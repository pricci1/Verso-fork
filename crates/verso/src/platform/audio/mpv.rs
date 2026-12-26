//! The desktop player: one `mpv` child per session, driven over its JSON IPC,
//! after KOReadalong's `mpvaudio.lua` and `mpvprocess.lua`. The socket is in a
//! private 0700 folder. Commands don't wait for their replies and there is no
//! reader thread: `status` reads what has arrived.
//!
//! A track is held paused until mpv has loaded it, then sought, then released,
//! so none of it plays from the wrong place. Each track observes properties
//! under its own IDs, so a late report about the last one is ignored.

use super::{Adapter, Notice, State, Status};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long mpv may take to open its socket.
const STARTUP: Duration = Duration::from_secs(2);
/// How long it may take to go, after `quit` and again after `SIGTERM`.
const GRACE: Duration = Duration::from_millis(400);

const ARGS: [&str; 7] = [
    "--no-config",
    "--idle=yes",
    "--no-video",
    "--no-terminal",
    "--input-default-bindings=no",
    "--input-vo-keyboard=no",
    // A machine without sound is an error, not silent playback.
    "--audio-fallback-to-null=no",
];

const PROPERTIES: [&str; 4] = ["time-pos", "duration", "pause", "idle-active"];

#[derive(Clone, Copy, Debug)]
enum Sent {
    Load,
    Seek,
    Pause(bool),
    Other,
}

/// What was sent and heard, apart from the process.
#[derive(Default)]
struct Protocol {
    status: Status,
    track: u64,
    next_id: u64,
    /// This track's unanswered commands.
    waiting: HashMap<u64, Sent>,
    outbox: Vec<Value>,
    want_paused: bool,
    speed: f64,
    /// `file-loaded` hasn't arrived.
    loading: bool,
    /// The `loadfile` reply has.
    accepted: bool,
    /// Reports of the time are stale while a seek is unanswered.
    seeks: u32,
    /// The last seek's target. mpv reports the audio being heard, which right
    /// after a seek falls short of it by what is buffered, and a clip's start
    /// would read as the clip before.
    floor: f64,
    stopping: bool,
    paused: Option<bool>,
    idle: Option<bool>,
    observing: bool,
}

impl Protocol {
    fn command(&mut self, sent: Sent, command: Value) {
        self.next_id += 1;
        self.waiting.insert(self.next_id, sent);
        self.outbox.push(json!({ "command": command, "request_id": self.next_id }));
    }

    fn open(&mut self, path: &str, position: f64, paused: bool, speed: f64) -> Result<()> {
        ensure!(self.status.state == State::Idle, "a track is still open");
        self.waiting.clear();
        if std::mem::take(&mut self.observing) {
            for i in 0..PROPERTIES.len() as u64 {
                self.command(Sent::Other, json!(["unobserve_property", self.track * 10 + i]));
            }
        }
        self.track += 1;
        self.status = Status { state: State::Loading, position: Some(position), ..Status::default() };
        (self.want_paused, self.speed) = (paused, speed);
        (self.loading, self.accepted, self.stopping) = (true, false, false);
        (self.seeks, self.floor, self.paused, self.idle) = (0, position, None, None);
        self.command(Sent::Load, json!(["loadfile", path, "replace"]));
        self.command(Sent::Other, json!(["set_property", "pause", true]));
        Ok(())
    }

    /// A track is loaded and takes commands.
    fn loaded(&self) -> bool {
        !self.loading && matches!(self.status.state, State::Loading | State::Playing | State::Paused)
    }

    fn set_paused(&mut self, paused: bool) {
        self.want_paused = paused;
        if self.loaded() {
            self.command(Sent::Pause(paused), json!(["set_property", "pause", paused]));
        }
    }

    fn seek(&mut self, position: f64) {
        self.status.position = Some(position);
        self.floor = position;
        if self.loaded() {
            self.seeks += 1;
            self.command(Sent::Seek, json!(["seek", position, "absolute+exact"]));
        }
    }

    fn set_speed(&mut self, speed: f64) {
        self.speed = speed;
        if self.loaded() {
            self.command(Sent::Other, json!(["set_property", "speed", speed]));
        }
    }

    fn stop(&mut self) {
        match self.status.state {
            State::Idle | State::Error => {}
            // Played to the end: mpv has let the file go.
            State::Ended => self.idle(),
            _ if !self.stopping => {
                self.stopping = true;
                self.command(Sent::Other, json!(["stop"]));
            }
            _ => {}
        }
    }

    fn idle(&mut self) {
        self.status = Status::default();
        (self.loading, self.stopping) = (false, false);
    }

    fn fail(&mut self, message: String) {
        let error = Some(Notice::with("readalong-error-other", message));
        self.status = Status { state: State::Error, error, ..Status::default() };
    }

    fn receive(&mut self, message: &Value) {
        if matches!(self.status.state, State::Idle | State::Error) {
            return;
        }
        if let Some(id) = message["request_id"].as_u64() {
            self.reply(id, message["error"].as_str().unwrap_or("success"));
        } else {
            match message["event"].as_str() {
                Some("property-change") => self.property(message),
                Some("file-loaded") => self.file_loaded(),
                Some("end-file") => self.end_file(message),
                _ => {}
            }
        }
        self.reconcile();
    }

    fn reply(&mut self, id: u64, error: &str) {
        let Some(sent) = self.waiting.remove(&id) else { return };
        if error != "success" {
            return self.fail(format!("mpv refused a command: {error}"));
        }
        match sent {
            Sent::Load => self.accepted = true,
            Sent::Seek => self.seeks = self.seeks.saturating_sub(1),
            Sent::Pause(paused) => self.paused = Some(paused),
            Sent::Other => {}
        }
    }

    fn property(&mut self, message: &Value) {
        if message["id"].as_u64().is_none_or(|id| id / 10 != self.track) {
            return;
        }
        let data = &message["data"];
        match message["name"].as_str() {
            Some("time-pos") if self.seeks == 0 => {
                self.status.position = data.as_f64().map(|t| t.max(self.floor)).or(self.status.position);
            }
            Some("duration") => self.status.duration = data.as_f64().or(self.status.duration),
            Some("pause") => self.paused = data.as_bool(),
            Some("idle-active") => self.idle = data.as_bool(),
            _ => {}
        }
    }

    fn file_loaded(&mut self) {
        if !std::mem::take(&mut self.loading) || self.stopping {
            return;
        }
        for (i, property) in PROPERTIES.iter().enumerate() {
            self.command(Sent::Other, json!(["observe_property", self.track * 10 + i as u64, property]));
        }
        self.observing = true;
        self.seek(self.status.position.unwrap_or(0.0));
        self.set_speed(self.speed);
        self.set_paused(self.want_paused);
    }

    fn end_file(&mut self, message: &Value) {
        match message["reason"].as_str() {
            _ if self.stopping => self.idle(),
            Some("eof") if !self.loading => {
                self.status.state = State::Ended;
                self.status.position = self.status.duration;
            }
            Some("error") => {
                let why = message["file_error"].as_str().map_or(String::new(), |e| format!(": {e}"));
                self.fail(format!("mpv couldn't play the track{why}"));
            }
            Some("stop" | "quit") => self.fail("mpv stopped the track".into()),
            _ => {}
        }
    }

    fn reconcile(&mut self) {
        if self.stopping {
            if self.idle == Some(true) {
                self.idle();
            }
            return;
        }
        if self.loaded()
            && self.accepted
            && self.idle == Some(false)
            && self.status.duration.is_some_and(|d| d > 0.0)
            && self.paused == Some(self.want_paused)
        {
            self.status.state = if self.want_paused { State::Paused } else { State::Playing };
        }
    }
}

/// The running mpv. Dropping it quits it, forcibly if need be.
struct Process {
    child: Child,
    socket: Option<UnixStream>,
    /// Bytes of a line not yet complete.
    partial: Vec<u8>,
    dir: PathBuf,
}

impl Process {
    fn start(program: &str, args: &[&str]) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "verso-mpv-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).context("couldn't make a folder for mpv")?;
        let path = dir.join("mpv.sock");
        let mut server = OsString::from("--input-ipc-server=");
        server.push(&path);
        let spawned = Command::new(program)
            .args(ARGS)
            .args(args)
            .arg(server)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let child = match spawned {
            Ok(child) => child,
            Err(e) => {
                let _ = std::fs::remove_dir(&dir);
                return Err(e).context("couldn't start mpv; is it installed?");
            }
        };
        let mut process = Self { child, socket: None, partial: Vec::new(), dir };
        let deadline = Instant::now() + STARTUP;
        let socket = loop {
            match UnixStream::connect(&path) {
                Ok(socket) => break socket,
                Err(e) => {
                    ensure!(process.child.try_wait()?.is_none(), "mpv exited as it started");
                    ensure!(Instant::now() < deadline, "mpv didn't start: {e}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        socket.set_nonblocking(true)?;
        process.socket = Some(socket);
        Ok(process)
    }

    fn send(&mut self, command: &Value) -> io::Result<()> {
        let socket = self.socket.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        socket.write_all(format!("{command}\n").as_bytes())
    }

    /// The messages that have arrived.
    fn receive(&mut self) -> io::Result<Vec<Value>> {
        let socket = self.socket.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        let mut buffer = [0; 4096];
        loop {
            match socket.read(&mut buffer) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.partial.extend_from_slice(&buffer[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') else { return Ok(Vec::new()) };
        let lines: Vec<u8> = self.partial.drain(..=end).collect();
        Ok(lines.split(|&b| b == b'\n').filter_map(|line| serde_json::from_slice(line).ok()).collect())
    }

    fn gone(&mut self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.send(&json!({ "command": ["quit"] }));
        if !self.gone(GRACE) {
            // SAFETY: the child hasn't been waited for, so the PID is still its own.
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
            if !self.gone(GRACE) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub struct Mpv {
    program: &'static str,
    /// Extra arguments; only tests pass any.
    args: &'static [&'static str],
    process: Option<Process>,
    protocol: Protocol,
    /// mpv couldn't start, so nothing was claimed.
    unstarted: bool,
}

impl Mpv {
    pub fn new(program: &'static str, args: &'static [&'static str]) -> Self {
        Self { program, args, process: None, protocol: Protocol::default(), unstarted: false }
    }

    fn flush(&mut self) {
        let Some(process) = &mut self.process else { return };
        for command in std::mem::take(&mut self.protocol.outbox) {
            if let Err(e) = process.send(&command) {
                self.protocol.fail(format!("lost mpv: {e}"));
                break;
            }
        }
    }

    fn pump(&mut self) {
        self.flush();
        let Some(process) = &mut self.process else { return };
        match process.receive() {
            Ok(messages) => messages.iter().for_each(|m| self.protocol.receive(m)),
            Err(e) => self.protocol.fail(format!("lost mpv: {e}")),
        }
        // A loaded file asks for more.
        self.flush();
        if self.protocol.status.state == State::Error {
            self.protocol.outbox.clear();
            self.process = None;
        }
    }
}

impl Adapter for Mpv {
    fn open(&mut self, path: &Path, position: f64, paused: bool, speed: f64) -> Result<()> {
        let path = path.to_str().context("the audio path isn't UTF-8")?;
        if self.process.is_none() {
            self.protocol = Protocol::default();
            let process = Process::start(self.program, self.args);
            self.unstarted = process.is_err();
            self.process = Some(process?);
        }
        self.protocol.open(path, position, paused, speed)?;
        self.flush();
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        self.protocol.set_paused(paused);
        self.pump();
        Ok(())
    }

    fn seek(&mut self, position: f64) -> Result<()> {
        self.protocol.seek(position);
        self.pump();
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.protocol.stop();
        self.pump();
        Ok(())
    }

    fn status(&mut self) -> Status {
        self.pump();
        Status { recoverable: self.unstarted, ..self.protocol.status.clone() }
    }

    fn set_speed(&mut self, speed: f64) -> Result<()> {
        self.protocol.set_speed(speed);
        self.pump();
        Ok(())
    }

    fn supports_speed(&self) -> bool {
        true
    }

    fn close(&mut self) -> bool {
        self.process = None;
        self.protocol = Protocol::default();
        true
    }
}

#[cfg(test)]
mod tests;
