//! The audio player behind Read along; `readalong::worker` is its only caller.
//! `open` picks the player: mpv in the simulator's window, and a silent
//! scripted one headless, so captures and tests are repeatable. The Kindle has
//! none yet.

use anyhow::Result;
use std::path::Path;
#[cfg(feature = "desktop")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "desktop")]
mod mpv;
#[cfg(any(feature = "desktop", test))]
pub mod scripted;

#[cfg(feature = "desktop")]
static SCRIPTED: AtomicBool = AtomicBool::new(false);

/// Plays the scripted player from here on, not mpv.
#[cfg(feature = "desktop")]
pub fn use_script() {
    SCRIPTED.store(true, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "desktop"), allow(dead_code))] // The Kindle has no player yet.
pub enum State {
    #[default]
    Idle,
    Loading,
    Playing,
    Paused,
    /// The track played to its end.
    Ended,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub state: State,
    /// Seconds into the track; the player reports it late after a command.
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub error: Option<String>,
    /// The error left nothing claimed, so starting again may work.
    pub recoverable: bool,
}

/// One player session. Commands return once accepted; `status` shows when
/// they took effect.
pub trait Adapter {
    fn open(&mut self, path: &Path, position: f64, paused: bool, speed: f64) -> Result<()>;
    fn set_paused(&mut self, paused: bool) -> Result<()>;
    fn seek(&mut self, position: f64) -> Result<()>;
    /// Lets the track go; `status` reports `Idle` once the file is free.
    fn stop(&mut self) -> Result<()>;
    fn status(&mut self) -> Status;
    #[allow(dead_code)] // Speed controls come with the saved place.
    fn set_speed(&mut self, speed: f64) -> Result<()>;
    fn supports_speed(&self) -> bool;
    /// Ends the session, waiting a bounded time for the player to go.
    fn close(&mut self);
}

#[cfg(not(feature = "desktop"))]
struct Unavailable;

#[cfg(not(feature = "desktop"))]
impl Adapter for Unavailable {
    fn open(&mut self, _: &Path, _: f64, _: bool, _: f64) -> Result<()> {
        anyhow::bail!("Read along can't play audio on this device yet")
    }
    fn set_paused(&mut self, _: bool) -> Result<()> {
        Ok(())
    }
    fn seek(&mut self, _: f64) -> Result<()> {
        Ok(())
    }
    fn stop(&mut self) -> Result<()> {
        Ok(())
    }
    fn status(&mut self) -> Status {
        Status { recoverable: true, ..Status::default() }
    }
    fn set_speed(&mut self, _: f64) -> Result<()> {
        Ok(())
    }
    fn supports_speed(&self) -> bool {
        false
    }
    fn close(&mut self) {}
}

/// The device's player.
pub fn open() -> Box<dyn Adapter> {
    #[cfg(feature = "desktop")]
    return if SCRIPTED.load(Ordering::Relaxed) {
        Box::new(scripted::Scripted::new(scripted::clock()))
    } else {
        Box::new(mpv::Mpv::new("mpv", &[]))
    };
    #[cfg(not(feature = "desktop"))]
    Box::new(Unavailable)
}
