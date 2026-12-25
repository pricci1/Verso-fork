//! Resolves an exact EPUB media-overlay target on `verso-book`. Never searches
//! for similar text elsewhere in the book. Ported from KOReadalong's
//! `fragmentresolver.lua`.

use super::overlays::{Clip, Overlays};
use crate::document::{CreDocument, Position, TextRange};
use std::cmp::Ordering::Less;

const MAX_STEPS: usize = 4096;

/// crengine serializes position paths with explicit indexes even where the
/// KOReader normalized spelling omits the `[1]`.
pub fn spine_index(position: &Position) -> Option<usize> {
    let mut path = position.0.strip_prefix('/')?.split('/');
    if !matches!(path.next()?, "body" | "body[1]") {
        return None;
    }
    let wrapper = path.next()?.strip_prefix("DocFragment[")?.strip_suffix(']')?;
    if wrapper.starts_with('0') || !wrapper.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let book_body = path.next()?.split('.').next()?;
    if !matches!(book_body, "body" | "body[1]") {
        return None;
    }
    wrapper.parse::<usize>().ok()?.checked_sub(1)
}

fn anchor(doc: &CreDocument, clip: &Clip) -> Option<Position> {
    let id = &clip.text_fragment;
    let lower = id.to_ascii_lowercase();
    if id.is_empty()
        || id.contains('#')
        || id.chars().any(char::is_whitespace)
        || lower.contains(":~:text=")
        || lower.contains("%3a~%3atext%3d")
    {
        return None;
    }
    let position = doc.fragment_position(clip.spine_index, id)?;
    let position = doc.normalize_position(&position)?;
    (spine_index(&position)? == clip.spine_index).then_some(position)
}

/// The passage starting at clip `index`.
pub fn passage(doc: &CreDocument, overlays: &Overlays, index: usize) -> Option<TextRange> {
    let (clip, following) = overlays.timeline.clips.get(index..)?.split_first()?;
    resolve(doc, clip, following)
}

/// Where a passage can lie, known without reading its text: it starts at
/// `start`, and ends no later than `end` where another target bounds it.
pub struct Extent {
    pub start: Position,
    pub end: Option<Position>,
}

/// The extent of the passage starting at clip `index`; none when it can't be
/// resolved. Far cheaper than `passage`, which may still refuse it.
pub fn extent(doc: &CreDocument, overlays: &Overlays, index: usize) -> Option<Extent> {
    let (clip, following) = overlays.timeline.clips.get(index..)?.split_first()?;
    bounds(doc, clip, following).map(|(_, extent)| extent)
}

/// The target's anchor and the passage's extent. The next distinct target can
/// bound a passage only within its XHTML; repeated consecutive clips for one
/// fragment share the same passage.
fn bounds(doc: &CreDocument, clip: &Clip, following: &[Clip]) -> Option<(Position, Extent)> {
    let target = anchor(doc, clip)?;
    let start = doc.next_visible_char(&target)?;
    let next = following
        .iter()
        .take_while(|c| c.spine_index == clip.spine_index && c.text_path == clip.text_path)
        .find(|c| c.text_fragment != clip.text_fragment);
    let end = if let Some(next) = next {
        let next = anchor(doc, next)?;
        if doc.compare_positions(&target, &next)? != Less {
            return None;
        }
        let boundary = doc.next_visible_char(&next)?;
        if doc.compare_positions(&start, &boundary)? != Less {
            return None;
        }
        Some(boundary)
    } else {
        None
    };
    Some((target, Extent { start, end }))
}

pub fn resolve(doc: &CreDocument, clip: &Clip, following: &[Clip]) -> Option<TextRange> {
    let (target, Extent { start, end: boundary }) = bounds(doc, clip, following)?;
    let text = doc.target_text(&target)?;
    if text.trim().is_empty() {
        return None;
    }
    let mut range = TextRange { end: start.clone(), start };
    let mut bytes = 0;
    for _ in 0..MAX_STEPS {
        let end = doc.next_visible_char(&range.end)?;
        if doc.compare_positions(&range.end, &end)? != Less {
            return None;
        }
        if let Some(boundary) = &boundary
            && doc.compare_positions(&end, boundary)?.is_gt()
        {
            return None;
        }
        range.end = end;
        let recovered = doc.range_text(&range)?;
        // Inline transitions may move the end without adding bytes.
        if recovered.len() < bytes || !text.starts_with(&recovered) {
            return None;
        }
        if recovered == text {
            return Some(range);
        }
        bytes = recovered.len();
    }
    None
}
