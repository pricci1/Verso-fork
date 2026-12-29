//! The decoder process over a fixture, with a stand-in helper
//! (`fixtures/helper.sh`): 24 kHz stereo, so 96,000 bytes a second.

use std::io::{BufRead, BufReader, PipeWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;
use verso_audio::Stream;
use verso_audio::protocol::{Command, Phase, Report, Start};
use verso_audio::serve::{Limits, serve};

const SECOND: usize = 96_000;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

struct Run {
    dir: tempfile::TempDir,
    commands: Option<PipeWriter>,
    reports: mpsc::Receiver<Report>,
    serving: Option<JoinHandle<()>>,
    seq: u64,
}

fn limits() -> Limits {
    let long = Duration::from_secs(20);
    Limits { start: long, stall: long, drain: long }
}

fn run(helper: &str, file: &str, position: f64, speed: f64, paused: bool, limits: Limits) -> Run {
    let dir = tempfile::tempdir().unwrap();
    // A link, not a copy: running a file just written can find it busy.
    let program = dir.path().join(helper);
    std::os::unix::fs::symlink(fixture("helper.sh"), &program).unwrap();
    let start = Start { helper: program, file: fixture(file), position, speed, paused };
    let (input, commands) = std::io::pipe().unwrap();
    let (output, out) = std::io::pipe().unwrap();
    let serving = std::thread::spawn(move || serve(&start, input, out, limits).unwrap());
    let (send, reports) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let report = Report::parse(&line.unwrap()).expect("a report");
            if send.send(report).is_err() {
                break;
            }
        }
    });
    Run { dir, commands: Some(commands), reports, serving: Some(serving), seq: 0 }
}

impl Run {
    fn send(&mut self, command: Command) {
        self.seq += 1;
        self.commands.as_mut().unwrap().write_all(command.line(self.seq).as_bytes()).unwrap();
    }

    fn next(&mut self) -> Report {
        self.reports.recv_timeout(Duration::from_secs(10)).expect("a report")
    }

    /// The next report in `phase` of the last command sent.
    fn until(&mut self, phase: Phase) -> Report {
        loop {
            let report = self.next();
            if (report.seq, report.phase) == (self.seq, phase) {
                return report;
            }
        }
    }

    /// What the `n`th helper has been given, once it is `bytes` long.
    fn heard(&self, n: u32, bytes: usize) -> Vec<u8> {
        let path = self.dir.path().join(format!("heard-{n}"));
        for _ in 0..1000 {
            if let Ok(found) = std::fs::read(&path)
                && found.len() >= bytes
            {
                return found;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("helper {n} didn't get {bytes} bytes");
    }

    /// Whether the `n`th helper is still there.
    fn running(&self, n: u32) -> bool {
        let run = std::fs::read_to_string(self.dir.path().join(format!("run-{n}"))).unwrap();
        let pid = run.split(' ').next().unwrap();
        Path::new("/proc").join(pid).exists()
    }

    /// Closes its input and waits for it to leave.
    fn leave(&mut self) {
        self.commands = None;
        self.serving.take().unwrap().join().unwrap();
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.commands = None;
    }
}

/// The track from `position` at `speed`, as bytes.
fn stream(position: f64, speed: f64) -> Vec<u8> {
    let mut stream = Stream::open(&fixture("aac.m4a")).unwrap();
    stream.seek(position).unwrap();
    stream.set_speed(speed);
    let (mut all, mut pcm) = (Vec::new(), Vec::new());
    while stream.read(&mut pcm).unwrap() {
        all.extend(pcm.iter().flat_map(|sample| sample.to_le_bytes()));
    }
    all
}

#[test]
fn the_helper_gets_the_track_between_silences_and_then_it_has_ended() {
    let mut run = run("keeps", "aac.m4a", 1.0, 1.5, false, limits());
    let ended = run.until(Phase::Ended);
    assert_eq!((ended.position, ended.duration), (3.0, 3.0));
    let (lead, audio, tail) = (SECOND / 4, stream(1.0, 1.5), SECOND * 3 / 2);
    let heard = run.heard(1, lead + audio.len() + tail);
    assert_eq!(heard.len(), lead + audio.len() + tail);
    assert!(heard[..lead].iter().chain(&heard[lead + audio.len()..]).all(|&b| b == 0));
    assert!(heard[lead..lead + audio.len()] == audio, "not the track");
    let told = std::fs::read_to_string(run.dir.path().join("run-1")).unwrap();
    assert!(told.ends_with(" 24000 2\n"), "{told:?}");
}

#[test]
fn pause_ends_the_output_and_play_starts_a_little_before_it() {
    let mut run = run("holds", "aac.m4a", 0.0, 1.0, false, limits());
    assert_eq!(run.until(Phase::Playing).position, 0.0);
    std::thread::sleep(Duration::from_millis(1500));
    run.send(Command::Pause);
    let at = run.until(Phase::Paused).position;
    // The time since it began, less the silence ahead and the sink's delay.
    assert!((0.7..1.3).contains(&at), "{at}");
    assert!(!run.running(1), "the helper was left");
    std::thread::sleep(Duration::from_millis(100));
    run.send(Command::Play);
    let back = run.until(Phase::Playing).position;
    assert!((back - (at - 0.5)).abs() < 0.002, "{back} after {at}");
}

#[test]
fn pausing_before_anything_is_heard_does_not_move_the_place() {
    let mut run = run("mute", "aac.m4a", 2.0, 1.0, false, limits());
    for _ in 0..3 {
        run.send(Command::Pause);
        assert_eq!(run.until(Phase::Paused).position, 2.0);
        run.send(Command::Play);
    }
}

#[test]
fn a_helper_that_never_finishes_has_not_reached_the_end() {
    let limits = Limits { drain: Duration::from_millis(500), ..limits() };
    let report = run("lingers", "aac.m4a", 2.0, 1.0, false, limits).until(Phase::Stalled);
    assert!(report.detail.contains("didn't finish"), "{report:?}");
}

#[test]
fn a_seek_starts_the_output_at_the_new_place() {
    let mut run = run("holds", "aac.m4a", 0.0, 1.0, false, limits());
    run.until(Phase::Playing);
    run.send(Command::Seek(2.0));
    assert_eq!(run.until(Phase::Playing).position, 2.0);
    let (lead, audio) = (SECOND / 4, stream(2.0, 1.0));
    assert!(run.heard(2, lead + audio.len())[lead..lead + audio.len()] == audio, "not from there");

    // Paused, it only moves.
    run.send(Command::Pause);
    run.until(Phase::Paused);
    run.send(Command::Seek(1.0));
    assert_eq!(run.until(Phase::Paused).position, 1.0);
    assert!(!run.dir.path().join("run-3").exists(), "started while paused");
}

#[test]
fn a_helper_that_stops_taking_audio_holds_the_place_and_is_given_up() {
    let limits = Limits { stall: Duration::from_millis(1500), ..limits() };
    let mut run = run("sips", "aac.m4a", 0.0, 1.0, false, limits);
    let stalled = run.until(Phase::Stalled);
    // The clock would have it past 1 s; only 0.3 s can have been heard.
    assert!((0.15..0.4).contains(&stalled.position), "{}", stalled.position);
    assert!(!run.running(1), "the helper was left");
    run.send(Command::Play);
    run.until(Phase::Playing);
}

#[test]
fn an_output_that_fails_is_told() {
    // Before it played, there is no output; after, the output was lost.
    for (helper, phase) in [("dies", Phase::NoOutput), ("breaks", Phase::Stalled)] {
        let report = run(helper, "aac.m4a", 1.0, 1.0, false, limits()).until(phase);
        assert!(report.detail.contains("ended early") && report.position == 1.0, "{report:?}");
    }

    let limits = Limits { start: Duration::from_millis(300), ..limits() };
    let report = run("mute", "aac.m4a", 0.0, 1.0, false, limits).until(Phase::NoOutput);
    assert!(report.detail.contains("didn't start"), "{report:?}");

    // The program is gone by the time it is wanted.
    let mut missing = run("keeps", "aac.m4a", 0.0, 1.0, true, limits);
    missing.until(Phase::Paused);
    std::fs::remove_file(missing.dir.path().join("keeps")).unwrap();
    missing.send(Command::Play);
    missing.until(Phase::NoOutput);
}

#[test]
fn a_bad_file_is_told_and_closing_the_input_ends_everything() {
    let mut bad = run("keeps", "helper.sh", 0.0, 1.0, false, limits());
    let report = loop {
        let report = bad.next();
        if report.phase != Phase::Loading {
            break report;
        }
    };
    assert_eq!(report.phase, Phase::BadFile, "{report:?}");
    bad.leave();

    let mut playing = run("holds", "aac.m4a", 0.0, 1.0, false, limits());
    playing.until(Phase::Playing);
    playing.leave();
    assert!(!playing.running(1), "the helper was left");
}
