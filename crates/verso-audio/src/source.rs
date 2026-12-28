//! A narration file as PCM on its own timeline: frame `n` is `n / rate` seconds
//! in, as media-overlay clip times count. That takes three things a bare
//! decoder doesn't do:
//!
//! - The encoder's lead-in is dropped and the track ends where its edit list
//!   says (`mp4`; MP3's gapless header does the same for Symphonia). A length
//!   a header states for only part of a file is measured instead.
//! - Packet times win over decoded lengths: a gap between packets plays as
//!   silence, and where packets overlap the audio already played is kept.
//! - A seek decodes from `PREROLL` before the target, to warm the decoder up,
//!   and drops everything before the target as overlap.

use crate::mask::{self, Patch};
use crate::{mp4, opus, tags};
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_MP3, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, TimeBase, Timestamp};

/// Seconds decoded before a seek's target. Opus needs 80 ms and AAC a packet;
/// the margin covers a gap between packets and MP3's bit reservoir.
const PREROLL: f64 = 1.0;
/// Silence is made this much at a time.
const SILENCE: u64 = 960;
/// This many packets in a row that won't decode end the track.
const MAX_FAILURES: u32 = 50;

enum Codec {
    Symphonia(Box<dyn AudioDecoder>),
    Opus(opus::Decoder),
}

impl Codec {
    /// Replaces `into` with a packet's interleaved samples and says their rate
    /// and channel count. None for a corrupt packet, which the next one's time
    /// covers.
    fn decode(&mut self, packet: &Packet, into: &mut Vec<i16>) -> Option<(u32, usize)> {
        into.clear();
        match self {
            Self::Opus(decoder) => {
                into.extend_from_slice(decoder.decode(&packet.data)?);
                Some((opus::RATE, decoder.channels()))
            }
            Self::Symphonia(decoder) => {
                // Whatever the error: damaged AAC also reads as a feature the
                // decoder lacks, or as running out of bits.
                let decoded = decoder.decode(packet).ok()?;
                decoded.copy_to_vec_interleaved(into);
                Some((decoded.spec().rate(), decoded.spec().channels().count()))
            }
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Symphonia(decoder) => decoder.reset(),
            Self::Opus(decoder) => decoder.reset(),
        }
    }
}

/// The file's container reader, with its first audio track.
fn demux(path: &Path, patches: &[Patch]) -> Result<(Box<dyn FormatReader>, Track, AudioCodecParameters)> {
    let file = mask::open(path, patches)?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(extension);
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let format = symphonia::default::get_probe()
        .probe(&hint, stream, FormatOptions::default(), MetadataOptions::default())
        .context("not an audio file Read along can play")?;
    let track = format.first_track_known_codec(TrackType::Audio).context("no audio track")?.clone();
    let params = track.codec_params.as_ref().and_then(|p| p.audio()).context("no audio track")?.clone();
    Ok((format, track, params))
}

/// The track's next packet. None at its end, or where the file is cut off.
fn next_packet(format: &mut dyn FormatReader, track: u32) -> Result<Option<Packet>> {
    loop {
        match format.next_packet() {
            Ok(Some(packet)) if packet.track_id == track => return Ok(Some(packet)),
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
}

/// The track's length in its ticks, from reading every packet.
fn measure((mut format, track, _): (Box<dyn FormatReader>, Track, AudioCodecParameters)) -> Result<u64> {
    let mut end = 0;
    while let Some(packet) = next_packet(format.as_mut(), track.id)? {
        // 0.6.1 leaves what the reader trims off an MP3 in `dur`.
        end = end.max(packet.pts.get().saturating_add_unsigned(packet.dur.get()));
    }
    Ok(end.max(0) as u64)
}

/// HE-AAC names its extension in front of an AAC-LC description or behind it,
/// and Symphonia refuses both. Told only of the LC core, it plays that: the
/// same speech with its top frequencies missing.
fn aac_core(config: &[u8]) -> Option<[u8; 2]> {
    let bits = u16::from_be_bytes([*config.first()?, *config.get(1)?]);
    match bits >> 11 {
        // LC: what follows these two bytes is the extension.
        2 => Some(bits.to_be_bytes()),
        // SBR or PS first: the same rate and channel fields, of the core.
        5 | 29 => Some((2 << 11 | bits & 0x07f8).to_be_bytes()),
        _ => None,
    }
}

pub struct Source {
    format: Box<dyn FormatReader>,
    codec: Codec,
    track: u32,
    /// Where the reader takes an MP3 to end, in ticks: what its first header
    /// says, or a guess. It trims packets there and won't seek past it.
    mp3_end: Option<u64>,
    time_base: TimeBase,
    rate: u32,
    channels: usize,
    /// Frames of the media before the track's time 0.
    lead_in: u64,
    /// Frames of silence before the media.
    delay: u64,
    /// Frames in the track.
    frames: u64,
    /// The next frame to hand out.
    cursor: u64,
    /// The frame `held` starts at.
    held_at: u64,
    /// Samples decoded and not yet handed out; empty when there are none.
    held: Vec<i16>,
}

impl Source {
    pub fn open(path: &Path) -> Result<Self> {
        let movie = mp4::read(path).context("not an audio file Read along can play")?;
        // What isn't an MP4 may carry tags the demuxer would take for audio.
        let patches = match &movie {
            Some(movie) => movie.others.clone(),
            None => tags::find(path)?,
        };
        let movie = movie.unwrap_or_default();
        let (mut format, track, mut params) = demux(path, &patches)?;
        // What a header states may cover only the start: the first of several
        // MP3s joined up, or a fragmented MP4's first fragment (whose own
        // headers `mp4` sums). An MP3 without a LAME header only guesses.
        let mp3 = params.codec == CODEC_ID_MP3;
        let stated = track.duration.map(Duration::get);
        let mut length = movie.length.or(stated.filter(|_| !mp3)).filter(|&ticks| ticks > 0);
        if length.is_none() {
            let end = measure(demux(path, &patches)?)?;
            // An encoder's padding, where a header names it, isn't the track's.
            length = Some(end.saturating_sub(track.padding.unwrap_or(0).into()));
            format = demux(path, &patches)?.0;
        }
        let time_base = track.time_base.context("the track has no clock")?;
        let head = match params.codec {
            CODEC_ID_OPUS => Some(opus::Head::parse(params.extra_data.as_deref().context("no Opus header")?)?),
            _ => None,
        };
        if params.codec == CODEC_ID_AAC
            && let Some(core) = params.extra_data.as_deref().and_then(aac_core)
        {
            params.extra_data = Some(core.into());
        }
        let codec = match &head {
            Some(head) => Codec::Opus(opus::Decoder::new(head)?),
            None => Codec::Symphonia(
                symphonia::default::get_codecs()
                    .make_audio_decoder(&params, &AudioDecoderOptions::default())
                    .context("an audio format Read along can't decode")?,
            ),
        };
        let mut this = Self {
            format,
            codec,
            track: track.id,
            mp3_end: stated.filter(|_| mp3),
            time_base,
            rate: 0,
            channels: 0,
            lead_in: 0,
            delay: 0,
            frames: u64::MAX,
            cursor: 0,
            held_at: 0,
            held: Vec::new(),
        };

        // The first packet that decodes tells what comes out.
        let mut first = Vec::new();
        for _ in 0..MAX_FAILURES {
            let packet = this.packet()?.context("the track has no audio")?;
            if let Some(spec) = this.codec.decode(&packet, &mut first).filter(|_| !first.is_empty()) {
                (this.rate, this.channels) = spec;
                break;
            }
        }
        ensure!(this.rate > 0, "the audio can't be decoded");
        ensure!((1..=2).contains(&this.channels), "only mono and stereo audio is supported");

        let held = length.map(|ticks| this.frames_in(ticks));
        match movie.edit {
            Some(edit) => {
                let scaled =
                    |ticks: u64, scale: u32| (u128::from(ticks) * u128::from(this.rate) / u128::from(scale)) as u64;
                this.lead_in = scaled(edit.start, edit.media_scale);
                this.delay = scaled(edit.delay, edit.movie_scale);
                this.frames = if edit.duration > 0 {
                    this.delay + scaled(edit.duration, edit.movie_scale)
                } else {
                    this.delay + held.context("the track has no length")?.saturating_sub(this.lead_in)
                };
            }
            None => {
                this.lead_in = head.map_or(0, |h| h.pre_skip);
                this.frames = held.context("the track has no length")?.saturating_sub(this.lead_in);
            }
        }
        this.seek(0.0)?;
        Ok(this)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Frames in the track.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The frame `read` hands out next.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Goes to `seconds` into the track.
    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        let target = ((seconds.max(0.0) * f64::from(self.rate)).round() as u64).min(self.frames);
        let preroll = (PREROLL * f64::from(self.rate)) as u64;
        // A target at the very end still has to land inside the media.
        let media = (target.min(self.frames.saturating_sub(1)).saturating_sub(self.delay) + self.lead_in)
            .saturating_sub(preroll);
        let ticks = u128::from(media) * u128::from(self.time_base.denom.get())
            / (u128::from(self.time_base.numer.get()) * u128::from(self.rate));
        let ticks = ticks as u64;
        let reach = self.mp3_end.map_or(ticks, |end| end.min(ticks));
        let to = SeekTo::Timestamp { ts: Timestamp::new(reach as i64), track_id: self.track };
        self.format.seek(SeekMode::Accurate, to).context("seeking")?;
        // The rest of the way is read on, without decoding.
        while reach < ticks
            && self.packet()?.is_some_and(|p| p.pts.get().saturating_add_unsigned(p.dur.get()) < ticks as i64)
        {}
        self.codec.reset();
        self.held.clear();
        self.cursor = target;
        Ok(())
    }

    /// Fills `pcm` with the next stretch of the track; false at its end.
    pub fn read(&mut self, pcm: &mut Vec<i16>) -> Result<bool> {
        pcm.clear();
        loop {
            if self.cursor >= self.frames || (self.held.is_empty() && !self.decode()?) {
                return Ok(false);
            }
            if self.held_at > self.cursor {
                let frames = (self.held_at.min(self.frames) - self.cursor).min(SILENCE);
                pcm.resize(frames as usize * self.channels, 0);
                self.cursor += frames;
                return Ok(true);
            }
            let length = (self.held.len() / self.channels) as u64;
            let skip = self.cursor - self.held_at;
            let take = length.saturating_sub(skip).min(self.frames - self.cursor);
            let from = skip.min(length) as usize * self.channels;
            pcm.extend_from_slice(&self.held[from..from + take as usize * self.channels]);
            self.cursor += take;
            self.held.clear();
            if take > 0 {
                return Ok(true);
            }
        }
    }

    /// Ticks of the track's clock, as frames.
    fn frames_in(&self, ticks: u64) -> u64 {
        (u128::from(ticks) * u128::from(self.time_base.numer.get()) * u128::from(self.rate)
            / u128::from(self.time_base.denom.get())) as u64
    }

    fn packet(&mut self) -> Result<Option<Packet>> {
        let mut packet = next_packet(self.format.as_mut(), self.track)?;
        if let Some(packet) = packet.as_mut().filter(|_| self.mp3_end.is_some()) {
            packet.trim_end = Duration::ZERO;
        }
        Ok(packet)
    }

    /// Holds the next packet that reaches the track's own timeline; false when
    /// there are none left.
    fn decode(&mut self) -> Result<bool> {
        let mut failures = 0;
        while let Some(packet) = self.packet()? {
            // One that comes out unlike the rest can't be played among them.
            if self.codec.decode(&packet, &mut self.held) != Some((self.rate, self.channels)) {
                self.held.clear();
                failures += 1;
                if failures >= MAX_FAILURES {
                    bail!("the audio can't be decoded");
                }
                continue;
            }
            failures = 0;
            // The decoder has dropped `trim_start` frames' worth already.
            let at = self.frames_in(packet.pts.get().saturating_add_unsigned(packet.trim_start.get()).max(0) as u64);
            let cut = self.lead_in.saturating_sub(at);
            if cut >= (self.held.len() / self.channels) as u64 {
                self.held.clear();
                continue;
            }
            self.held.drain(..cut as usize * self.channels);
            self.held_at = at + cut - self.lead_in + self.delay;
            return Ok(true);
        }
        Ok(false)
    }
}
