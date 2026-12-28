//! The ID3v2 and APEv2 tags of an MP3 past those it opens with: appended, or
//! where two files were joined. Symphonia hunts for frames through them, and a
//! picture holds bytes that pass for frames, which add to the track's length,
//! move what follows, or end it with nothing decodable. So they are blanked.
//! The ID3v2 tags in front are left for it to read as tags.

use crate::mask::Patch;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

/// Read at a time.
const BLOCK: usize = 64 << 10;
/// The longer of the two tags' headers.
const HEADER: usize = 32;

pub fn find(path: &Path) -> std::io::Result<Vec<Patch>> {
    let mut file = File::open(path)?;
    let mut block = Vec::with_capacity(BLOCK);
    let mut found = Vec::new();
    let (mut at, mut leading) = (0, true);
    loop {
        file.seek(SeekFrom::Start(at))?;
        block.clear();
        (&mut file).take(BLOCK as u64).read_to_end(&mut block)?;
        if block.is_empty() {
            return Ok(found);
        }
        if leading {
            if let Some(size) = id3v2(&block) {
                at += size;
                continue;
            }
            leading = false;
        }
        // In a full block, stop short of where a header could be cut off.
        let limit = if block.len() == BLOCK { BLOCK - HEADER } else { block.len() };
        let tag = block[..limit].iter().enumerate().filter(|&(_, b)| matches!(b, b'I' | b'A')).find_map(|(i, _)| {
            let here = at + i as u64;
            id3v2(&block[i..]).map(|size| here..here + size).or_else(|| ape(&block[i..], here))
        });
        match tag {
            Some(range) => {
                at = range.end;
                found.push(Patch { range, with: &[0] });
            }
            None => at += limit as u64,
        }
    }
}

/// The length of the ID3v2 tag `bytes` starts with, its footer included.
fn id3v2(bytes: &[u8]) -> Option<u64> {
    let &[b'I', b'D', b'3', 2..=4, 0, flags, a, b, c, d, ..] = bytes else { return None };
    if flags & 0x0f != 0 || (a | b | c | d) & 0x80 != 0 {
        return None;
    }
    let size = [a, b, c, d].iter().fold(0, |size, &byte| size << 7 | u64::from(byte));
    let footer = if flags & 0x10 != 0 { 10 } else { 0 };
    Some(10 + size + footer)
}

/// Where the APE tag lies whose header or footer `bytes` starts with, `at`
/// bytes into the file.
fn ape(bytes: &[u8], at: u64) -> Option<Range<u64>> {
    let rest = bytes.strip_prefix(b"APETAGEX")?;
    let word = |i: usize| Some(u32::from_le_bytes(rest.get(i..i + 4)?.try_into().ok()?));
    let (version, size, flags) = (word(0)?, u64::from(word(4)?), word(12)?);
    if version != 1000 && version != 2000 {
        return None;
    }
    // The size counts the items and the footer, and says which end this is.
    let end = at + HEADER as u64;
    Some(if flags & 1 << 29 != 0 { at..end + size } else { end.saturating_sub(size)..end })
}
