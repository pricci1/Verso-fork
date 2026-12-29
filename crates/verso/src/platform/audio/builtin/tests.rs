//! The adapter against a stand-in for the decoder process: the test reads the
//! commands and writes the reports.

use super::*;
use std::io::{BufRead, BufReader, PipeReader, PipeWriter};
use std::process::Command as Program;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// The process's ends.
struct Process {
    commands: BufReader<PipeReader>,
    reports: PipeWriter,
}

impl Process {
    fn command(&mut self) -> String {
        // One never sent fails the test rather than hanging it.
        if self.commands.buffer().is_empty() {
            let fd = self.commands.get_ref().as_raw_fd();
            let mut wait = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: an array of one entry.
            assert_eq!(unsafe { libc::poll(&mut wait, 1, 5000) }, 1, "no command was sent");
        }
        let mut line = String::new();
        self.commands.read_line(&mut line).unwrap();
        line.trim_end().to_string()
    }

    fn say(&mut self, seq: u64, phase: Phase, position: f64) {
        let report = Report { seq, phase, position, duration: 60.0, detail: String::new() };
        self.reports.write_all(report.line().as_bytes()).unwrap();
    }
}

struct Device {
    radio: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    /// `btfd`'s mode; above 3, unreadable.
    mode: Arc<AtomicU32>,
    settings: Arc<AtomicBool>,
    /// The claims added (true) and given up.
    claims: Arc<Mutex<Vec<bool>>>,
    /// Holds the claim's note.
    dir: tempfile::TempDir,
    /// The other ends of the process last started.
    process: Arc<Mutex<Option<Process>>>,
}

impl Device {
    fn process(&self) -> Process {
        self.process.lock().unwrap().take().expect("a process was started")
    }
}

/// A player that looks at the device on every `status`, and whose process is
/// the test; `child` stands for the process to be ended.
fn player(silent: Duration, child: impl Fn() -> Option<Child> + Send + 'static) -> (Builtin, Device) {
    let device = Device {
        radio: Arc::new(AtomicBool::new(true)),
        connected: Arc::new(AtomicBool::new(true)),
        mode: Arc::new(AtomicU32::new(TIMED)),
        settings: Arc::new(AtomicBool::new(true)),
        claims: Arc::default(),
        dir: tempfile::tempdir().unwrap(),
        process: Arc::default(),
    };
    let (mode, settings, claims) = (device.mode.clone(), device.settings.clone(), device.claims.clone());
    let (radio, connected, started) = (device.radio.clone(), device.connected.clone(), device.process.clone());
    let setup = Setup {
        helper: "audioout".into(),
        launch: Box::new(move |_| {
            let (input, commands) = std::io::pipe()?;
            let (reports, output) = std::io::pipe()?;
            *started.lock().unwrap() = Some(Process { commands: BufReader::new(input), reports: output });
            Ok(Link { commands: Box::new(commands), reports: Box::new(reports), child: child() })
        }),
        bluetooth: Box::new(move || Some(radio.load(Ordering::SeqCst))),
        connected: Box::new(move || Some(connected.load(Ordering::SeqCst))),
        focus: Box::new(|| {}),
        mode: Box::new(move || Some(mode.load(Ordering::SeqCst)).filter(|&mode| mode <= BOTH)),
        settings_claim: Box::new(move || settings.load(Ordering::SeqCst)),
        claim: Box::new(move |add| {
            claims.lock().unwrap().push(add);
            true
        }),
        claim_marker: device.dir.path().join("claim"),
        output_check: Duration::ZERO,
        silent,
    };
    (Builtin::new(setup), device)
}

const LONG: Duration = Duration::from_secs(60);

/// Open at 1 s and reported playing there.
fn playing() -> (Builtin, Device, Process) {
    let (mut player, device) = player(LONG, || None);
    player.open(Path::new("book.m4a"), 1.0, false, 1.0).unwrap();
    let mut process = device.process();
    process.say(0, Phase::Playing, 1.0);
    assert_eq!(player.status().state, State::Playing);
    (player, device, process)
}

fn place(status: &Status) -> (State, Option<f64>) {
    (status.state, status.position)
}

#[test]
fn a_report_from_before_a_command_does_not_undo_it() {
    let (mut player, device) = player(LONG, || None);
    player.open(Path::new("book.m4a"), 1.0, false, 1.0).unwrap();
    let mut process = device.process();
    assert_eq!(place(&player.status()), (State::Loading, Some(1.0)));
    assert_eq!(player.status().duration, None);
    process.say(0, Phase::Playing, 1.2);
    assert_eq!(place(&player.status()), (State::Playing, Some(1.2)));

    player.seek(10.0).unwrap();
    assert_eq!((process.command(), process.command()), ("1 seek 10".into(), "2 play".into()));
    process.say(0, Phase::Playing, 1.3);
    assert_eq!(place(&player.status()), (State::Loading, Some(10.0)));
    process.say(2, Phase::Playing, 10.1);
    assert_eq!(place(&player.status()), (State::Playing, Some(10.1)));

    player.set_paused(true).unwrap();
    assert_eq!(process.command(), "3 pause");
    process.say(2, Phase::Playing, 10.2);
    assert_eq!(player.status().state, State::Paused);
    // Paused, a seek only moves.
    player.seek(20.0).unwrap();
    assert_eq!(process.command(), "4 seek 20");
    player.set_speed(1.5).unwrap();
    assert_eq!(process.command(), "5 speed 1.5");
    process.say(5, Phase::Ended, 60.0);
    assert_eq!(player.status().state, State::Ended);
}

#[test]
fn headphones_that_leave_pause_it_and_play_goes_back_over_what_was_lost() {
    for (radio, notice) in [(false, BLUETOOTH_OFF), (true, AUDIO_STOPPED)] {
        let (mut player, device, mut process) = playing();
        process.say(0, Phase::Playing, 20.0);
        let lost = if radio { &device.connected } else { &device.radio };
        lost.store(false, Ordering::SeqCst);
        let status = player.status();
        assert_eq!(place(&status), (State::Paused, Some(20.0)));
        assert_eq!(status.interrupted, Some(notice));
        assert_eq!(process.command(), "1 pause");

        // Still gone, Play changes nothing.
        player.set_paused(false).unwrap();
        assert_eq!(player.status().state, State::Paused);
        lost.store(true, Ordering::SeqCst);
        player.set_paused(false).unwrap();
        // Nothing was sent meanwhile.
        assert_eq!(process.command(), "2 seek 15");
        assert_eq!(process.command(), "3 play");
        assert_eq!(player.status().interrupted, None);

        // Lost again short of the spot, the spot stands.
        process.say(3, Phase::Playing, 17.0);
        assert_eq!(player.status().state, State::Playing);
        lost.store(false, Ordering::SeqCst);
        assert_eq!(place(&player.status()), (State::Paused, Some(20.0)));
        assert_eq!(process.command(), "4 pause");
        process.say(4, Phase::Paused, 17.1);
        assert_eq!(place(&player.status()), (State::Paused, Some(20.0)));
        lost.store(true, Ordering::SeqCst);
        player.set_paused(false).unwrap();
        assert_eq!(process.command(), "5 seek 15");
    }
}

#[test]
fn headphones_are_asked_to_stay_only_when_playback_starts_with_them_connected() {
    let (mut player, device) = player(LONG, || None);
    let kept = || device.claims.lock().unwrap().len();
    player.open(Path::new("book.m4a"), 0.0, true, 1.0).unwrap();
    assert_eq!(kept(), 0, "opened paused");
    player.set_paused(false).unwrap();
    assert_eq!(kept(), 1);
    player.set_paused(true).unwrap();
    assert_eq!(kept(), 1, "paused");

    // With the radio off the call would turn it on.
    for gone in [&device.radio, &device.connected] {
        gone.store(false, Ordering::SeqCst);
        player.set_paused(false).unwrap();
        assert_eq!(kept(), 1);
        gone.store(true, Ordering::SeqCst);
        player.set_paused(true).unwrap();
    }

    // The next file starts playing.
    player.stop().unwrap();
    player.open(Path::new("book.m4a"), 0.0, false, 1.0).unwrap();
    assert_eq!(kept(), 2);

    // Where no timer runs there is nothing to stop, and no claim to call ours.
    for mode in [0, 1, BOTH, 9] {
        device.mode.store(mode, Ordering::SeqCst);
        player.set_paused(false).unwrap();
        assert_eq!(kept(), 2, "mode {mode}");
    }
}

#[test]
fn the_claim_is_given_back_at_the_end_only_where_bluetooth_stays_on() {
    // The mode and Settings' claim at the end; whether ours is given back, and
    // whether it is still to be.
    for (mode, settings, given, still) in [
        (BOTH, true, true, false),
        // Not yet seen by `btfd`.
        (TIMED, true, true, false),
        // It is the only claim, or the one that keeps the radio on: off it goes.
        (BOTH, false, false, true),
        (1, true, false, true),
        (9, true, false, true),
        (0, true, false, false),
    ] {
        let (mut player, device) = player(LONG, || None);
        let claims = || device.claims.lock().unwrap().clone();
        player.open(Path::new("book.m4a"), 0.0, false, 1.0).unwrap();
        device.mode.store(BOTH, Ordering::SeqCst);
        // Neither a pause nor the change of file ends narration.
        player.set_paused(true).unwrap();
        player.stop().unwrap();
        assert_eq!(claims(), [true]);

        device.mode.store(mode, Ordering::SeqCst);
        device.settings.store(settings, Ordering::SeqCst);
        player.narration_ended();
        let expected: &[bool] = if given { &[true, false] } else { &[true] };
        assert_eq!(claims(), expected, "mode {mode}, Settings {settings}");
        assert_eq!(device.dir.path().join("claim").exists(), still, "mode {mode}, Settings {settings}");

        // Closing tries what is left, once it can be done.
        device.mode.store(BOTH, Ordering::SeqCst);
        device.settings.store(true, Ordering::SeqCst);
        assert!(player.close());
        let expected: &[bool] = if given || still { &[true, false] } else { &[true] };
        assert_eq!(claims(), expected, "mode {mode}, Settings {settings}");
    }
}

#[test]
fn a_claim_that_is_not_ours_is_left_alone() {
    let (mut player, device) = player(LONG, || None);
    device.mode.store(BOTH, Ordering::SeqCst);
    player.open(Path::new("book.m4a"), 0.0, false, 1.0).unwrap();
    player.narration_ended();
    assert!(player.close());
    assert!(device.claims.lock().unwrap().is_empty());
}

#[test]
fn an_output_that_stalls_is_an_interruption_to_play_past() {
    let (mut player, _device, mut process) = playing();
    process.say(0, Phase::Stalled, 8.0);
    let status = player.status();
    assert_eq!(place(&status), (State::Paused, Some(8.0)));
    assert_eq!(status.interrupted, Some(AUDIO_STOPPED));
    player.set_paused(false).unwrap();
    assert_eq!((process.command(), process.command()), ("1 seek 3".into(), "2 play".into()));

    // Tries that get no further don't walk back.
    process.say(2, Phase::Stalled, 3.0);
    assert_eq!(place(&player.status()), (State::Paused, Some(8.0)));
    player.set_paused(false).unwrap();
    assert_eq!((process.command(), process.command()), ("3 seek 3".into(), "4 play".into()));
    // One that gets past it moves it on.
    process.say(4, Phase::Stalled, 12.0);
    assert_eq!(place(&player.status()), (State::Paused, Some(12.0)));
    player.set_paused(false).unwrap();
    assert_eq!((process.command(), process.command()), ("5 seek 7".into(), "6 play".into()));
}

#[test]
fn a_seek_over_a_stall_not_yet_read_still_plays() {
    let (mut player, _device, mut process) = playing();
    process.say(0, Phase::Stalled, 8.0);
    player.seek(30.0).unwrap();
    // The process only moves on a seek once its output has gone.
    assert_eq!((process.command(), process.command()), ("1 seek 30".into(), "2 play".into()));
    assert_eq!(place(&player.status()), (State::Loading, Some(30.0)));
    assert_eq!(player.status().interrupted, None);
}

#[test]
fn a_process_that_fails_is_told_and_can_be_tried_again() {
    let failed = |player: &mut Builtin| {
        let status = player.status();
        assert_eq!((status.state, status.recoverable), (State::Error, true));
        let error = status.error.unwrap();
        player.stop().unwrap();
        assert_eq!(player.status().state, State::Idle);
        error
    };
    // It went.
    let (mut player_, _device, process) = playing();
    drop(process);
    assert_eq!(failed(&mut player_), STOPPED);

    // The file can't be played, whatever was sent since.
    let (mut player_, _device, mut process) = playing();
    player_.set_speed(2.0).unwrap();
    process.reports.write_all(b"0 bad-file 0.000 0.000 not audio\n").unwrap();
    assert_eq!(failed(&mut player_), Notice::with("readalong-error-format", "not audio"));

    // It says nothing while it should.
    let (mut stuck, device) = player(Duration::ZERO, || None);
    stuck.open(Path::new("book.m4a"), 0.0, false, 1.0).unwrap();
    let _process = device.process();
    assert_eq!(failed(&mut stuck), STOPPED);
}

#[test]
fn stopping_ends_a_process_that_will_not_leave() {
    let pid = Arc::new(Mutex::new(0));
    let started = pid.clone();
    let (mut player, _device) = player(LONG, move || {
        let child = Program::new("sleep").arg("60").spawn().unwrap();
        *started.lock().unwrap() = child.id();
        Some(child)
    });
    player.open(Path::new("book.m4a"), 0.0, false, 1.0).unwrap();
    let began = Instant::now();
    assert!(player.close());
    assert!(began.elapsed() < Duration::from_secs(10));
    let pid = *pid.lock().unwrap();
    // SAFETY: signal 0 only asks whether the process is there.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1, "still there");
}

#[test]
fn it_does_not_start_with_nowhere_to_play() {
    let (mut player, device) = player(LONG, || None);
    device.connected.store(false, Ordering::SeqCst);
    let error = player.open(Path::new("book.m4a"), 0.0, false, 1.0).unwrap_err();
    assert_eq!(error.downcast_ref::<Notice>(), Some(&NO_BLUETOOTH));
    assert!(device.process.lock().unwrap().is_none(), "started a process");
    let status = player.status();
    assert_eq!((status.state, status.recoverable), (State::Error, true));
    player.stop().unwrap();
    assert_eq!(player.status().state, State::Idle);
}
