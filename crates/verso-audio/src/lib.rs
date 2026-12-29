//! Read along's audio engine. A `Stream` turns a narration file (Opus or
//! AAC-LC in MP4, or MP3) into interleaved 16-bit PCM at the file's own rate
//! and channel count, at any speed without changing pitch, and maps frames of
//! that output back to seconds of the track.
//!
//! Output buffers on the way to the headphones run seconds ahead of what is
//! heard, so the caller counts the frames its sink has taken and asks
//! `position_at` where that is.
//!
//! Decoding is `source`; blocking and file reads are the caller's to keep off
//! the UI thread. `serve` is the decoder process that plays a `Stream`, and
//! `protocol` what it and Verso say to each other.

mod mask;
mod mp4;
mod opus;
pub mod protocol;
pub mod serve;
mod sonic;
mod source;
mod tags;

use anyhow::Result;
use sonic::Sonic;
use source::Source;
use std::path::Path;

/// A point where an output frame and the track's frame that made it are known:
/// where a speed began, and every second of output Sonic makes. Sonic's length
/// is only about its speed, up to 0.5 s out over 10 minutes (measured), so
/// positions are read between these and not reckoned from the speed.
struct Mark {
    /// In output frames.
    out: u64,
    /// In the track's frames.
    at: u64,
    speed: f64,
}

pub struct Stream {
    source: Source,
    speed: f64,
    /// None at 1x, which passes through untouched.
    tempo: Option<Sonic>,
    /// Since the last seek, oldest first.
    marks: Vec<Mark>,
    /// Frames handed out since the last seek.
    output: u64,
    /// The last of the track has been handed out.
    ended: bool,
    decoded: Vec<i16>,
}

impl Stream {
    /// Opens the track at its start, at 1x.
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            source: Source::open(path)?,
            speed: 1.0,
            tempo: None,
            marks: Vec::new(),
            output: 0,
            ended: false,
            decoded: Vec::new(),
        })
    }

    /// Frames per second of the output.
    pub fn rate(&self) -> u32 {
        self.source.rate()
    }

    /// 1 or 2.
    pub fn channels(&self) -> usize {
        self.source.channels()
    }

    /// The track's length in seconds.
    pub fn duration(&self) -> f64 {
        self.seconds(self.source.frames())
    }

    /// Takes effect from the next `read`: what is already out keeps its speed.
    /// `speed` is positive; Verso offers 0.5 to 3.
    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed;
    }

    /// Goes to `seconds` into the track. Output frames count from 0 again, so
    /// the caller drops what it had buffered.
    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        self.source.seek(seconds)?;
        self.tempo = None;
        self.marks.clear();
        self.output = 0;
        self.ended = false;
        Ok(())
    }

    /// Fills `pcm` with the next of the output; false once there is no more.
    pub fn read(&mut self, pcm: &mut Vec<i16>) -> Result<bool> {
        pcm.clear();
        while pcm.is_empty() && !self.ended {
            if self.marks.last().is_none_or(|mark| mark.speed != self.speed) {
                // What the old speed still holds comes first.
                if let Some(tempo) = self.tempo.take() {
                    tempo.finish(pcm)?;
                }
                let out = self.output + (pcm.len() / self.channels()) as u64;
                self.marks.push(Mark { out, at: self.source.cursor(), speed: self.speed });
                if self.speed != 1.0 {
                    self.tempo = Some(Sonic::new(self.rate(), self.channels(), self.speed)?);
                }
                if !pcm.is_empty() {
                    break;
                }
            }
            if !self.source.read(&mut self.decoded)? {
                if let Some(tempo) = self.tempo.take() {
                    tempo.finish(pcm)?;
                }
                self.ended = true;
            } else if let Some(tempo) = &mut self.tempo {
                tempo.write(&self.decoded, pcm)?;
                self.mark_along(pcm.len());
            } else {
                pcm.extend_from_slice(&self.decoded);
            }
        }
        self.output += (pcm.len() / self.channels()) as u64;
        Ok(!pcm.is_empty())
    }

    /// Seconds into the track once `played` frames of output, counted since the
    /// last seek, have been heard.
    pub fn position_at(&self, played: u64) -> f64 {
        let played = played.min(self.output);
        let next = self.marks.partition_point(|mark| mark.out <= played);
        let Some(mark) = next.checked_sub(1).map(|i| &self.marks[i]) else {
            return self.seconds(self.source.cursor());
        };
        let end = match self.marks.get(next) {
            Some(mark) => Some((mark.out, mark.at)),
            None => self.ended.then(|| (self.output, self.source.cursor())),
        };
        let (limit, ratio) = match end {
            Some((out, at)) if out > mark.out => (at, (at - mark.at) as f64 / (out - mark.out) as f64),
            _ => (self.source.cursor(), mark.speed),
        };
        let at = mark.at + ((played - mark.out) as f64 * ratio).round() as u64;
        self.seconds(at.min(limit))
    }

    /// Marks where Sonic has got to, a second of output after the last mark.
    fn mark_along(&mut self, waiting: usize) {
        let out = self.output + (waiting / self.channels()) as u64;
        let Some(last) = self.marks.last() else { return };
        if out - last.out < u64::from(self.rate()) {
            return;
        }
        // Sonic holds back about its longest pitch period, 1/65 s.
        let at = self.source.cursor().saturating_sub(u64::from(self.rate() / 65)).max(last.at);
        self.marks.push(Mark { out, at, speed: last.speed });
    }

    fn seconds(&self, frames: u64) -> f64 {
        frames as f64 / f64::from(self.rate())
    }
}
