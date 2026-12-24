//! Which clip narrates a place in the book, ported from
//! `playbackcoordinator.lua`. Resolving a passage is slow, so only the
//! chapters at the place are tried, one clip per passage.
//!
//! `resolve` gives the range of a passage's first clip, or none when its
//! target can't be read; `before(a, b)` says whether `a` precedes `b`.

use super::overlays::Overlays;
use super::resolver;
use super::timeline::Timeline;
use crate::document::{CreDocument, Position, TextRange};
use std::cmp::Ordering::Less;

type Resolve<'a> = dyn FnMut(usize) -> Option<TextRange> + 'a;
type Before<'a> = dyn Fn(&Position, &Position) -> Option<bool> + 'a;

/// The first clip of each passage in the chapters `first..=last`; an end that
/// is unknown leaves that side open.
fn passages(timeline: &Timeline, first: Option<usize>, last: Option<usize>) -> impl Iterator<Item = usize> {
    timeline.clips.iter().enumerate().filter_map(move |(i, clip)| {
        let within = first.is_none_or(|f| clip.spine_index >= f) && last.is_none_or(|l| clip.spine_index <= l);
        (within && timeline.passage(i) == i).then_some(i)
    })
}

/// Start here: the first passage that ends after `pointer`, in chapter `spine`
/// or a later one.
pub fn at_or_after(
    timeline: &Timeline,
    spine: Option<usize>,
    pointer: &Position,
    resolve: &mut Resolve,
    before: &Before,
) -> Option<usize> {
    passages(timeline, spine, None).find(|&i| resolve(i).is_some_and(|r| before(pointer, &r.end) == Some(true)))
}

/// Read from here: the first passage that shares text with the selection
/// `start..end`. Ranges are half-open, so touching an end doesn't count.
pub fn containing(
    timeline: &Timeline,
    (first, last): (Option<usize>, Option<usize>),
    (start, end): (&Position, &Position),
    resolve: &mut Resolve,
    before: &Before,
) -> Option<usize> {
    if before(start, end) != Some(true) {
        return None;
    }
    passages(timeline, first, last).find(|&i| {
        resolve(i).is_some_and(|r| before(start, &r.end) == Some(true) && before(&r.start, end) == Some(true))
    })
}

/// The passage to start here: the first that ends after the top of `page`.
pub fn on_or_after_page(doc: &CreDocument, overlays: &Overlays, page: usize) -> Option<usize> {
    let top = doc.page_start(page)?;
    let spine = resolver::spine_index(&top);
    let mut resolve = |i| resolver::passage(doc, overlays, i);
    let before = |a: &Position, b: &Position| doc.compare_positions(a, b).map(|o| o == Less);
    at_or_after(&overlays.timeline, spine, &top, &mut resolve, &before)
}

/// The passage to read a selection from.
pub fn selected(doc: &CreDocument, overlays: &Overlays, range: &TextRange) -> Option<usize> {
    let chapters = (resolver::spine_index(&range.start), resolver::spine_index(&range.end));
    let mut resolve = |i| resolver::passage(doc, overlays, i);
    let before = |a: &Position, b: &Position| doc.compare_positions(a, b).map(|o| o == Less);
    containing(&overlays.timeline, chapters, (&range.start, &range.end), &mut resolve, &before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readalong::overlays::Clip;

    fn at(n: usize) -> Position {
        Position(n.to_string())
    }

    fn before(a: &Position, b: &Position) -> Option<bool> {
        Some(a.0.parse::<usize>().ok()? < b.0.parse::<usize>().ok()?)
    }

    fn timeline(chapters: &[usize]) -> Timeline {
        let clips = chapters.iter().enumerate().map(|(i, &spine_index)| Clip {
            text_path: format!("{spine_index}.xhtml"),
            text_fragment: i.to_string(),
            spine_index,
            audio_path: "a.wav".into(),
            clip_begin: i as f64,
            clip_end: i as f64 + 1.0,
        });
        Timeline::new(clips.collect()).unwrap()
    }

    #[test]
    fn start_here_tries_only_later_chapters_and_skips_unreadable_passages() {
        // Passage i covers 10i..10i+5; the third can't be read.
        let timeline = timeline(&[0, 1, 2, 2, 3]);
        let tried = std::cell::RefCell::new(Vec::new());
        let mut resolve = |i: usize| {
            tried.borrow_mut().push(i);
            (i != 2).then(|| TextRange { start: at(10 * i), end: at(10 * i + 5) })
        };
        assert_eq!(at_or_after(&timeline, Some(2), &at(20), &mut resolve, &before), Some(3));
        assert_eq!(*tried.borrow(), [2, 3]);
        // Its end is exclusive.
        assert_eq!(at_or_after(&timeline, Some(2), &at(35), &mut resolve, &before), Some(4));
        assert_eq!(at_or_after(&timeline, Some(3), &at(45), &mut resolve, &before), None);
        // An unknown chapter searches from the first clip.
        assert_eq!(at_or_after(&timeline, None, &at(0), &mut resolve, &before), Some(0));
    }

    #[test]
    fn read_from_here_needs_shared_text_within_the_selections_chapters() {
        let timeline = timeline(&[0, 1, 1, 2]);
        // 10..20, 20..30, 40..50, 60..70.
        let starts = [10, 20, 40, 60];
        let mut resolve = |i: usize| Some(TextRange { start: at(starts[i]), end: at(starts[i] + 10) });
        let mut find = |chapters: (usize, usize), a: usize, b: usize| {
            let chapters = (Some(chapters.0), Some(chapters.1));
            containing(&timeline, chapters, (&at(a), &at(b)), &mut resolve, &before)
        };
        assert_eq!(find((0, 0), 12, 18), Some(0));
        assert_eq!(find((0, 1), 20, 25), Some(1));
        assert_eq!(find((0, 0), 5, 10), None);
        assert_eq!(find((1, 1), 30, 40), None);
        assert_eq!(find((1, 1), 39, 41), Some(2));
        assert_eq!(find((2, 2), 15, 65), Some(3));
        assert_eq!(find((1, 1), 25, 25), None);
    }
}
