//! Audio for the player, copied out of the EPUB into `cache/readalong/`, ported
//! from KOReadalong's `materializer.lua`. On disk, because the Kindle's /tmp
//! is small. One file at a time, two during a handoff; they are disposable, so
//! they aren't synced, and leftovers from a crash go at the next start.

use super::coordinator::{Failure, Files};
use crate::platform::audio::Notice;
use anyhow::{Context, Result};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Left free beside the extracted file.
const MARGIN: u64 = 32 << 20;

type FreeSpace = fn(&Path) -> io::Result<u64>;

pub struct Extractor {
    book: PathBuf,
    dir: PathBuf,
    free: FreeSpace,
    owned: Vec<PathBuf>,
}

/// Every name this process gives a file starts with this.
fn prefix() -> String {
    format!("audio-{}-", std::process::id())
}

impl Extractor {
    pub fn new(book: PathBuf, dir: PathBuf) -> Self {
        Self { book, dir, free: crate::update::download::free_space, owned: Vec::new() }
    }

    fn copy(&mut self, audio_path: &str) -> Result<Result<PathBuf, Failure>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&self.book)?)?;
        let mut entry = zip.by_name(audio_path).with_context(|| format!("missing EPUB entry {audio_path}"))?;
        std::fs::create_dir_all(&self.dir)?;
        if (self.free)(&self.dir)? < entry.size().saturating_add(MARGIN) {
            let message = Notice::new("readalong-error-no-space");
            return Ok(Err(Failure { message, recoverable: true }));
        }
        // The player may go by the extension.
        let suffix = Path::new(audio_path)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.len() <= 15 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map_or(String::new(), |e| format!(".{e}"));
        let path = self.dir.join(format!("{}{}{suffix}", prefix(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut file = std::fs::File::create(&path)?;
        self.owned.push(path.clone());
        let started = Instant::now();
        match io::copy(&mut entry, &mut file) {
            Ok(bytes) => log::info!("read-along: extracted {audio_path}, {bytes} bytes, in {:?}", started.elapsed()),
            Err(e) => {
                let _ = self.remove(&path);
                return Err(e.into());
            }
        }
        Ok(Ok(path))
    }
}

impl Files for Extractor {
    fn extract(&mut self, audio_path: &str) -> Result<PathBuf, Failure> {
        self.copy(audio_path)
            .unwrap_or_else(|e| Err(Failure { message: Notice::of("readalong-error-extract", e), recoverable: false }))
    }

    fn remove(&mut self, path: &Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        self.owned.retain(|owned| owned != path);
        Ok(())
    }

    fn cleanup(&mut self) {
        for path in self.owned.clone() {
            if let Err(e) = self.remove(&path) {
                log::warn!("read-along: removing {}: {e:#}", path.display());
            }
        }
    }
}

/// Removes what an earlier run left, off the UI thread.
pub fn clear_leftovers(dir: PathBuf) {
    let spawned = std::thread::Builder::new().name("verso-overlays".into()).spawn(move || remove_others(&dir));
    if let Err(e) = spawned {
        log::warn!("read-along: couldn't clear old audio: {e}");
    }
}

fn remove_others(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("audio-")
            && !name.starts_with(&prefix())
            && let Err(e) = std::fs::remove_file(entry.path())
        {
            log::warn!("read-along: removing {name}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_one_entry_only_with_room_to_spare_and_removes_what_it_owns() {
        let book = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chapter-transition.epub");
        let dir = tempfile::tempdir().unwrap();
        let mut extractor = Extractor::new(book.clone(), dir.path().join("readalong"));

        // The entry is 19,244 bytes.
        extractor.free = |_| Ok(MARGIN + 19_243);
        let failure = extractor.extract("audio/001.wav").unwrap_err();
        assert!(failure.recoverable, "{}", failure.message);
        assert_eq!(std::fs::read_dir(&extractor.dir).unwrap().count(), 0);

        extractor.free = |_| Ok(MARGIN + 19_244);
        let first = extractor.extract("audio/001.wav").unwrap();
        assert_eq!(first.extension().unwrap(), "wav");
        let mut expected = Vec::new();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(book).unwrap()).unwrap();
        io::Read::read_to_end(&mut zip.by_name("audio/001.wav").unwrap(), &mut expected).unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), expected);
        assert!(!extractor.extract("audio/missing.wav").unwrap_err().recoverable);

        // A crashed run's file goes at the next start; this run's stays.
        let stale = extractor.dir.join("audio-0-1.wav");
        std::fs::write(&stale, b"old").unwrap();
        remove_others(&extractor.dir);
        assert!(!stale.exists() && first.exists());

        let second = extractor.extract("audio/002.wav").unwrap();
        extractor.cleanup();
        assert!(!first.exists() && !second.exists());
    }
}
