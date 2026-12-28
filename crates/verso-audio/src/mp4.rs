//! An MP4's `moov`, for what Symphonia reads there and gets wrong:
//!
//! - The edit list isn't applied: how much of the start of the audio is the
//!   encoder's lead-in, how long the track plays, and any silence before it.
//!   Narration clip times count from there.
//! - A seek moves every track and fails when one ends before the target, as a
//!   chapter or cover track does, so it is shown one audio track alone.
//! - A fragmented file's length is taken from its first fragment. Reading every
//!   packet for it takes time that grows with the square of a fragment's size
//!   (3 s for an hour in one), so it is summed from the fragments' headers.

use crate::mask::Patch;
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// What the file says of the audio track to play.
#[derive(Default)]
pub struct Movie {
    pub edit: Option<Edit>,
    /// A fragmented file's length, in media ticks.
    pub length: Option<u64>,
    /// Renames the other tracks' boxes to `free`, which the demuxer skips.
    pub others: Vec<Patch>,
}

/// What a fragment leaves to the header to say.
struct Fragmented {
    track: u32,
    /// Of a sample, in media ticks.
    duration: u32,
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

/// A `moov` or `moof` larger than this isn't believed.
const MAX_BOX: u64 = 64 << 20;

/// None for a file that isn't an MP4.
pub fn read(path: &Path) -> Result<Option<Movie>> {
    let mut file = File::open(path)?;
    let end = file.metadata()?.len();
    let (mut at, mut mp4) = (0, false);
    let mut movie = None::<(Movie, Option<Fragmented>)>;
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
        let mut payload = || -> Result<Vec<u8>> {
            let size = size.checked_sub(skip).filter(|&n| n <= MAX_BOX).context("bad MP4 header")?;
            let mut payload = vec![0; size as usize];
            file.read_exact(&mut payload)?;
            Ok(payload)
        };
        match &header[4..8] {
            b"ftyp" => mp4 = true,
            _ if !mp4 => break,
            b"moov" if movie.is_none() => {
                let found = from_moov(&payload()?, at + skip)?;
                let fragmented = found.1.is_some();
                movie = Some(found);
                if !fragmented {
                    break;
                }
            }
            // One cut off ends the file.
            b"moof" if size <= end - at => {
                if let Some((movie, Some(fragmented))) = &mut movie {
                    let ticks = fragment(&payload()?, fragmented)?;
                    movie.length = movie.length.map(|length| length.saturating_add(ticks));
                }
            }
            _ => {}
        }
        // Damage past `moov` is left for the demuxer to meet.
        if movie.is_some() && size < skip {
            break;
        }
        ensure!(size >= skip, "bad MP4 box");
        at = at.saturating_add(size);
    }
    Ok(mp4.then(|| movie.map_or_else(Movie::default, |(movie, _)| movie)))
}

/// `moov`'s payload, which starts `base` bytes into the file.
fn from_moov(moov: &[u8], base: u64) -> Result<(Movie, Option<Fragmented>)> {
    let movie_scale = timescale(child(moov, b"mvhd").context("no mvhd")?)?;
    let traks = || boxes(moov).filter(|(_, name, _)| name == b"trak");
    let sound = || traks().filter(|&(_, _, trak)| is_sound(trak));
    // The first the decoders know, else whatever Symphonia makes of the first.
    // With none for sound, leave it to Symphonia to find one.
    let Some((chosen, _, trak)) = sound().find(|&(_, _, trak)| is_known(trak)).or_else(|| sound().next()) else {
        return Ok((Movie::default(), None));
    };
    let track = track_id(child(trak, b"tkhd").context("no tkhd")?)?;
    let mdia = child(trak, b"mdia").context("no mdia")?;
    let hide = |name: u64| Patch { range: base + name..base + name + 4, with: b"free" };
    let mut movie = Movie {
        edit: edit(trak, mdia, movie_scale)?,
        length: None,
        others: traks().filter(|&(at, ..)| at != chosen).map(|(at, ..)| hide(at as u64)).collect(),
    };
    let Some((at, _, mvex)) = boxes(moov).find(|(_, name, _)| name == b"mvex") else { return Ok((movie, None)) };
    // Fragments are described track by track here, and must match the tracks.
    let mut duration = 0;
    for (inner, name, trex) in boxes(mvex) {
        if name != *b"trex" {
            continue;
        }
        if u32_at(trex, 4)? == track {
            duration = u32_at(trex, 12)?;
        } else {
            movie.others.push(hide((at + 4 + inner) as u64));
        }
    }
    movie.length = Some(listed(mdia)?);
    Ok((movie, Some(Fragmented { track, duration })))
}

fn is_sound(trak: &[u8]) -> bool {
    let handler = child(trak, b"mdia").and_then(|mdia| child(mdia, b"hdlr"));
    handler.and_then(|hdlr| hdlr.get(8..12)) == Some(b"soun")
}

/// Whether the track's samples are described as AAC or MP3, both `mp4a`, or
/// Opus.
fn is_known(trak: &[u8]) -> bool {
    let table = child(trak, b"mdia").and_then(|mdia| child(mdia, b"minf")).and_then(|minf| child(minf, b"stbl"));
    let entry = table.and_then(|stbl| child(stbl, b"stsd")).and_then(|stsd| stsd.get(12..16));
    matches!(entry, Some(b"mp4a" | b"Opus" | b".mp3"))
}

/// The ticks of the samples `moov` itself lists, ahead of any fragment.
fn listed(mdia: &[u8]) -> Result<u64> {
    let table = child(mdia, b"minf").and_then(|minf| child(minf, b"stbl")).and_then(|stbl| child(stbl, b"stts"));
    let stts = table.context("no stts")?;
    let mut ticks = 0u64;
    for i in 0..u32_at(stts, 4)? as usize {
        let run = u64::from(u32_at(stts, 8 + 8 * i)?) * u64::from(u32_at(stts, 12 + 8 * i)?);
        ticks = ticks.saturating_add(run);
    }
    Ok(ticks)
}

/// The ticks of the track's samples in one `moof`.
fn fragment(moof: &[u8], of: &Fragmented) -> Result<u64> {
    let mut ticks = 0u64;
    for (_, name, traf) in boxes(moof) {
        if name != *b"traf" {
            continue;
        }
        let tfhd = child(traf, b"tfhd").context("no tfhd")?;
        if u32_at(tfhd, 4)? != of.track {
            continue;
        }
        let flags = u32_at(tfhd, 0)?;
        // The default duration follows a data offset and a description index.
        let before = if flags & 0x01 != 0 { 8 } else { 0 } + if flags & 0x02 != 0 { 4 } else { 0 };
        let default = if flags & 0x08 != 0 { u32_at(tfhd, 8 + before)? } else { of.duration };
        for (_, name, trun) in boxes(traf) {
            if name != *b"trun" {
                continue;
            }
            let (flags, count) = (u32_at(trun, 0)?, u32_at(trun, 4)?);
            if flags & 0x100 == 0 {
                ticks = ticks.saturating_add(u64::from(count) * u64::from(default));
                continue;
            }
            // Past the data offset and first sample's flags, a row for each
            // sample: duration, then size, flags and composition offset.
            let start = 8 + 4 * (flags & 0x005).count_ones() as usize;
            let row = 4 * (flags & 0xf00).count_ones() as usize;
            for i in 0..count as usize {
                ticks = ticks.saturating_add(u64::from(u32_at(trun, start + i * row)?));
            }
        }
    }
    Ok(ticks)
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
