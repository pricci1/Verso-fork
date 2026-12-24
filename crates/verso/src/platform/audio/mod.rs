//! The audio player behind Read along; `readalong::worker` is its only caller.
//! `open` picks the player: a scripted one in the headless simulator, so
//! captures and tests are repeatable. The Kindle has none yet.
#![allow(dead_code)] // The reader starts playback in the next commit.

use anyhow::Result;
use std::path::Path;

#[cfg(any(feature = "desktop", test))]
pub mod scripted;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
    return Box::new(scripted::Scripted::new(scripted::clock()));
    #[cfg(not(feature = "desktop"))]
    Box::new(Unavailable)
}
