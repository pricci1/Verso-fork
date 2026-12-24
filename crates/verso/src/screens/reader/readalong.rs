//! Read along on the reader's side: detection, the mark, Follow and Browsing,
//! and the requests to `verso-book` (clips, passages, rectangles) and to
//! `verso-readalong` (playback), after KOReadalong's `main.lua`.
//!
//! Detection is one shot, after the first page presents. Each opening owns its
//! result channel, so a closed book cannot deliver a toast to the next book.
//! The parsed overlays and the playback session move to the new reader when
//! the screen turns (`Carried`).
//!
//! Narration geometry is keyed to the presented page and never enters the
//! page cache or the annotation store. A passage keeps its mark until the
//! next one's is known, so each change refreshes once; a Follow turn fetches
//! the mark first and draws it with the new page.

use super::{EventCx, Overlay, Reader};
use crate::document::thread::{Command, Passage, ReadAlongQuery, ReadAlongResult};
use crate::document::{TextLine, TextRange};
use crate::geom::Rect;
use crate::library::format::BookFormat;
use crate::platform::RefreshMode;
use crate::readalong::coordinator::State;
use crate::readalong::overlays::{self, DeclaredOverlay, Overlays};
use crate::readalong::worker::{Request, Session, Update};
use crate::store::NarrationMark;
use std::rc::Rc;
use std::sync::{Arc, mpsc};

pub(super) type Detection = mpsc::Receiver<Result<Option<Overlays>, ()>>;

type Boxes = Vec<(Rect, Option<TextLine>)>;

/// The passage (its first clip), layout generation and page of a mark.
type Key = (usize, u64, usize);

/// What the next reader of the same opening takes over when the screen
/// turns, so playback goes on and the book isn't detected again (R44, R45).
#[derive(Clone, Default)]
pub struct Carried {
    detection: Option<Rc<Detection>>,
    /// Detection has been started.
    checked: bool,
    pub(super) overlays: Option<Arc<Overlays>>,
    pub(super) session: Option<Rc<Session>>,
    /// Errors already shown.
    errors: u64,
    /// Follow is suspended.
    pub(super) browsing: bool,
}

impl PartialEq for Carried {
    fn eq(&self, other: &Self) -> bool {
        let same = |a: Option<*const ()>, b: Option<*const ()>| a == b;
        let session = |c: &Self| c.session.as_ref().map(|s| Rc::as_ptr(s).cast());
        let overlays = |c: &Self| c.overlays.as_ref().map(|o| Arc::as_ptr(o).cast());
        same(session(self), session(other)) && same(overlays(self), overlays(other)) && self.browsing == other.browsing
    }
}

impl Eq for Carried {}

impl std::fmt::Debug for Carried {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Carried").field("browsing", &self.browsing).finish_non_exhaustive()
    }
}

/// The passage being narrated, as `verso-book` read it in one layout.
struct Located {
    passage: usize,
    generation: u64,
    /// None when its text can't be read: no mark, and nothing to follow.
    data: Option<Passage>,
}

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Passage(usize, u64),
    Rects(Key),
}

impl Ask {
    fn generation(self) -> u64 {
        match self {
            Self::Passage(_, generation) | Self::Rects((_, generation, _)) => generation,
        }
    }
}

#[derive(Default)]
pub(super) struct ReadAlong {
    pub(super) book: Carried,
    /// What playback last reported.
    pub(super) update: Update,
    located: Option<Located>,
    /// The mark request under way, and its ID.
    asked: Option<(u64, Ask)>,
    rects: Option<(Key, Boxes)>,
    marks: Vec<Rect>,
    /// The generation and page the marks belong to.
    marked: Option<(u64, usize)>,
    /// The page a Follow turn is going to: any other turn is the reader's.
    follow_to: Option<usize>,
    /// Return to narration was chosen and its turn hasn't been made.
    returning: bool,
    /// The Start here or Read from here lookup under way, and its generation.
    finding: Option<(u64, u64)>,
    next_id: u64,
}

/// Playing, paused or between two files.
fn engaged(state: State) -> bool {
    matches!(state, State::Loading | State::Playing | State::Paused | State::Stopping)
}

impl Reader {
    /// The page on screen in a full layout, as (generation, number).
    fn settled_page(&self) -> Option<(u64, usize)> {
        self.shown
            .as_ref()
            .filter(|p| p.generation == self.cache.generation && !self.trying && !self.laying_out)
            .map(|p| (p.generation, p.number))
    }

    /// Brings the mark and Follow up to date with playback and the page.
    pub(super) fn update_narration(&mut self, cx: &mut EventCx) {
        let Some(session) = self.narration.book.session.clone() else { return };
        // Asked first: once answered, the update copied next includes the answer.
        let waiting = session.pending();
        self.narration.update = session.update();
        let status = self.narration.update.status.clone();
        if status.errors != self.narration.book.errors {
            self.narration.book.errors = status.errors;
            if let Some(error) = &status.error {
                match status.state {
                    State::Error => {
                        cx.toast(format!("Read along stopped: {error}. Reopen the book to try again."), None)
                    }
                    _ => cx.toast(error.clone(), None),
                }
            }
        }
        if !engaged(status.state) {
            // Stop, the end and errors go back to following.
            self.narration.book.browsing = false;
            self.narration.returning = false;
            self.narration.follow_to = None;
        }
        let active = self
            .narration
            .book
            .overlays
            .as_ref()
            .zip(status.clip.filter(|_| status.narrating()))
            .map(|(o, clip)| o.timeline.passage(clip));
        let generation = self.cache.generation;
        if self.narration.located.as_ref().is_some_and(|l| Some(l.passage) != active || l.generation != generation) {
            self.narration.located = None;
        }
        let page = self.settled_page();
        if active.is_none() || page.is_some() && self.narration.marked != page {
            self.show_marks(Vec::new(), cx);
        }
        let Some(passage) = active else {
            self.narration.asked = None;
            self.narration.rects = None;
            return;
        };
        if page.is_none() {
            return;
        }
        let Some(located) = &self.narration.located else {
            self.ask(Ask::Passage(passage, generation));
            return;
        };
        let Some(data) = &located.data else {
            self.show_marks(Vec::new(), cx);
            return;
        };
        let range = data.range.clone();
        // Following, the mark stays until the worker has the crossing times:
        // the passage may start on another page.
        if waiting && !self.narration.book.browsing {
            return;
        }
        if let Some(goal) = self.follow_goal() {
            // The mark first, so that the new page shows with it.
            if !self.narration.rects.as_ref().is_some_and(|(key, _)| *key == (passage, generation, goal)) {
                self.ask_rects((passage, generation, goal), range);
                return;
            }
            self.narration.returning = false;
            self.narration.follow_to = Some(goal);
            self.go_to_part(goal, 0, false, true, cx);
        }
        // A cached page is already shown.
        let Some((generation, shown)) = self.settled_page() else { return };
        if self.narration.follow_to.is_some_and(|goal| goal != shown) {
            return;
        }
        let key = (passage, generation, shown);
        match &self.narration.rects {
            Some((at, boxes)) if *at == key => {
                let boxes = boxes.clone();
                self.show_marks(boxes, cx);
            }
            _ => self.ask_rects(key, range),
        }
    }

    /// The page Follow should turn to now.
    fn follow_goal(&mut self) -> Option<usize> {
        let narration = &self.narration;
        if narration.book.browsing && !narration.returning {
            return None;
        }
        let settled = matches!(self.overlay, Overlay::None)
            && self.selection.selected.is_none()
            && !self.selection.extending
            && !self.pending_turn
            && self.jump == 0
            && self.layout_at.is_none()
            && self.shown.as_ref().is_some_and(|p| self.is_target(p));
        if !settled {
            return None;
        }
        let current = self.shown.as_ref()?.number;
        let pages = narration.located.as_ref()?.data.as_ref()?.pages.as_ref()?;
        let target = pages.target(narration.update.crossed);
        if target == current {
            self.narration.returning = false;
            return None;
        }
        // A reader who turned ahead within the passage isn't pulled back.
        if !narration.returning && pages.contains(current) && target < current {
            return None;
        }
        Some(target)
    }

    fn ask(&mut self, ask: Ask) {
        if self.narration.asked.is_some_and(|(_, asked)| asked == ask) {
            return;
        }
        let Some(overlays) = self.narration.book.overlays.clone() else { return };
        let Ask::Passage(clip, generation) = ask else { return };
        let id = self.next_narration_id();
        self.narration.asked = Some((id, ask));
        self.worker.send(Command::ReadAlong { generation, id, query: ReadAlongQuery::Passage { overlays, clip } });
    }

    fn ask_rects(&mut self, key: Key, range: TextRange) {
        let ask = Ask::Rects(key);
        if self.narration.asked.is_some_and(|(_, asked)| asked == ask) {
            return;
        }
        let id = self.next_narration_id();
        self.narration.asked = Some((id, ask));
        let (_, generation, page) = key;
        self.worker.send(Command::ReadAlong { generation, id, query: ReadAlongQuery::PassageRects { page, range } });
    }

    fn next_narration_id(&mut self) -> u64 {
        self.narration.next_id += 1;
        self.narration.next_id
    }

    pub(super) fn narration_reply(&mut self, generation: u64, id: u64, result: ReadAlongResult, cx: &mut EventCx) {
        if generation != self.cache.generation {
            return;
        }
        if let ReadAlongResult::Found(found) = result {
            if self.narration.finding.take_if(|(asked, _)| *asked == id).is_some() {
                match found {
                    Some(clip) => self.start_narration(clip),
                    None => cx.toast("No narration here", None),
                }
            }
        } else if let Some((_, ask)) = self.narration.asked.take_if(|(asked, _)| *asked == id) {
            match (ask, result) {
                (Ask::Passage(passage, generation), ReadAlongResult::Passage(data)) => {
                    self.send_crossings(passage, data.as_ref());
                    self.narration.located = Some(Located { passage, generation, data });
                }
                (Ask::Rects(key), ReadAlongResult::PassageRects(boxes)) => {
                    self.narration.rects = Some((key, boxes.unwrap_or_default()));
                }
                _ => {}
            }
        }
        self.update_narration(cx);
    }

    /// The audio times at which the passage reaches further pages.
    fn send_crossings(&self, passage: usize, data: Option<&Passage>) {
        let Some((session, overlays)) = self.narration.book.session.as_ref().zip(self.narration.book.overlays.as_ref())
        else {
            return;
        };
        let (begin, end) = overlays.timeline.passage_span(passage);
        let times = data
            .and_then(|d| d.pages.as_ref())
            .map_or(Vec::new(), |p| p.breaks.iter().map(|(share, _)| begin + share * (end - begin)).collect());
        session.send(Request::Crossings { passage, times });
    }

    fn show_marks(&mut self, boxes: Boxes, cx: &mut EventCx) {
        let thickness = cx.theme.mm(0.2).max(1);
        let marks = match self.settings.narration_mark {
            NarrationMark::MarginBar if !boxes.is_empty() => {
                let font = self.settings.typography.font_px(cx.theme.dpi);
                let side = self.settings.page_layout.geometry(self.screen.w, self.screen.h, cx.theme.dpi, font).side;
                // Anchor to the margin, not the first glyph of an indented line.
                let edge = boxes.iter().map(|(r, _)| r.x).min().unwrap_or(side).min(side);
                let gap = cx.theme.mm(1.0).max(1).min(edge - thickness);
                let top = boxes.iter().map(|(r, _)| r.y).min().unwrap();
                let bottom = boxes.iter().map(|(r, _)| r.bottom()).max().unwrap();
                if gap < 0 { Vec::new() } else { vec![Rect::new(edge - gap - thickness, top, thickness, bottom - top)] }
            }
            NarrationMark::Underline => boxes
                .iter()
                .filter_map(|(r, line)| crate::annotations::Style::Underline.line(*r, thickness, *line, true))
                .collect(),
            _ => Vec::new(),
        };
        self.narration.marked = self.settled_page();
        if marks != self.narration.marks {
            let old = &self.narration.marks;
            for &rect in old.iter().filter(|r| !marks.contains(r)).chain(marks.iter().filter(|r| !old.contains(r))) {
                cx.refresh(rect, RefreshMode::Ui);
            }
            self.narration.marks = marks;
        }
    }

    /// The marks to draw over the page `(generation, number)`.
    pub(super) fn narration_marks(&self, page: (u64, usize)) -> &[Rect] {
        if self.narration.marked == Some(page) { &self.narration.marks } else { &[] }
    }

    /// Called before a different page is shown: a turn or jump that Follow
    /// didn't ask for suspends it.
    pub(super) fn narration_turns_to(&mut self, generation: u64, number: usize) {
        let asked = self.narration.follow_to.take();
        let Some(previous) = self.shown.as_ref() else { return };
        // A relayout renumbers pages; that isn't a turn.
        if previous.generation != generation || previous.number == number || asked == Some(number) {
            return;
        }
        if !engaged(self.narration.update.status.state) {
            return;
        }
        // Reading ahead within the passage being narrated keeps following.
        let ahead = self
            .narration
            .located
            .as_ref()
            .filter(|l| l.generation == generation)
            .and_then(|l| l.data.as_ref()?.pages.as_ref())
            .is_some_and(|p| p.contains(previous.number) && p.contains(number) && number > previous.number);
        if self.narration.book.browsing || !ahead {
            self.narration.book.browsing = true;
            self.narration.returning = false;
        }
    }

    pub(super) fn narration_busy(&self) -> bool {
        let generation = self.cache.generation;
        self.narration.asked.is_some_and(|(_, ask)| ask.generation() == generation)
            || self.narration.finding.is_some_and(|(_, asked)| asked == generation)
            || self
                .narration
                .book
                .session
                .as_ref()
                .is_some_and(|s| s.pending() || matches!(s.update().status.state, State::Loading | State::Stopping))
    }

    /// The playback session, started at the first use.
    fn session(&mut self) -> Option<Rc<Session>> {
        if self.narration.book.session.is_none() {
            let (path, overlays) = self.book_path.clone().zip(self.narration.book.overlays.clone())?;
            match Session::new(path, self.store.readalong_cache(), overlays, self.worker.waker()) {
                Ok(session) => self.narration.book.session = Some(Rc::new(session)),
                Err(e) => log::error!("starting read-along: {e}"),
            }
        }
        self.narration.book.session.clone()
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    fn start_narration(&mut self, clip: usize) {
        self.narration.book.browsing = false;
        self.narration.returning = false;
        self.narration.follow_to = None;
        if let Some(session) = self.session() {
            session.send(Request::Start(clip));
        }
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    fn find(&mut self, query: impl FnOnce(Arc<Overlays>, usize) -> ReadAlongQuery) {
        let Some(((generation, page), overlays)) = self.settled_page().zip(self.narration.book.overlays.clone()) else {
            return;
        };
        let id = self.next_narration_id();
        self.narration.finding = Some((id, generation));
        self.worker.send(Command::ReadAlong { generation, id, query: query(overlays, page) });
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    /// Start here: the first passage at or after the top of the page.
    pub(super) fn narrate_from_page(&mut self) {
        self.find(|overlays, page| ReadAlongQuery::FindOnPage { overlays, page });
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    /// Read from here: the passage holding `range`.
    pub(super) fn narrate_from_selection(&mut self, range: TextRange) {
        self.find(|overlays, _| ReadAlongQuery::FindSelected { overlays, range });
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    /// Play, Pause, or Start here when nothing is loaded.
    pub(super) fn toggle_playback(&mut self) {
        match (&self.narration.book.session, self.narration.update.status.state) {
            (Some(session), State::Playing) => session.send(Request::Pause),
            (Some(session), State::Paused) => session.send(Request::Resume),
            (_, State::Idle | State::Ended) => self.narrate_from_page(),
            _ => {}
        }
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    pub(super) fn narration_request(&self, request: Request) {
        if let Some(session) = &self.narration.book.session {
            session.send(request);
        }
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    pub(super) fn can_return_to_narration(&self) -> bool {
        self.narration.book.browsing && self.narration.located.as_ref().is_some_and(|l| l.data.is_some())
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    /// Follow on/off. Turning it on returns to the narration.
    pub(super) fn toggle_follow(&mut self) {
        if self.narration.book.browsing {
            self.return_to_narration();
        } else if engaged(self.narration.update.status.state) {
            self.narration.book.browsing = true;
        }
    }

    #[allow(dead_code)] // The narration bar calls this in the next commit.
    pub(super) fn return_to_narration(&mut self) {
        self.narration.book.browsing = false;
        self.narration.returning = true;
    }

    /// Sleep ends narration and removes the extracted audio.
    pub(super) fn sleep_narration(&mut self) {
        self.narration_request(Request::Release);
        self.narration.book.browsing = false;
        self.narration.returning = false;
        self.narration.finding = None;
    }

    /// Closing the book ends narration.
    pub(super) fn end_narration(&mut self) {
        self.narration = ReadAlong::default();
    }

    /// What the reader rebuilt after the screen turns takes over.
    pub fn carry_narration(&self) -> Carried {
        self.narration.book.clone()
    }

    pub fn adopt_narration(&mut self, carried: Carried) {
        if let Some(session) = &carried.session {
            self.narration.update = session.update();
        }
        self.narration.book = carried;
    }

    pub(super) fn detect_overlays(&mut self) {
        if std::mem::replace(&mut self.narration.book.checked, true) {
            return;
        }
        let Some(path) = self.book_path.as_ref().filter(|p| BookFormat::from_path(p) == Some(BookFormat::Epub)) else {
            return;
        };
        let path = path.clone();
        let wake = self.worker.waker();
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new().name("verso-overlays".into()).spawn(move || {
            let result = match overlays::load(&path) {
                Ok(overlays) => Ok(overlays),
                Err(error) if error.is::<DeclaredOverlay>() => {
                    log::warn!("read-along detection failed: {error:#}");
                    Err(())
                }
                Err(_) => Ok(None),
            };
            if tx.send(result).is_ok() {
                wake.wake();
            }
        }) {
            Ok(_) => self.narration.book.detection = Some(Rc::new(rx)),
            Err(error) => log::warn!("couldn't start read-along detection: {error}"),
        }
    }

    pub(super) fn receive_overlays(&mut self, cx: &mut EventCx) {
        let Some(rx) = &self.narration.book.detection else { return };
        let result = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            result => result.ok(),
        };
        self.narration.book.detection = None;
        let overlays = match result {
            Some(Ok(Some(overlays))) => overlays,
            Some(Err(())) => {
                cx.toast("Read along is unavailable", None);
                return;
            }
            _ => return,
        };
        let count = overlays.skipped_clips;
        let unavailable = overlays.timeline.is_empty();
        let label = if unavailable { "Read along is unavailable" } else { "Read along" };
        if count > 0 {
            let noun = if count == 1 { "clip" } else { "clips" };
            cx.toast(format!("{label} · Skipped {count} invalid {noun}"), None);
        } else if unavailable {
            cx.toast(label, None);
        }
        if !unavailable {
            self.narration.book.overlays = Some(Arc::new(overlays));
        }
    }
}
