//! Ported from KOReadalong's `spec/playbackcoordinator_spec.lua`.

use super::*;
use crate::platform::audio::{Notice, Status as PlayerStatus};
use crate::readalong::overlays::Clip;
use crate::readalong::timeline::Timeline;
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Default)]
struct Deck {
    status: PlayerStatus,
    /// Commands as they arrived, `open <file> <position>` and so on.
    log: Vec<String>,
    /// `stop` is accepted but the file isn't let go.
    stop_waits: bool,
    fail_open: Option<(&'static str, bool)>,
    fail_pause: bool,
    /// The extracted files that exist.
    files: Vec<String>,
    fail_extract: Option<bool>,
    fail_remove: bool,
    /// `close` can't confirm the file is free.
    holds_on_close: bool,
    /// What `narrated_until` last said.
    narrated: Option<f64>,
    /// How often `narration_ended` was said.
    ended: usize,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Deck>>);

impl Fake {
    /// The player has loaded the track.
    fn ready(&self) {
        let mut deck = self.0.borrow_mut();
        deck.status.state = Player::Playing;
        deck.status.duration = Some(10.0);
    }
    fn at(&self, position: f64) {
        self.0.borrow_mut().status.position = Some(position);
    }
    fn set(&self, state: Player) {
        self.0.borrow_mut().status.state = state;
    }
    fn files(&self) -> Vec<String> {
        self.0.borrow().files.clone()
    }
    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().log)
    }
}

impl Adapter for Fake {
    fn open(&mut self, path: &Path, position: f64, paused: bool, speed: f64) -> Result<()> {
        let mut deck = self.0.borrow_mut();
        assert!(!paused);
        let at = if speed == 1.0 { String::new() } else { format!(" at {speed}×") };
        deck.log.push(format!("open {} {position}{at}", path.display()));
        if let Some((message, recoverable)) = deck.fail_open {
            deck.status = PlayerStatus { state: Player::Idle, recoverable, ..PlayerStatus::default() };
            bail!(message);
        }
        deck.status = PlayerStatus { state: Player::Loading, position: Some(position), ..PlayerStatus::default() };
        Ok(())
    }
    fn set_paused(&mut self, paused: bool) -> Result<()> {
        let mut deck = self.0.borrow_mut();
        deck.log.push(format!("paused {paused}"));
        if deck.fail_pause {
            bail!("pause failed");
        }
        Ok(())
    }
    fn seek(&mut self, position: f64) -> Result<()> {
        self.0.borrow_mut().log.push(format!("seek {position}"));
        Ok(())
    }
    fn stop(&mut self) -> Result<()> {
        let mut deck = self.0.borrow_mut();
        deck.log.push("stop".into());
        if !deck.stop_waits {
            deck.status = PlayerStatus::default();
        }
        Ok(())
    }
    fn status(&mut self) -> PlayerStatus {
        self.0.borrow().status.clone()
    }
    fn narrated_until(&mut self, end: f64) {
        self.0.borrow_mut().narrated = Some(end);
    }
    fn narration_ended(&mut self) {
        self.0.borrow_mut().ended += 1;
    }
    fn set_speed(&mut self, speed: f64) -> Result<()> {
        self.0.borrow_mut().log.push(format!("speed {speed}"));
        Ok(())
    }
    fn supports_speed(&self) -> bool {
        true
    }
    fn close(&mut self) -> bool {
        let mut deck = self.0.borrow_mut();
        deck.log.push("close".into());
        !deck.holds_on_close
    }
}

impl Files for Fake {
    fn extract(&mut self, audio_path: &str) -> Result<PathBuf, Failure> {
        let mut deck = self.0.borrow_mut();
        if let Some(recoverable) = deck.fail_extract {
            return Err(Failure { message: Notice::with("readalong-error-extract", "read failed"), recoverable });
        }
        deck.files.push(audio_path.into());
        Ok(audio_path.into())
    }
    fn remove(&mut self, path: &Path) -> Result<()> {
        let mut deck = self.0.borrow_mut();
        if deck.fail_remove {
            bail!("remove failed");
        }
        deck.files.retain(|f| Path::new(f) != path);
        Ok(())
    }
    fn cleanup(&mut self) {
        self.0.borrow_mut().files.clear();
    }
}

/// Two passages in `a`, one of them split in two clips, then one in `b`.
fn coordinator() -> (Coordinator, Fake) {
    let clip = |audio: &str, fragment: &str, spine_index, clip_begin, clip_end| Clip {
        text_path: format!("{spine_index}.xhtml"),
        text_fragment: fragment.into(),
        spine_index,
        audio_path: audio.into(),
        clip_begin,
        clip_end,
    };
    let clips = vec![
        clip("a", "one", 3, 0.5, 2.0),
        clip("a", "two", 3, 2.0, 3.0),
        clip("a", "two", 3, 3.0, 4.0),
        clip("b", "three", 5, 1.0, 2.0),
    ];
    let overlays = Overlays { timeline: Timeline::new(clips).unwrap(), content_hash: [0; 32], skipped_clips: 0 };
    let fake = Fake::default();
    (Coordinator::new(Arc::new(overlays), Box::new(fake.clone()), Box::new(fake.clone())), fake)
}

fn playing() -> (Coordinator, Fake) {
    let (mut c, fake) = coordinator();
    c.start(0).unwrap();
    fake.ready();
    c.poll();
    fake.take_log();
    (c, fake)
}

#[test]
fn opens_only_on_start_with_the_clips_position_and_waits_for_the_player() {
    let (mut c, fake) = coordinator();
    assert!(!c.active() && fake.take_log().is_empty());
    c.start(0).unwrap();
    assert_eq!(fake.take_log(), ["open a 0.5"]);
    // The last narration in that file, however the clips before it lie.
    assert_eq!(fake.0.borrow().narrated, Some(4.0));
    c.poll();
    assert_eq!((c.status().state, c.status().clip), (State::Loading, None));
    assert!(c.start(1).is_err(), "no jump while loading");
    c.pause();
    c.stop();
    assert_eq!(c.status().state, State::Loading);
    fake.ready();
    c.poll();
    let status = c.status();
    assert_eq!((status.state, status.clip, status.position), (State::Playing, Some(0), Some(0.5)));
    assert_eq!((status.duration, status.book.chapter, status.book.chapter_count), (Some(10.0), Some(1), 2));
    assert!(fake.take_log().is_empty(), "nothing more was sent");
}

#[test]
fn resumes_inside_the_clip_at_the_set_speed_which_later_files_keep() {
    let (mut c, fake) = coordinator();
    c.set_speed(1.5);
    assert_eq!(c.status().speed, Some(1.5));
    c.resume_at(2, 3.25).unwrap();
    assert_eq!(fake.take_log(), ["open a 3.25 at 1.5×"]);
    fake.ready();
    c.poll();
    assert_eq!((c.status().clip, c.status().position), (Some(2), Some(3.25)));
    assert!(c.resume_at(0, 0.5).is_err(), "only with nothing loaded");
    c.set_speed(2.0);
    assert_eq!(fake.take_log(), ["speed 2"]);
    fake.set(Player::Ended);
    c.poll();
    c.poll();
    assert_eq!(fake.take_log(), ["stop", "open b 1 at 2×"]);
    fake.ready();
    c.poll();
    c.stop();
    c.poll();
    fake.take_log();
    // A time outside the clip starts at its beginning.
    c.resume_at(2, 9.0).unwrap();
    assert_eq!(fake.take_log(), ["open a 3 at 2×"]);
}

#[test]
fn plays_through_clips_gaps_and_files_to_the_end() {
    let (mut c, fake) = playing();
    fake.at(2.5);
    c.poll();
    assert_eq!(c.status().clip, Some(1));
    assert_eq!(c.status().book.elapsed, Some(2.0));
    fake.at(9.0);
    c.poll();
    assert_eq!((c.status().state, c.status().clip), (State::Playing, None), "a gap");

    fake.0.borrow_mut().stop_waits = true;
    fake.set(Player::Ended);
    c.poll();
    c.poll();
    assert_eq!(c.status().state, State::Stopping);
    assert_eq!(fake.take_log(), ["stop"]);
    assert_eq!(fake.files(), ["a"], "kept until the player lets it go");
    fake.set(Player::Idle);
    c.poll();
    assert_eq!(fake.take_log(), ["open b 1"]);
    assert_eq!(fake.files(), ["b"]);
    fake.ready();
    c.poll();
    assert_eq!((c.status().clip, c.status().book.chapter), (Some(3), Some(2)));

    fake.0.borrow_mut().stop_waits = false;
    fake.set(Player::Ended);
    c.poll();
    c.poll();
    let status = c.status();
    assert_eq!((status.state, status.clip, status.book.elapsed), (State::Ended, None, None));
    assert!(fake.files().is_empty() && !c.active());
    c.start(0).unwrap();
    assert_eq!(c.status().state, State::Loading);
}

#[test]
fn pause_and_seek_converge_on_the_players_late_reports() {
    let (mut c, fake) = coordinator();
    c.seek_by(15.0);
    c.start(0).unwrap();
    c.seek_by(15.0);
    assert_eq!(fake.take_log(), ["open a 0.5"], "no seek before the track is ready");
    fake.ready();
    c.poll();
    fake.at(1.9);
    c.pause();
    assert_eq!((c.status().state, c.status().clip), (State::Paused, Some(0)));
    // The player still says playing: its clock is ignored until it is paused.
    fake.at(2.4);
    c.poll();
    assert_eq!(c.status().position, Some(1.9));
    fake.set(Player::Paused);
    c.poll();
    assert_eq!((c.status().position, c.status().clip), (Some(2.4), Some(1)));

    fake.take_log();
    c.seek_by(-15.0);
    assert_eq!((c.status().position, c.status().clip), (Some(0.0), None));
    c.seek_by(15.0);
    assert_eq!(c.status().position, Some(10.0));
    assert_eq!(fake.take_log(), ["seek 0", "seek 10"]);
    // A backend that seeks to whole seconds reports where it went.
    fake.at(3.0);
    c.poll();
    assert_eq!((c.status().state, c.status().clip), (State::Paused, Some(2)));
    c.resume();
    assert_eq!(c.status().state, State::Playing);
    assert_eq!(fake.take_log(), ["paused false"]);
}

#[test]
fn read_from_here_jumps_within_the_file_or_hands_off() {
    let (mut c, fake) = playing();
    c.pause();
    fake.take_log();
    c.start(1).unwrap();
    assert_eq!(fake.take_log(), ["seek 2", "paused false"]);
    assert_eq!((c.status().state, c.status().clip), (State::Playing, Some(1)));

    fake.0.borrow_mut().stop_waits = true;
    c.pause();
    fake.take_log();
    c.start(3).unwrap();
    assert_eq!((c.status().state, c.status().clip), (State::Stopping, None));
    assert!(c.start(0).is_err(), "no jump while stopping");
    c.poll();
    assert_eq!(fake.take_log(), ["stop"]);
    fake.set(Player::Idle);
    c.poll();
    assert_eq!(fake.take_log(), ["open b 1"]);
    fake.ready();
    c.poll();
    assert_eq!((c.status().state, c.status().clip), (State::Playing, Some(3)));
    assert_eq!(fake.files(), ["b"]);
}

#[test]
fn stop_releases_the_file_and_close_removes_everything() {
    let (mut c, fake) = playing();
    c.stop();
    assert_eq!(c.status().state, State::Stopping);
    c.poll();
    assert_eq!((c.status().state, c.status().clip), (State::Idle, None));
    assert!(fake.files().is_empty() && !c.active());

    c.start(0).unwrap();
    fake.take_log();
    // Closing while loading cancels the player without a stop.
    let _files = c.close();
    assert_eq!(fake.take_log(), ["close"]);
    assert!(fake.files().is_empty());

    // A player that may still hold the file keeps it.
    let (c, fake) = playing();
    fake.0.borrow_mut().holds_on_close = true;
    let _files = c.close();
    assert_eq!(fake.take_log(), ["stop", "close"]);
    assert_eq!(fake.files(), ["a"]);
}

#[test]
fn the_player_hears_that_narration_ended_but_not_of_pauses_or_the_next_file() {
    let (mut c, fake) = playing();
    let ended = || fake.0.borrow().ended;
    c.pause();
    c.resume();
    // On to the second file, and then to the end of the book.
    for (state, said) in [(State::Loading, 0), (State::Ended, 1)] {
        fake.set(Player::Ended);
        c.poll();
        c.poll();
        assert_eq!((c.status().state, ended()), (state, said));
        fake.ready();
        c.poll();
    }

    let (mut c, fake) = playing();
    c.stop();
    c.poll();
    assert_eq!((c.status().state, fake.0.borrow().ended), (State::Idle, 1));

    let (mut c, fake) = playing();
    fake.set(Player::Error);
    c.poll();
    assert_eq!((c.status().state, fake.0.borrow().ended), (State::Error, 1));
}

#[test]
fn lost_output_pauses_narration_until_resumed() {
    let (mut c, fake) = playing();
    fake.0.borrow_mut().status.interrupted = Some(Notice::new("readalong-error-bluetooth-off"));
    fake.set(Player::Paused);
    fake.at(2.5);
    c.poll();
    c.poll();
    let status = c.status();
    assert_eq!((status.state, status.clip, status.errors), (State::Paused, Some(1), 1));
    assert_eq!(status.error, Some(Notice::new("readalong-error-bluetooth-off")));
    // Still off: paused again, and said again.
    c.resume();
    c.poll();
    assert_eq!((c.status().state, c.status().errors), (State::Paused, 2));
    fake.0.borrow_mut().status.interrupted = None;
    c.resume();
    fake.set(Player::Playing);
    c.poll();
    assert_eq!((c.status().state, c.status().errors), (State::Playing, 2));

    // The next file may come up without output, and says why too.
    fake.set(Player::Ended);
    c.poll();
    c.poll();
    fake.0.borrow_mut().status.interrupted = Some(Notice::new("readalong-error-audio-stopped"));
    fake.0.borrow_mut().status.duration = Some(10.0);
    fake.set(Player::Paused);
    c.poll();
    let status = c.status();
    assert_eq!((status.state, status.clip, status.errors), (State::Paused, Some(3), 3));
    assert_eq!(status.error, Some(Notice::new("readalong-error-audio-stopped")));
}

#[test]
fn an_error_keeps_the_file_until_the_player_lets_go_and_ends_narration() {
    let (mut c, fake) = playing();
    fake.0.borrow_mut().stop_waits = true;
    fake.0.borrow_mut().fail_pause = true;
    c.pause();
    let status = c.status();
    assert_eq!((status.state, status.clip, status.errors), (State::Error, None, 1));
    assert!(status.error.unwrap().detail.unwrap().contains("pause failed"));
    c.poll();
    assert_eq!(fake.files(), ["a"]);
    fake.set(Player::Idle);
    c.poll();
    assert!(fake.files().is_empty() && !c.active());
    assert!(c.start(0).unwrap_err().to_string().contains("reopen"));
    c.stop();
    c.pause();
    assert_eq!(c.status().state, State::Error);

    let (mut c, fake) = playing();
    fake.0.borrow_mut().status.error = Some(Notice::with("readalong-error-other", "decoder disconnected"));
    fake.set(Player::Error);
    c.poll();
    assert_eq!(c.status().error, Some(Notice::with("readalong-error-other", "decoder disconnected")));
    assert_eq!(c.status().state, State::Error);
}

#[test]
fn only_an_error_that_claimed_nothing_returns_to_idle() {
    for recoverable in [true, false] {
        let (mut c, fake) = coordinator();
        fake.0.borrow_mut().fail_open = Some(("player is busy", recoverable));
        c.start(0).unwrap();
        let expected = if recoverable { State::Idle } else { State::Error };
        assert_eq!((c.status().state, c.status().errors), (expected, 1));
        assert!(fake.files().is_empty());
        fake.0.borrow_mut().fail_open = None;
        assert_eq!(c.start(0).is_ok(), recoverable);

        let (mut c, fake) = coordinator();
        fake.0.borrow_mut().fail_extract = Some(recoverable);
        c.start(0).unwrap();
        assert_eq!(c.status().state, expected);
        assert!(c.status().error.unwrap().detail.unwrap().contains("read failed"));
    }
}

#[test]
fn a_file_that_cannot_be_removed_stops_the_handoff() {
    let (mut c, fake) = playing();
    fake.0.borrow_mut().fail_remove = true;
    fake.set(Player::Ended);
    c.poll();
    c.poll();
    assert_eq!(c.status().state, State::Error);
    assert!(c.status().error.unwrap().detail.unwrap().contains("remove failed"));
    assert_eq!(fake.take_log(), ["stop"], "the next file isn't opened");
}
