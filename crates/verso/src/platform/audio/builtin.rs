//! The Kindle's player without KinAMP: a second copy of Verso, started with
//! `--narrate`, decodes the track and feeds our output helper
//! (`verso_audio::serve`), and this talks to it (`verso_audio::protocol`). A
//! file that crashes the decoder ends that process alone.
//!
//! On trial: a `builtin-audio` file in Verso's folder chooses it, and KinAMP is
//! still the player otherwise.
//!
//! A track has its own process, so letting it go is ending it. What is known
//! only here is the device: the helper can't tell headphones that left from
//! ones that are playing, so Bluetooth and `audiomgrd` are asked while it
//! plays.
//!
//! Bluetooth also drops headphones 20 minutes after they connect, sound or
//! not. Starting and resuming stop that timer by adding the screen reader's
//! claim on the radio, and the end of narration gives the claim back
//! (docs/kindle-notes.md, "Headphone idle timer"). `CLAIM_MARKER` says it is
//! Verso's, also to the launcher, which gives back what a Verso that died left.

use super::{Adapter, Notice, State, Status};
use anyhow::{Result, ensure};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};
use verso_audio::protocol::{ARG, Command, Phase, Report, Start};

const NO_BLUETOOTH: Notice = Notice::new("readalong-error-no-bluetooth");
const BLUETOOTH_OFF: Notice = Notice::new("readalong-error-bluetooth-off");
const AUDIO_STOPPED: Notice = Notice::new("readalong-error-audio-stopped");
const STOPPED: Notice = Notice::new("readalong-error-player-stopped");

/// There while the screen reader's claim on Bluetooth is Verso's
/// (dist/kindle/verso/verso.sh has the same name).
const CLAIM_MARKER: &str = "/tmp/verso-bt-claim";
/// `btfd`'s modes: who claims Bluetooth. Its idle disconnect runs only with
/// Kindle Settings' claim or an audio app's alone.
const UNCLAIMED: u32 = 0;
const TIMED: u32 = 2;
/// The screen reader's claim beside that one.
const BOTH: u32 = 3;

/// How far before the spot where output was lost Play starts again.
const REPLAY: f64 = 5.0;
/// How long the process has to leave when asked.
const LEAVE: Duration = Duration::from_secs(1);

/// What the decoder process's reports are read from, without blocking.
pub trait Reports: Read + AsRawFd + Send {}
impl<T: Read + AsRawFd + Send> Reports for T {}

/// The two ends of a decoder process.
pub struct Link {
    pub commands: Box<dyn Write + Send>,
    pub reports: Box<dyn Reports>,
    pub child: Option<Child>,
}

type Ask = dyn Fn() -> Option<bool> + Send;
type Launch = dyn Fn(&Start) -> std::io::Result<Link> + Send;

/// The process and what surrounds it.
pub struct Setup {
    pub helper: PathBuf,
    pub launch: Box<Launch>,
    /// Whether the radio is on.
    pub bluetooth: Box<Ask>,
    /// Whether an audio device is connected.
    pub connected: Box<Ask>,
    /// Takes the music stream's audio focus.
    pub focus: Box<dyn Fn() + Send>,
    /// Who claims Bluetooth: `btfd`'s mode.
    pub mode: Box<dyn Fn() -> Option<u32> + Send>,
    /// Whether Kindle Settings claims it, so that it stays on without ours.
    pub settings_claim: Box<dyn Fn() -> bool + Send>,
    /// Adds (true) or gives up the screen reader's claim; true if sent.
    pub claim: Box<dyn Fn(bool) -> bool + Send>,
    /// `CLAIM_MARKER`.
    pub claim_marker: PathBuf,
    /// Between looks at the two while playing.
    pub output_check: Duration,
    /// A process that should be reporting and says nothing this long is stuck.
    /// Opening a long MP3 reads all of it.
    pub silent: Duration,
}

impl Setup {
    pub fn device() -> Self {
        let helper = std::env::var_os("VERSO_AUDIOOUT").filter(|path| !path.is_empty());
        Self {
            helper: helper
                .map_or_else(|| crate::platform::storage::paths().app().join("bin/verso-audioout"), PathBuf::from),
            launch: Box::new(launch),
            bluetooth: Box::new(device::bluetooth),
            connected: Box::new(device::connected),
            focus: Box::new(device::focus),
            mode: Box::new(device::mode),
            settings_claim: Box::new(device::settings_claim),
            claim: Box::new(device::claim),
            claim_marker: PathBuf::from(CLAIM_MARKER),
            output_check: Duration::from_secs(2),
            silent: Duration::from_secs(30),
        }
    }
}

/// Whether this Kindle has been told to try it.
#[cfg(not(feature = "desktop"))]
pub fn chosen() -> bool {
    crate::platform::storage::paths().app().join("builtin-audio").exists()
}

#[cfg(feature = "kindle")]
mod device {
    use std::process::{Command, Stdio};

    pub fn bluetooth() -> Option<bool> {
        crate::platform::bluetooth::enabled()
    }

    pub fn connected() -> Option<bool> {
        let args = ["-i", "com.lab126.audiomgrd", "audioOutputConnected"];
        let output = Command::new("lipc-get-prop").args(args).output().ok()?;
        let value: u32 = std::str::from_utf8(output.stdout.trim_ascii()).ok()?.parse().ok()?;
        output.status.success().then_some(value != 0)
    }

    pub fn focus() {
        let args = ["com.lab126.audiomgrd", "setFocus", "Music"];
        let set = Command::new("lipc-set-prop").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status();
        if !set.is_ok_and(|status| status.success()) {
            log::warn!("read-along: couldn't take the audio focus");
        }
    }

    pub fn mode() -> Option<u32> {
        crate::platform::bluetooth::operating_mode()
    }

    pub fn settings_claim() -> bool {
        crate::platform::bluetooth::settings_claim()
    }

    pub fn claim(add: bool) -> bool {
        let sent = crate::platform::bluetooth::screen_reader_claim(add);
        sent.inspect_err(|e| log::warn!("read-along: {e:#}")).is_ok()
    }
}

/// Elsewhere there is nothing to ask.
#[cfg(not(feature = "kindle"))]
mod device {
    pub fn bluetooth() -> Option<bool> {
        None
    }

    pub fn connected() -> Option<bool> {
        None
    }

    pub fn focus() {}

    pub fn mode() -> Option<u32> {
        None
    }

    pub fn settings_claim() -> bool {
        false
    }

    pub fn claim(_add: bool) -> bool {
        false
    }
}

/// Starts this same executable as the decoder process, killed by the kernel if
/// Verso dies without ending it.
fn launch(start: &Start) -> std::io::Result<Link> {
    let program = if cfg!(target_os = "linux") { PathBuf::from("/proc/self/exe") } else { std::env::current_exe()? };
    let mut command = std::process::Command::new(program);
    command.arg(ARG).args(start.to_args());
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id();
        // SAFETY: prctl, getppid and _exit are async-signal-safe, as required
        // between fork and exec.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(move || {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                // Verso died before prctl took effect.
                if libc::getppid() as u32 != parent {
                    libc::_exit(0);
                }
                Ok(())
            });
        }
    }
    let mut child = command.spawn()?;
    let commands = child.stdin.take().expect("piped");
    let reports = child.stdout.take().expect("piped");
    Ok(Link { commands: Box::new(commands), reports: Box::new(reports), child: Some(child) })
}

/// The decoder process's own `main`.
pub fn run_child() -> Result<()> {
    use std::os::fd::AsFd;
    let start = Start::parse(std::env::args_os().skip(2))?;
    // Unbuffered, so that what `poll` sees is all there is.
    let commands = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    verso_audio::serve::serve(&start, commands, std::io::stdout(), Default::default())
}

struct Track {
    link: Link,
    /// Read and not yet a whole line.
    read: Vec<u8>,
    /// The number of the last command sent.
    seq: u64,
    /// What the process last said, or what a command since will make it say.
    report: Report,
    spoke: Instant,
    checked: Instant,
    /// Why output stopped: held paused until resumed.
    interrupted: Option<Notice>,
    /// Where output was last lost; only a seek forgets it.
    lost: Option<f64>,
    failure: Option<Notice>,
}

impl Track {
    fn send(&mut self, command: Command) -> Result<()> {
        self.seq += 1;
        let line = command.line(self.seq);
        // A process that has gone is seen at the next `status`.
        match self.link.commands.write_all(line.as_bytes()).and_then(|()| self.link.commands.flush()) {
            Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Takes in what the process has said.
    fn read(&mut self) {
        let mut block = [0; 1024];
        let gone = loop {
            match self.link.reports.read(&mut block) {
                Ok(0) => break true,
                Ok(n) => self.read.extend_from_slice(&block[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => break e.kind() != ErrorKind::WouldBlock,
            }
        };
        while let Some(end) = self.read.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.read.drain(..=end).collect();
            let Some(report) = Report::parse(&String::from_utf8_lossy(&line)) else { continue };
            self.spoke = Instant::now();
            self.apply(report);
        }
        if gone && self.failure.is_none() && self.report.phase != Phase::Ended {
            log::warn!("read-along: the decoder process went");
            self.failure = Some(STOPPED);
        }
    }

    fn apply(&mut self, report: Report) {
        let failed = |id| Some(Notice::with(id, report.detail.clone()));
        match report.phase {
            // These end the track whenever they were sent.
            Phase::BadFile => self.failure = failed("readalong-error-format"),
            Phase::NoOutput => self.failure = failed("readalong-error-output"),
            // From before a command, so out of date.
            _ if report.seq < self.seq => {}
            phase => {
                self.report = report;
                if phase == Phase::Stalled && self.interrupted.is_none() {
                    log::warn!("read-along: {}", self.report.detail);
                    self.interrupted = Some(AUDIO_STOPPED);
                    self.lose(self.report.position);
                } else if let (Some(_), Some(at)) = (&self.interrupted, self.lost) {
                    // The spot stands until Play or a seek.
                    self.report.position = at;
                }
            }
        }
    }

    /// Notes output lost at `position`. A try that got no further than the last
    /// leaves the spot as it was, so that Play can't walk back from it.
    fn lose(&mut self, position: f64) {
        let at = self.lost.map_or(position, |lost| lost.max(position));
        (self.lost, self.report.position) = (Some(at), at);
    }

    /// Ends the process, waiting a little for it to stop its helper.
    fn end(mut self) {
        let _ = self.send(Command::Quit);
        let Some(mut child) = self.link.child.take() else { return };
        let asked = Instant::now();
        while asked.elapsed() < LEAVE {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        log::warn!("read-along: killing the decoder process");
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub struct Builtin {
    setup: Setup,
    track: Option<Track>,
    /// Why a track couldn't be opened.
    failure: Option<Notice>,
    speed: f64,
}

impl Builtin {
    /// Starts nothing until `open`.
    pub fn new(setup: Setup) -> Self {
        Self { setup, track: None, failure: None, speed: 1.0 }
    }

    /// Why there is nowhere to play to, if so.
    fn unheard(&self) -> Option<Notice> {
        if (self.setup.bluetooth)() == Some(false) {
            Some(BLUETOOTH_OFF)
        } else if (self.setup.connected)() == Some(false) {
            Some(AUDIO_STOPPED)
        } else {
            None
        }
    }

    /// For playback that starts or resumes with headphones connected: stops
    /// the timer that would disconnect them. Only where it runs, so that the
    /// claim given back later is ours, and never unless the radio reads on:
    /// claiming would turn it on.
    fn keep_connected(&self) {
        let setup = &self.setup;
        if (setup.bluetooth)() != Some(true) || (setup.connected)() != Some(true) || (setup.mode)() != Some(TIMED) {
            return;
        }
        // Noted first: a claim that isn't noted is never given back.
        match std::fs::write(&setup.claim_marker, "") {
            Ok(()) => _ = (setup.claim)(true),
            Err(e) => log::warn!("read-along: couldn't note the Bluetooth claim: {e}"),
        }
    }

    /// Gives back the claim `keep_connected` added, so the 20 minutes run
    /// again. Only beside Kindle Settings' claim: giving up the only one turns
    /// the radio off. Where it can't be given back the note stays, for a later
    /// end of narration or the launcher.
    fn give_back(&self) {
        let setup = &self.setup;
        if !setup.claim_marker.exists() {
            return;
        }
        match (setup.mode)() {
            // The radio is off, and the claim went with it.
            Some(UNCLAIMED) => {}
            // `TIMED` too: ours may still be on its way, and `btfd` takes the
            // two in order.
            Some(TIMED | BOTH) if (setup.settings_claim)() => {
                if !(setup.claim)(false) {
                    return;
                }
            }
            _ => return,
        }
        if let Err(e) = std::fs::remove_file(&setup.claim_marker) {
            log::warn!("read-along: couldn't remove the Bluetooth claim's note: {e}");
        }
    }

    fn start(&mut self, path: &Path, position: f64, paused: bool) -> Result<(), Notice> {
        if self.unheard().is_some() {
            return Err(NO_BLUETOOTH);
        }
        (self.setup.focus)();
        if !paused {
            self.keep_connected();
        }
        let helper = self.setup.helper.clone();
        let start = Start { helper, file: path.to_owned(), position, speed: self.speed, paused };
        let link = (self.setup.launch)(&start).map_err(|e| Notice::with("readalong-error-output", e.to_string()))?;
        nonblocking(link.reports.as_ref()).map_err(|e| Notice::with("readalong-error-output", e.to_string()))?;
        self.track = Some(Track {
            link,
            read: Vec::new(),
            seq: 0,
            report: Report { position, ..Report::default() },
            spoke: Instant::now(),
            checked: Instant::now(),
            interrupted: None,
            lost: None,
            failure: None,
        });
        Ok(())
    }

    /// Sees whether there is still somewhere to play to, and whether the
    /// process still answers.
    fn check(&mut self) {
        let Some(track) = &self.track else { return };
        if track.failure.is_some() || track.interrupted.is_some() {
            return;
        }
        let busy = matches!(track.report.phase, Phase::Loading | Phase::Playing);
        if busy && track.spoke.elapsed() > self.setup.silent {
            log::warn!("read-along: the decoder process stopped answering");
            if let Some(track) = &mut self.track {
                track.failure = Some(STOPPED);
            }
            return;
        }
        if track.report.phase != Phase::Playing || track.checked.elapsed() < self.setup.output_check {
            return;
        }
        let why = self.unheard();
        let Some(track) = &mut self.track else { return };
        track.checked = Instant::now();
        if let Some(why) = why {
            log::warn!("read-along: {why}");
            if let Err(e) = track.send(Command::Pause) {
                log::warn!("read-along: {e:#}");
            }
            (track.interrupted, track.report.phase) = (Some(why), Phase::Paused);
            track.lose(track.report.position);
        }
    }
}

impl Adapter for Builtin {
    fn open(&mut self, path: &Path, position: f64, paused: bool, speed: f64) -> Result<()> {
        ensure!(self.track.is_none(), "a track is still open");
        (self.failure, self.speed) = (None, speed);
        self.start(path, position, paused).map_err(|notice| {
            log::warn!("read-along: {notice}");
            self.failure = Some(notice.clone());
            notice.into()
        })
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        let unheard = !paused && self.unheard().is_some();
        if !paused {
            self.keep_connected();
        }
        let Some(track) = &mut self.track else { anyhow::bail!("no track is open") };
        if paused {
            track.send(Command::Pause)?;
            track.report.phase = Phase::Paused;
            return Ok(());
        }
        if track.interrupted.is_some() {
            // Still nowhere to play to, the interruption stands.
            if unheard {
                return Ok(());
            }
            (self.setup.focus)();
            track.interrupted = None;
            // Some of what was lost is heard again.
            if let Some(at) = track.lost {
                let to = (at - REPLAY).max(0.0);
                track.send(Command::Seek(to))?;
                track.report.position = to;
            }
        }
        track.send(Command::Play)?;
        (track.report.phase, track.spoke, track.checked) = (Phase::Loading, Instant::now(), Instant::now());
        Ok(())
    }

    fn seek(&mut self, position: f64) -> Result<()> {
        let Some(track) = &mut self.track else { anyhow::bail!("no track is open") };
        track.send(Command::Seek(position))?;
        (track.report.position, track.lost) = (position, None);
        if matches!(track.report.phase, Phase::Loading | Phase::Playing) {
            // The process may have stalled or ended without that having been
            // read yet, and then it only moves.
            track.send(Command::Play)?;
            (track.report.phase, track.spoke) = (Phase::Loading, Instant::now());
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(track) = self.track.take() {
            track.end();
        }
        self.failure = None;
        Ok(())
    }

    fn status(&mut self) -> Status {
        if let Some(track) = &mut self.track {
            track.read();
        }
        self.check();
        let failure = self.failure.as_ref().or_else(|| self.track.as_ref().and_then(|t| t.failure.as_ref()));
        if let Some(notice) = failure {
            let error = Some(notice.clone());
            return Status { state: State::Error, error, recoverable: true, ..Status::default() };
        }
        let Some(track) = &self.track else { return Status::default() };
        let state = match track.report.phase {
            _ if track.interrupted.is_some() => State::Paused,
            Phase::Loading => State::Loading,
            Phase::Playing => State::Playing,
            Phase::Ended => State::Ended,
            _ => State::Paused,
        };
        Status {
            state,
            position: Some(track.report.position),
            duration: Some(track.report.duration).filter(|&d| d > 0.0),
            interrupted: track.interrupted.clone(),
            ..Status::default()
        }
    }

    fn narration_ended(&mut self) {
        self.give_back();
    }

    fn set_speed(&mut self, speed: f64) -> Result<()> {
        self.speed = speed;
        match &mut self.track {
            Some(track) => track.send(Command::Speed(speed)),
            // It goes with the next `open`.
            None => Ok(()),
        }
    }

    fn supports_speed(&self) -> bool {
        true
    }

    fn close(&mut self) -> bool {
        let _ = self.stop();
        self.give_back();
        true
    }
}

impl Drop for Builtin {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn nonblocking(fd: &dyn Reports) -> std::io::Result<()> {
    // SAFETY: an open descriptor, and flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    // SAFETY: the same.
    if flags < 0 || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
