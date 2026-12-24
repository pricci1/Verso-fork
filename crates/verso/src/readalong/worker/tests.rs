//! The worker with the real extractor and the scripted player on the fixture,
//! whose narrated spine items 3 and 5 sit either side of a plain one.

use super::*;
use crate::platform::audio::scripted::{self, Scripted};
use crate::readalong::overlays;
use std::path::Path;
use std::time::Instant;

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
    let session = Session::with(
        overlays,
        Waker::new(|| {}),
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

    session.send(Request::Start(0));
    // The second passage starts 0.6 s into the first file.
    session.send(Request::Crossings { passage: 1, times: vec![0.9] });
    let update = wait(&session, "the first clip", |u| u.status.state == State::Playing);
    assert_eq!((update.status.clip, files()), (Some(0), 1));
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
    session.send(Request::Release);
    wait(&session, "release", |u| u.status.state == State::Idle);
    assert_eq!(files(), 0);
    session.send(Request::Start(0));
    wait(&session, "a start after release", |u| u.status.state == State::Playing);
    assert_eq!(files(), 1);
    drop(session);
    join_all();
    assert_eq!(files(), 0, "dropping the session removes the file");
}
