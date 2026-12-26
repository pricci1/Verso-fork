//! The adapter against a stand-in daemon over a real FIFO and status file,
//! ported from KOReadalong's `kinamp_integration_spec.lua` and
//! `kindleaudio_spec.lua`. The stand-in follows `cli_player.cpp`: what it does
//! with a command, what it publishes and when it goes deaf are KinAMP's, not
//! what the adapter hopes for. `real_kinamp` runs a host build of the daemon.

mod daemon;

use super::*;
use daemon::Daemon as Fake;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A device with nothing installed or running under `dir`.
fn setup(dir: &Path, timeouts: Timeouts) -> Setup {
    std::fs::create_dir_all(dir.join("proc")).unwrap();
    Setup {
        runtime: dir.into(),
        audio_pipe: dir.join("audio_pipe"),
        dirs: vec![dir.join("kinamp")],
        root: dir.join("root"),
        proc: dir.join("proc"),
        launch: Box::new(|_, _| panic!("a daemon is running")),
        bluetooth: Box::new(|| None),
        timeouts,
    }
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// This process as the records name it.
fn this_process() -> String {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start = stat.rsplit_once(')').unwrap().1.split_ascii_whitespace().nth(19).unwrap();
    format!("{}:{start}", std::process::id())
}

struct Rig {
    fake: Fake,
    bluetooth: Arc<AtomicBool>,
    player: Kinamp,
    dir: tempfile::TempDir,
}

fn timeouts() -> Timeouts {
    Timeouts {
        start: Duration::from_millis(300),
        claim: Duration::from_secs(2),
        load: Duration::from_secs(1),
        release: Duration::from_secs(1),
        output_check: Duration::ZERO,
    }
}

impl Rig {
    fn new(speed: bool) -> Self {
        Self::with(speed, timeouts())
    }

    fn with(speed: bool, timeouts: Timeouts) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::start(dir.path(), speed);
        let bluetooth = Arc::new(AtomicBool::new(true));
        let on = bluetooth.clone();
        let bluetooth_on = Box::new(move || Some(on.load(Ordering::SeqCst)));
        let player = Kinamp::new(Setup { bluetooth: bluetooth_on, ..setup(dir.path(), timeouts) });
        Self { fake, bluetooth, player, dir }
    }

    /// A track of `seconds`, which the stand-in reads from the file.
    fn track(&self, name: &str, seconds: f64) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, seconds.to_string()).unwrap();
        path
    }

    fn until(&mut self, what: &str, done: impl Fn(&Status) -> bool) -> Status {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let status = self.player.status();
            if done(&status) {
                return status;
            }
            assert!(Instant::now() < deadline, "no {what}: {status:?}, sent {:?}", self.fake.log());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn at(&mut self, state: State, position: f64) -> Status {
        self.until(&format!("{state:?} at {position}"), |s| s.state == state && s.position == Some(position))
    }

    /// Long enough for anything sent to have been answered.
    fn settle(&mut self) -> Status {
        for _ in 0..40 {
            self.player.status();
            std::thread::sleep(Duration::from_millis(2));
        }
        self.player.status()
    }

    /// The commands since the last call, without `status` and the playlist's
    /// name.
    fn sent(&self) -> Vec<String> {
        self.fake.take_log().into_iter().map(|c| c.split_once(".m3u").map_or(c.clone(), |_| "load".into())).collect()
    }

    /// Waits for the daemon to get exactly these, and for what follows them.
    fn expect(&mut self, commands: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while self.fake.log().len() < commands.len() && Instant::now() < deadline {
            self.player.status();
            std::thread::sleep(Duration::from_millis(2));
        }
        self.settle();
        assert_eq!(self.sent(), commands);
    }

    /// Waits for another client's command to have taken.
    fn published(&self, state: Daemon) {
        let port = Port::new(self.dir.path());
        let deadline = Instant::now() + Duration::from_secs(5);
        while port.status().unwrap().unwrap().state != state {
            assert!(Instant::now() < deadline, "never {state:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn playlists(&self) -> usize {
        let names = std::fs::read_dir(self.dir.path()).unwrap().flatten().map(|e| e.file_name());
        names.filter(|n| n.to_string_lossy().ends_with(".m3u")).count()
    }
}

#[test]
fn stock_kinamp_loads_pauses_seeks_and_lets_go() {
    let mut rig = Rig::new(false);
    let track = rig.track("a.mp3", 100.0);
    rig.player.open(&track, 12.6, false, 1.5).unwrap();
    // Whole seconds, held at the target: never the clip before it.
    let status = rig.at(State::Playing, 12.6);
    assert_eq!(status.duration, Some(100.0));
    assert!(!rig.player.supports_speed());
    rig.expect(&["load", "strategy 0", "index 0", "seek 12"]);
    assert_eq!(rig.playlists(), 1);
    rig.fake.advance(3.4);
    rig.at(State::Playing, 15.0);

    rig.player.set_paused(true).unwrap();
    rig.at(State::Paused, 15.0);
    rig.fake.advance(60.0);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 15.0);
    rig.settle();
    // Not `play`, which would set the clock back by the pause.
    rig.expect(&["pause", "seek 15"]);

    rig.player.seek(40.5).unwrap();
    rig.at(State::Playing, 40.5);
    rig.expect(&["seek 40"]);
    rig.fake.advance(2.0);
    rig.at(State::Playing, 42.0);
    rig.player.seek(30.0).unwrap();
    rig.at(State::Playing, 30.0);
    rig.expect(&["seek 30"]);

    // A seek would start a paused stock player: it waits for the resume.
    rig.player.set_paused(true).unwrap();
    rig.at(State::Paused, 30.0);
    rig.player.seek(10.2).unwrap();
    assert_eq!(rig.settle().position, Some(10.2));
    rig.expect(&["pause"]);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 10.2);
    assert_eq!(rig.settle().position, Some(10.2));
    rig.expect(&["seek 10"]);

    // Past the end it would play from the start, also with the resume.
    rig.player.seek(100.0).unwrap();
    rig.settle();
    rig.expect(&["seek 99"]);
    rig.player.set_paused(true).unwrap();
    rig.until("a pause", |s| s.state == State::Paused);
    rig.player.seek(100.0).unwrap();
    rig.player.set_paused(false).unwrap();
    rig.until("a resume", |s| s.state == State::Playing);
    rig.expect(&["pause", "seek 99"]);

    rig.player.stop().unwrap();
    rig.until("release", |s| s.state == State::Idle);
    rig.expect(&["stop"]);
    assert_eq!(rig.playlists(), 0);
}

#[test]
fn the_speed_fork_resumes_with_play_only_where_it_changes_speed() {
    let mut rig = Rig::new(true);
    let track = rig.track("a.m4a", 100.0);
    rig.player.open(&track, 0.0, false, 1.5).unwrap();
    rig.at(State::Playing, 0.0);
    assert!(rig.player.supports_speed());
    rig.expect(&["load", "strategy 0", "speed 1.5", "index 0"]);
    rig.fake.advance(2.0);
    rig.at(State::Playing, 3.0);
    rig.player.set_paused(true).unwrap();
    rig.at(State::Paused, 3.0);
    rig.fake.advance(30.0);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 3.0);
    rig.player.set_speed(2.0).unwrap();
    rig.settle();
    rig.expect(&["pause", "play", "speed 2"]);

    // It stays paused through a seek.
    rig.player.set_paused(true).unwrap();
    rig.at(State::Paused, 3.0);
    rig.player.seek(20.2).unwrap();
    assert_eq!(rig.settle().state, State::Paused);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 20.2);
    rig.expect(&["pause", "seek 20", "play"]);
    rig.player.stop().unwrap();
    rig.until("release", |s| s.state == State::Idle);
    rig.expect(&["stop"]);

    // An MP3 can't change speed, and `play` alone would set its clock back.
    let other = rig.track("b.mp3", 100.0);
    rig.player.open(&other, 0.0, false, 1.0).unwrap();
    rig.at(State::Playing, 0.0);
    assert!(!rig.player.supports_speed());
    rig.fake.advance(5.0);
    rig.at(State::Playing, 5.0);
    rig.player.set_paused(true).unwrap();
    rig.at(State::Paused, 5.0);
    rig.fake.advance(30.0);
    rig.expect(&["load", "strategy 0", "speed 1", "index 0", "pause"]);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 5.0);
    // The seek back follows `play`: the clock mustn't move before it lands.
    rig.expect(&["play", "seek 5"]);
    rig.fake.advance(1.0);
    rig.at(State::Playing, 6.0);
}

#[test]
fn the_end_of_a_track_releases_it_for_the_next() {
    let mut rig = Rig::new(false);
    let (first, second) = (rig.track("a.mp3", 8.0), rig.track("b.mp3", 8.0));
    // A saved Repeat would play the track over and never end it.
    rig.fake.repeat();
    rig.player.open(&first, 6.0, false, 1.0).unwrap();
    rig.at(State::Playing, 6.0);
    rig.expect(&["load", "strategy 0", "index 0", "seek 6"]);
    rig.fake.advance(3.0);
    // Stopped, at an old position: the end.
    rig.until("the end", |s| s.state == State::Ended);
    // What `stop` and its `status` publish can look like what was there.
    rig.settle();
    rig.fake.drop_publications(2);
    rig.player.stop().unwrap();
    rig.until("release", |s| s.state == State::Idle);
    rig.expect(&["stop"]);
    assert_eq!(rig.playlists(), 0);
    rig.player.open(&second, 0.0, false, 1.0).unwrap();
    rig.at(State::Playing, 0.0);
    rig.expect(&["load", "strategy 0", "index 0"]);
    assert!(rig.player.close(), "a playing track is let go");
    rig.expect(&["stop"]);
    assert_eq!(rig.playlists(), 0);
}

#[test]
fn lost_bluetooth_pauses_and_start_carries_on() {
    let mut rig = Rig::new(false);
    let track = rig.track("a.mp3", 100.0);
    rig.player.open(&track, 20.0, false, 1.0).unwrap();
    rig.at(State::Playing, 20.0);
    rig.expect(&["load", "strategy 0", "index 0", "seek 20"]);
    rig.bluetooth.store(false, Ordering::SeqCst);
    let status = rig.until("an interruption", |s| s.state == State::Paused);
    assert_eq!(status.interrupted, Some(BLUETOOTH_OFF));
    // Not `pause`, a toggle that would start a track that had stopped already.
    rig.expect(&["stop"]);
    rig.player.set_paused(false).unwrap();
    let status = rig.settle();
    assert!(status.interrupted.is_some() && status.state == State::Paused);
    rig.expect(&[]);
    rig.bluetooth.store(true, Ordering::SeqCst);
    rig.player.set_paused(false).unwrap();
    let status = rig.at(State::Playing, 20.0);
    assert_eq!(status.interrupted, None);
    rig.expect(&["seek 20"]);

    // KinAMP may have stopped already without saying so: the place stays.
    let mut rig = Rig::with(false, Timeouts { output_check: Duration::from_millis(50), ..timeouts() });
    let track = rig.track("a.mp3", 100.0);
    rig.player.open(&track, 20.0, false, 1.0).unwrap();
    rig.at(State::Playing, 20.0);
    rig.expect(&["load", "strategy 0", "index 0", "seek 20"]);
    rig.fake.advance(30.0);
    rig.at(State::Playing, 50.0);
    rig.sent();
    rig.fake.lose_output();
    std::thread::sleep(Duration::from_millis(10));
    rig.bluetooth.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(60));
    let status = rig.settle();
    assert_eq!((status.state, status.position), (State::Paused, Some(50.0)));
    assert!(!rig.sent().contains(&"pause".to_owned()));
}

#[test]
fn output_lost_with_the_radio_on_pauses_and_keeps_the_place() {
    let mut rig = Rig::new(false);
    let track = rig.track("a.mp3", 100.0);
    rig.player.open(&track, 20.0, false, 1.0).unwrap();
    rig.player.narrated_until(99.0);
    rig.at(State::Playing, 20.0);
    rig.expect(&["load", "strategy 0", "index 0", "seek 20"]);
    rig.fake.advance(10.0);
    rig.at(State::Playing, 30.0);
    rig.sent();
    rig.fake.set_no_output(true);
    let status = rig.until("anything else", |s| s.state != State::Playing);
    assert_eq!((status.state, status.position, status.interrupted), (State::Paused, Some(30.0), Some(AUDIO_STOPPED)));
    assert_eq!(rig.settle().position, Some(30.0));
    rig.expect(&[]);

    // Play, from a little before, while there is still no output.
    rig.player.set_paused(false).unwrap();
    rig.until("an interruption again", |s| s.state == State::Paused);
    assert_eq!(rig.settle().position, Some(30.0));
    rig.expect(&["seek 25"]);

    // A later try that stops short of the spot lost the output again.
    rig.fake.set_no_output(false);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 25.0);
    rig.fake.advance(4.0);
    rig.at(State::Playing, 29.0);
    rig.fake.lose_output();
    let status = rig.until("anything else", |s| s.state != State::Playing);
    assert_eq!((status.state, status.position), (State::Paused, Some(30.0)));

    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 25.0);
    rig.fake.advance(20.0);
    rig.at(State::Playing, 45.0);

    // Past that spot it is forgotten: nothing jumps back to it later.
    rig.bluetooth.store(false, Ordering::SeqCst);
    rig.until("an interruption", |s| s.state == State::Paused);
    rig.bluetooth.store(true, Ordering::SeqCst);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 45.0);
}

#[test]
fn an_end_is_told_apart_however_wrong_the_reported_length_is() {
    // Longer than the track: the narration says where it ends.
    let mut rig = Rig::new(false);
    let track = rig.dir.path().join("long.mp3");
    write(&track, "100/90");
    rig.player.open(&track, 80.0, false, 1.0).unwrap();
    rig.player.narrated_until(90.0);
    rig.at(State::Playing, 80.0);
    rig.expect(&["load", "strategy 0", "index 0", "seek 80"]);
    rig.fake.advance(9.0);
    rig.at(State::Playing, 89.0);
    rig.fake.advance(2.0);
    rig.until("the end", |s| s.state == State::Ended);

    // Shorter: audio past it proves it wrong, so lost output isn't the end.
    let mut rig = Rig::new(false);
    let track = rig.dir.path().join("short.mp3");
    write(&track, "80/100");
    rig.player.open(&track, 70.0, false, 1.0).unwrap();
    rig.player.narrated_until(100.0);
    rig.at(State::Playing, 70.0);
    rig.expect(&["load", "strategy 0", "index 0", "seek 70"]);
    rig.fake.advance(15.0);
    rig.at(State::Playing, 85.0);
    rig.fake.lose_output();
    let status = rig.until("anything else", |s| s.state != State::Playing);
    assert_eq!((status.state, status.position, status.duration), (State::Paused, Some(85.0), Some(100.0)));
    rig.sent();
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 80.0);
    rig.expect(&["seek 80"]);
    rig.fake.advance(19.0);
    rig.at(State::Playing, 99.0);
    rig.fake.advance(2.0);
    rig.until("the end", |s| s.state == State::Ended);

    // With neither length right, Play doesn't stop at the same spot for ever:
    // playing up to it again is the end.
    let mut rig = Rig::new(false);
    let track = rig.dir.path().join("both.mp3");
    write(&track, "100/90");
    rig.player.open(&track, 80.0, false, 1.0).unwrap();
    rig.at(State::Playing, 80.0);
    rig.expect(&["load", "strategy 0", "index 0", "seek 80"]);
    rig.fake.advance(9.0);
    rig.at(State::Playing, 89.0);
    rig.fake.advance(2.0);
    rig.until("an interruption", |s| s.state == State::Paused);
    rig.player.set_paused(false).unwrap();
    rig.at(State::Playing, 84.0);
    rig.fake.advance(5.0);
    rig.at(State::Playing, 89.0);
    rig.fake.advance(2.0);
    rig.until("the end", |s| s.state == State::Ended);
}

#[test]
fn other_audio_or_no_bluetooth_is_refused_before_anything_is_sent() {
    let mut rig = Rig::new(false);
    let theirs = rig.track("theirs.mp3", 100.0);
    let playlist = rig.dir.path().join("theirs.m3u");
    std::fs::write(&playlist, format!("{}\n", theirs.display())).unwrap();
    rig.fake.client(&format!("load {}\nindex 0", playlist.display()));
    rig.published(Daemon::Playing);
    rig.sent();

    let track = rig.track("a.mp3", 100.0);
    assert!(rig.player.open(&track, 0.0, false, 1.0).unwrap_err().to_string().contains("other audio"));
    let status = rig.player.status();
    assert_eq!((status.state, status.recoverable), (State::Error, true));
    rig.player.stop().unwrap();
    assert_eq!(rig.settle().state, State::Idle);
    // It is left playing.
    rig.expect(&[]);

    rig.fake.client("stop");
    rig.published(Daemon::Stopped);
    rig.sent();
    rig.bluetooth.store(false, Ordering::SeqCst);
    assert!(rig.player.open(&track, 0.0, false, 1.0).unwrap_err().to_string().contains("Bluetooth"));
    assert!(rig.player.status().recoverable);
    rig.expect(&[]);
    assert_eq!(rig.playlists(), 1, "only theirs");
    rig.bluetooth.store(true, Ordering::SeqCst);
    rig.player.open(&track, 0.0, false, 1.0).unwrap();
    rig.at(State::Playing, 0.0);
}

#[test]
fn a_daemon_stuck_on_a_track_it_cant_decode_is_freed_and_releases_it() {
    let mut rig = Rig::new(false);
    let track = rig.track("opus.mp4", 80.0);
    // Resuming: the `seek` queued behind the start sticks it a second time.
    rig.player.open(&track, 12.0, false, 1.0).unwrap();
    let status = rig.until("the timeout", |s| s.state == State::Error);
    assert!(!status.recoverable);
    assert_eq!(status.error.as_deref(), Some(NO_AUDIO));
    // Freed at once: it holds nothing and hears others again.
    rig.expect(&["load", "strategy 0", "index 0", "seek 12", "stop"]);
    assert!(rig.player.close(), "the stop got through");
    assert_eq!(rig.playlists(), 0);
}

#[test]
fn a_daemon_that_goes_or_falls_silent_ends_narration_and_may_keep_the_file() {
    let mut rig = Rig::new(false);
    let track = rig.track("a.mp3", 100.0);
    rig.player.open(&track, 0.0, false, 1.0).unwrap();
    rig.at(State::Playing, 0.0);
    rig.fake.kill();
    let status = rig.until("the daemon's end", |s| s.state == State::Error);
    assert_eq!((status.error.as_deref(), status.recoverable), (Some(GONE), false));
    assert!(rig.player.close());

    // Silent while playing, then silent to a `stop`.
    for stop in [false, true] {
        let mut rig = Rig::new(false);
        let track = rig.track("a.mp3", 100.0);
        rig.player.open(&track, 0.0, false, 1.0).unwrap();
        rig.at(State::Playing, 0.0);
        rig.fake.ignore_commands();
        if stop {
            rig.player.stop().unwrap();
        }
        let started = Instant::now();
        let status = rig.until("giving up", |s| s.state == State::Error);
        assert_eq!((status.error.as_deref(), status.recoverable), (Some(SILENT), false), "stop: {stop}");
        assert!(started.elapsed() >= Duration::from_millis(900), "a slow answer is waited for");
        let started = Instant::now();
        assert!(!rig.player.close());
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(rig.playlists(), 1);
    }
}

#[test]
fn a_daemon_slow_to_answer_or_to_know_the_length_is_waited_for() {
    let mut rig = Rig::new(false);
    let track = rig.track("a.mp3", 100.0);
    rig.fake.set_length_hidden(true);
    rig.player.open(&track, 0.0, false, 1.0).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.settle().state, State::Loading);
    rig.fake.set_length_hidden(false);
    rig.at(State::Playing, 0.0);
    // A seek in a long MP3 has KinAMP read all of it first.
    rig.fake.slow_next_seek(Duration::from_millis(600));
    rig.player.seek(40.0).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.settle().state, State::Playing);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(rig.settle().state, State::Playing);
}

#[test]
fn a_daemon_another_client_takes_over_is_left_to_it() {
    // Noticed by the player's poll, by a command to it, and by Stop.
    for first in ["poll", "command", "stop"] {
        let mut rig = Rig::new(false);
        let track = rig.track("a.mp3", 100.0);
        rig.player.open(&track, 0.0, false, 1.0).unwrap();
        rig.at(State::Playing, 0.0);
        rig.settle();
        rig.sent();
        let theirs = rig.track("theirs.mp3", 100.0);
        let playlist = rig.dir.path().join("theirs.m3u");
        std::fs::write(&playlist, format!("{}\n", theirs.display())).unwrap();
        rig.fake.client(&format!("load {}\nindex 0", playlist.display()));
        while Port::new(rig.dir.path()).status().unwrap().unwrap().path != theirs.to_str().unwrap() {
            std::thread::sleep(Duration::from_millis(2));
        }
        match first {
            "command" => {
                rig.player.set_paused(true).unwrap();
                rig.player.seek(5.0).unwrap();
                rig.player.set_speed(2.0).unwrap();
            }
            "stop" => rig.player.stop().unwrap(),
            _ => {}
        }
        if first == "stop" {
            rig.until("release", |s| s.state == State::Idle);
        } else {
            let status = rig.until("the takeover", |s| s.state == State::Error);
            assert_eq!(status.error.as_deref(), Some(TAKEN), "{first}");
        }
        assert!(rig.player.close(), "their audio doesn't hold the file");
        rig.settle();
        rig.expect(&["load", "index 0"]);
        rig.published(Daemon::Playing);
        assert_eq!(rig.playlists(), 1, "only theirs");
    }
}

#[test]
fn an_absent_daemon_is_started_recorded_and_quit_on_exit_only_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let started = Arc::new(std::sync::Mutex::new(Vec::new()));
    let daemons = started.clone();
    let proc = root.join(format!("proc/{}/comm", std::process::id()));
    let launch = move |install: &Install, runtime: &Path| {
        // Listed as running once launched; the stand-in is this process.
        write(&proc, "KinAMP-minimal\n");
        daemons.lock().unwrap().push((install.binary.clone(), Fake::start(runtime, false)));
        Ok(())
    };
    let mut player = Kinamp::new(Setup { launch: Box::new(launch), ..setup(root, timeouts()) });
    let track = root.join("a.mp3");
    write(&track, "100");
    let refused = player.open(&track, 0.0, false, 1.0).unwrap_err().to_string();
    assert_eq!(refused, NOT_INSTALLED);
    assert!(player.status().recoverable);
    // Asking about speed starts nothing.
    assert!(!player.supports_speed());
    assert!(started.lock().unwrap().is_empty() && !root.join("kinamp_cmd").exists());

    // No hard-float loader under `root`: the old devices' binary.
    write(&root.join("kinamp/KinAMP-minimal-pw2"), "a build with capabilities=speed-v1 in it");
    assert!(Kinamp::new(setup(root, timeouts())).supports_speed(), "the binary says so");
    player.stop().unwrap();
    player.open(&track, 0.0, false, 1.0).unwrap();
    assert_eq!(std::fs::read_to_string(root.join("verso-kinamp-started")).unwrap(), format!("{}\n", this_process()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while player.status().state != State::Playing {
        assert!(Instant::now() < deadline, "{:?}", player.status());
        std::thread::sleep(Duration::from_millis(2));
    }
    let binary = started.lock().unwrap()[0].0.clone();
    assert_eq!(binary, root.join("kinamp/KinAMP-minimal-pw2"));
    let record = |name: &str| std::fs::read_to_string(root.join(name));
    let owner = record("verso-kinamp-owner").unwrap();
    let owner: Vec<&str> = owner.lines().collect();
    assert_eq!(owner[..3], [this_process(), this_process(), track.display().to_string()]);

    let quits = || started.lock().unwrap()[0].1.log().iter().filter(|c| *c == "quit").count();
    quit_idle(root);
    assert_eq!(quits(), 0, "a playing daemon is left alone");
    assert!(player.close());
    assert!(record("verso-kinamp-owner").is_err(), "released");
    std::thread::sleep(Duration::from_millis(50));
    started.lock().unwrap()[0].1.drop_publications(1);
    quit_idle(root);
    let deadline = Instant::now() + Duration::from_secs(5);
    while root.join("kinamp_cmd").exists() {
        assert!(Instant::now() < deadline, "the daemon didn't go");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(quits(), 1);
    assert_eq!(started.lock().unwrap().len(), 1);
}

#[test]
fn a_daemon_that_doesnt_come_up_is_reported_and_one_that_exists_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(&root.join("kinamp/KinAMP-minimal-pw2"), "");
    let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = launches.clone();
    let launch = move |_: &Install, _: &Path| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    let mut player = Kinamp::new(Setup { launch: Box::new(launch), ..setup(root, timeouts()) });
    let track = root.join("a.mp3");
    write(&track, "100");
    let mut fail = || {
        player.open(&track, 0.0, false, 1.0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = player.status();
            if status.state == State::Error {
                assert_eq!((status.error.as_deref(), status.recoverable), (Some(NOT_READY), true));
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        player.stop().unwrap();
        launches.load(Ordering::SeqCst)
    };
    assert_eq!(fail(), 1);
    // A process without a FIFO may still be starting, or have lost it.
    write(&root.join("proc/77/comm"), "KinAMP-minimal\n");
    assert_eq!(fail(), 1);
}

#[test]
fn only_a_dead_versos_own_track_in_the_same_daemon_is_taken_back() {
    let mut rig = Rig::new(false);
    let left = rig.track("left.mp3", 100.0);
    let playlist = rig.dir.path().join("verso-1-0.m3u");
    write(&playlist, &format!("{}\n", left.display()));
    let records = rig.dir.path().join("verso-kinamp-owner");
    let record = |verso: &str, daemon: &str, audio: &Path| {
        write(&records, &format!("{verso}\n{daemon}\n{}\n{}\n", audio.display(), playlist.display()));
    };
    rig.fake.client(&format!("load {}\nindex 0", playlist.display()));
    rig.published(Daemon::Playing);
    rig.sent();
    let track = rig.track("a.mp3", 100.0);
    // No process has this PID, so whoever wrote it is gone.
    let dead = "4294967000:1";
    let me = this_process();
    for (verso, daemon, audio) in [(me.as_str(), me.as_str(), &left), (dead, "1:0", &left), (dead, &me, &track)] {
        record(verso, daemon, audio);
        let refused = rig.player.open(&track, 0.0, false, 1.0).unwrap_err().to_string();
        assert_eq!(refused, BUSY, "{verso} {daemon} {}", audio.display());
        rig.player.stop().unwrap();
    }
    rig.expect(&[]);

    record(dead, &me, &left);
    rig.player.open(&track, 0.0, false, 1.0).unwrap();
    rig.at(State::Playing, 0.0);
    rig.expect(&["stop", "load", "strategy 0", "index 0"]);
    assert!(!playlist.exists());
    assert!(std::fs::read_to_string(&records).unwrap().contains("a.mp3"));
}

#[test]
fn the_binary_follows_the_devices_libraries() {
    let dir = tempfile::tempdir().unwrap();
    let (root, kinamp) = (dir.path().join("root"), dir.path().join("kinamp"));
    for name in ["KinAMP-minimal", "KinAMP-minimal-gst", "KinAMP-minimal-pw2"] {
        write(&kinamp.join(name), "");
    }
    let dirs = [dir.path().join("absent"), kinamp.clone()];
    let chosen = || {
        let install = Install::find(&dirs, &root).unwrap();
        let name = |p: &Path| p.strip_prefix(&kinamp).unwrap().to_str().unwrap().to_owned();
        (name(&install.binary), name(&install.libraries))
    };
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(chosen(), pair("KinAMP-minimal-pw2", "libs_pw2"));
    write(&root.join("lib/ld-linux-armhf.so.3"), "");
    assert_eq!(chosen(), pair("KinAMP-minimal", "libs_hf"));
    write(&root.join("usr/lib/libgstreamer-1.0.so.0"), "");
    assert_eq!(chosen(), pair("KinAMP-minimal-gst", "libs_hf"));
    write(&root.join("usr/lib/libgstreamer-0.10.so.0"), "");
    assert_eq!(chosen(), pair("KinAMP-minimal", "libs_hf"));
    assert!(!Install::find(&dirs, &root).unwrap().speed());
}

/// The same against KinAMP itself, built for this machine with a silent sink:
/// `VERSO_KINAMP=<KinAMP-minimal> cargo test -p verso real_kinamp -- --ignored`
/// (build with `-DGST10=ON -DKINAMP_MINIMAL_ONLY=ON -DKINAMP_KOBO=ON
/// -DKINAMP_AUDIO_SINK="identity datarate=176400 ! fakesink sync=true"`).
#[test]
#[ignore = "needs a host build of KinAMP and ffmpeg"]
fn real_kinamp() {
    use std::process::Command as Process;
    let binary = std::env::var_os("VERSO_KINAMP").expect("VERSO_KINAMP names a host KinAMP-minimal");
    let dir = tempfile::tempdir().unwrap();
    let track = dir.path().join("tone.m4a");
    let made = Process::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi", "-i", "sine=f=440:d=20", "-c:a", "aac"])
        .arg(&track)
        .status()
        .unwrap();
    assert!(made.success());
    // The adapter starts it, as the binary for a device without hard float.
    let kinamp = dir.path().join("kinamp");
    std::fs::create_dir_all(&kinamp).unwrap();
    std::os::unix::fs::symlink(binary, kinamp.join("KinAMP-minimal-pw2")).unwrap();
    // A saved Repeat, which the daemon reads where it runs.
    write(&kinamp.join(".kinamp.conf"), "playback_strategy=1\n");
    let mut player = Kinamp::new(Setup {
        audio_pipe: PathBuf::from("/tmp/kinamp_audio_pipe"),
        launch: Box::new(Install::launch),
        proc: PathBuf::from("/proc"),
        ..setup(dir.path(), Setup::device().timeouts)
    });
    let started = Instant::now();
    let until = |player: &mut Kinamp, what: &str, done: &dyn Fn(&Status) -> bool| loop {
        let status = player.status();
        assert!(status.state != State::Error, "{what}: {status:?}");
        if done(&status) {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "no {what}: {status:?}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let position = |s: &Status| s.position.unwrap_or(0.0);

    player.open(&track, 4.5, false, 1.5).unwrap();
    let speed = player.supports_speed();
    until(&mut player, "audio", &|s| s.state == State::Playing && position(s) >= 6.0);
    player.set_paused(true).unwrap();
    let paused = position(&until(&mut player, "a pause", &|s| s.state == State::Paused));
    std::thread::sleep(Duration::from_secs(3));
    player.set_paused(false).unwrap();
    until(&mut player, "a resume", &|s| s.state == State::Playing);
    std::thread::sleep(Duration::from_secs(2));
    let resumed = position(&player.status());
    assert!(resumed >= paused && resumed <= paused + 4.5, "paused at {paused}, then {resumed}");
    player.seek(2.0).unwrap();
    let back = until(&mut player, "a seek back", &|s| position(s) < resumed);
    assert!(position(&back) >= 2.0);
    player.seek(17.0).unwrap();
    until(&mut player, "the end", &|s| s.state == State::Ended);
    player.stop().unwrap();
    until(&mut player, "release", &|s| s.state == State::Idle);
    quit_idle(dir.path());
    let gone = Instant::now();
    while dir.path().join("kinamp_cmd").exists() {
        assert!(gone.elapsed() < Duration::from_secs(5), "the daemon didn't quit");
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("speed {speed}: paused at {paused}, resumed to {resumed}");
}
