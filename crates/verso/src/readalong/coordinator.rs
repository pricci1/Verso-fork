//! The playback state machine, ported from KOReadalong's
//! `playbackcoordinator.lua`: start, resume, pause, seek, speed, the handoff
//! between audio files and the end of the book. It knows audio time and clips only; finding
//! text and pages is the reader's and `verso-book`'s work.

use super::overlays::Overlays;
use super::timeline::BookProgress;
use crate::platform::audio::{Adapter, Notice, State as Player};
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Idle,
    Loading,
    Playing,
    Paused,
    /// Waiting for the player to let the file go.
    Stopping,
    /// The last clip has played.
    Ended,
    /// Narration is over until the book is reopened.
    Error,
}

/// Why extraction failed, and whether trying again may work.
#[derive(Debug)]
pub struct Failure {
    pub message: Notice,
    pub recoverable: bool,
}

/// The extracted audio files.
pub trait Files {
    fn extract(&mut self, audio_path: &str) -> Result<PathBuf, Failure>;
    fn remove(&mut self, path: &Path) -> Result<()>;
    /// Removes whatever is left.
    fn cleanup(&mut self);
}

/// What the coordinator is doing, for the reader.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub state: State,
    /// The clip under the playback position; none in a gap.
    pub clip: Option<usize>,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub book: BookProgress,
    pub speed: Option<f64>,
    pub error: Option<Notice>,
    /// Counts errors, so each is shown once.
    pub errors: u64,
}

enum Then {
    Play(usize),
    End,
    Idle,
}

struct Resource {
    audio_path: String,
    file: PathBuf,
}

pub struct Coordinator {
    overlays: Arc<Overlays>,
    player: Box<dyn Adapter>,
    files: Box<dyn Files>,
    state: State,
    /// The last clip reached, which the next file follows.
    cursor: usize,
    clip: Option<usize>,
    resource: Option<Resource>,
    start: f64,
    position: Option<f64>,
    duration: Option<f64>,
    pending: Option<Then>,
    /// An error left a file the player hasn't let go of yet.
    releasing: bool,
    error: Option<Notice>,
    errors: u64,
    speed: f64,
}

impl Coordinator {
    pub fn new(overlays: Arc<Overlays>, player: Box<dyn Adapter>, files: Box<dyn Files>) -> Self {
        Self {
            overlays,
            player,
            files,
            state: State::Idle,
            cursor: 0,
            clip: None,
            resource: None,
            start: 0.0,
            position: None,
            duration: None,
            pending: None,
            releasing: false,
            error: None,
            errors: 0,
            speed: 1.0,
        }
    }

    pub fn status(&self) -> Status {
        let timeline = &self.overlays.timeline;
        let audible = matches!(self.state, State::Playing | State::Paused);
        // Without a place, only the totals.
        let (path, position) = match (&self.resource, self.position) {
            (Some(resource), Some(position)) if audible => (resource.audio_path.as_str(), position),
            _ => ("", 0.0),
        };
        Status {
            state: self.state,
            clip: self.clip,
            position: self.position,
            duration: self.duration,
            book: timeline.book_progress(path, position),
            speed: self.player.supports_speed().then_some(self.speed),
            error: self.error.clone(),
            errors: self.errors,
        }
    }

    /// Whether `poll` has anything to watch.
    pub fn active(&self) -> bool {
        matches!(self.state, State::Loading | State::Playing | State::Paused | State::Stopping) || self.releasing
    }

    /// Resume: plays clip `index` from `position` when nothing is loaded. A
    /// position outside the clip starts at its beginning.
    pub fn resume_at(&mut self, index: usize, position: f64) -> Result<()> {
        if !matches!(self.state, State::Idle | State::Ended) {
            bail!("narration is already going");
        }
        if index >= self.overlays.timeline.clips.len() {
            bail!("no such clip");
        }
        self.error = None;
        self.load(index, Some(position));
        Ok(())
    }

    /// Takes effect now on a loaded track, and on every later one.
    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed;
        if matches!(self.state, State::Loading | State::Playing | State::Paused)
            && self.resource.is_some()
            && let Err(e) = self.player.set_speed(speed)
        {
            self.fail(Notice::of("readalong-error-speed", e), false);
        }
    }

    /// Plays from the start of clip `index`: Start here when idle, Read from
    /// here also while playing or paused.
    pub fn start(&mut self, index: usize) -> Result<()> {
        let Some(clip) = self.overlays.timeline.clips.get(index) else { bail!("no such clip") };
        match self.state {
            State::Idle | State::Ended => {
                self.error = None;
                self.load(index, None);
            }
            State::Playing | State::Paused => {
                if self.resource.as_ref().is_some_and(|r| r.audio_path == clip.audio_path) {
                    self.jump(index);
                } else {
                    self.clip = None;
                    self.release(Then::Play(index));
                }
            }
            State::Loading => bail!("audio is still loading"),
            State::Stopping => bail!("audio is still stopping"),
            State::Error => bail!("read-along audio failed; reopen the book to retry"),
        }
        Ok(())
    }

    pub fn pause(&mut self) {
        if self.state != State::Playing {
            return;
        }
        if let Err(e) = self.player.set_paused(true) {
            return self.fail(Notice::of("readalong-error-pause", e), false);
        }
        self.state = State::Paused;
        if let Some(position) = self.player.status().position {
            self.position = Some(position);
            self.update_clip(position);
        }
    }

    pub fn resume(&mut self) {
        if self.state != State::Paused {
            return;
        }
        match self.player.set_paused(false) {
            Ok(()) => self.state = State::Playing,
            Err(e) => self.fail(Notice::of("readalong-error-resume", e), false),
        }
    }

    pub fn seek_by(&mut self, seconds: f64) {
        if !matches!(self.state, State::Playing | State::Paused) {
            return;
        }
        let (Some(position), Some(duration)) = (self.position, self.duration) else { return };
        let to = (position + seconds).clamp(0.0, duration);
        if let Err(e) = self.player.seek(to) {
            return self.fail(Notice::of("readalong-error-seek", e), false);
        }
        self.position = Some(to);
        self.update_clip(to);
    }

    pub fn stop(&mut self) {
        if matches!(self.state, State::Playing | State::Paused) {
            self.clip = None;
            self.error = None;
            self.release(Then::Idle);
        }
    }

    pub fn poll(&mut self) {
        if !self.active() {
            return;
        }
        let player = self.player.status();
        if self.releasing {
            match player.state {
                Player::Idle => {
                    self.releasing = false;
                    if let Err(e) = self.remove_resource() {
                        log::warn!("read-along: {e:#}");
                    }
                }
                Player::Error => self.releasing = false,
                _ => {}
            }
            return;
        }
        if self.state == State::Stopping {
            return self.finish_release(&player);
        }
        if player.state == Player::Error {
            let message = player.error.unwrap_or(Notice::new("readalong-error-playback"));
            return self.fail(message, false);
        }
        let previous = self.position;
        if let Some(why) = player.interrupted.clone()
            && self.state == State::Playing
        {
            self.state = State::Paused;
            self.error = Some(why);
            self.errors += 1;
        }
        if let Some(position) = player.position
            && (self.state != State::Paused || player.state == Player::Paused)
        {
            self.position = Some(position);
        }
        if let Some(duration) = player.duration.filter(|&d| d > 0.0) {
            self.duration = Some(duration);
        }
        if self.state == State::Loading {
            return self.finish_load(&player);
        }
        if player.state == Player::Ended {
            self.advance();
        } else if self.state == State::Playing {
            if let Some(position) = player.position {
                self.update_clip(position);
            }
        } else if player.state == Player::Paused
            && previous != self.position
            && let Some(position) = self.position
        {
            // A pause or seek is accepted before its final time is reported.
            self.update_clip(position);
        }
    }

    /// Stops the player and removes the extracted files. A player that may
    /// still hold them keeps them until Verso next starts.
    pub fn close(mut self) -> Box<dyn Files> {
        if !matches!(self.state, State::Loading | State::Stopping) {
            let _ = self.player.stop();
        }
        if self.player.close() {
            self.files.cleanup();
        }
        self.files
    }

    fn update_clip(&mut self, position: f64) {
        let Some(resource) = &self.resource else { return };
        self.clip = self.overlays.timeline.index_at(&resource.audio_path, position);
        if let Some(index) = self.clip {
            self.cursor = index;
        }
    }

    fn load(&mut self, index: usize, at: Option<f64>) {
        let clip = &self.overlays.timeline.clips[index];
        let start = at.filter(|t| (clip.clip_begin..clip.clip_end).contains(t)).unwrap_or(clip.clip_begin);
        let audio_path = clip.audio_path.clone();
        self.cursor = index;
        self.clip = None;
        self.start = start;
        self.position = None;
        self.duration = None;
        self.state = State::Loading;
        let file = match self.files.extract(&audio_path) {
            Ok(file) => file,
            Err(failure) => return self.fail(failure.message, failure.recoverable),
        };
        let end = self.overlays.timeline.narrated_end(&audio_path);
        self.resource = Some(Resource { audio_path, file: file.clone() });
        match self.player.open(&file, start, false, self.speed) {
            Ok(()) => end.into_iter().for_each(|end| self.player.narrated_until(end)),
            Err(e) => self.fail(Notice::other(e), false),
        }
    }

    fn finish_load(&mut self, player: &crate::platform::audio::Status) {
        match player.state {
            Player::Ended => self.fail(Notice::new("readalong-error-ended-early"), false),
            Player::Playing | Player::Paused if player.duration.is_some_and(|d| d.is_finite() && d > 0.0) => {
                self.state = if player.state == Player::Paused { State::Paused } else { State::Playing };
                self.position = Some(self.start);
                self.duration = player.duration;
                self.update_clip(self.start);
                // It came up without output.
                if let Some(why) = player.interrupted.clone() {
                    self.error = Some(why);
                    self.errors += 1;
                }
            }
            _ => {}
        }
    }

    /// Another clip in the file already loaded.
    fn jump(&mut self, index: usize) {
        let start = self.overlays.timeline.clips[index].clip_begin;
        self.cursor = index;
        if let Err(e) = self.player.seek(start).and_then(|()| self.player.set_paused(false)) {
            return self.fail(Notice::of("readalong-error-seek", e), false);
        }
        self.state = State::Playing;
        self.position = Some(start);
        self.update_clip(start);
    }

    /// The file ran out: on to the next one, or the end of the book.
    fn advance(&mut self) {
        let clips = &self.overlays.timeline.clips;
        let Some(resource) = &self.resource else { return };
        let mut index = self.cursor;
        while clips.get(index + 1).is_some_and(|c| c.audio_path == resource.audio_path) {
            index += 1;
        }
        self.cursor = index;
        self.clip = None;
        let then = if index + 1 < clips.len() { Then::Play(index + 1) } else { Then::End };
        self.release(then);
    }

    fn release(&mut self, then: Then) {
        self.pending = Some(then);
        self.state = State::Stopping;
        if let Err(e) = self.player.stop() {
            self.fail_after_stop(Notice::of("readalong-error-stop", e));
        }
    }

    /// The old file goes only after the player lets it go.
    fn finish_release(&mut self, player: &crate::platform::audio::Status) {
        match player.state {
            Player::Error => {
                let why = player.error.clone().unwrap_or(Notice::new("readalong-error-stop-failed"));
                return self.fail_after_stop(why);
            }
            Player::Idle => {}
            _ => return,
        }
        if let Err(e) = self.remove_resource() {
            return self.fail_after_stop(Notice::of("readalong-error-remove", e));
        }
        match self.pending.take() {
            Some(Then::Play(index)) => return self.load(index, None),
            Some(Then::End) => self.state = State::Ended,
            Some(Then::Idle) | None => self.state = State::Idle,
        }
        self.player.narration_ended();
    }

    fn remove_resource(&mut self) -> Result<()> {
        if let Some(resource) = &self.resource {
            self.files.remove(&resource.file)?;
        }
        self.resource = None;
        self.position = None;
        self.duration = None;
        Ok(())
    }

    fn fail(&mut self, message: Notice, recoverable: bool) {
        let recoverable = recoverable || self.player.status().recoverable;
        if self.resource.is_some() {
            let _ = self.player.stop();
        }
        self.end_in_error(message, recoverable);
    }

    /// A failure with the stop already sent.
    fn fail_after_stop(&mut self, message: Notice) {
        self.end_in_error(message, false);
    }

    fn end_in_error(&mut self, message: Notice, recoverable: bool) {
        self.pending = None;
        self.clip = None;
        self.releasing = false;
        let mut clean = true;
        if self.resource.is_some() {
            if self.player.status().state == Player::Idle {
                if let Err(e) = self.remove_resource() {
                    log::warn!("read-along: cleanup failed: {e:#}");
                    clean = false;
                }
            } else {
                self.releasing = true;
            }
        }
        log::warn!("read-along: {message}");
        self.state = if recoverable && clean && !self.releasing { State::Idle } else { State::Error };
        self.error = Some(message);
        self.errors += 1;
        self.player.narration_ended();
    }
}

#[cfg(test)]
mod tests;
