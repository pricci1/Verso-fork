//! A silent player for headless runs and tests. Its clock moves only when a
//! script advances it, so a capture shows the same passage every time. It
//! reads a track's length from its WAV header; anything else fails to start,
//! like a track a player can't decode.

use super::{Adapter, Notice, State, Status};
use anyhow::{Context, Result, ensure};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Microseconds of playback a script has let pass.
pub type Clock = Arc<AtomicU64>;

static CLOCK: LazyLock<Clock> = LazyLock::new(Clock::default);

/// The process's script clock, which `--play` advances.
pub fn clock() -> Clock {
    CLOCK.clone()
}

pub fn advance(clock: &Clock, seconds: f64) {
    clock.fetch_add((seconds.max(0.0) * 1e6).round() as u64, Ordering::SeqCst);
}

struct Track {
    duration: f64,
    /// The position when the clock read `since`.
    position: f64,
    since: u64,
    paused: bool,
    loading: bool,
}

pub struct Scripted {
    clock: Clock,
    track: Option<Track>,
    error: Option<String>,
    speed: f64,
}

impl Scripted {
    pub fn new(clock: Clock) -> Self {
        Self { clock, track: None, error: None, speed: 1.0 }
    }

    fn now(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn position(&self, track: &Track) -> f64 {
        let played = if track.paused { 0 } else { self.now() - track.since };
        // Whole microseconds, so clip boundaries land exactly.
        let position = ((track.position * 1e6).round() + played as f64 * self.speed) / 1e6;
        position.min(track.duration)
    }

    /// Restarts the clock reading from where the track is now.
    fn rebase(&mut self, to: Option<f64>) -> Result<()> {
        let now = self.now();
        let position = self.track.as_ref().map(|t| self.position(t));
        let track = self.track.as_mut().context("no track is open")?;
        track.position = to.or(position).unwrap_or(0.0).clamp(0.0, track.duration);
        track.since = now;
        Ok(())
    }
}

impl Adapter for Scripted {
    fn open(&mut self, path: &Path, position: f64, paused: bool, speed: f64) -> Result<()> {
        ensure!(self.track.is_none(), "a track is still open");
        self.speed = speed;
        match wav_seconds(path) {
            Ok(duration) => {
                self.error = None;
                self.track = Some(Track { duration, position, since: self.now(), paused, loading: true });
            }
            // As with a real player, a bad track shows in the status.
            Err(e) => self.error = Some(format!("the player couldn't decode the track: {e:#}")),
        }
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        self.rebase(None)?;
        if let Some(track) = &mut self.track {
            track.paused = paused;
        }
        Ok(())
    }

    fn seek(&mut self, position: f64) -> Result<()> {
        self.rebase(Some(position))
    }

    fn stop(&mut self) -> Result<()> {
        self.track = None;
        self.error = None;
        Ok(())
    }

    fn status(&mut self) -> Status {
        if let Some(error) = &self.error {
            let error = Some(Notice::with("readalong-error-other", error));
            return Status { state: State::Error, error, ..Status::default() };
        }
        let now = self.now();
        let Some(track) = &mut self.track else { return Status::default() };
        if std::mem::take(&mut track.loading) {
            // Playback starts once it has loaded.
            track.since = now;
            return Status { state: State::Loading, ..Status::default() };
        }
        let duration = track.duration;
        let track = self.track.as_ref().expect("checked above");
        let position = self.position(track);
        let state = if track.paused {
            State::Paused
        } else if position >= duration {
            State::Ended
        } else {
            State::Playing
        };
        Status { state, position: Some(position), duration: Some(duration), ..Status::default() }
    }

    fn set_speed(&mut self, speed: f64) -> Result<()> {
        if self.track.is_some() {
            self.rebase(None)?;
        }
        self.speed = speed;
        Ok(())
    }

    fn supports_speed(&self) -> bool {
        true
    }

    fn close(&mut self) -> bool {
        self.track = None;
        true
    }
}

/// The length of a PCM WAV file, from its chunk headers.
fn wav_seconds(path: &Path) -> Result<f64> {
    let mut file = std::fs::File::open(path)?;
    let mut header = [0; 12];
    file.read_exact(&mut header)?;
    ensure!(&header[..4] == b"RIFF" && &header[8..] == b"WAVE", "not a WAV file");
    let mut byte_rate = None;
    loop {
        let mut chunk = [0; 8];
        file.read_exact(&mut chunk).context("the WAV file has no audio")?;
        let size = u32::from_le_bytes(chunk[4..].try_into().expect("four bytes"));
        match &chunk[..4] {
            b"data" => {
                let rate: u32 = byte_rate.context("the WAV file has no format")?;
                ensure!(rate > 0 && size > 0, "the WAV file has no audio");
                return Ok(f64::from(size) / f64::from(rate));
            }
            b"fmt " => {
                let mut format = [0; 12];
                file.read_exact(&mut format)?;
                byte_rate = Some(u32::from_le_bytes(format[8..].try_into().expect("four bytes")));
                file.seek(SeekFrom::Current(i64::from(size + size % 2) - 12))?;
            }
            _ => {
                file.seek(SeekFrom::Current(i64::from(size + size % 2)))?;
            }
        }
    }
}
