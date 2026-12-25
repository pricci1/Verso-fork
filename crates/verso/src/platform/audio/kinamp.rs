//! The Kindle's player: the separately installed KinAMP daemon, after
//! KOReadalong's `kindleaudio.lua`. Commands go down its FIFO and `status`
//! reads what it last published (`port`); nothing here waits but `close`.
//!
//! A track is claimed from a freshly published idle daemon with `load`, and
//! let go by `stop` and a publication that shows it. Between the two KinAMP
//! may hold the extracted file. An absent daemon is started, and a track that
//! a dead Verso left playing is taken back (`service`). A running daemon is
//! never killed or replaced.
//!
//! What KinAMP does shapes the rest (`cli_player.cpp`; each seen on a host
//! build):
//! - `pause` and `play` toggle, and stock KinAMP's clock falls back by the
//!   length of the pause, so it resumes by seeking, as does the speed fork on
//!   a track it can't change the speed of.
//! - `seek` and `pause` start a stopped track, so neither is sent to one unless
//!   it should play.
//! - Stock reports and seeks whole seconds. A seek goes to the second at or
//!   before its target, and reports never go below the target, so a jump
//!   doesn't mark the clip before it.
//! - An end of track, an external stop and lost output all read as stopped.
//!   With Bluetooth off it is an interruption; otherwise the end.
//! - A saved Repeat or Shuffle would keep it from ever ending, so each claim
//!   sets `strategy 0`.
//! - A track it can't decode can leave it stuck opening its audio pipe,
//!   deaf to every command. Opening that pipe lets it go on.

mod port;
mod service;
#[cfg(test)]
mod tests;

pub use service::{Install, quit_idle};

use super::{Adapter, State, Status};
use anyhow::{Context, Result, bail, ensure};
use port::{Command, Port, State as Daemon};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const NOT_INSTALLED: &str =
    "KinAMP isn't installed. Put it in the KinAMP folder on your Kindle, then press Start again.";
const BUSY: &str = "KinAMP is playing other audio. Stop it, then press Start again.";
const NO_BLUETOOTH: &str = "No Bluetooth audio device is connected. Connect one, then press Start again.";
const NOT_READY: &str = "KinAMP didn't become ready. Check its installation, then press Start again.";
const NO_AUDIO: &str = "KinAMP didn't start the audio. Stock KinAMP can't play Opus in MP4; the optional player can.";
const GONE: &str = "KinAMP stopped running.";
const STOPPED: &str = "KinAMP stopped before the audio ended.";

/// A command whose effect isn't seen after this long is taken as lost.
const ANSWER: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub struct Timeouts {
    /// For a daemon just started, or one not answering yet.
    pub start: Duration,
    /// For the idle publication a track is claimed from.
    pub claim: Duration,
    /// For audio after `load`. KinAMP reads all of an MP3 to learn its length.
    pub load: Duration,
    /// For `close` to see the track let go.
    pub release: Duration,
    /// Between looks at Bluetooth while playing.
    pub output_check: Duration,
}

/// Starts an install's binary with a runtime folder.
type Launch = dyn Fn(&Install, &Path) -> std::io::Result<()> + Send;

/// Where the daemon is and what surrounds it.
pub struct Setup {
    /// Holds `kinamp_cmd`, `kinamp_status` and Verso's playlist.
    pub runtime: PathBuf,
    /// The pipe KinAMP's decoder and output meet on.
    pub audio_pipe: PathBuf,
    /// Where KinAMP may be installed, the first that has its binary.
    pub dirs: Vec<PathBuf>,
    /// Where the system libraries that decide the binary are.
    pub root: PathBuf,
    /// The process list.
    pub proc: PathBuf,
    pub launch: Box<Launch>,
    /// `platform::bluetooth::enabled`; off means no device is connected.
    pub bluetooth: Box<dyn Fn() -> Option<bool> + Send>,
    pub timeouts: Timeouts,
}

impl Setup {
    pub fn device() -> Self {
        let set = |name| std::env::var_os(name).filter(|dir| !dir.is_empty()).map(PathBuf::from);
        let runtime = set("KINAMP_RUNTIME_DIR");
        // `KINAMP_DIR` overrides the folders KinAMP's own plugin looks in.
        let dirs = set("KINAMP_DIR")
            .map_or_else(|| ["/mnt/us/KinAMP", "/mnt/us/koreader/kinamp"].map(PathBuf::from).into(), |dir| vec![dir]);
        Self {
            runtime: runtime.unwrap_or_else(|| PathBuf::from("/tmp")),
            audio_pipe: PathBuf::from("/tmp/kinamp_audio_pipe"),
            dirs,
            root: PathBuf::from("/"),
            proc: PathBuf::from("/proc"),
            launch: Box::new(Install::launch),
            bluetooth: Box::new(crate::platform::bluetooth::enabled),
            timeouts: Timeouts {
                start: Duration::from_secs(6),
                claim: Duration::from_secs(3),
                load: Duration::from_secs(10),
                release: Duration::from_secs(2),
                output_check: Duration::from_secs(3),
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// Waiting for the daemon to answer.
    Starting,
    /// Waiting for a fresh idle publication.
    Claiming,
    /// `load` or a restarting `seek` sent; waiting to see it play.
    Loading,
    /// Playing or paused.
    Active,
    /// Played to the end. It may still hold the file.
    Ended,
    /// `stop` sent; publications after this one show whether it took.
    Releasing(Option<port::Token>),
}

struct Seek {
    to: f64,
    /// None: to be sent with the resume, so publications are still from
    /// before it.
    sent: Option<Instant>,
}

struct Track {
    audio: PathBuf,
    phase: Phase,
    /// When `phase` began, for its timeout.
    since: Instant,
    /// The publication last acted on.
    seen: Option<port::Token>,
    /// An orphaned track has been told to stop.
    stopped_orphan: bool,
    /// `load` has been sent, so only a seen `stop` frees the file.
    claimed: bool,
    playlist: Option<PathBuf>,
    /// The daemon takes `speed`.
    capable: bool,
    /// This track can change speed; None until it has been heard.
    supported: Option<bool>,
    want_paused: bool,
    /// Where listening was last sent: reports never go below it.
    target: f64,
    position: f64,
    duration: Option<f64>,
    /// The daemon's state when this track was last heard of.
    daemon: Option<Daemon>,
    seek: Option<Seek>,
    /// A pause or resume sent and not yet seen.
    asked: Option<(bool, Instant)>,
    checked_output: Instant,
    /// Bluetooth went off: held paused until resumed.
    interrupted: bool,
}

/// The latest second to seek to: past the end KinAMP plays from the start.
fn last_second(duration: Option<f64>) -> f64 {
    duration.map_or(f64::MAX, |d| (d - 1.0).max(0.0))
}

/// Why a track failed.
enum Fault {
    Error(String),
    /// No audio and perhaps no more commands either.
    Silent,
}

impl From<anyhow::Error> for Fault {
    fn from(error: anyhow::Error) -> Self {
        Self::Error(format!("{error:#}"))
    }
}

pub struct Kinamp {
    setup: Setup,
    port: Port,
    track: Option<Track>,
    /// The message, and whether starting again may work.
    failure: Option<(String, bool)>,
    speed: f64,
    /// Whether the last track heard could change speed.
    supported: Option<bool>,
    /// The daemon's answer to the same, asked once before any track.
    capable: Cell<Option<bool>>,
}

impl Kinamp {
    /// Touches nothing: the daemon is looked at when first asked about.
    pub fn new(setup: Setup) -> Self {
        let port = Port::new(&setup.runtime);
        Self { setup, port, track: None, failure: None, speed: 1.0, supported: None, capable: Cell::new(None) }
    }

    fn bluetooth_off(&self) -> bool {
        (self.setup.bluetooth)() == Some(false)
    }

    /// Looks for a daemon, starting one if there is none. Sends it nothing to
    /// play: that waits for a fresh idle publication.
    fn prepare(&mut self, path: &Path, position: f64, paused: bool) -> Result<()> {
        let audio = std::path::absolute(path)?;
        ensure!(audio.to_str().is_some_and(|p| !p.contains(['\0', '\r', '\n'])), "unsafe audio path");
        let runtime = &self.setup.runtime;
        let running = self.port.running();
        // Without a daemon this is a dead one's, to be told from a new one's.
        let current = self.port.status()?;
        if running && let Some(status) = &current {
            ensure!(status.state == Daemon::Stopped || service::orphan(runtime, status), BUSY);
        }
        ensure!(!self.bluetooth_off(), NO_BLUETOOTH);
        if !running && service::process_id(&self.setup.proc).is_none() {
            let install = Install::find(&self.setup.dirs, &self.setup.root).context(NOT_INSTALLED)?;
            (self.setup.launch)(&install, runtime).context("Couldn't start KinAMP.")?;
            // There was none before, so this is the one just started. Its name
            // can lag its launch by a moment.
            let found = (0..20).find_map(|_| {
                let pid = service::process_id(&self.setup.proc);
                if pid.is_none() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                pid
            });
            match found {
                Some(pid) => service::started(runtime, pid),
                None => log::warn!("read-along: KinAMP didn't stay up"),
            }
        }
        let now = Instant::now();
        self.track = Some(Track {
            audio,
            phase: if running { Phase::Claiming } else { Phase::Starting },
            since: now,
            seen: current.map(|s| s.token),
            stopped_orphan: false,
            claimed: false,
            playlist: None,
            capable: false,
            supported: None,
            want_paused: paused,
            target: position,
            position,
            duration: None,
            daemon: None,
            seek: None,
            asked: None,
            checked_output: now,
            interrupted: false,
        });
        if running {
            self.port.send(&[Command::Status])?;
        }
        Ok(())
    }

    /// Moves the track on by what KinAMP has published.
    fn step(&mut self) {
        let Some(mut track) = self.track.take() else { return };
        match self.advance(&mut track) {
            Ok(true) => self.track = Some(track),
            Ok(false) => self.forget(track),
            Err(Fault::Error(message)) => self.fail(track, message),
            Err(Fault::Silent) => {
                self.fail(track, NO_AUDIO.into());
                self.unstick();
            }
        }
    }

    /// Lets a daemon stuck on its audio pipe get to what was sent next: it is
    /// waiting for a writer. Without one waiting this does nothing.
    fn unstick(&self) {
        if port::open_writer(&self.setup.audio_pipe).is_ok() {
            log::warn!("read-along: opened KinAMP's audio pipe to free it");
        }
    }

    /// False once the track has been let go.
    fn advance(&mut self, track: &mut Track) -> Result<bool, Fault> {
        match track.phase {
            Phase::Releasing(before) => {
                if self.released(track, before) {
                    return Ok(false);
                }
                // What `stop` published may look like what was there
                // (`port::Token`), so ask until something new shows.
                let _ = self.port.send(&[Command::Status]);
                return Ok(true);
            }
            Phase::Ended => return Ok(true),
            Phase::Starting if self.port.running() => (track.phase, track.since) = (Phase::Claiming, Instant::now()),
            Phase::Starting if track.since.elapsed() > self.setup.timeouts.start => {
                return Err(Fault::Error(NOT_READY.into()));
            }
            Phase::Starting => return Ok(true),
            _ => {}
        }
        if !self.port.running() {
            return Err(Fault::Error(GONE.into()));
        }
        // Publishes now, for the next read if not this one.
        self.port.send(&[Command::Status])?;
        if let Some(status) = self.port.status()?.filter(|s| Some(s.token) != track.seen) {
            track.seen = Some(status.token);
            let ours = Path::new(&status.path) == track.audio;
            match track.phase {
                Phase::Claiming => self.claim(track, &status)?,
                Phase::Loading if ours && status.duration > 0.0 && status.state != Daemon::Stopped => {
                    self.record(track, &status);
                    track.daemon = Some(status.state);
                    track.phase = Phase::Active;
                }
                Phase::Active if ours => self.heard(track, &status)?,
                _ => {}
            }
        }
        let waited = track.since.elapsed();
        match track.phase {
            Phase::Claiming if waited > self.setup.timeouts.claim => return Err(Fault::Error(NOT_READY.into())),
            Phase::Loading if waited > self.setup.timeouts.load => return Err(Fault::Silent),
            Phase::Active => {
                self.reconcile(track)?;
                self.check_output(track)?;
            }
            _ => {}
        }
        Ok(true)
    }

    /// Takes the idle daemon: the playlist, the speed and the place to start,
    /// in one write.
    fn claim(&mut self, track: &mut Track, status: &port::Status) -> Result<(), Fault> {
        let runtime = &self.setup.runtime;
        let orphan = service::orphan(runtime, status);
        if status.state != Daemon::Stopped {
            if !orphan {
                return Err(Fault::Error(BUSY.into()));
            }
            if !std::mem::replace(&mut track.stopped_orphan, true) {
                self.port.send(&[Command::Stop, Command::Status])?;
            }
            return Ok(());
        }
        if orphan {
            service::clear_orphan(runtime);
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!("verso-{}-{}.m3u", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let playlist = runtime.join(name);
        std::fs::write(&playlist, format!("{}\n", track.audio.display()))
            .map_err(|e| Fault::Error(format!("couldn't write the playlist: {e}")))?;
        track.playlist = Some(playlist.clone());
        service::claim(runtime, status, &track.audio, &playlist)?;
        track.capable = status.speed_capable;
        self.capable.set(Some(track.capable));

        let mut commands = vec![Command::Load(&playlist), Command::PlayThrough];
        if track.capable {
            commands.push(Command::Speed(self.speed));
        }
        commands.push(Command::Play0);
        let at = track.target.floor();
        if at >= 1.0 {
            commands.push(Command::Seek(at as u64));
            track.seek = Some(Seek { to: at, sent: Some(Instant::now()) });
        }
        if track.want_paused {
            commands.push(Command::Pause);
            track.asked = Some((true, Instant::now()));
        }
        // A failed write doesn't prove the daemon got none of it.
        track.claimed = true;
        self.port.send(&commands)?;
        (track.phase, track.since) = (Phase::Loading, Instant::now());
        Ok(())
    }

    fn record(&mut self, track: &mut Track, status: &port::Status) {
        if status.duration > 0.0 {
            track.duration = Some(status.duration);
        }
        track.supported = Some(status.speed_supported);
        self.supported = track.supported;
        // After a stop or the end the position can be any earlier one.
        if status.state == Daemon::Stopped {
            return;
        }
        if let Some(seek) = &track.seek {
            let Some(sent) = seek.sent else { return };
            let ran = sent.elapsed().as_secs_f64() * self.speed + 1.5;
            if !(seek.to..=seek.to + ran).contains(&status.position) && sent.elapsed() < ANSWER {
                return;
            }
            track.seek = None;
        }
        track.position = status.position.max(track.target);
    }

    fn heard(&mut self, track: &mut Track, status: &port::Status) -> Result<(), Fault> {
        self.record(track, status);
        let before = track.daemon.replace(status.state);
        if status.state != Daemon::Stopped || track.interrupted {
            return Ok(());
        }
        if self.bluetooth_off() {
            (track.interrupted, track.want_paused, track.asked) = (true, true, None);
        } else if before == Some(Daemon::Playing) {
            track.phase = Phase::Ended;
        } else if before == Some(Daemon::Paused) {
            return Err(Fault::Error(STOPPED.into()));
        }
        Ok(())
    }

    /// Sends what is needed for the daemon to be paused or playing as wanted.
    fn reconcile(&mut self, track: &mut Track) -> Result<(), Fault> {
        // Only a resume restarts a stopped track.
        let Some(daemon @ (Daemon::Playing | Daemon::Paused)) = track.daemon else { return Ok(()) };
        let paused = daemon == Daemon::Paused;
        if let Some((asked, at)) = track.asked {
            if asked != paused && at.elapsed() < ANSWER {
                return Ok(());
            }
            track.asked = None;
        }
        if paused == track.want_paused {
            return Ok(());
        }
        if track.want_paused {
            self.port.send(&[Command::Pause])?;
            track.asked = Some((true, Instant::now()));
            Ok(())
        } else {
            self.resume(track)
        }
    }

    fn resume(&mut self, track: &mut Track) -> Result<(), Fault> {
        let paused = track.daemon == Some(Daemon::Paused);
        let unsent = matches!(track.seek, Some(Seek { sent: None, .. }));
        if paused && track.supported == Some(true) && !unsent {
            self.port.send(&[Command::Play])?;
        } else {
            let at = track.position.floor().min(last_second(track.duration));
            track.target = track.position;
            let seek = Command::Seek(at as u64);
            // The speed fork stays paused through a seek.
            if paused && track.capable {
                self.port.send(&[Command::Play, seek])?;
            } else {
                self.port.send(&[seek])?;
            }
            track.seek = Some(Seek { to: at, sent: Some(Instant::now()) });
        }
        if paused {
            track.asked = Some((false, Instant::now()));
        } else {
            (track.phase, track.since, track.daemon) = (Phase::Loading, Instant::now(), None);
        }
        Ok(())
    }

    fn check_output(&mut self, track: &mut Track) -> Result<(), Fault> {
        if track.daemon != Some(Daemon::Playing)
            || track.interrupted
            || track.checked_output.elapsed() < self.setup.timeouts.output_check
        {
            return Ok(());
        }
        track.checked_output = Instant::now();
        if self.bluetooth_off() {
            self.port.send(&[Command::Pause])?;
            (track.interrupted, track.want_paused) = (true, true);
            track.asked = Some((true, Instant::now()));
        }
        Ok(())
    }

    /// Asks for the track back.
    fn release(&mut self, track: &mut Track) {
        let before = self.port.status().ok().flatten().map(|s| s.token);
        if let Err(e) = self.port.send(&[Command::Stop, Command::Status]) {
            log::warn!("read-along: {e:#}");
        }
        track.phase = Phase::Releasing(before);
    }

    /// A publication since `stop` shows the file is free, or the daemon went.
    fn released(&self, track: &Track, before: Option<port::Token>) -> bool {
        if !self.port.running() {
            return true;
        }
        let Ok(Some(status)) = self.port.status() else { return false };
        let ours = Path::new(&status.path) == track.audio;
        Some(status.token) != before && (ours && status.state == Daemon::Stopped || !ours && !status.path.is_empty())
    }

    /// Drops what was written for a track the daemon doesn't hold.
    fn forget(&mut self, track: Track) {
        if let Some(playlist) = &track.playlist {
            service::disown(&self.setup.runtime, playlist);
            if let Err(e) = std::fs::remove_file(playlist) {
                log::warn!("read-along: removing the playlist: {e}");
            }
        }
    }

    fn fail(&mut self, mut track: Track, message: String) {
        log::warn!("read-along: {message}");
        if track.claimed {
            self.failure = Some((message, false));
            if !matches!(track.phase, Phase::Releasing(_)) {
                self.release(&mut track);
            }
            self.track = Some(track);
        } else {
            self.failure = Some((message, true));
            self.forget(track);
        }
    }

    fn report(&self) -> Status {
        let failed = |message: &str, recoverable| Status {
            state: State::Error,
            error: Some(message.into()),
            recoverable,
            ..Status::default()
        };
        match (&self.failure, &self.track) {
            (Some((message, false)), _) => return failed(message, false),
            (Some((message, true)), None) => return failed(message, true),
            _ => {}
        }
        let Some(track) = &self.track else { return Status::default() };
        let state = match track.phase {
            Phase::Starting | Phase::Claiming | Phase::Loading | Phase::Releasing(_) => State::Loading,
            Phase::Ended => State::Ended,
            Phase::Active if track.interrupted || track.daemon == Some(Daemon::Paused) => State::Paused,
            Phase::Active => State::Playing,
        };
        Status {
            state,
            position: Some(track.position),
            duration: track.duration,
            interrupted: track.interrupted,
            ..Status::default()
        }
    }
}

impl Adapter for Kinamp {
    fn open(&mut self, path: &Path, position: f64, paused: bool, speed: f64) -> Result<()> {
        ensure!(self.track.is_none(), "a track is still open");
        if let Some((message, false)) = &self.failure {
            bail!("{message}");
        }
        (self.failure, self.speed) = (None, speed);
        self.prepare(path, position, paused).inspect_err(|e| {
            let message = e.to_string();
            match self.track.take() {
                Some(track) => self.fail(track, message),
                None => self.failure = Some((message, true)),
            }
        })
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        // Still without output, the interruption stands.
        if !paused && self.track.as_ref().is_some_and(|t| t.interrupted) && self.bluetooth_off() {
            return Ok(());
        }
        let Some(mut track) = self.track.take() else { bail!("no track is open") };
        track.want_paused = paused;
        let mut result = Ok(());
        if !paused && track.interrupted {
            track.interrupted = false;
            if track.daemon == Some(Daemon::Stopped) {
                result = self.resume(&mut track);
            }
        }
        if result.is_ok() && track.phase == Phase::Active {
            result = self.reconcile(&mut track);
        }
        match result {
            Err(Fault::Error(message)) => {
                self.track = Some(track);
                bail!(message)
            }
            _ => {
                self.track = Some(track);
                Ok(())
            }
        }
    }

    fn seek(&mut self, position: f64) -> Result<()> {
        let Some(track) = &mut self.track else { bail!("no track is open") };
        (track.target, track.position) = (position, position);
        if !track.claimed || matches!(track.phase, Phase::Ended | Phase::Releasing(_)) {
            return Ok(());
        }
        let to = position.floor().min(last_second(track.duration));
        let held = track.interrupted
            || track.daemon == Some(Daemon::Stopped)
            || track.daemon == Some(Daemon::Paused) && !track.capable;
        track.seek = Some(Seek { to, sent: (!held).then(Instant::now) });
        if held {
            return Ok(());
        }
        self.port.send(&[Command::Seek(to as u64)])
    }

    fn stop(&mut self) -> Result<()> {
        match self.track.take() {
            Some(mut track) if track.claimed => {
                if !matches!(track.phase, Phase::Releasing(_)) {
                    self.release(&mut track);
                }
                self.track = Some(track);
            }
            track => {
                if let Some(track) = track {
                    self.forget(track);
                }
                self.failure.take_if(|(_, recoverable)| *recoverable);
            }
        }
        Ok(())
    }

    fn status(&mut self) -> Status {
        self.step();
        self.report()
    }

    fn set_speed(&mut self, speed: f64) -> Result<()> {
        self.speed = speed;
        match &self.track {
            Some(t) if t.claimed && t.capable && matches!(t.phase, Phase::Loading | Phase::Active) => {
                self.port.send(&[Command::Speed(speed)])
            }
            // It goes with the next `load`.
            _ => Ok(()),
        }
    }

    fn supports_speed(&self) -> bool {
        self.track.as_ref().and_then(|t| t.supported).or(self.supported).unwrap_or_else(|| {
            if let Some(capable) = self.capable.get() {
                return capable;
            }
            // A running daemon says; without one, the binary that would run.
            let published = self.port.running().then(|| self.port.status().ok().flatten()).flatten();
            let capable = published.map_or_else(
                || Install::find(&self.setup.dirs, &self.setup.root).is_some_and(|i| i.speed()),
                |s| s.speed_capable,
            );
            self.capable.set(Some(capable));
            capable
        })
    }

    /// Waits, briefly, to see KinAMP let the track go.
    fn close(&mut self) -> bool {
        let _ = self.stop();
        let (start, wait) = (Instant::now(), self.setup.timeouts.release);
        let mut unstuck = false;
        while self.track.is_some() && start.elapsed() < wait {
            // Never heard since `load`: it may be stuck.
            if !unstuck && start.elapsed() > wait / 2 && self.track.as_ref().is_some_and(|t| t.supported.is_none()) {
                unstuck = true;
                self.unstick();
            }
            self.step();
            std::thread::sleep(Duration::from_millis(20));
        }
        self.failure = None;
        let released = self.track.take().is_none();
        if !released {
            log::warn!("read-along: KinAMP didn't let the track go");
        }
        released
    }
}
