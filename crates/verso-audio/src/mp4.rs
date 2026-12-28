//! An MP4's edit list, which Symphonia reads and doesn't apply: how much of
//! the start of the audio is the encoder's lead-in, how long the track plays,
//! and any silence before it. Narration clip times count from there.

use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The first audio track's edit.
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

/// None for a file that isn't an MP4, or has no edit list.
pub fn edit(path: &Path) -> Result<Option<Edit>> {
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
            _ if !mp4 => return Ok(None),
            b"moov" => {
                let size = size.checked_sub(skip).filter(|&n| n <= MAX_MOOV).context("bad MP4 header")?;
                let mut moov = vec![0; size as usize];
                file.read_exact(&mut moov)?;
                return from_moov(&moov);
            }
            _ => {}
        }
        ensure!(size >= skip, "bad MP4 box");
        at = at.saturating_add(size);
    }
    Ok(None)
}

fn from_moov(moov: &[u8]) -> Result<Option<Edit>> {
    let movie_scale = timescale(child(moov, b"mvhd").context("no mvhd")?)?;
    for (name, trak) in boxes(moov) {
        let Some(mdia) = child(trak, b"mdia").filter(|_| name == *b"trak") else { continue };
        if child(mdia, b"hdlr").and_then(|hdlr| hdlr.get(8..12)) != Some(b"soun") {
            continue;
        }
        let media_scale = timescale(child(mdia, b"mdhd").context("no mdhd")?)?;
        let Some(elst) = child(trak, b"edts").and_then(|edts| child(edts, b"elst")) else { return Ok(None) };
        let long = elst.first() == Some(&1);
        let size = if long { 20 } else { 12 };
        let mut delay = 0;
        for i in 0..u32_at(elst, 4)? as usize {
            let at = 8 + i * size;
            // A time of -1 is an empty edit: silence.
            let (duration, start) = if long {
                (u64_at(elst, at)?, u64_at(elst, at + 8)? as i64)
            } else {
                (u64::from(u32_at(elst, at)?), i64::from(u32_at(elst, at + 4)? as i32))
            };
            match u64::try_from(start) {
                Ok(start) => return Ok(Some(Edit { delay, start, duration, movie_scale, media_scale })),
                Err(_) => delay += duration,
            }
        }
        return Ok(None);
    }
    Ok(None)
}

/// The `timescale` of an `mvhd` or `mdhd`.
fn timescale(header: &[u8]) -> Result<u32> {
    let scale = u32_at(header, if header.first() == Some(&1) { 20 } else { 12 })?;
    ensure!(scale > 0, "MP4 timescale is zero");
    Ok(scale)
}

/// The boxes of a container's payload, up to the first that doesn't fit.
fn boxes(mut data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let size = u32_at(data, 0).ok()? as usize;
        let name = data.get(4..8)?.try_into().ok()?;
        let payload = data.get(8..size)?;
        data = &data[size..];
        Some((name, payload))
    })
}

fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(found, _)| found == name).map(|(_, payload)| payload)
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data.get(at..at + 4).context("MP4 box is cut short")?;
    Ok(u32::from_be_bytes(bytes.try_into()?))
}

fn u64_at(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from(u32_at(data, at)?) << 32 | u64::from(u32_at(data, at + 4)?))
}
