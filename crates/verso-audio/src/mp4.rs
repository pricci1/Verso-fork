//! An MP4's `moov`, for what Symphonia reads there and gets wrong:
//!
//! - The edit list isn't applied: how much of the start of the audio is the
//!   encoder's lead-in, how long the track plays, and any silence before it.
//!   Narration clip times count from there.
//! - A seek moves every track and fails when one ends before the target, as a
//!   chapter or cover track does, so it is shown the first audio track alone.
//! - A fragmented file's length is taken from its first fragment.

use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use symphonia::core::io::MediaSource;

/// What `moov` says of the first audio track. All empty for a file that isn't
/// an MP4.
#[derive(Default)]
pub struct Movie {
    pub edit: Option<Edit>,
    /// More samples follow in fragments.
    pub fragmented: bool,
    /// Where in the file the names of the other tracks' boxes are.
    others: Vec<u64>,
}

#[derive(Debug, PartialEq)]
pub struct Edit {
    /// Silence before the audio starts, in movie ticks.
    pub delay: u64,
    /// Where in the media it starts, in media ticks.
    pub start: u64,
    /// How long it plays, in movie ticks; 0 is to the end.
    pub duration: u64,
    /// Ticks per second.
    pub movie_scale: u32,
    pub media_scale: u32,
}

/// A `moov` larger than this isn't believed.
const MAX_MOOV: u64 = 64 << 20;

pub fn read(path: &Path) -> Result<Movie> {
    let mut file = File::open(path)?;
    let end = file.metadata()?.len();
    let (mut at, mut mp4) = (0, false);
    while at + 8 <= end {
        file.seek(SeekFrom::Start(at))?;
        let mut header = [0; 16];
        file.read_exact(&mut header[..8])?;
        let (mut size, mut skip) = (u64::from(u32_at(&header, 0)?), 8);
        if size == 1 {
            file.read_exact(&mut header[8..])?;
            (size, skip) = (u64_at(&header, 8)?, 16);
        } else if size == 0 {
            size = end - at;
        }
        match &header[4..8] {
            b"ftyp" => mp4 = true,
            _ if !mp4 => break,
            b"moov" => {
                let size = size.checked_sub(skip).filter(|&n| n <= MAX_MOOV).context("bad MP4 header")?;
                let mut moov = vec![0; size as usize];
                file.read_exact(&mut moov)?;
                return from_moov(&moov, at + skip);
            }
            _ => {}
        }
        ensure!(size >= skip, "bad MP4 box");
        at = at.saturating_add(size);
    }
    Ok(Movie::default())
}

/// `moov`'s payload, which starts `base` bytes into the file.
fn from_moov(moov: &[u8], base: u64) -> Result<Movie> {
    let movie_scale = timescale(child(moov, b"mvhd").context("no mvhd")?)?;
    let mut movie = Movie::default();
    let mut audio = None;
    for (at, name, trak) in boxes(moov) {
        if name != *b"trak" {
            continue;
        }
        let mdia = child(trak, b"mdia");
        let handler = mdia.and_then(|mdia| child(mdia, b"hdlr")).and_then(|hdlr| hdlr.get(8..12));
        match mdia.filter(|_| audio.is_none() && handler == Some(b"soun")) {
            Some(mdia) => {
                audio = Some(track_id(child(trak, b"tkhd").context("no tkhd")?)?);
                movie.edit = edit(trak, mdia, movie_scale)?;
            }
            None => movie.others.push(base + at as u64),
        }
    }
    // With no track known for sound, leave it to Symphonia to find one.
    let Some(audio) = audio else { return Ok(Movie::default()) };
    // Fragments are described track by track here, and must match the tracks.
    if let Some((at, _, mvex)) = boxes(moov).find(|(_, name, _)| name == b"mvex") {
        movie.fragmented = true;
        for (inner, name, trex) in boxes(mvex) {
            if name == *b"trex" && u32_at(trex, 4)? != audio {
                movie.others.push(base + (at + 4 + inner) as u64);
            }
        }
    }
    Ok(movie)
}

fn track_id(tkhd: &[u8]) -> Result<u32> {
    u32_at(tkhd, if tkhd.first() == Some(&1) { 20 } else { 12 })
}

fn edit(trak: &[u8], mdia: &[u8], movie_scale: u32) -> Result<Option<Edit>> {
    let media_scale = timescale(child(mdia, b"mdhd").context("no mdhd")?)?;
    let Some(elst) = child(trak, b"edts").and_then(|edts| child(edts, b"elst")) else { return Ok(None) };
    let long = elst.first() == Some(&1);
    let size = if long { 20 } else { 12 };
    let (mut delay, mut edit) = (0, None::<Edit>);
    for i in 0..u32_at(elst, 4)? as usize {
        let at = 8 + i * size;
        // A time of -1 is an empty edit: silence.
        let (duration, start) = if long {
            (u64_at(elst, at)?, u64_at(elst, at + 8)? as i64)
        } else {
            (u64::from(u32_at(elst, at)?), i64::from(u32_at(elst, at + 4)? as i32))
        };
        match (u64::try_from(start), &mut edit) {
            (Ok(start), None) => edit = Some(Edit { delay, start, duration, movie_scale, media_scale }),
            // Parts aren't followed one by one: play from the first to the end.
            (Ok(_), Some(first)) => first.duration = 0,
            (Err(_), None) => delay += duration,
            (Err(_), Some(_)) => {}
        }
    }
    Ok(edit)
}

/// The `timescale` of an `mvhd` or `mdhd`.
fn timescale(header: &[u8]) -> Result<u32> {
    let scale = u32_at(header, if header.first() == Some(&1) { 20 } else { 12 })?;
    ensure!(scale > 0, "MP4 timescale is zero");
    Ok(scale)
}

/// The boxes of a container's payload, up to the first that doesn't fit: where
/// each one's name is, the name, and its payload.
fn boxes(data: &[u8]) -> impl Iterator<Item = (usize, [u8; 4], &[u8])> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let size = u32_at(data, at).ok()? as usize;
        let name = data.get(at + 4..at + 8)?.try_into().ok()?;
        let payload = data.get(at + 8..at.checked_add(size)?)?;
        let found = (at + 4, name, payload);
        at += size;
        Some(found)
    })
}

fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(_, found, _)| found == name).map(|(_, _, payload)| payload)
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data.get(at..at + 4).context("MP4 box is cut short")?;
    Ok(u32::from_be_bytes(bytes.try_into()?))
}

fn u64_at(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from(u32_at(data, at)?) << 32 | u64::from(u32_at(data, at + 4)?))
}

/// The file as the demuxer is to see it: the other tracks' boxes renamed to
/// `free`, which it skips.
pub struct Masked {
    file: File,
    at: u64,
    others: Vec<u64>,
}

impl Movie {
    pub fn mask(&self, path: &Path) -> Result<Masked> {
        Ok(Masked { file: File::open(path)?, at: 0, others: self.others.clone() })
    }
}

impl Read for Masked {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(into)?;
        for &name in &self.others {
            for (i, &byte) in b"free".iter().enumerate() {
                let offset = (name + i as u64).checked_sub(self.at).filter(|&o| o < read as u64);
                if let Some(offset) = offset {
                    into[offset as usize] = byte;
                }
            }
        }
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Masked {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.at = self.file.seek(to)?;
        Ok(self.at)
    }
}

impl MediaSource for Masked {
    fn is_seekable(&self) -> bool {
        self.file.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.file.byte_len()
    }
}
