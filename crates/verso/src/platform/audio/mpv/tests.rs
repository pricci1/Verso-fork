//! The protocol against made-up replies, after `mpvaudio_spec.lua`, and the
//! adapter against a real mpv with a null sink (`mpv_integration_spec.lua`),
//! which needs mpv: `cargo test -p verso mpv -- --ignored`.

use super::*;

/// Answers every queued command with success and returns their names.
fn answer(protocol: &mut Protocol) -> Vec<String> {
    let sent = std::mem::take(&mut protocol.outbox);
    let names = sent
        .iter()
        .map(|m| {
            let words = m["command"].as_array().unwrap();
            let words = words.iter().filter(|w| w.as_str() != Some("replace"));
            words.map(|w| w.as_str().map_or(w.to_string(), str::to_owned)).collect::<Vec<_>>().join(" ")
        })
        .collect();
    for message in sent {
        protocol.receive(&json!({ "request_id": message["request_id"], "error": "success" }));
    }
    names
}

fn report(protocol: &mut Protocol, track: u64, name: &str, data: Value) {
    let id = track * 10 + PROPERTIES.iter().position(|p| *p == name).unwrap() as u64;
    protocol.receive(&json!({ "event": "property-change", "id": id, "name": name, "data": data }));
}

fn playing() -> Protocol {
    let mut p = Protocol::default();
    p.open("a.wav", 2.0, false, 1.0).unwrap();
    answer(&mut p);
    p.receive(&json!({ "event": "file-loaded" }));
    report(&mut p, 1, "idle-active", json!(false));
    report(&mut p, 1, "duration", json!(10.0));
    answer(&mut p);
    assert_eq!(p.status.state, State::Playing);
    p
}

#[test]
fn a_track_is_held_paused_until_loaded_then_sought_and_released() {
    let mut p = Protocol::default();
    p.open("a.wav", 2.0, false, 1.5).unwrap();
    assert_eq!(answer(&mut p), ["loadfile a.wav", "set_property pause true"]);
    assert_eq!((p.status.state, p.status.position), (State::Loading, Some(2.0)));
    p.receive(&json!({ "event": "file-loaded" }));
    // Reports from before the seek is answered don't move the time.
    report(&mut p, 1, "time-pos", json!(0.0));
    report(&mut p, 1, "idle-active", json!(false));
    report(&mut p, 1, "duration", json!(10.0));
    report(&mut p, 1, "pause", json!(true));
    assert_eq!((p.status.state, p.status.position), (State::Loading, Some(2.0)));
    let sent = answer(&mut p);
    assert_eq!(
        sent[4..],
        ["seek 2.0 absolute+exact", "set_property speed 1.5", "set_property pause false"],
        "{sent:?}"
    );
    assert_eq!(p.status.state, State::Playing);
    report(&mut p, 1, "time-pos", json!(2.5));
    assert_eq!(p.status.position, Some(2.5));

    p.set_paused(true);
    assert_eq!(p.status.state, State::Playing, "until mpv says so");
    answer(&mut p);
    assert_eq!(p.status.state, State::Paused);
    p.seek(7.0);
    report(&mut p, 1, "time-pos", json!(2.6));
    assert_eq!(p.status.position, Some(7.0));
    // Buffered audio puts mpv's own report short of the target at first.
    answer(&mut p);
    report(&mut p, 1, "time-pos", json!(6.83));
    assert_eq!(p.status.position, Some(7.0));
    report(&mut p, 1, "time-pos", json!(7.4));
    assert_eq!(p.status.position, Some(7.4));
}

#[test]
fn stopping_waits_for_mpv_and_the_next_track_ignores_the_last_ones_reports() {
    let mut p = playing();
    p.stop();
    assert!(p.open("b.wav", 0.0, false, 1.0).is_err(), "not until the file is free");
    answer(&mut p);
    assert_eq!(p.status.state, State::Playing);
    p.receive(&json!({ "event": "end-file", "reason": "stop" }));
    assert_eq!(p.status.state, State::Idle);

    p.open("b.wav", 0.0, false, 1.0).unwrap();
    let sent = answer(&mut p);
    assert_eq!(sent[..4], [10, 11, 12, 13].map(|id| format!("unobserve_property {id}")));
    report(&mut p, 1, "idle-active", json!(false));
    report(&mut p, 1, "duration", json!(99.0));
    assert_eq!((p.status.state, p.status.duration), (State::Loading, None));
}

#[test]
fn the_end_of_a_file_frees_it_and_errors_are_reported() {
    let mut p = playing();
    p.receive(&json!({ "event": "end-file", "reason": "eof" }));
    assert_eq!((p.status.state, p.status.position), (State::Ended, Some(10.0)));
    p.stop();
    assert_eq!(p.status.state, State::Idle);

    let mut p = playing();
    p.receive(&json!({ "event": "end-file", "reason": "error", "file_error": "unrecognized file format" }));
    assert_eq!(p.status.state, State::Error);
    assert!(p.status.error.unwrap().detail.unwrap().ends_with("unrecognized file format"));

    let mut p = playing();
    p.seek(3.0);
    let id = p.outbox[0]["request_id"].clone();
    p.receive(&json!({ "request_id": id, "error": "property unavailable" }));
    assert_eq!(p.status.state, State::Error);
}

#[test]
fn a_missing_mpv_claims_nothing() {
    let mut mpv = Mpv::new("/nonexistent/mpv", &[]);
    let error = mpv.open(Path::new("a.wav"), 0.0, false, 1.0).unwrap_err();
    assert!(error.to_string().contains("installed"), "{error:#}");
    let status = mpv.status();
    assert_eq!((status.state, status.recoverable), (State::Idle, true));
}

/// Silent 8 kHz mono PCM.
fn wav(seconds: f64) -> Vec<u8> {
    let data = (16_000.0 * seconds) as u32;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + data).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend([1, 0, 1, 0]);
    out.extend(8000u32.to_le_bytes());
    out.extend(16_000u32.to_le_bytes());
    out.extend([2, 0, 16, 0]);
    out.extend(b"data");
    out.extend(data.to_le_bytes());
    out.resize(out.len() + data as usize, 0);
    out
}

fn wait(mpv: &mut Mpv, what: &str, done: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = mpv.status();
        if done(&status) {
            return status;
        }
        assert!(status.state != State::Error && Instant::now() < deadline, "waiting for {what}: {status:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "needs mpv"]
fn real_mpv_starts_pauses_seeks_ends_reopens_and_goes() {
    let dir = tempfile::tempdir().unwrap();
    let track = dir.path().join("track.wav");
    std::fs::write(&track, wav(2.0)).unwrap();
    let mut mpv = Mpv::new("mpv", &["--ao=null"]);

    mpv.open(&track, 0.5, false, 1.0).unwrap();
    let status = wait(&mut mpv, "playing", |s| s.state == State::Playing);
    assert_eq!(status.duration, Some(2.0));
    assert!(status.position.unwrap() >= 0.5, "started before the seek: {status:?}");

    mpv.set_paused(true).unwrap();
    wait(&mut mpv, "paused", |s| s.state == State::Paused);
    mpv.seek(1.25).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let position = mpv.status().position.unwrap();
    assert!((position - 1.25).abs() < 0.05, "{position}");
    mpv.set_paused(false).unwrap();
    wait(&mut mpv, "the end", |s| s.state == State::Ended);
    mpv.stop().unwrap();
    wait(&mut mpv, "idle", |s| s.state == State::Idle);

    mpv.open(&track, 0.0, true, 1.5).unwrap();
    wait(&mut mpv, "a second track, paused", |s| s.state == State::Paused);
    mpv.stop().unwrap();
    wait(&mut mpv, "idle after stop", |s| s.state == State::Idle);

    let process = mpv.process.as_ref().unwrap();
    let (pid, socket_dir) = (process.child.id(), process.dir.clone());
    mpv.close();
    assert!(!socket_dir.exists());
    assert!(!Path::new(&format!("/proc/{pid}")).exists(), "mpv is still running");
}
