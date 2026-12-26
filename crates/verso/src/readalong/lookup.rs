//! Which clip narrates a place in the book, ported from
//! `playbackcoordinator.lua`. Resolving a passage reads its text a character
//! at a time, so only the chapters at the place are tried, one clip per
//! passage, and of those only the passages whose extent can match.
//!
//! `extent` gives where the range of a passage's first clip can lie, `resolve`
//! the range itself; each gives none when the target can't be read.
//! `before(a, b)` says whether `a` precedes `b`.

use super::overlays::Overlays;
use super::resolver::{self, Extent};
use super::timeline::Timeline;
use crate::document::{CreDocument, Position, TextRange};
use std::cmp::Ordering::Less;

type Within<'a> = dyn Fn(usize) -> Option<Extent> + 'a;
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
    extent: &Within,
    resolve: &mut Resolve,
    before: &Before,
) -> Option<usize> {
    let after = |end: &Position| before(pointer, end) == Some(true);
    passages(timeline, spine, None).find(|&i| {
        extent(i).is_some_and(|e| e.end.is_none_or(|end| after(&end))) && resolve(i).is_some_and(|r| after(&r.end))
    })
}

/// Read from here: the first passage that shares text with the selection
/// `start..end`. Ranges are half-open, so touching an end doesn't count.
pub fn containing(
    timeline: &Timeline,
    (first, last): (Option<usize>, Option<usize>),
    (start, end): (&Position, &Position),
    extent: &Within,
    resolve: &mut Resolve,
    before: &Before,
) -> Option<usize> {
    if before(start, end) != Some(true) {
        return None;
    }
    let starts = |at: &Position| before(at, end) == Some(true);
    let ends = |at: &Position| before(start, at) == Some(true);
    passages(timeline, first, last).find(|&i| {
        extent(i).is_some_and(|e| starts(&e.start) && e.end.is_none_or(|l| ends(&l)))
            && resolve(i).is_some_and(|r| starts(&r.start) && ends(&r.end))
    })
}

/// The passage to start here: the first that ends after the top of `page`.
pub fn on_or_after_page(doc: &CreDocument, overlays: &Overlays, page: usize) -> Option<usize> {
    let top = doc.page_start(page)?;
    let spine = resolver::spine_index(&top);
    let extent = |i| resolver::extent(doc, overlays, i);
    let mut resolve = |i| resolver::passage(doc, overlays, i);
    let before = |a: &Position, b: &Position| doc.compare_positions(a, b).map(|o| o == Less);
    at_or_after(&overlays.timeline, spine, &top, &extent, &mut resolve, &before)
}

/// The passage to read a selection from.
pub fn selected(doc: &CreDocument, overlays: &Overlays, range: &TextRange) -> Option<usize> {
    let chapters = (resolver::spine_index(&range.start), resolver::spine_index(&range.end));
    let extent = |i| resolver::extent(doc, overlays, i);
    let mut resolve = |i| resolver::passage(doc, overlays, i);
    let before = |a: &Position, b: &Position| doc.compare_positions(a, b).map(|o| o == Less);
    containing(&overlays.timeline, chapters, (&range.start, &range.end), &extent, &mut resolve, &before)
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

    /// Another target bounds each passage but the last, 10 after its start.
    fn extent(i: usize, start: usize, last: usize) -> Option<Extent> {
        Some(Extent { start: at(start), end: (i < last).then(|| at(start + 10)) })
    }

    #[test]
    fn start_here_reads_only_passages_that_can_end_after_the_pointer() {
        // Passage i covers 10i..10i+5; the third can't be read.
        let timeline = timeline(&[0, 1, 2, 2, 3]);
        let tried = std::cell::RefCell::new(Vec::new());
        let mut resolve = |i: usize| {
            tried.borrow_mut().push(i);
            (i != 2).then(|| TextRange { start: at(10 * i), end: at(10 * i + 5) })
        };
        let within = |i| extent(i, 10 * i, 4);
        let mut find = |spine, pointer| {
            tried.borrow_mut().clear();
            let found = at_or_after(&timeline, spine, &at(pointer), &within, &mut resolve, &before);
            (found, tried.borrow().clone())
        };
        assert_eq!(find(Some(2), 20), (Some(3), vec![2, 3]));
        // Ends are exclusive: the third passage's limit is 30.
        assert_eq!(find(Some(2), 30), (Some(3), vec![3]));
        assert_eq!(find(Some(2), 35), (Some(4), vec![3, 4]));
        assert_eq!(find(Some(3), 45), (None, vec![4]));
        // An unknown chapter searches from the first clip.
        assert_eq!(find(None, 0), (Some(0), vec![0]));
    }

    #[test]
    fn read_from_here_needs_shared_text_within_the_selections_chapters() {
        let timeline = timeline(&[0, 1, 1, 2]);
        // 10..20, 20..30, 40..50, 60..70.
        let starts = [10, 20, 40, 60];
        let tried = std::cell::Cell::new(0);
        let mut resolve = |i: usize| {
            tried.set(tried.get() + 1);
            Some(TextRange { start: at(starts[i]), end: at(starts[i] + 10) })
        };
        let within = |i| extent(i, starts[i], 3);
        let mut find = |chapters: (usize, usize), a: usize, b: usize| {
            let chapters = (Some(chapters.0), Some(chapters.1));
            containing(&timeline, chapters, (&at(a), &at(b)), &within, &mut resolve, &before)
        };
        assert_eq!(find((0, 0), 12, 18), Some(0));
        assert_eq!(find((0, 1), 20, 25), Some(1));
        assert_eq!(find((0, 0), 5, 10), None);
        assert_eq!(find((1, 1), 30, 40), None);
        assert_eq!(find((1, 1), 39, 41), Some(2));
        assert_eq!(find((2, 2), 15, 65), Some(3));
        assert_eq!(find((1, 1), 25, 25), None);
        // Only the passage picked was read: none that ends before a selection
        // or starts after it.
        tried.set(0);
        assert_eq!(find((0, 2), 62, 65), Some(3));
        assert_eq!(find((0, 2), 35, 38), None);
        assert_eq!(tried.get(), 1);
    }
}
