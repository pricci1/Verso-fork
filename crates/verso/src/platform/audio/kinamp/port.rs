//! KinAMP's control channel: commands written to its FIFO `kinamp_cmd`, and
//! the status file `kinamp_status` it replaces on every change, both in its
//! runtime folder. After KinAMP's `cli_player.cpp` (3.0.0 and the `speed-v1`
//! fork) and KOReadalong's `kinampport.lua`.

use anyhow::{Context, Result, bail, ensure};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Linux's `PIPE_BUF`: one write no longer than this arrives whole.
const MAX_COMMANDS: usize = 4096;
const MAX_STATUS: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command<'a> {
    /// Stages an M3U playlist without starting it.
    Load(&'a Path),
    /// Neither Repeat nor Shuffle, whatever `.kinamp.conf` saved.
    PlayThrough,
    /// Plays the playlist's first entry.
    Play0,
    Play,
    /// A toggle: resumes what is paused, and starts what is stopped.
    Pause,
    Stop,
    /// Restarts the track at this second, also when it is stopped. Paused, only
    /// the `speed-v1` fork stays paused.
    Seek(u64),
    Speed(f64),
    Status,
    Quit,
}

/// The bytes of one batch, a line per command.
fn encode(commands: &[Command]) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    for command in commands {
        let line = match command {
            Command::Load(path) => {
                let path = path.to_str().context("the playlist path isn't UTF-8")?;
                ensure!(!path.contains(['\0', '\r', '\n']), "the playlist path has a control character");
                format!("load {path}")
            }
            Command::PlayThrough => "strategy 0".into(),
            Command::Play0 => "index 0".into(),
            Command::Play => "play".into(),
            Command::Pause => "pause".into(),
            Command::Stop => "stop".into(),
            Command::Seek(seconds) => format!("seek {seconds}"),
            Command::Speed(speed) => format!("speed {speed}"),
            Command::Status => "status".into(),
            Command::Quit => "quit".into(),
        };
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');
    }
    ensure!(!payload.is_empty() && payload.len() <= MAX_COMMANDS, "the commands don't fit one FIFO write");
    Ok(payload)
}

/// The whole batch in one write, or an error: a part of it would be a
/// different command.
fn write_once(to: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match to.write(payload) {
            Ok(n) if n == payload.len() => return Ok(()),
            Ok(_) => return Err(io::Error::other("short write to KinAMP's FIFO")),
            Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) && tries < 3 => {
                tries += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Playing,
    Paused,
    Stopped,
}

/// Which publication a status is: KinAMP renames a new file into place. Two
/// within a clock tick can look alike, as a freed inode may be used again (seen
/// on ext4), so whoever waits for a new one asks again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token(u64, i64, i64, u64);

#[derive(Clone, Debug)]
pub struct Status {
    pub token: Token,
    pub pid: u32,
    pub state: State,
    /// The playlist's current entry; empty between `load` and `index`.
    pub path: String,
    pub index: i64,
    pub count: i64,
    pub mode: String,
    /// Seconds of the track's own time: whole ones from stock KinAMP, which
    /// after the end or a stop can be any earlier time.
    pub position: f64,
    pub duration: f64,
    /// The daemon takes `speed`.
    pub speed_capable: bool,
    /// The track it opened last can change speed.
    pub speed_supported: bool,
}

fn parse(text: &str, token: Token) -> Result<Status> {
    let mut fields = std::collections::HashMap::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once('=').context("a status line without a value")?;
        ensure!(fields.insert(key, value).is_none(), "KinAMP's status repeats {key}");
    }
    let text = |key: &str| fields.get(key).copied().unwrap_or_default();
    // The speed fork can report a position before zero after a resume.
    let number = |key: &str| -> Result<i64> {
        fields
            .get(key)
            .map_or(Ok(0), |value| value.parse().with_context(|| format!("KinAMP's status has {key}={value}")))
    };
    let state = match text("state") {
        "playing" => State::Playing,
        "paused" => State::Paused,
        "stopped" => State::Stopped,
        other => bail!("KinAMP's status has state={other}"),
    };
    let speed_capable = text("capabilities").split(',').any(|c| c == "speed-v1");
    let position = if speed_capable && fields.contains_key("pos_ms") {
        number("pos_ms")? as f64 / 1000.0
    } else {
        number("pos")? as f64
    };
    Ok(Status {
        token,
        pid: u32::try_from(number("pid")?).unwrap_or(0),
        state,
        path: fields.get("path").copied().unwrap_or_default().into(),
        index: number("index")?,
        count: number("count")?,
        mode: fields.get("mode").copied().unwrap_or_default().into(),
        position: position.max(0.0),
        duration: number("dur")?.max(0) as f64,
        speed_capable,
        speed_supported: speed_capable && text("speed_supported") == "1",
    })
}

pub struct Port {
    fifo: PathBuf,
    status: PathBuf,
}

/// Opens a FIFO for writing without waiting: it fails when nothing reads it.
pub fn open_writer(fifo: &Path) -> io::Result<File> {
    let file = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(fifo)?;
    if !file.metadata()?.file_type().is_fifo() {
        return Err(io::Error::other("not a FIFO"));
    }
    Ok(file)
}

impl Port {
    pub fn new(runtime: &Path) -> Self {
        Self { fifo: runtime.join("kinamp_cmd"), status: runtime.join("kinamp_status") }
    }

    /// A daemon is reading commands. Writes nothing.
    pub fn running(&self) -> bool {
        open_writer(&self.fifo).is_ok()
    }

    /// Sends one batch. Never waits.
    pub fn send(&self, commands: &[Command]) -> Result<()> {
        let payload = encode(commands)?;
        let mut fifo = open_writer(&self.fifo).context("KinAMP isn't running")?;
        // Rust ignores SIGPIPE, so a daemon that just went is an error here.
        write_once(&mut fifo, &payload).context("couldn't send to KinAMP")
    }

    /// The last publication; None before the first.
    pub fn status(&self) -> Result<Option<Status>> {
        let token = |m: &std::fs::Metadata| Token(m.ino(), m.mtime(), m.mtime_nsec(), m.len());
        for _ in 0..3 {
            let mut file = match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&self.status) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).context("couldn't read KinAMP's status"),
            };
            let before = file.metadata()?;
            ensure!(before.is_file() && before.len() <= MAX_STATUS, "KinAMP's status isn't a small file");
            let mut bytes = Vec::new();
            (&mut file).take(MAX_STATUS).read_to_end(&mut bytes)?;
            // Written aside and renamed, so an unchanged name is a whole file.
            if std::fs::metadata(&self.status).is_ok_and(|after| token(&after) == token(&before)) {
                return parse(&String::from_utf8_lossy(&bytes), token(&before)).map(Some);
            }
        }
        // Replaced faster than it could be read; the next poll gets one.
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn a_batch_is_one_whole_write_with_no_nul() {
        let payload =
            encode(&[Command::Load(Path::new("/tmp/a b.m3u")), Command::Speed(1.3), Command::Play0, Command::Seek(7)])
                .unwrap();
        assert_eq!(payload, b"load /tmp/a b.m3u\nspeed 1.3\nindex 0\nseek 7\n");
        assert_eq!(encode(&[Command::Status]).unwrap(), b"status\n");
        assert!(encode(&[Command::Load(Path::new("/tmp/a\nstop"))]).is_err());
        assert!(encode(&vec![Command::Status; 586]).is_err(), "longer than a pipe writes whole");

        struct Script(VecDeque<io::Result<usize>>, usize);
        impl Write for Script {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.1 += 1;
                self.0.pop_front().unwrap()
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let run = |results: Vec<io::Result<usize>>| {
            let mut to = Script(results.into(), 0);
            (write_once(&mut to, &payload).is_ok(), to.1)
        };
        let fails = |kind: io::ErrorKind| Err(kind.into());
        let n = payload.len();
        assert_eq!(run(vec![fails(io::ErrorKind::Interrupted), fails(io::ErrorKind::WouldBlock), Ok(n)]), (true, 3));
        assert_eq!(run((0..4).map(|_| fails(io::ErrorKind::WouldBlock)).collect()), (false, 4));
        // Never the rest of a short write, and no retry once the daemon went.
        assert_eq!(run(vec![Ok(n - 1)]), (false, 1));
        assert_eq!(run(vec![fails(io::ErrorKind::BrokenPipe)]), (false, 1));
    }

    #[test]
    fn a_status_reads_stock_and_speed_publications() {
        let token = Token(1, 2, 3, 4);
        let stock = "pid=12\nstate=stopped\nmode=music\nindex=-1\ncount=1\npath=\ntitle=a=b\npos=0\ndur=0\n";
        let status = parse(stock, token).unwrap();
        assert_eq!((status.pid, status.state, status.index, status.path.as_str()), (12, State::Stopped, -1, ""));
        assert!(!status.speed_capable);

        let speed = "state=playing\npath=/a.m4a\npos=2\ndur=8\ncapabilities=speed-v1\nspeed_supported=1\npos_ms=2661\n";
        let status = parse(speed, token).unwrap();
        assert_eq!((status.position, status.duration), (2.661, 8.0));
        assert!(status.speed_capable && status.speed_supported);
        assert_eq!(parse("state=paused\ncapabilities=speed-v1\npos_ms=-104\n", token).unwrap().position, 0.0);

        for bad in ["", "state=playing\nstate=paused\n", "state=rewinding\n", "state=playing\npos=x\n", "nonsense"] {
            assert!(parse(bad, token).is_err(), "{bad:?}");
        }
    }
}
