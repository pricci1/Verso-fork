//! The decoder process: reads a narration file through a `Stream` and feeds the
//! PCM to the output helper (`helper/audioout.c`), which plays it. It is apart
//! from Verso so that a file that crashes a demuxer or a decoder, or makes it
//! run out of memory, takes only this process with it.
//!
//! - Pause and seek end the helper, and playing starts another at the new
//!   place: audio already on its way would play on otherwise.
//! - A speed change applies from the next audio decoded; what is buffered,
//!   about a second, plays at the old speed.
//! - The sink has no clock, so the place heard is reckoned from the time since
//!   the helper said it was playing, and held back to what has left for it.

use crate::Stream;
use crate::protocol::{Command, Phase, Report, Start};
use anyhow::Result;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::time::{Duration, Instant};

/// Seconds of silence ahead of the audio, for a sleeping Bluetooth link.
const LEAD: f64 = 0.25;
/// Seconds of silence after it: the sink says it is done before all of it has
/// been heard, up to 0.9 s early (measured on a PW6).
const TAIL: f64 = 1.5;
/// Seconds from the helper saying it is playing to the first sound. A guess
/// until measured; what the mixer buffers beyond that delays no sound.
const LATENCY: f64 = 0.25;
/// Seconds of audio that can have left here and not been heard at the least:
/// what the pipe and the helper's queue hold.
const BACKLOG: f64 = 0.25;
/// Playing again after a pause starts this far back.
const REWIND: f64 = 0.5;
/// The pipe to the helper, kept small so little is on its way.
#[cfg(target_os = "linux")]
const PIPE: libc::c_int = 4096;
/// How often the helper is looked at, and a report sent while one runs.
const TICK: Duration = Duration::from_millis(50);
const REPORT: Duration = Duration::from_millis(100);
/// How long a helper told to stop has to do it.
const STOP: Duration = Duration::from_millis(500);

/// How long the helper may take.
#[derive(Clone, Copy)]
pub struct Limits {
    /// To say it is playing.
    pub start: Duration,
    /// To take more audio, once playing.
    pub stall: Duration,
    /// To play out and leave, once it has all the audio.
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { start: Duration::from_secs(8), stall: Duration::from_secs(5), drain: Duration::from_secs(8) }
    }
}

/// A running helper.
struct Output {
    helper: Child,
    /// None once it has all the audio.
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    said: Vec<u8>,
    /// What is being written, and how much of it has gone.
    pending: Vec<u8>,
    sent: usize,
    /// Bytes of audio, silence aside, made so far.
    content: u64,
    /// Bytes gone to the helper.
    written: u64,
    bytes_per_second: f64,
    /// The stream has run out and the silence after it is queued.
    tailed: bool,
    started: Instant,
    progressed: Instant,
    /// When `heard` was last moved on; None until the helper is playing.
    playing: Option<Instant>,
    /// Seconds of the stream's output heard, below 0 before its start.
    heard: f64,
    closed: Option<Instant>,
}

impl Output {
    fn start(helper: &Path, rate: u32, channels: usize) -> std::io::Result<Self> {
        let mut command = std::process::Command::new(helper);
        command.args([rate.to_string(), channels.to_string()]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(target_os = "linux")]
        // SAFETY: prctl is async-signal-safe, as required between fork and exec.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                // It closes its stream and leaves if this process dies.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut helper = command.spawn()?;
        let stdin = helper.stdin.take().expect("piped");
        let stdout = helper.stdout.take().expect("piped");
        nonblocking(&stdin)?;
        nonblocking(&stdout)?;
        #[cfg(target_os = "linux")]
        // SAFETY: an open pipe, and a size.
        unsafe {
            libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, PIPE);
        }
        let frame = 2 * channels;
        let now = Instant::now();
        Ok(Self {
            helper,
            stdin: Some(stdin),
            stdout: Some(stdout),
            said: Vec::new(),
            pending: vec![0; (LEAD * f64::from(rate)) as usize * frame],
            sent: 0,
            content: 0,
            written: 0,
            bytes_per_second: f64::from(rate) * frame as f64,
            tailed: false,
            started: now,
            progressed: now,
            playing: None,
            heard: -(LEAD + LATENCY),
            closed: None,
        })
    }

    /// Notes the helper saying it is playing.
    fn listen(&mut self) {
        let Some(stdout) = &mut self.stdout else { return };
        let mut block = [0; 64];
        loop {
            match stdout.read(&mut block) {
                Ok(0) => break self.stdout = None,
                Ok(n) => self.said.extend_from_slice(&block[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        if self.playing.is_none() && self.said.windows(8).any(|w| w == b"playing\n") {
            (self.playing, self.progressed) = (Some(Instant::now()), Instant::now());
        }
    }

    /// Writes what the pipe will take, decoding as it goes, and no more than a
    /// few blocks at a time so commands are not kept waiting.
    fn pump(&mut self, stream: &mut Stream, pcm: &mut Vec<i16>) -> Result<()> {
        for _ in 0..16 {
            if self.stdin.is_none() {
                break;
            }
            if self.sent == self.pending.len() {
                self.pending.clear();
                self.sent = 0;
                if self.tailed {
                    (self.stdin, self.closed) = (None, Some(Instant::now()));
                    break;
                }
                if stream.read(pcm)? {
                    self.pending.extend(pcm.iter().flat_map(|sample| sample.to_le_bytes()));
                    self.content += self.pending.len() as u64;
                } else {
                    let frames = (TAIL * f64::from(stream.rate())) as usize;
                    self.pending.resize(frames * 2 * stream.channels(), 0);
                    self.tailed = true;
                }
            }
            let Some(stdin) = &mut self.stdin else { break };
            match stdin.write(&self.pending[self.sent..]) {
                Ok(n) => {
                    self.sent += n;
                    self.written += n as u64;
                    self.progressed = Instant::now();
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                // Full, or the helper has gone, which `check` sees.
                Err(_) => break,
            }
        }
        Ok(())
    }

    /// Moves `heard` on by the time passed.
    fn advance(&mut self) {
        let Some(last) = self.playing else { return };
        let now = Instant::now();
        self.playing = Some(now);
        let content = self.content as f64 / self.bytes_per_second;
        let left = match self.closed {
            Some(_) => content,
            None => content.min(self.written as f64 / self.bytes_per_second - LEAD - BACKLOG),
        };
        self.heard = (self.heard + (now - last).as_secs_f64()).min(left);
    }

    /// Ok(true) once everything has been played.
    fn check(&mut self, limits: &Limits) -> Result<bool, String> {
        match self.helper.try_wait() {
            Ok(Some(status)) if self.closed.is_some() && status.success() => Ok(true),
            Ok(Some(status)) => Err(format!("the audio output ended early ({status})")),
            Err(e) => Err(format!("lost the audio output: {e}")),
            Ok(None) => match (self.closed, self.playing) {
                // `mixersink` signals the end of its stream, so a helper that
                // stays can't be taken to have played it.
                (Some(closed), _) if closed.elapsed() > limits.drain => Err("the audio output didn't finish".into()),
                (None, None) if self.started.elapsed() > limits.start => Err("the audio output didn't start".into()),
                (None, Some(_)) if self.progressed.elapsed() > limits.stall => {
                    Err("the audio output stopped taking audio".into())
                }
                _ => Ok(false),
            },
        }
    }
}

impl Drop for Output {
    /// Asks the helper to stop, so it can close its stream, and kills one that
    /// doesn't.
    fn drop(&mut self) {
        if matches!(self.helper.try_wait(), Ok(Some(_))) {
            return;
        }
        // SAFETY: a child not yet waited for, so the id is still its own.
        unsafe { libc::kill(self.helper.id() as libc::pid_t, libc::SIGTERM) };
        self.stdin = None;
        let asked = Instant::now();
        while asked.elapsed() < STOP {
            if !matches!(self.helper.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.helper.kill();
        let _ = self.helper.wait();
    }
}

struct Player<'a> {
    stream: Stream,
    helper: &'a Path,
    output: Option<Output>,
    /// The phase while there is no output.
    idle: Phase,
    /// The place while there is no output.
    place: f64,
    /// Playing again goes back a little.
    rewind: bool,
    detail: String,
}

impl Player<'_> {
    fn place(&self) -> f64 {
        match &self.output {
            Some(output) => {
                let frames = output.heard.max(0.0) * f64::from(self.stream.rate());
                self.stream.position_at(frames as u64)
            }
            None => self.place,
        }
    }

    fn phase(&self) -> Phase {
        match &self.output {
            Some(output) if output.playing.is_some() => Phase::Playing,
            Some(_) => Phase::Loading,
            None => self.idle,
        }
    }

    fn start(&mut self) {
        if std::mem::take(&mut self.rewind) {
            self.place = (self.place - REWIND).max(0.0);
        }
        self.detail.clear();
        if let Err(e) = self.stream.seek(self.place) {
            (self.idle, self.detail) = (Phase::BadFile, format!("{e:#}"));
            return;
        }
        match Output::start(self.helper, self.stream.rate(), self.stream.channels()) {
            Ok(output) => self.output = Some(output),
            Err(e) => (self.idle, self.detail) = (Phase::NoOutput, format!("{}: {e}", self.helper.display())),
        }
    }

    /// Ends the output and keeps the place. One nothing was heard from leaves
    /// nothing to play again.
    fn halt(&mut self, phase: Phase) {
        if let Some(output) = &self.output {
            (self.place, self.rewind) = (self.place(), output.heard > 0.0);
            self.output = None;
        }
        self.idle = phase;
    }

    fn act(&mut self, command: Command) {
        match command {
            Command::Pause => self.halt(Phase::Paused),
            Command::Play if self.output.is_none() => self.start(),
            Command::Play => {}
            Command::Seek(to) => {
                let playing = self.output.take().is_some();
                (self.place, self.rewind) = (to.clamp(0.0, self.stream.duration()), false);
                self.idle = Phase::Paused;
                if playing {
                    self.start();
                }
            }
            Command::Speed(speed) if speed > 0.0 => self.stream.set_speed(speed),
            Command::Speed(_) | Command::Quit => {}
        }
    }

    /// Feeds the helper and sees how it is doing.
    fn run(&mut self, pcm: &mut Vec<i16>, limits: &Limits) {
        let Some(output) = &mut self.output else { return };
        output.listen();
        if let Err(e) = output.pump(&mut self.stream, pcm) {
            self.halt(Phase::BadFile);
            self.detail = format!("{e:#}");
            return;
        }
        output.advance();
        match output.check(limits) {
            Ok(false) => {}
            Ok(true) => {
                self.output = None;
                (self.idle, self.place, self.rewind) = (Phase::Ended, self.stream.duration(), false);
            }
            Err(why) => {
                // It may have said it was playing and left at once.
                output.listen();
                // Output that never played wasn't lost: there is none.
                let phase = if output.playing.is_some() { Phase::Stalled } else { Phase::NoOutput };
                self.halt(phase);
                self.detail = why;
            }
        }
    }
}

/// Plays `start` until `input` ends or says to quit, telling `out` how it goes.
pub fn serve(start: &Start, mut input: impl Read + AsRawFd, mut out: impl Write, limits: Limits) -> Result<()> {
    let mut report = Report::default();
    send(&mut out, &report)?;
    let stream = match Stream::open(&start.file) {
        Ok(stream) => stream,
        Err(e) => {
            (report.phase, report.detail) = (Phase::BadFile, format!("{e:#}"));
            return send(&mut out, &report);
        }
    };
    let mut player = Player {
        place: start.position.clamp(0.0, stream.duration()),
        stream,
        helper: &start.helper,
        output: None,
        idle: Phase::Paused,
        rewind: false,
        detail: String::new(),
    };
    player.stream.set_speed(start.speed);
    if !start.paused {
        player.start();
    }
    let (mut commands, mut pcm, mut seq, mut sent) = (Vec::new(), Vec::new(), 0, Instant::now());
    loop {
        let now = Report {
            seq,
            phase: player.phase(),
            position: player.place(),
            duration: player.stream.duration(),
            detail: player.detail.clone(),
        };
        let changed = (now.seq, now.phase, &now.detail) != (report.seq, report.phase, &report.detail)
            || now.duration != report.duration;
        if changed || player.output.is_some() && sent.elapsed() >= REPORT {
            send(&mut out, &now)?;
            (report, sent) = (now, Instant::now());
        }

        let ready = wait(&input, player.output.as_ref());
        if ready {
            let mut block = [0; 512];
            let n = match input.read(&mut block) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => 0,
                Err(e) => return Err(e.into()),
            };
            commands.extend_from_slice(&block[..n]);
            while let Some(end) = commands.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = commands.drain(..=end).collect();
                let Some((number, command)) = Command::parse(&String::from_utf8_lossy(&line)) else { continue };
                if command == Command::Quit {
                    return Ok(());
                }
                seq = number;
                player.act(command);
            }
        }
        player.run(&mut pcm, &limits);
    }
}

fn send(out: &mut impl Write, report: &Report) -> Result<()> {
    out.write_all(report.line().as_bytes())?;
    out.flush()?;
    Ok(())
}

/// Waits for a command, or for the helper to say something or take more; true
/// if there is a command to read.
fn wait(input: &impl AsRawFd, output: Option<&Output>) -> bool {
    let entry = |fd, events| libc::pollfd { fd, events, revents: 0 };
    // poll skips a negative descriptor.
    let stdin = output.and_then(|o| o.stdin.as_ref()).map_or(-1, AsRawFd::as_raw_fd);
    let stdout = output.and_then(|o| o.stdout.as_ref()).map_or(-1, AsRawFd::as_raw_fd);
    let mut fds = [entry(input.as_raw_fd(), libc::POLLIN), entry(stdin, libc::POLLOUT), entry(stdout, libc::POLLIN)];
    let timeout = if output.is_some() { TICK.as_millis() as libc::c_int } else { -1 };
    // SAFETY: an array of `len` entries.
    let found = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    found > 0 && fds[0].revents != 0
}

fn nonblocking(fd: &impl AsRawFd) -> std::io::Result<()> {
    // SAFETY: an open descriptor, and flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    // SAFETY: the same.
    if flags < 0 || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
