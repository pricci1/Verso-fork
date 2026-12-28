//! A file as the demuxer is to see it: stretches of it read as something else,
//! to keep from it what it would trip over.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;
use symphonia::core::io::MediaSource;

#[derive(Clone)]
pub struct Patch {
    /// Where in the file.
    pub range: Range<u64>,
    /// What it reads as, repeated over the range.
    pub with: &'static [u8],
}

pub struct Masked {
    file: File,
    at: u64,
    patches: Vec<Patch>,
}

pub fn open(path: &Path, patches: &[Patch]) -> std::io::Result<Masked> {
    Ok(Masked { file: File::open(path)?, at: 0, patches: patches.to_vec() })
}

impl Read for Masked {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(into)?;
        let end = self.at + read as u64;
        for patch in &self.patches {
            for at in patch.range.start.max(self.at)..patch.range.end.min(end) {
                into[(at - self.at) as usize] = patch.with[(at - patch.range.start) as usize % patch.with.len()];
            }
        }
        self.at = end;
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
