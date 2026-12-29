//! The audio player behind Read along; `readalong::worker` is its only caller.
//! `open` picks the player: KinAMP on the Kindle (or `builtin`, on trial), mpv
//! in the simulator's window, and a silent scripted one headless, so captures
//! and tests are repeatable. `VERSO_SIM_AUDIO=kinamp` or `builtin` runs one of
//! the Kindle's in the simulator.

use anyhow::Result;
use std::path::Path;
#[cfg(feature = "desktop")]
use std::sync::atomic::{AtomicU8, Ordering};

pub mod builtin;
pub mod kinamp;
#[cfg(feature = "desktop")]
mod mpv;
#[cfg(any(feature = "desktop", test))]
pub mod scripted;

/// The simulator's player.
#[cfg(feature = "desktop")]
#[derive(Clone, Copy)]
pub enum Sim {
    Mpv,
    Script,
    Kinamp,
    Builtin,
}

#[cfg(feature = "desktop")]
static SIM: AtomicU8 = AtomicU8::new(Sim::Mpv as u8);

/// Plays with this from here on.
#[cfg(feature = "desktop")]
pub fn use_sim(player: Sim) {
    SIM.store(player as u8, Ordering::Relaxed);
}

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

/// Why Read along failed, as the reader is told it: an `en.ftl` message, with
/// the system's own words where there are any. Logs show the ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub id: &'static str,
    pub detail: Option<String>,
}

impl Notice {
    pub const fn new(id: &'static str) -> Self {
        Self { id, detail: None }
    }

    /// A message that ends with `detail`.
    pub fn with(id: &'static str, detail: impl Into<String>) -> Self {
        Self { id, detail: Some(detail.into()) }
    }

    /// The notice `error` carries, else `id` with the error's text.
    pub fn of(id: &'static str, error: anyhow::Error) -> Self {
        match error.downcast_ref::<Self>() {
            Some(notice) => notice.clone(),
            None => Self::with(id, format!("{error:#}")),
        }
    }

    /// A failure with no message of its own: its text is all there is.
    pub fn other(error: anyhow::Error) -> Self {
        Self::of("readalong-error-other", error)
    }
}

impl std::fmt::Display for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(self.id)?;
        match &self.detail {
            Some(detail) => write!(f, ": {detail}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for Notice {}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub state: State,
    /// Seconds into the track; the player reports it late after a command.
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub error: Option<Notice>,
    /// The error left nothing claimed, so starting again may work.
    pub recoverable: bool,
    /// Why output stopped, while the player holds the track paused for it.
    pub interrupted: Option<Notice>,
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
    /// Where narration of the open track ends, in its seconds. A player that
    /// can't tell the end of a track from lost output goes by it.
    fn narrated_until(&mut self, _end: f64) {}
    /// Narration is over with the session still open: stopped, finished or
    /// failed. Not said for a pause or between two files; `close` implies it.
    fn narration_ended(&mut self) {}
    fn set_speed(&mut self, speed: f64) -> Result<()>;
    fn supports_speed(&self) -> bool;
    /// Ends the session, waiting a bounded time for the player to go. False if
    /// it may still hold the file.
    fn close(&mut self) -> bool;
}

/// What plays narration here.
pub enum Found {
    KinAmp {
        dir: std::path::PathBuf,
        speed: bool,
    },
    /// No KinAMP is installed.
    Missing,
    /// The simulator's.
    #[cfg(feature = "desktop")]
    Simulator {
        name: &'static str,
    },
}

/// Looks for the player, for Settings. Reads files, so off the UI thread.
pub fn found() -> Found {
    #[cfg(feature = "desktop")]
    match SIM.load(Ordering::Relaxed) {
        x if x == Sim::Mpv as u8 => return Found::Simulator { name: "mpv" },
        x if x == Sim::Script as u8 => return Found::Simulator { name: "the silent scripted player" },
        x if x == Sim::Builtin as u8 => return Found::Simulator { name: "Verso's own" },
        _ => {}
    }
    let setup = kinamp::Setup::device();
    match kinamp::Install::find(&setup.dirs, &setup.root) {
        Some(install) => Found::KinAmp { speed: install.speed(), dir: install.dir },
        None => Found::Missing,
    }
}

/// Verso is leaving: a KinAMP it started and that is idle quits.
pub fn on_exit() {
    #[cfg(feature = "desktop")]
    if SIM.load(Ordering::Relaxed) != Sim::Kinamp as u8 {
        return;
    }
    kinamp::quit_idle(&kinamp::Setup::device().runtime);
}

/// Whether this device can play Read along: KinAMP is a Kindle program, so a
/// Kobo or Tolino offers none of it.
pub fn supported() -> bool {
    crate::platform::device_name() == "Kindle"
}

/// The device's player.
pub fn open() -> Box<dyn Adapter> {
    #[cfg(feature = "desktop")]
    return match SIM.load(Ordering::Relaxed) {
        x if x == Sim::Script as u8 => Box::new(scripted::Scripted::new(scripted::clock())),
        x if x == Sim::Kinamp as u8 => Box::new(kinamp::Kinamp::new(kinamp::Setup::device())),
        x if x == Sim::Builtin as u8 => Box::new(builtin::Builtin::new(builtin::Setup::device())),
        _ => Box::new(mpv::Mpv::new("mpv", &[])),
    };
    #[cfg(not(feature = "desktop"))]
    if builtin::chosen() {
        Box::new(builtin::Builtin::new(builtin::Setup::device()))
    } else {
        Box::new(kinamp::Kinamp::new(kinamp::Setup::device()))
    }
}
