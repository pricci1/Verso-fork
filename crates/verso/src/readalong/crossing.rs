//! Where a long passage breaks across pages, ported from KOReadalong's
//! `pageprogress.lua`: a turn happens at the share of the passage's characters
//! before each page break. The pages belong to one layout, so they are asked
//! for again after every relayout, and are unavailable during a preview.

use crate::document::{CreDocument, Position, TextRange};
use std::cmp::Ordering::Less;

const MAX_PAGE_BREAKS: usize = 128;

/// What the estimate needs of the open book.
pub trait Layout {
    fn page(&self, at: &Position) -> Option<usize>;
    fn page_start(&self, page: usize) -> Option<Position>;
    fn text(&self, range: &TextRange) -> Option<String>;
    fn before(&self, a: &Position, b: &Position) -> Option<bool>;
}

impl Layout for CreDocument {
    fn page(&self, at: &Position) -> Option<usize> {
        self.position_page(at)
    }
    fn page_start(&self, page: usize) -> Option<Position> {
        CreDocument::page_start(self, page)
    }
    fn text(&self, range: &TextRange) -> Option<String> {
        self.range_text(range)
    }
    fn before(&self, a: &Position, b: &Position) -> Option<bool> {
        self.compare_positions(a, b).map(|o| o == Less)
    }
}

/// The pages a passage shows on.
#[derive(Clone, Debug, PartialEq)]
pub struct Pages {
    pub first: usize,
    pub last: usize,
    /// The share of the passage's characters at which each further page
    /// begins; empty when it can't be estimated, which leaves the turn to the
    /// passage's end.
    pub breaks: Vec<(f64, usize)>,
}

impl Pages {
    pub fn contains(&self, page: usize) -> bool {
        (self.first..=self.last).contains(&page)
    }

    /// The page to show once `crossed` of the breaks have passed.
    pub fn target(&self, crossed: usize) -> usize {
        crossed.min(self.breaks.len()).checked_sub(1).map_or(self.first, |i| self.breaks[i].1)
    }
}

/// None without a layout to measure.
pub fn pages(book: &impl Layout, range: &TextRange) -> Option<Pages> {
    let first = book.page(&range.start)?;
    let last = book.page(&range.end)?;
    if last < first {
        return None;
    }
    let breaks = breaks(book, range, first, last);
    // The range's end is exclusive: a page holding only it shows none of it.
    let last = breaks.as_ref().map_or(last, |b| b.last().map_or(first, |&(_, page)| page));
    Some(Pages { first, last, breaks: breaks.unwrap_or_default() })
}

fn breaks(book: &impl Layout, range: &TextRange, first: usize, last: usize) -> Option<Vec<(f64, usize)>> {
    if first == last {
        return Some(Vec::new());
    }
    if last - first > MAX_PAGE_BREAKS {
        return None;
    }
    let text = book.text(range)?;
    if text.trim().is_empty() {
        return None;
    }
    // Characters, not bytes: accented and CJK text must not move the turn.
    let total = text.chars().count();
    let mut breaks = Vec::new();
    let (mut previous, mut counted) = (range.start.clone(), 0);
    for page in first + 1..=last {
        let pointer = book.page_start(page)?;
        if !book.before(&previous, &pointer)? {
            return None;
        }
        if !book.before(&pointer, &range.end)? {
            break;
        }
        let prefix = book.text(&TextRange { start: range.start.clone(), end: pointer.clone() })?;
        let count = prefix.chars().count();
        if !text.starts_with(&prefix) || count < counted || count > total {
            return None;
        }
        if count < total {
            breaks.push((count as f64 / total as f64, page));
        }
        (previous, counted) = (pointer, count);
    }
    Some(breaks)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ten characters in thirteen bytes; positions are byte offsets.
    const TEXT: &str = "é漢abcdefgh";

    struct Book {
        page_starts: Vec<usize>,
        /// Replaces the text before a page break.
        prefix: Option<&'static str>,
    }

    fn at(n: usize) -> Position {
        Position(n.to_string())
    }

    fn offset(p: &Position) -> usize {
        p.0.parse().unwrap()
    }

    impl Layout for Book {
        fn page(&self, at: &Position) -> Option<usize> {
            self.page_starts.iter().rposition(|&start| offset(at) >= start)
        }
        fn page_start(&self, page: usize) -> Option<Position> {
            self.page_starts.get(page).map(|&n| at(n))
        }
        fn text(&self, range: &TextRange) -> Option<String> {
            match self.prefix {
                Some(bad) if offset(&range.end) < TEXT.len() => Some(bad.into()),
                _ => Some(TEXT[offset(&range.start)..offset(&range.end)].into()),
            }
        }
        fn before(&self, a: &Position, b: &Position) -> Option<bool> {
            Some(offset(a) < offset(b))
        }
    }

    fn whole() -> TextRange {
        TextRange { start: at(0), end: at(TEXT.len()) }
    }

    #[test]
    fn breaks_fall_at_shares_of_the_characters() {
        // After two and eight characters.
        let book = Book { page_starts: vec![0, 5, 11], prefix: None };
        let found = pages(&book, &whole()).unwrap();
        assert_eq!(found, Pages { first: 0, last: 2, breaks: vec![(0.2, 1), (0.8, 2)] });
        assert_eq!([0, 1, 2, 3].map(|crossed| found.target(crossed)), [0, 1, 2, 2]);

        // A page starting at the range's exclusive end shows none of it.
        let book = Book { page_starts: vec![0, 5, 13], prefix: None };
        let found = pages(&book, &whole()).unwrap();
        assert_eq!(found, Pages { first: 0, last: 1, breaks: vec![(0.2, 1)] });
        assert!(found.contains(1) && !found.contains(2));
    }

    #[test]
    fn layout_that_does_not_add_up_keeps_the_first_page() {
        let first_page_only = Some(Pages { first: 0, last: 2, breaks: vec![] });
        for bad in ["not a prefix", "é漢abcdefghoutside"] {
            let book = Book { page_starts: vec![0, 5, 11], prefix: Some(bad) };
            assert_eq!(pages(&book, &whole()), first_page_only, "{bad}");
            assert_eq!(pages(&book, &whole()).unwrap().target(1), 0);
        }
        // Page starts out of order.
        let book = Book { page_starts: vec![0, 11, 5], prefix: None };
        assert_eq!(pages(&book, &whole()), first_page_only);
        assert_eq!(pages(&Book { page_starts: vec![], prefix: None }, &whole()), None, "no layout");
    }
}
