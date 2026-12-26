//! KinAMP's daemon mode as `cli_player.cpp` behaves, in a thread: stock 3.0.0,
//! or with `speed` the `speed-v1` fork. Its clock moves only when told to. A
//! track file holds its length in seconds; on stock, one named `opus*` can't
//! be decoded.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Default)]
struct Shared {
    /// Microseconds of playback the test has let pass.
    clock: AtomicU64,
    log: Mutex<Vec<String>>,
    /// Exit without cleaning up, like a crash.
    killed: AtomicBool,
    quit: AtomicBool,
    deaf: AtomicBool,
    /// The output fails once, as with headphones gone.
    lose: AtomicBool,
    /// Every start fails the same way from here on.
    no_output: AtomicBool,
    /// Publish no length yet.
    hide_length: AtomicBool,
    /// Publications to leave out: a new one can be told from the last only by
    /// the status file's inode, time and size, which can all come round again.
    unseen: AtomicU8,
    /// Milliseconds the next `seek` takes, answering nothing meanwhile.
    slow_seek: AtomicU64,
    /// `playback_strategy`: 0 plays on, 1 repeats.
    strategy: AtomicU8,
}

pub struct Daemon {
    shared: Arc<Shared>,
    runtime: PathBuf,
    thread: Option<JoinHandle<()>>,
}

fn mkfifo(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

struct Player {
    shared: Arc<Shared>,
    runtime: PathBuf,
    speed_fork: bool,
    playlist: Vec<PathBuf>,
    index: i64,
    playing: bool,
    paused: bool,
    /// `MusicBackend::last_position`.
    last: f64,
    /// The clock when playback last started.
    base: u64,
    speed: f64,
    /// The last opened track can change speed.
    tempo: bool,
}

impl Player {
    fn clock(&self) -> u64 {
        self.shared.clock.load(Ordering::SeqCst)
    }

    fn running(&self) -> f64 {
        (self.clock() - self.base) as f64 / 1e6
    }

    fn position(&self) -> f64 {
        if self.playing && !self.paused {
            let rate = if self.tempo { self.speed } else { 1.0 };
            self.last + self.running() * rate
        } else {
            self.last
        }
    }

    /// The track file holds `<reported>` seconds, or `<reported>/<real>` where
    /// the two differ.
    fn lengths(&self) -> (f64, f64) {
        let track = usize::try_from(self.index).ok().and_then(|i| self.playlist.get(i));
        let text = track.and_then(|t| std::fs::read_to_string(t).ok()).unwrap_or_else(|| "0".into());
        let (reported, real) = text.split_once('/').unwrap_or((&text, &text));
        (reported.parse().unwrap(), real.parse().unwrap())
    }

    fn name(&self) -> String {
        let track = usize::try_from(self.index).ok().and_then(|i| self.playlist.get(i));
        track.map_or(String::new(), |t| t.display().to_string())
    }

    fn publish(&self) {
        let unseen = self.shared.unseen.load(Ordering::SeqCst);
        if unseen > 0 {
            self.shared.unseen.store(unseen - 1, Ordering::SeqCst);
            return;
        }
        let state = match (self.playing, self.paused) {
            (false, _) => "stopped",
            (true, false) => "playing",
            (true, true) => "paused",
        };
        // Nothing decodes such a track, so its length is unknown too.
        let unknown = self.stuck_on(&self.name()) || self.shared.hide_length.load(Ordering::SeqCst);
        let duration = if unknown { 0.0 } else { self.lengths().0 };
        let mut status = format!(
            "pid={}\nstate={state}\nmode=music\ndaemon=1\nindex={}\ncount={}\nstrategy={}\npath={}\ntitle=A = B\npos={}\ndur={}\n",
            std::process::id(),
            self.index,
            self.playlist.len(),
            self.shared.strategy.load(Ordering::SeqCst),
            self.name(),
            self.position() as i64,
            duration as i64,
        );
        if self.speed_fork {
            status += &format!(
                "capabilities=speed-v1\nspeed_min=0.5\nspeed_max=3\nspeed_formats=aac-mp4,opus-mp4\nspeed={}\n\
                 speed_supported={}\npos_ms={}\n",
                self.speed,
                u8::from(self.tempo),
                (self.position() * 1000.0).round() as i64,
            );
        }
        let tmp = self.runtime.join("kinamp_status.tmp");
        std::fs::write(&tmp, status).unwrap();
        std::fs::rename(tmp, self.runtime.join("kinamp_status")).unwrap();
    }

    fn stuck_on(&self, track: &str) -> bool {
        !self.speed_fork && Path::new(track).file_name().is_some_and(|n| n.to_string_lossy().starts_with("opus"))
    }

    /// `MusicBackend::play_file`.
    fn play_file(&mut self, from: f64, paused: bool) {
        let extension = Path::new(&self.name()).extension().map(|e| e.to_string_lossy().into_owned());
        self.tempo = self.speed_fork && matches!(extension.as_deref(), Some("m4a" | "m4b" | "mp4"));
        (self.playing, self.paused, self.last, self.base) = (true, paused, from, self.clock());
        if self.stuck_on(&self.name()) {
            // The output waits for the decoder to open the pipe, and the
            // decoder has failed: nothing else runs, and nothing is published,
            // until someone does. KinAMP then carries on as if it played.
            let mut pipe = OpenOptions::new().read(true).open(self.runtime.join("audio_pipe")).unwrap();
            let _ = pipe.read_to_end(&mut Vec::new());
        }
    }

    /// `MusicBackend::pause`, a toggle. Stock's resume takes the whole time
    /// since playback began, the pause included, back out of the position.
    fn toggle(&mut self) {
        if !self.paused {
            (self.last, self.paused) = (self.position(), true);
        } else {
            if !self.tempo {
                self.last -= self.running();
            }
            (self.paused, self.base) = (false, self.clock());
        }
    }

    fn play_index(&mut self, index: i64) {
        if usize::try_from(index).is_ok_and(|i| i < self.playlist.len()) {
            self.index = index;
            self.play_file(0.0, false);
            self.publish();
        }
    }

    fn command(&mut self, line: &str) {
        let (verb, arg) = line.split_once(' ').unwrap_or((line, ""));
        match verb {
            "pause" if self.playing => {
                self.toggle();
                self.publish();
            }
            "pause" => self.play_index(self.index),
            "play" if self.paused => {
                self.toggle();
                self.publish();
            }
            "play" if !self.playing => self.play_index(self.index.max(0)),
            "play" => {}
            "stop" => {
                // Only the fork's tempo path keeps the position.
                if self.tempo {
                    self.last = self.position();
                }
                (self.playing, self.paused) = (false, false);
                self.publish();
            }
            "index" => self.play_index(arg.parse().unwrap()),
            "seek" if self.index >= 0 => {
                std::thread::sleep(Duration::from_millis(self.shared.slow_seek.swap(0, Ordering::SeqCst)));
                let paused = self.speed_fork && self.paused;
                self.play_file(arg.parse().unwrap(), paused);
                self.publish();
            }
            "speed" if self.speed_fork => {
                if self.playing && !self.paused {
                    (self.last, self.base) = (self.position(), self.clock());
                }
                self.speed = arg.parse().unwrap();
                self.publish();
            }
            "load" => {
                let list = std::fs::read_to_string(arg).unwrap();
                let entries = list.lines().map(str::trim_end).filter(|l| !l.is_empty() && !l.starts_with('#'));
                self.playlist = entries.map(PathBuf::from).collect();
                (self.index, self.playing, self.paused) = (-1, false, false);
                self.publish();
            }
            "strategy" => {
                if let Ok(strategy @ 0..=2) = arg.parse() {
                    self.shared.strategy.store(strategy, Ordering::SeqCst);
                }
                self.publish();
            }
            "status" => self.publish(),
            "quit" => self.shared.quit.store(true, Ordering::SeqCst),
            _ => {}
        }
    }

    /// A failed output stops the backend and publishes nothing.
    fn lose_output(&mut self) {
        let lost = self.shared.lose.swap(false, Ordering::SeqCst) || self.shared.no_output.load(Ordering::SeqCst);
        if lost && self.playing {
            // The fork's tempo path keeps the position.
            if self.tempo {
                self.last = self.position();
            }
            (self.playing, self.paused) = (false, false);
        }
    }

    fn end_of_stream(&mut self) {
        let end = self.lengths().1;
        if self.playing && !self.paused && !self.stuck_on(&self.name()) && self.position() >= end {
            // Stock's position falls back to where playback began.
            if self.tempo {
                self.last = end;
            }
            (self.playing, self.paused) = (false, false);
            if self.shared.strategy.load(Ordering::SeqCst) == 1 {
                // Repeat wraps a list of one to its start.
                self.play_index(0);
            } else {
                self.publish();
            }
        }
    }
}

impl Daemon {
    pub fn start(runtime: &Path, speed_fork: bool) -> Self {
        let commands = runtime.join("kinamp_cmd");
        let _ = std::fs::remove_file(&commands);
        mkfifo(&commands);
        if !runtime.join("audio_pipe").exists() {
            mkfifo(&runtime.join("audio_pipe"));
        }
        let shared = Arc::new(Shared::default());
        // Read and write, so a client closing is no end of file.
        let mut fifo =
            OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&commands).unwrap();
        let mut player = Player {
            shared: shared.clone(),
            runtime: runtime.into(),
            speed_fork,
            playlist: Vec::new(),
            index: -1,
            playing: false,
            paused: false,
            last: 0.0,
            base: 0,
            speed: 1.0,
            tempo: false,
        };
        player.publish();
        let thread = std::thread::spawn(move || {
            let mut pending = Vec::new();
            while !player.shared.quit.load(Ordering::SeqCst) {
                let mut buffer = [0; 1024];
                if let Ok(n) = fifo.read(&mut buffer) {
                    pending.extend_from_slice(&buffer[..n]);
                }
                while let Some(end) = pending.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8(pending.drain(..=end).collect()).unwrap();
                    let line = line.trim_end();
                    if player.shared.deaf.load(Ordering::SeqCst) {
                        continue;
                    }
                    if line != "status" {
                        player.shared.log.lock().unwrap().push(line.into());
                    }
                    // A track that ran out has stopped before anything is
                    // answered, or a `status` could still report it playing.
                    player.end_of_stream();
                    player.command(line);
                }
                player.lose_output();
                player.end_of_stream();
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(fifo);
            if !player.shared.killed.load(Ordering::SeqCst) {
                let _ = std::fs::remove_file(player.runtime.join("kinamp_cmd"));
                let _ = std::fs::remove_file(player.runtime.join("kinamp_status"));
            }
        });
        Self { shared, runtime: runtime.into(), thread: Some(thread) }
    }

    pub fn advance(&self, seconds: f64) {
        self.shared.clock.fetch_add((seconds * 1e6).round() as u64, Ordering::SeqCst);
    }

    pub fn lose_output(&self) {
        self.shared.lose.store(true, Ordering::SeqCst);
    }

    pub fn set_no_output(&self, gone: bool) {
        self.shared.no_output.store(gone, Ordering::SeqCst);
    }

    pub fn drop_publications(&self, count: u8) {
        self.shared.unseen.store(count, Ordering::SeqCst);
    }

    pub fn set_length_hidden(&self, hidden: bool) {
        self.shared.hide_length.store(hidden, Ordering::SeqCst);
    }

    pub fn slow_next_seek(&self, by: Duration) {
        self.shared.slow_seek.store(by.as_millis() as u64, Ordering::SeqCst);
    }

    /// A saved Repeat, as `.kinamp.conf` gives it to a daemon.
    pub fn repeat(&self) {
        self.shared.strategy.store(1, Ordering::SeqCst);
    }

    /// Another client's commands.
    pub fn client(&self, commands: &str) {
        let mut fifo = super::super::port::open_writer(&self.runtime.join("kinamp_cmd")).unwrap();
        std::io::Write::write_all(&mut fifo, format!("{commands}\n").as_bytes()).unwrap();
    }

    pub fn log(&self) -> Vec<String> {
        self.shared.log.lock().unwrap().clone()
    }

    pub fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.shared.log.lock().unwrap())
    }

    pub fn ignore_commands(&self) {
        self.shared.deaf.store(true, Ordering::SeqCst);
    }

    /// Gone, leaving its files behind.
    pub fn kill(&mut self) {
        self.shared.killed.store(true, Ordering::SeqCst);
        self.stop();
    }

    fn stop(&mut self) {
        self.shared.quit.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            // Free it for as long as it is stuck.
            while !thread.is_finished() {
                let _ = super::super::port::open_writer(&self.runtime.join("audio_pipe"));
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = thread.join();
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}
