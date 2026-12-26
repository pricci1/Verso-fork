//! The installed KinAMP, after KOReadalong's `kinampservice.lua`: which binary
//! this Kindle runs, starting it, and Verso's two records in the runtime
//! folder. `verso-kinamp-started` names a daemon Verso started, which is the
//! only one it quits. `verso-kinamp-owner` names the track Verso gave a
//! daemon, so that a later run can take back what a crash left playing.
//! Processes are named by PID and start time, so a reused PID doesn't match,
//! and one that can't be looked at counts as neither running nor gone.

use super::port::{self, Command, Port};
use anyhow::{Context, Result};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const STARTED: &str = "verso-kinamp-started";
const OWNER: &str = "verso-kinamp-owner";
/// How long the exit waits for the daemon to say it is stopped.
const QUIT_WAIT: Duration = Duration::from_millis(500);

pub struct Install {
    pub dir: PathBuf,
    pub binary: PathBuf,
    pub libraries: PathBuf,
}

impl Install {
    /// The binary this Kindle runs, from the first of `dirs` that has it.
    /// `root` is where the system libraries are looked for.
    pub fn find(dirs: &[PathBuf], root: &Path) -> Option<Self> {
        let armhf = root.join("lib/ld-linux-armhf.so.3").exists();
        let has = |library: &str| {
            ["lib", "usr/lib", "lib/arm-linux-gnueabihf", "usr/lib/arm-linux-gnueabihf", "usr/local/lib"]
                .iter()
                .any(|dir| root.join(dir).join(library).exists())
        };
        let newer_only = !has("libgstreamer-0.10.so.0") && has("libgstreamer-1.0.so.0");
        dirs.iter().find_map(|dir| {
            let (name, libraries) = if !armhf {
                ("KinAMP-minimal-pw2", "libs_pw2")
            } else if newer_only && dir.join("KinAMP-minimal-gst").exists() {
                ("KinAMP-minimal-gst", "libs_hf")
            } else {
                ("KinAMP-minimal", "libs_hf")
            };
            let binary = dir.join(name);
            binary.is_file().then(|| Self { dir: dir.clone(), binary, libraries: dir.join(libraries) })
        })
    }

    /// The binary takes `speed`: the line that says so is in it.
    pub fn speed(&self) -> bool {
        const LINE: &[u8] = b"capabilities=speed-v1";
        std::fs::read(&self.binary).is_ok_and(|bytes| bytes.windows(LINE.len()).any(|w| w == LINE))
    }

    /// Starts it idle, detached so that it outlives Verso.
    pub fn launch(&self, runtime: &Path) -> io::Result<()> {
        let mut command = std::process::Command::new(&self.binary);
        command
            .arg("--idle")
            .current_dir(&self.dir)
            .env("LD_LIBRARY_PATH", &self.libraries)
            .env("KINAMP_RUNTIME_DIR", runtime)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        crate::platform::process::spawn_detached(&mut command)?;
        Ok(())
    }
}

/// A KinAMP process, its window included. One that doesn't answer yet, or has
/// a broken FIFO, is waited for and never replaced.
pub fn process_id(proc: &Path) -> Option<u32> {
    std::fs::read_dir(proc).ok()?.flatten().find_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let name = std::fs::read_to_string(entry.path().join("comm")).ok()?;
        name.starts_with("KinAMP").then_some(pid)
    })
}

#[derive(PartialEq)]
enum Process {
    /// `pid:start`.
    Running(String),
    Gone,
    Unknown,
}

fn process(pid: u32) -> Process {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The start time is the 22nd field; the name before it may hold spaces.
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_ascii_whitespace().nth(19))
            .map_or(Process::Unknown, |start| Process::Running(format!("{pid}:{start}"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Process::Gone,
        Err(_) => Process::Unknown,
    }
}

/// The process a record names, as it is now.
fn now(recorded: &str) -> Process {
    recorded.split_once(':').and_then(|(pid, _)| pid.parse().ok()).map_or(Process::Unknown, process)
}

fn read(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    (text.len() <= 4096).then_some(text)
}

/// The runtime folder is in memory on the Kindle: no syncing.
fn replace(path: &Path, content: &str) -> Result<()> {
    let new = path.with_extension("new");
    std::fs::write(&new, content)?;
    std::fs::rename(new, path).with_context(|| format!("couldn't write {}", path.display()))
}

struct Owner {
    verso: String,
    daemon: String,
    audio: String,
    playlist: PathBuf,
}

fn owner(runtime: &Path) -> Option<Owner> {
    let text = read(&runtime.join(OWNER))?;
    let mut lines = text.lines();
    let owner = Owner {
        verso: lines.next()?.into(),
        daemon: lines.next()?.into(),
        audio: lines.next()?.into(),
        playlist: lines.next()?.into(),
    };
    lines.next().is_none().then_some(owner)
}

/// What `status` plays or holds is a track a Verso that has died gave this
/// same daemon.
pub fn orphan(runtime: &Path, status: &port::Status) -> bool {
    let Some(owner) = owner(runtime) else { return false };
    let dead = match now(&owner.verso) {
        Process::Running(now) => now != owner.verso,
        Process::Gone => true,
        Process::Unknown => false,
    };
    dead && status.path == owner.audio
        && status.index == 0
        && status.count == 1
        && status.mode == "music"
        && process(status.pid) == Process::Running(owner.daemon)
}

/// Records, before `load`, that this run gives `audio` to the daemon.
pub fn claim(runtime: &Path, status: &port::Status, audio: &Path, playlist: &Path) -> Result<()> {
    let (Process::Running(verso), Process::Running(daemon)) = (process(std::process::id()), process(status.pid)) else {
        anyhow::bail!("couldn't record who holds the track");
    };
    let record = format!("{verso}\n{daemon}\n{}\n{}\n", audio.display(), playlist.display());
    replace(&runtime.join(OWNER), &record)
}

/// Drops this run's record of `playlist`.
pub fn disown(runtime: &Path, playlist: &Path) {
    let ours = owner(runtime).is_some_and(|o| o.playlist == playlist && now(&o.verso) == Process::Running(o.verso));
    if ours && let Err(e) = std::fs::remove_file(runtime.join(OWNER)) {
        log::warn!("read-along: {e}");
    }
}

/// Clears what a dead run left once the daemon has stopped its track. Its
/// audio file went when Verso started.
pub fn clear_orphan(runtime: &Path) {
    let Some(owner) = owner(runtime) else { return };
    let name = owner.playlist.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if owner.playlist.parent() == Some(runtime) && name.starts_with("verso-") && name.ends_with(".m3u") {
        let _ = std::fs::remove_file(&owner.playlist);
    }
    let _ = std::fs::remove_file(runtime.join(OWNER));
}

/// Records that Verso started the daemon at `pid`.
pub fn started(runtime: &Path, pid: u32) {
    if let Process::Running(daemon) = process(pid)
        && let Err(e) = replace(&runtime.join(STARTED), &format!("{daemon}\n"))
    {
        log::warn!("read-along: {e:#}");
    }
}

/// On exit: quits the daemon if Verso started it and it says it is stopped. A
/// playing or paused one is someone's.
pub fn quit_idle(runtime: &Path) {
    let record = runtime.join(STARTED);
    let Some(daemon) = read(&record).map(|text| text.trim_end().to_owned()) else { return };
    if now(&daemon) != Process::Running(daemon.clone()) {
        if now(&daemon) != Process::Unknown {
            let _ = std::fs::remove_file(record);
        }
        return;
    }
    let port = Port::new(runtime);
    let before = port.status().ok().flatten().map(|s| s.token);
    if port.send(&[Command::Status]).is_err() {
        return;
    }
    let deadline = Instant::now() + QUIT_WAIT;
    while Instant::now() < deadline {
        match port.status() {
            Ok(Some(status)) if Some(status.token) != before => {
                if status.state == port::State::Stopped
                    && process(status.pid) == Process::Running(daemon)
                    && let Err(e) = port.send(&[Command::Quit])
                {
                    log::warn!("read-along: {e:#}");
                }
                return;
            }
            _ => {
                std::thread::sleep(Duration::from_millis(10));
                // Its answer may look like what was there, so ask again.
                let _ = port.send(&[Command::Status]);
            }
        }
    }
}
