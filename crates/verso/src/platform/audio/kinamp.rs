//! The Kindle's player: the separately installed KinAMP daemon, after
//! KOReadalong's `kindleaudio.lua`. Commands go down its FIFO and `status`
//! reads what it last published (`port`); nothing here waits but `close`.
//!
//! A track is claimed from a freshly published idle daemon with `load`, and
//! let go by `stop` and a publication that shows it. Between the two KinAMP
//! may hold the extracted file. An absent daemon is started, and a track that
//! a dead Verso left playing is taken back (`service`). A running daemon is
//! never killed or replaced. One that stops answering is given up with the
//! file possibly still held, and one that another client has taken over is
//! left to it.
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
//! - An end of track, an external stop and lost output all read as stopped,
//!   and lost output isn't even published until asked. `BTstate` says only
//!   whether the radio is on, so a stop is the end only near where the audio
//!   ends (`ran_out`). Anything else pauses narration and keeps the place.
//! - A saved Repeat or Shuffle would keep it from ever ending, so each claim
//!   sets `strategy 0`.
//! - A track it can't decode leaves it stuck opening its audio pipe, publishing
//!   nothing and deaf to every command. Opening that pipe lets it go on to the
//!   next command, which may stick it again.

mod port;
mod service;
#[cfg(test)]
mod tests;

pub use service::{Install, quit_idle};

use super::{Adapter, Notice, State, Status};
use anyhow::{Context, Result, bail, ensure};
use port::{Command, Port, State as Daemon};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const NOT_INSTALLED: Notice = Notice::new("readalong-error-not-installed");
const START_FAILED: Notice = Notice::new("readalong-error-start-failed");
const BUSY: Notice = Notice::new("readalong-error-busy");
const NO_BLUETOOTH: Notice = Notice::new("readalong-error-no-bluetooth");
const NOT_READY: Notice = Notice::new("readalong-error-not-ready");
const NO_AUDIO: Notice = Notice::new("readalong-error-no-audio");
const GONE: Notice = Notice::new("readalong-error-gone");
const SILENT: Notice = Notice::new("readalong-error-silent");
const TAKEN: Notice = Notice::new("readalong-error-taken");
const BLUETOOTH_OFF: Notice = Notice::new("readalong-error-bluetooth-off");
const AUDIO_STOPPED: Notice = Notice::new("readalong-error-audio-stopped");

/// A command whose effect isn't seen after this long is taken as lost.
const ANSWER: Duration = Duration::from_secs(2);
/// A stop this close to the end is the end: the last position heard lags the
/// audio by a poll, and stock KinAMP's is in whole seconds.
const END_SLACK: f64 = 3.0;
/// How far before the spot where output was lost Play starts again.
const REPLAY: f64 = 5.0;
/// A later try that stops no more than this short of that spot, or this far
/// past it, stopped at the same one. Well short is output lost again.
const SAME_SPOT: std::ops::RangeInclusive<f64> = -0.5..=1.5;

#[derive(Clone, Copy)]
pub struct Timeouts {
    /// For a daemon just started, or one not answering yet.
    pub start: Duration,
    /// For the idle publication a track is claimed from.
    pub claim: Duration,
    /// For audio after `load`. KinAMP reads all of an MP3 to learn its length,
    /// answering nothing meanwhile, so it is also how long a daemon that holds
    /// a track may be silent.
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
    /// Since when `status` has been asked for without an answer.
    unanswered: Option<Instant>,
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
    /// Where the track's narration ends.
    narrated: Option<f64>,
    /// The furthest the daemon has played.
    furthest: f64,
    /// The daemon's state when this track was last heard of.
    daemon: Option<Daemon>,
    seek: Option<Seek>,
    /// A pause or resume sent and not yet seen.
    asked: Option<(bool, Instant)>,
    checked_output: Instant,
    /// Why output stopped: held paused until resumed.
    interrupted: Option<Notice>,
    /// Where output was last lost with the radio on.
    lost: Option<f64>,
}

/// The length to go by: KinAMP's, until the audio runs past it and proves it
/// wrong (an MP3's can be).
fn length(track: &Track) -> Option<f64> {
    let believable = |&d: &f64| track.narrated.is_none() || track.furthest <= d + 1.0;
    track.duration.filter(believable).or(track.narrated)
}

/// The position is close enough to where the audio ends.
fn ran_out(track: &Track) -> bool {
    [length(track), track.narrated].into_iter().flatten().any(|end| track.position >= end - END_SLACK)
}

/// `status` shows the daemon holding something else than the track it was
/// given: another client has it. Before the track is heard, a stopped one may
/// still be from before the claim.
fn theirs(track: &Track, status: &port::Status) -> bool {
    Path::new(&status.path) != track.audio
        && (track.supported.is_some() || !status.path.is_empty() && status.state != Daemon::Stopped)
}

/// The latest second to seek to: past the end KinAMP plays from the start.
fn last_second(duration: Option<f64>) -> f64 {
    duration.map_or(f64::MAX, |d| (d - 1.0).max(0.0))
}

/// Why a track failed.
enum Fault {
    Error(Notice),
    /// No audio and perhaps no more commands either.
    Silent,
    /// Another client has the daemon, so the track is free.
    Taken,
}

impl From<anyhow::Error> for Fault {
    fn from(error: anyhow::Error) -> Self {
        Self::Error(Notice::other(error))
    }
}

pub struct Kinamp {
    setup: Setup,
    port: Port,
    track: Option<Track>,
    /// The message, and whether starting again may work.
    failure: Option<(Notice, bool)>,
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
            let install = Install::find(&self.setup.dirs, &self.setup.root).ok_or(NOT_INSTALLED)?;
            (self.setup.launch)(&install, runtime).context(START_FAILED)?;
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
            unanswered: None,
            stopped_orphan: false,
            claimed: false,
            playlist: None,
            capable: false,
            supported: None,
            want_paused: paused,
            target: position,
            position,
            duration: None,
            narrated: None,
            furthest: 0.0,
            daemon: None,
            seek: None,
            asked: None,
            checked_output: now,
            interrupted: None,
            lost: None,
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
                self.fail(track, NO_AUDIO);
                self.wait_release();
            }
            Err(Fault::Taken) => {
                log::warn!("read-along: {TAKEN}");
                self.failure = Some((TAKEN, false));
                self.forget(track);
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

    /// Waits, briefly, to see KinAMP let the track go. A track never heard may
    /// have it stuck on its audio pipe, again for each command queued behind.
    fn wait_release(&mut self) {
        let (start, wait) = (Instant::now(), self.setup.timeouts.release);
        while self.track.is_some() && start.elapsed() < wait {
            self.step();
            let unheard = self.track.as_ref().is_some_and(|t| t.supported.is_none());
            if unheard && start.elapsed() > Duration::from_millis(100) {
                self.unstick();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// False once the track has been let go.
    fn advance(&mut self, track: &mut Track) -> Result<bool, Fault> {
        match track.phase {
            Phase::Releasing(before) => {
                if self.released(track, before) {
                    return Ok(false);
                }
                // A daemon that has stopped answering may still hold the file.
                if self.failure.is_none() && track.since.elapsed() > self.setup.timeouts.load {
                    return Err(Fault::Error(SILENT));
                }
                // What `stop` published may look like what was there
                // (`port::Token`), so ask until something new shows.
                let _ = self.port.send(&[Command::Status]);
                return Ok(true);
            }
            Phase::Ended => return Ok(true),
            Phase::Starting if self.port.running() => (track.phase, track.since) = (Phase::Claiming, Instant::now()),
            Phase::Starting if track.since.elapsed() > self.setup.timeouts.start => {
                return Err(Fault::Error(NOT_READY));
            }
            Phase::Starting => return Ok(true),
            _ => {}
        }
        if !self.port.running() {
            return Err(Fault::Error(GONE));
        }
        // Publishes now, for the next read if not this one.
        self.port.send(&[Command::Status])?;
        track.unanswered.get_or_insert_with(Instant::now);
        if let Some(status) = self.port.status()?.filter(|s| Some(s.token) != track.seen) {
            track.seen = Some(status.token);
            track.unanswered = None;
            let ours = Path::new(&status.path) == track.audio;
            match track.phase {
                Phase::Claiming => self.claim(track, &status)?,
                Phase::Loading | Phase::Active if theirs(track, &status) => return Err(Fault::Taken),
                Phase::Loading if ours && status.duration > 0.0 && status.state != Daemon::Stopped => {
                    self.record(track, &status);
                    track.daemon = Some(status.state);
                    track.phase = Phase::Active;
                }
                // It knows the length and isn't playing: the output failed, or
                // the track was over before it was heard.
                Phase::Loading if ours && status.duration > 0.0 && track.since.elapsed() > ANSWER => {
                    self.record(track, &status);
                    (track.phase, track.daemon) = (Phase::Active, Some(Daemon::Stopped));
                    self.stopped(track, !track.want_paused);
                }
                Phase::Active if ours => self.heard(track, &status),
                _ => {}
            }
        }
        let waited = track.since.elapsed();
        match track.phase {
            Phase::Claiming if waited > self.setup.timeouts.claim => return Err(Fault::Error(NOT_READY)),
            Phase::Loading if waited > self.setup.timeouts.load => return Err(Fault::Silent),
            Phase::Active if track.unanswered.is_some_and(|at| at.elapsed() > self.setup.timeouts.load) => {
                return Err(Fault::Error(SILENT));
            }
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
                return Err(Fault::Error(BUSY));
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
            .map_err(|e| Fault::Error(Notice::with("readalong-error-playlist", e.to_string())))?;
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
        track.furthest = track.furthest.max(status.position);
        if let Some(seek) = &track.seek {
            let Some(sent) = seek.sent else { return };
            let ran = sent.elapsed().as_secs_f64() * self.speed + 1.5;
            if !(seek.to..=seek.to + ran).contains(&status.position) && sent.elapsed() < ANSWER {
                return;
            }
            track.seek = None;
        }
        track.position = status.position.max(track.target);
        // Played past the spot where output was last lost: it is behind now.
        if track.lost.is_some_and(|at| track.position > at + SAME_SPOT.end()) {
            track.lost = None;
        }
    }

    fn heard(&mut self, track: &mut Track, status: &port::Status) {
        self.record(track, status);
        let before = track.daemon.replace(status.state);
        if status.state == Daemon::Stopped && track.interrupted.is_none() {
            self.stopped(track, before == Some(Daemon::Playing));
        }
    }

    /// KinAMP stopped the track by itself. That is its end only if it was
    /// playing close to it, or had played up to where it stopped the last time,
    /// so that Play can't stop there for ever. Anything else lost the output.
    fn stopped(&self, track: &mut Track, playing: bool) {
        let why = if self.bluetooth_off() {
            BLUETOOTH_OFF
        } else {
            let again = track.lost.is_some_and(|at| at >= REPLAY && SAME_SPOT.contains(&(track.position - at)));
            if playing && (ran_out(track) || again) {
                track.phase = Phase::Ended;
                return;
            }
            // A try that got nowhere leaves the spot as it was.
            let at = track.lost.map_or(track.position, |at| at.max(track.position));
            (track.lost, track.position, track.target) = (Some(at), at, at);
            AUDIO_STOPPED
        };
        (track.interrupted, track.want_paused, track.asked) = (Some(why), true, None);
    }

    /// Sends what is needed for the daemon to be paused or playing as wanted.
    fn reconcile(&mut self, track: &mut Track) -> Result<(), Fault> {
        // An interrupted track was stopped, or has been told to.
        if track.interrupted.is_some() {
            return Ok(());
        }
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
            self.control(track, &[Command::Pause])?;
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
            self.control(track, &[Command::Play])?;
        } else {
            let at = track.position.floor().min(last_second(length(track)));
            track.target = track.position;
            let seek = Command::Seek(at as u64);
            // The speed fork stays paused through a seek.
            if paused && track.capable {
                self.control(track, &[Command::Play, seek])?;
            } else {
                self.control(track, &[seek])?;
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
            || track.interrupted.is_some()
            || track.checked_output.elapsed() < self.setup.timeouts.output_check
        {
            return Ok(());
        }
        track.checked_output = Instant::now();
        if self.bluetooth_off() {
            // Not `pause`: it is a toggle, and would start again from the
            // beginning a track that the lost output had stopped already.
            self.control(track, &[Command::Stop, Command::Status])?;
            (track.interrupted, track.want_paused, track.asked) = (Some(BLUETOOTH_OFF), true, None);
        }
        Ok(())
    }

    /// Another client has the daemon.
    fn taken(&self, track: &Track) -> bool {
        self.port.status().ok().flatten().is_some_and(|s| theirs(track, &s))
    }

    /// Sends what touches what plays, unless that is another client's now: the
    /// next `status` says so.
    fn control(&self, track: &Track, commands: &[Command]) -> Result<()> {
        if self.taken(track) {
            return Ok(());
        }
        self.port.send(commands)
    }

    /// Asks for the track back. Another client's audio is left alone: the
    /// track is free already.
    fn release(&mut self, track: &mut Track) {
        let mut before = None;
        if !self.taken(track) {
            before = self.port.status().ok().flatten().map(|s| s.token);
            if let Err(e) = self.port.send(&[Command::Stop, Command::Status]) {
                log::warn!("read-along: {e:#}");
            }
        }
        (track.phase, track.since) = (Phase::Releasing(before), Instant::now());
    }

    /// A publication since `stop` shows the file is free, or the daemon went.
    fn released(&self, track: &Track, before: Option<port::Token>) -> bool {
        if !self.port.running() {
            return true;
        }
        let Ok(Some(status)) = self.port.status() else { return false };
        let ours = Path::new(&status.path) == track.audio;
        let gone = !ours && !status.path.is_empty() || theirs(track, &status);
        Some(status.token) != before && (ours && status.state == Daemon::Stopped || gone)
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

    fn fail(&mut self, mut track: Track, message: Notice) {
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
        let failed = |message: &Notice, recoverable| Status {
            state: State::Error,
            error: Some(message.clone()),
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
            Phase::Active if track.interrupted.is_some() || track.daemon == Some(Daemon::Paused) => State::Paused,
            Phase::Active => State::Playing,
        };
        Status {
            state,
            position: Some(track.position),
            // Where it is wrong, seeks and the bar go by the narration's.
            duration: track.duration.and(length(track)),
            interrupted: track.interrupted.clone(),
            ..Status::default()
        }
    }
}

impl Adapter for Kinamp {
    fn open(&mut self, path: &Path, position: f64, paused: bool, speed: f64) -> Result<()> {
        ensure!(self.track.is_none(), "a track is still open");
        if let Some((message, false)) = &self.failure {
            return Err(message.clone().into());
        }
        (self.failure, self.speed) = (None, speed);
        self.prepare(path, position, paused).inspect_err(|e| {
            log::warn!("read-along: {e:#}");
            let message = match e.downcast_ref::<Notice>() {
                Some(notice) => notice.clone(),
                None => Notice::with("readalong-error-other", format!("{e:#}")),
            };
            match self.track.take() {
                Some(track) => self.fail(track, message),
                None => self.failure = Some((message, true)),
            }
        })
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        // Still without output, the interruption stands.
        if !paused && self.track.as_ref().is_some_and(|t| t.interrupted.is_some()) && self.bluetooth_off() {
            return Ok(());
        }
        let Some(mut track) = self.track.take() else { bail!("no track is open") };
        track.want_paused = paused;
        let mut result = Ok(());
        if !paused && track.interrupted.take().is_some() {
            // Some of what was lost is heard again.
            if let Some(at) = track.lost {
                (track.position, track.target) = ((at - REPLAY).max(0.0), (at - REPLAY).max(0.0));
            }
            // Its `stop` may not have been seen yet; `seek` follows it anyway.
            track.daemon = Some(Daemon::Stopped);
            result = self.resume(&mut track);
        }
        if result.is_ok() && track.phase == Phase::Active {
            result = self.reconcile(&mut track);
        }
        match result {
            Err(Fault::Error(message)) => {
                self.track = Some(track);
                Err(message.into())
            }
            _ => {
                self.track = Some(track);
                Ok(())
            }
        }
    }

    fn seek(&mut self, position: f64) -> Result<()> {
        let Some(track) = &mut self.track else { bail!("no track is open") };
        (track.target, track.position, track.lost) = (position, position, None);
        if !track.claimed || matches!(track.phase, Phase::Ended | Phase::Releasing(_)) {
            return Ok(());
        }
        let to = position.floor().min(last_second(length(track)));
        let held = track.interrupted.is_some()
            || track.daemon == Some(Daemon::Stopped)
            || track.daemon == Some(Daemon::Paused) && !track.capable;
        track.seek = Some(Seek { to, sent: (!held).then(Instant::now) });
        if held {
            return Ok(());
        }
        let seek = [Command::Seek(to as u64)];
        match &self.track {
            Some(track) => self.control(track, &seek),
            None => Ok(()),
        }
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

    fn narrated_until(&mut self, end: f64) {
        if let Some(track) = &mut self.track {
            track.narrated = Some(end);
        }
    }

    fn set_speed(&mut self, speed: f64) -> Result<()> {
        self.speed = speed;
        match &self.track {
            Some(t) if t.claimed && t.capable && matches!(t.phase, Phase::Loading | Phase::Active) => {
                self.control(t, &[Command::Speed(speed)])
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

    fn close(&mut self) -> bool {
        let _ = self.stop();
        self.wait_release();
        self.failure = None;
        let released = self.track.take().is_none();
        if !released {
            log::warn!("read-along: KinAMP didn't let the track go");
        }
        released
    }
}
