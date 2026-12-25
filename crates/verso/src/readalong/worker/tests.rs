//! The worker with the real extractor and the scripted player on the fixture,
//! whose narrated spine items 3 and 5 sit either side of a plain one.

use super::*;
use crate::platform::audio::scripted::{self, Scripted};
use crate::platform::wifi::{Link, Radio};
use crate::readalong::overlays;
use std::path::Path;
use std::time::Instant;

/// A keeper over a radio that is off and stays so.
fn keeper() -> Arc<Keeper> {
    struct Off;
    impl Radio for Off {
        fn link(&self) -> anyhow::Result<Link> {
            Ok(Link::Off)
        }
        fn bluetooth_staying_on(&self) -> bool {
            false
        }
        fn set_wifi(&self, _: bool) -> anyhow::Result<()> {
            Ok(())
        }
        fn restore_bluetooth(&self, _: &dyn Fn()) {}
    }
    Arc::new(Keeper::new(Arc::new(Off), true))
}

fn wait(session: &Session, what: &str, done: impl Fn(&Update) -> bool) -> Update {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let update = session.update();
        if !session.pending() && done(&update) {
            return update;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}: {update:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn plays_the_fixture_across_its_two_files_and_leaves_none_behind() {
    let book = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chapter-transition.epub");
    let overlays = Arc::new(overlays::load(&book).unwrap().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("readalong");
    let clock = scripted::Clock::default();
    let (player_clock, files_cache) = (clock.clone(), cache.clone());
    let wifi = keeper();
    let session = Session::with(
        overlays,
        1.0,
        Waker::new(|| {}),
        wifi.clone(),
        move || Box::new(Scripted::new(player_clock.clone())),
        move || Box::new(Extractor::new(book, files_cache)),
    )
    .unwrap();
    let files = || std::fs::read_dir(&cache).map_or(0, Iterator::count);
    let play = |seconds| {
        scripted::advance(&clock, seconds);
        session.send(Request::Poll);
    };
    assert_eq!(session.update().status.book.chapter_count, 2);
    // Before any start, for the bar's speed controls.
    wait(&session, "the player's speed support", |u| u.status.speed == Some(1.0));

    session.send(Request::Start(0));
    // The second passage starts 0.6 s into the first file.
    session.send(Request::Crossings { passage: 1, times: vec![0.9] });
    let update = wait(&session, "the first clip", |u| u.status.state == State::Playing);
    assert_eq!((update.status.clip, files()), (Some(0), 1));
    // Wi-Fi isn't turned off under playback, and may be while paused.
    assert!(wifi.blocked());
    session.send(Request::Pause);
    wait(&session, "a pause", |u| u.status.state == State::Paused);
    assert!(!wifi.blocked());
    session.send(Request::Resume);
    wait(&session, "a resume", |u| u.status.state == State::Playing);
    assert!(wifi.blocked());
    // With nothing watching the time, movement isn't sent but can be read.
    scripted::advance(&clock, 0.25);
    let deadline = Instant::now() + Duration::from_secs(10);
    while session.current().status.position != Some(0.25) {
        assert!(Instant::now() < deadline, "the position wasn't polled");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(session.update().status.position, Some(0.0));
    play(0.6);
    let update = wait(&session, "the second clip", |u| u.status.clip == Some(1));
    assert_eq!(update.crossed, 0);
    play(0.3);
    wait(&session, "the page crossing", |u| u.crossed == 1);
    play(0.3);
    let update = wait(&session, "the next file", |u| u.status.clip == Some(2));
    assert_eq!((update.status.state, update.status.book.chapter, files()), (State::Playing, Some(2), 1));
    play(1.2);
    let update = wait(&session, "the end", |u| u.status.state == State::Ended);
    assert_eq!((update.status.clip, files()), (None, 0));

    session.send(Request::Start(0));
    wait(&session, "a second start", |u| u.status.state == State::Playing);
    // Sleep waits here for the player to have been stopped.
    session.send(Request::Release);
    assert!(session.settle());
    assert_eq!((session.update().status.state, files()), (State::Idle, 0));
    assert!(!wifi.blocked());
    session.send(Request::Start(0));
    wait(&session, "a start after release", |u| u.status.state == State::Playing);
    assert_eq!(files(), 1);
    drop(session);
    join_all();
    assert_eq!(files(), 0, "dropping the session removes the file");
}

#[test]
fn sleep_does_not_revive_narration_that_an_error_ended() {
    let book = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chapter-transition.epub");
    let overlays = Arc::new(overlays::load(&book).unwrap().unwrap());
    let dir = tempfile::tempdir().unwrap();
    // The audio can't be extracted while the book is gone.
    let (moved, cache) = (dir.path().join("book.epub"), dir.path().join("readalong"));
    let files = moved.clone();
    let session = Session::with(
        overlays,
        1.0,
        Waker::new(|| {}),
        keeper(),
        || Box::new(Scripted::new(Default::default())),
        move || Box::new(Extractor::new(files, cache)),
    )
    .unwrap();
    session.send(Request::Start(0));
    wait(&session, "the failure", |u| u.status.state == State::Error);
    // Back again, so a revived player would get as far as loading it.
    std::fs::copy(book, moved).unwrap();
    session.send(Request::Release);
    session.send(Request::Start(0));
    let update = wait(&session, "a start after sleep", |_| true);
    assert_eq!((update.status.state, update.status.errors), (State::Error, 1));
}
