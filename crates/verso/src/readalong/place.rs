//! The saved listening place and speed, the `readalong` object of a book's
//! record, after KOReadalong's `narrationstate.lua`. A place names its clip by
//! index; the hash of the whole clip list makes that safe, and a place that no
//! longer matches is dropped.

use super::overlays::Overlays;
use crate::document::{Position, TextRange};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// The playback speeds a book can be set to.
pub const SPEEDS: std::ops::RangeInclusive<f64> = 0.5..=3.0;

/// How often the place is written while playing: each write is fsynced.
pub const SAVE_EVERY: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Narration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<Place>,
    /// None is 1×.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub clip: usize,
    pub spine_index: usize,
    /// The ends of the passage's text.
    pub xpointers: [Position; 2],
    /// Seconds into the clip's audio file.
    pub audio_time: f64,
    pub content_hash: String,
}

impl Place {
    /// None unless `audio_time` is inside the clip.
    pub fn new(overlays: &Overlays, clip: usize, range: &TextRange, audio_time: f64) -> Option<Self> {
        let at = overlays.timeline.clips.get(clip)?;
        (at.clip_begin..at.clip_end).contains(&audio_time).then(|| Self {
            clip,
            spine_index: at.spine_index,
            xpointers: [range.start.clone(), range.end.clone()],
            audio_time,
            content_hash: hex(&overlays.content_hash),
        })
    }

    /// The clip, if this place was saved from these overlays. Whether its text
    /// is still the same is for the caller to check against `xpointers`.
    pub fn clip_in(&self, overlays: &Overlays) -> Option<usize> {
        let clip = overlays.timeline.clips.get(self.clip)?;
        (self.content_hash == hex(&overlays.content_hash)
            && self.spine_index == clip.spine_index
            && (clip.clip_begin..clip.clip_end).contains(&self.audio_time))
        .then_some(self.clip)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What to change in a book's `Narration`; a field left None stays.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Change {
    pub place: Option<Option<Place>>,
    pub speed: Option<f64>,
}

impl Change {
    /// One change doing both, `later` winning.
    pub fn merge(&mut self, later: Self) {
        self.place = later.place.or(self.place.take());
        self.speed = later.speed.or(self.speed);
    }

    /// Nothing left to hold is None, so the record drops the field.
    pub fn apply(&self, to: &mut Option<Narration>) {
        let mut narration = to.take().unwrap_or_default();
        if let Some(place) = &self.place {
            narration.place.clone_from(place);
        }
        if let Some(speed) = self.speed {
            narration.speed = (speed != 1.0).then_some(speed);
        }
        *to = (narration != Narration::default()).then_some(narration);
    }
}
