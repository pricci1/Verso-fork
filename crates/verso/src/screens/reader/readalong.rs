//! Read along on the reader's side: detection, the mark, Follow and Browsing,
//! and the requests to `verso-book` (clips, passages, rectangles) and to
//! `verso-readalong` (playback), after KOReadalong's `main.lua`.
//!
//! Detection is one shot, after the first page presents. Each opening owns its
//! result channel, so a closed book cannot deliver a toast to the next book.
//! The parsed overlays and the playback session move to the new reader when
//! the screen turns (`Carried`).
//!
//! The listening place is confirmed here, where the passage's XPointers are
//! known: a playback position inside the clip of a passage `verso-book` has
//! read. It goes to the position writer at once when paused, else once per
//! `SAVE_EVERY` period of playback, and at sleep, close and quit with the
//! player's position now. Under another screen the reader hears nothing from
//! `verso-book`, so there, and on leaving, a passage it hasn't read saves
//! without XPointers.
//!
//! Narration geometry is keyed to the presented page and never enters the
//! page cache or the annotation store. A passage keeps its mark until the
//! next one's is known, so each change refreshes once; a Follow turn fetches
//! the mark first and draws it with the new page.

use super::narration_bar::{self, BarEvent, BarState, NarrationBar, Panel, View};
use super::narration_prompt::{NarrationPrompt, notice_text};
use super::{EventCx, Overlay, Reader};
use crate::document::thread::{Command, Passage, ReadAlongQuery, ReadAlongResult};
use crate::document::{Position, TextLine, TextRange};
use crate::geom::Rect;
use crate::library::format::BookFormat;
use crate::page_layout::PageLayout;
use crate::platform::RefreshMode;
use crate::readalong::coordinator::{State, Status};
use crate::readalong::overlays::{self, DeclaredOverlay, Overlays};
use crate::readalong::place::{Change, Narration, Place, SPEEDS};
use crate::readalong::worker::{Request, Session, Update};
use crate::store::NarrationMark;
use crate::ui::theme::Theme;
use std::rc::Rc;
use std::sync::{Arc, mpsc};

pub(super) type Detection = mpsc::Receiver<Result<Option<Overlays>, ()>>;

type Boxes = Vec<(Rect, Option<TextLine>)>;

const SEEK_SECONDS: f64 = 15.0;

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
    /// The narration bar, while open.
    pub(super) bar: Option<BarState>,
    /// The listening place in the book's record.
    pub(super) saved: Option<Place>,
    /// None is 1×.
    speed: Option<f64>,
}

impl PartialEq for Carried {
    fn eq(&self, other: &Self) -> bool {
        let same = |a: Option<*const ()>, b: Option<*const ()>| a == b;
        let session = |c: &Self| c.session.as_ref().map(|s| Rc::as_ptr(s).cast());
        let overlays = |c: &Self| c.overlays.as_ref().map(|o| Arc::as_ptr(o).cast());
        same(session(self), session(other))
            && same(overlays(self), overlays(other))
            && (self.browsing, self.bar) == (other.browsing, other.bar)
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
    /// The page a Follow turn is going to, and whether it leaves the page
    /// that was showing the narration; any other turn is the reader's.
    follow_to: Option<(usize, bool)>,
    /// The (generation, page) that showed the narration at the last look, so
    /// a turn from it is playback's and no jump.
    in_step: Option<(u64, usize)>,
    /// Return to narration was chosen and its turn hasn't been made.
    returning: bool,
    /// The Start here, Read from here or Start over lookup under way: its ID,
    /// generation, and whether it is Start over.
    finding: Option<(u64, u64, bool)>,
    /// Resume's read of the saved passage: its ID and generation.
    resuming: Option<(u64, u64)>,
    /// A confirmed place not yet written.
    confirmed: Option<Place>,
    /// The playback period in which the place was last written.
    written: Option<u64>,
    /// Updates answering less than this request predate a start, seek or stop.
    floor: u64,
    next_id: u64,
    pub(super) controls: NarrationBar,
    /// What the bar last showed, to redraw it only on a change.
    drawn: Option<Summary>,
    /// The worker reports each second.
    watching: bool,
}

/// What of the bar can change.
#[derive(PartialEq)]
enum Summary {
    Expanded([String; 2], State, [bool; 3], Option<f64>, Option<Panel>),
    Folded(crate::gfx::Icon, String),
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
            .filter(|p| p.generation == self.cache.generation && !self.layout.busy() && !self.layout.trying())
            .map(|p| (p.generation, p.number))
    }

    /// Brings the mark, Follow and the bar up to date with playback and the
    /// page.
    pub(super) fn update_narration(&mut self, cx: &mut EventCx) {
        self.follow_playback(cx);
        self.tend_bar(cx);
    }

    fn follow_playback(&mut self, cx: &mut EventCx) {
        let Some(session) = self.narration.book.session.clone() else { return };
        // Asked first: once answered, the update copied next includes the answer.
        let waiting = session.pending();
        self.narration.update = session.update();
        let status = self.narration.update.status.clone();
        if status.errors != self.narration.book.errors {
            self.narration.book.errors = status.errors;
            if let Some(notice) = &status.error {
                let error = notice_text(notice, cx.l10n);
                let failed = matches!(status.state, State::Error | State::Idle);
                // Something already open over the page stays.
                if failed && matches!(self.overlay, Overlay::None) {
                    let over = status.state == State::Error;
                    let prompt = NarrationPrompt::new(cx.theme, self.screen, &error, over, cx.l10n);
                    self.overlay = Overlay::Narration(Box::new(prompt));
                    cx.redraw();
                } else {
                    cx.toast(error, None);
                }
            }
        }
        if !engaged(status.state) {
            // Stop, the end and errors go back to following.
            self.narration.book.browsing = false;
            self.narration.returning = false;
            self.narration.follow_to = None;
            self.narration.in_step = None;
        }
        // The saved place stays as it was.
        if status.state == State::Error {
            self.narration.confirmed = None;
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
        self.confirm_place(&self.narration.update.clone(), false);
        self.write_due_place();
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
            let in_step =
                !self.narration.returning && self.settled_page().is_some_and(|at| self.narration.in_step == Some(at));
            self.narration.returning = false;
            self.narration.follow_to = Some((goal, in_step));
            self.go_to_part(goal, 0, false, true, cx);
        }
        // A cached page is already shown.
        let Some((generation, shown)) = self.settled_page() else { return };
        if self.narration.follow_to.is_some_and(|(goal, _)| goal != shown) {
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
            && !self.covered
            && !self.card_visible()
            && self.selection.selected.is_none()
            && !self.selection.extending
            && !self.pending_turn
            && self.jump == 0
            && !self.layout.busy()
            && self.shown.as_ref().is_some_and(|p| self.is_target(p));
        if !settled {
            return None;
        }
        let (generation, current) = self.shown.as_ref().map(|p| (p.generation, p.number))?;
        let pages = narration.located.as_ref()?.data.as_ref()?.pages.as_ref()?;
        let target = pages.target(narration.update.crossed);
        if target == current {
            self.narration.returning = false;
            if self.narration.update.done >= self.narration.floor {
                self.narration.in_step = Some((generation, current));
            }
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
            if let Some((.., over)) = self.narration.finding.take_if(|(asked, ..)| *asked == id) {
                match found {
                    Some(clip) => {
                        if over {
                            self.clear_place();
                        }
                        self.start_narration(clip, None);
                    }
                    None => cx.toast(cx.l10n.t("readalong-nothing-here"), None),
                }
            }
        } else if self.narration.resuming.take_if(|(asked, _)| *asked == id).is_some() {
            if let ReadAlongResult::Passage(data) = result {
                self.resume_from(data);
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
            NarrationMark::MarginBar => self.margin_bars(&boxes, thickness, cx.theme),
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

    /// A bar in the margin beside the passage's lines, on each page of the
    /// screen that shows some: before them, or after them in a right-to-left
    /// book. None where the margin is too narrow to keep it off the text.
    fn margin_bars(&self, boxes: &Boxes, thickness: i32, t: &Theme) -> Vec<Rect> {
        let side = self.page_geometry(t.dpi).side;
        let (width, rtl) = (self.screen.w, self.book_rtl());
        // Where each page starts and ends, and where its text column does.
        let pages = if self.columns == 2 {
            let half_gutter = PageLayout::two_page_gutter(side, self.font_px()) / 2;
            let middle = width / 2;
            vec![(0, middle, side, middle - half_gutter), (middle, width, middle + half_gutter, width - side)]
        } else {
            vec![(0, width, side, width - side)]
        };
        pages
            .into_iter()
            .filter_map(|(from, to, start, end)| {
                let lines = boxes.iter().map(|(r, _)| r).filter(|r| (from..to).contains(&r.center().x));
                let top = lines.clone().map(|r| r.y).min()?;
                let bottom = lines.clone().map(|r| r.bottom()).max()?;
                // Anchor to the margin, not to where an indented or short line
                // begins or ends.
                let edge =
                    if rtl { lines.map(|r| r.right()).max()?.max(end) } else { lines.map(|r| r.x).min()?.min(start) };
                let room = if rtl { to - edge } else { edge - from };
                let gap = t.mm(1.0).max(1).min(room - thickness);
                let x = if rtl { edge + gap } else { edge - gap - thickness };
                (gap >= 0).then(|| Rect::new(x, top, thickness, bottom - top))
            })
            .collect()
    }

    /// The marks to draw over the page `(generation, number)`.
    pub(super) fn narration_marks(&self, page: (u64, usize)) -> &[Rect] {
        if self.narration.marked == Some(page) { &self.narration.marks } else { &[] }
    }

    /// Called before a different page is shown: a turn or jump that Follow
    /// didn't ask for suspends it. True when playback moved the reading on to
    /// this page from the one it was on, which is a page turn, not a jump.
    pub(super) fn narration_turns_to(&mut self, generation: u64, number: usize) -> bool {
        let asked = self.narration.follow_to.take();
        let Some(previous) = self.shown.as_ref() else { return false };
        // A relayout renumbers pages; that isn't a turn.
        if previous.generation != generation || previous.number == number {
            return false;
        }
        if let Some((goal, in_step)) = asked
            && goal == number
        {
            return in_step;
        }
        self.narration.in_step = None;
        if !engaged(self.narration.update.status.state) {
            return false;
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
        false
    }

    pub(super) fn narration_busy(&self) -> bool {
        let generation = self.cache.generation;
        self.narration.asked.is_some_and(|(_, ask)| ask.generation() == generation)
            || self.narration.finding.is_some_and(|(_, asked, _)| asked == generation)
            || self.narration.resuming.is_some_and(|(_, asked)| asked == generation)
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
            let (cache, speed) = (self.store.readalong_cache(), self.speed());
            match Session::new(path, cache, overlays, speed, self.worker.waker(), self.store.wifi()) {
                Ok(session) => {
                    self.narration.watching = false;
                    self.narration.book.session = Some(Rc::new(session));
                }
                Err(e) => log::error!("starting read-along: {e}"),
            }
        }
        self.narration.book.session.clone()
    }

    /// Plays clip `clip`, from `at` when resuming.
    fn start_narration(&mut self, clip: usize, at: Option<f64>) {
        self.narration.book.browsing = false;
        self.narration.returning = false;
        self.narration.follow_to = None;
        self.narration.resuming = None;
        // Where listening was, in case this start fails; the new place is
        // written as soon as it is confirmed.
        self.write_place();
        self.narration.written = None;
        if let Some(session) = self.session() {
            session.send(at.map_or(Request::Start(clip), |at| Request::ResumeAt(clip, at)));
            self.narration_moved();
        }
    }

    /// Playback was sent somewhere else: what it reported before is behind,
    /// and the turn that follows is a jump.
    fn narration_moved(&mut self) {
        self.narration.in_step = None;
        if let Some(session) = &self.narration.book.session {
            self.narration.floor = session.sent();
        }
    }

    fn find(&mut self, over: bool, query: impl FnOnce(Arc<Overlays>, usize) -> ReadAlongQuery) {
        let Some(((generation, page), overlays)) = self.settled_page().zip(self.narration.book.overlays.clone()) else {
            return;
        };
        let id = self.next_narration_id();
        self.narration.resuming = None;
        self.narration.finding = Some((id, generation, over));
        self.worker.send(Command::ReadAlong { generation, id, query: query(overlays, page) });
    }

    /// Start here: the first passage at or after the top of the page.
    pub(super) fn narrate_from_page(&mut self) {
        self.find(false, |overlays, page| ReadAlongQuery::FindOnPage { overlays, page });
    }

    /// Start over: the book's first passage, forgetting the place.
    fn narrate_from_start(&mut self) {
        self.find(true, |overlays, _| ReadAlongQuery::FindOnPage { overlays, page: 0 });
    }

    /// Resume: reads the saved clip's passage, to see that the text there is
    /// still what was saved. A stale place is dropped for Start here.
    fn resume_narration(&mut self) {
        let Some((place, overlays)) = self.narration.book.saved.clone().zip(self.narration.book.overlays.clone())
        else {
            return;
        };
        let Some(clip) = place.clip_in(&overlays) else {
            self.clear_place();
            return self.narrate_from_page();
        };
        let Some((generation, _)) = self.settled_page() else { return };
        let id = self.next_narration_id();
        self.narration.finding = None;
        self.narration.resuming = Some((id, generation));
        let clip = overlays.timeline.passage(clip);
        self.worker.send(Command::ReadAlong { generation, id, query: ReadAlongQuery::Passage { overlays, clip } });
    }

    fn resume_from(&mut self, passage: Option<Passage>) {
        let Some(place) = self.narration.book.saved.clone() else { return };
        // A place saved unread has no text to compare: the clips' hash and the
        // passage still being there do.
        let unread = <[Position; 2]>::default();
        if passage.is_some_and(|p| place.xpointers == unread || [p.range.start, p.range.end] == place.xpointers) {
            self.start_narration(place.clip, Some(place.audio_time));
        } else {
            self.clear_place();
            self.narrate_from_page();
        }
    }

    /// Takes `update`'s position as the listening place, or clears the place
    /// at the book's end. The passage's text is saved with it, so `verso-book`
    /// must have read the passage, unless `unread` allows saving without: it
    /// isn't heard from under another screen, and leaving can't wait for it.
    fn confirm_place(&mut self, update: &Update, unread: bool) {
        let status = &update.status;
        if update.done < self.narration.floor {
            return;
        }
        if status.state == State::Ended {
            return self.clear_place();
        }
        if !status.narrating() {
            return;
        }
        let Some((overlays, (clip, position))) =
            self.narration.book.overlays.as_ref().zip(status.clip.zip(status.position))
        else {
            return;
        };
        let passage = overlays.timeline.passage(clip);
        let range = match self.narration.located.as_ref().filter(|l| l.passage == passage) {
            Some(located) => located.data.as_ref().map(|d| d.range.clone()),
            None => unread.then(|| TextRange { start: Position::default(), end: Position::default() }),
        };
        if let Some(place) = range.and_then(|range| Place::new(overlays, clip, &range, position)) {
            self.narration.confirmed = Some(place);
        }
    }

    /// Writes the place at once while paused, else once in each period.
    fn write_due_place(&mut self) {
        let update = &self.narration.update;
        if update.status.state == State::Paused || self.narration.written != Some(update.period) {
            self.write_place();
        }
    }

    /// The place follows playback with another screen over the book too.
    pub(super) fn keep_narration_place(&mut self) {
        let Some(session) = self.narration.book.session.clone() else { return };
        self.narration.update = session.update();
        self.confirm_place(&self.narration.update.clone(), true);
        self.write_due_place();
    }

    fn write_place(&mut self) {
        let Some(place) = self.narration.confirmed.take() else { return };
        self.narration.written = Some(self.narration.update.period);
        if self.narration.book.saved.as_ref() != Some(&place) {
            self.persistence.narration(Change { place: Some(Some(place.clone())), speed: None });
            self.narration.book.saved = Some(place);
        }
    }

    /// Stop, Start over and the end of the book: the place goes, the speed
    /// stays.
    fn clear_place(&mut self) {
        self.narration.confirmed = None;
        if self.narration.book.saved.take().is_some() {
            self.persistence.narration(Change { place: Some(None), speed: None });
        }
    }

    /// Sleep, close and quit: queues the place at the player's position now,
    /// ahead of the writer's flush.
    pub(super) fn save_narration(&mut self) {
        if let Some(session) = self.narration.book.session.clone() {
            self.confirm_place(&session.current(), true);
        }
        self.write_place();
    }

    /// The book's record as it was opened.
    pub(super) fn load_narration(&mut self, saved: Option<&Narration>) {
        self.narration.book.saved = saved.and_then(|n| n.place.clone());
        self.narration.book.speed = saved.and_then(|n| n.speed).filter(|s| SPEEDS.contains(s));
    }

    fn speed(&self) -> f64 {
        self.narration.book.speed.unwrap_or(1.0)
    }

    fn set_speed(&mut self, speed: f64) {
        // In tenths.
        let speed = (speed.clamp(*SPEEDS.start(), *SPEEDS.end()) * 10.0).round() / 10.0;
        if speed == self.speed() {
            return;
        }
        self.narration.book.speed = Some(speed);
        self.persistence.narration(Change { place: None, speed: Some(speed) });
        self.narration_request(Request::Speed(speed));
    }

    /// Read from here, on a word or passage selected on the page; the card
    /// or bar closes.
    pub(super) fn read_from_selection(&mut self) {
        if let Some(range) = self.selection.selected.as_ref().map(|s| s.range.clone()) {
            self.find(false, |overlays, _| ReadAlongQuery::FindSelected { overlays, range });
        }
        self.overlay = Overlay::None;
        self.selection.clear();
    }

    /// Play, Pause, or Start here when nothing is loaded.
    pub(super) fn toggle_playback(&mut self) {
        match (&self.narration.book.session, self.narration.update.status.state) {
            (Some(session), State::Playing) => session.send(Request::Pause),
            (Some(session), State::Paused) => session.send(Request::Resume),
            (_, State::Idle | State::Ended) => self.narrate_from_page(),
            _ => {}
        }
    }

    pub(super) fn narration_request(&self, request: Request) {
        if let Some(session) = &self.narration.book.session {
            session.send(request);
        }
    }

    pub(super) fn can_return_to_narration(&self) -> bool {
        self.narration.book.browsing && self.narration.located.as_ref().is_some_and(|l| l.data.is_some())
    }

    /// Follow on/off. Turning it on returns to the narration.
    pub(super) fn toggle_follow(&mut self) {
        if self.narration.book.browsing {
            self.return_to_narration();
        } else if engaged(self.narration.update.status.state) {
            self.narration.book.browsing = true;
        }
    }

    pub(super) fn return_to_narration(&mut self) {
        self.narration.book.browsing = false;
        self.narration.returning = true;
        self.narration.in_step = None;
    }

    /// Sleep ends narration and removes the extracted audio. It waits, briefly,
    /// for the player to have been stopped.
    pub(super) fn sleep_narration(&mut self) {
        self.narration_request(Request::Release);
        if self.narration.book.session.as_ref().is_some_and(|s| !s.settle()) {
            log::warn!("read-along: sleeping before the player let go");
        }
        // The place is queued already; what was reported before mustn't
        // replace it.
        self.narration_moved();
        self.narration.confirmed = None;
        self.narration.book.browsing = false;
        self.narration.returning = false;
        self.narration.finding = None;
        self.narration.resuming = None;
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
        // Sent again by `tend_bar`, for this screen's bar.
        self.narration.watching = false;
        if let Some(session) = &carried.session {
            self.narration.update = session.update();
        }
        self.narration.book = carried;
    }

    pub(super) fn narration_view(&self) -> View {
        let narration = &self.narration;
        let status = match (&narration.book.session, &narration.book.overlays) {
            (Some(_), _) => narration.update.status.clone(),
            (None, Some(overlays)) => Status { book: overlays.timeline.book_progress("", 0.0), ..Status::default() },
            (None, None) => Status::default(),
        };
        View {
            status,
            browsing: narration.book.browsing,
            can_return: self.can_return_to_narration(),
            can_resume: narration.book.saved.is_some(),
        }
    }

    /// The narration bar and the Search bar don't show together.
    pub(super) fn open_narration_bar(&mut self, cx: &mut EventCx) {
        self.close_search_bar();
        self.overlay = Overlay::None;
        self.narration.book.bar.get_or_insert_default().folded = false;
        // Started with the bar, which shows what its player can do.
        self.session();
        self.update_narration(cx);
        cx.redraw();
    }

    fn watch(&mut self, on: bool) {
        if on != self.narration.watching
            && let Some(session) = &self.narration.book.session
        {
            self.narration.watching = on;
            session.send(Request::Watch(on));
        }
    }

    /// Another sheet or the search bar takes the narration bar's place. Also
    /// checked as a frame is drawn, so the first one under a sheet is right.
    pub(super) fn close_covered_bar(&mut self) -> bool {
        let sheet = !matches!(self.overlay, Overlay::None | Overlay::Narration(_));
        let covered = sheet || self.search_bar.is_some();
        covered && self.narration.book.bar.take().is_some()
    }

    /// Closes the bar under another sheet or bar, and redraws it when what it
    /// shows changes: the time once a second while expanded, and folded only
    /// the state, speed and chapter.
    fn tend_bar(&mut self, cx: &mut EventCx) {
        if self.close_covered_bar() {
            cx.redraw();
        }
        let Some(bar) = self.narration.book.bar else {
            self.narration.drawn = None;
            self.watch(false);
            return;
        };
        self.watch(!bar.folded);
        let view = self.narration_view();
        let summary = if bar.folded {
            let (icon, text) = narration_bar::compact(&view, cx.l10n);
            Summary::Folded(icon, text)
        } else {
            let seekable = view.status.duration.is_some();
            let lines = narration_bar::status_lines(&view, cx.l10n);
            let buttons = [view.can_return, view.can_resume, seekable];
            Summary::Expanded(lines, view.status.state, buttons, view.status.speed, bar.panel)
        };
        if self.narration.drawn.as_ref() != Some(&summary) {
            self.narration.drawn = Some(summary);
            cx.redraw();
        }
    }

    pub(super) fn on_narration_bar(&mut self, event: BarEvent, cx: &mut EventCx) {
        let Some(bar) = &mut self.narration.book.bar else { return };
        match event {
            BarEvent::More => bar.panel = (bar.panel != Some(Panel::More)).then_some(Panel::More),
            BarEvent::Speed => bar.panel = (bar.panel != Some(Panel::Speed)).then_some(Panel::Speed),
            BarEvent::Fold => bar.folded = true,
            BarEvent::Unfold => bar.folded = false,
            BarEvent::Close => self.narration.book.bar = None,
            BarEvent::SeekBack => self.seek_narration(-SEEK_SECONDS),
            BarEvent::SeekForward => self.seek_narration(SEEK_SECONDS),
            BarEvent::Toggle => self.toggle_playback(),
            BarEvent::Follow => self.toggle_follow(),
            BarEvent::Stop => {
                self.narration_request(Request::Stop);
                self.narration_moved();
                self.clear_place();
            }
            BarEvent::Resume => self.resume_narration(),
            BarEvent::StartHere => self.narrate_from_page(),
            BarEvent::StartOver => self.narrate_from_start(),
            BarEvent::Slower => self.set_speed(self.speed() - 0.1),
            BarEvent::ResetSpeed => self.set_speed(1.0),
            BarEvent::Faster => self.set_speed(self.speed() + 0.1),
            BarEvent::Return => self.return_to_narration(),
        }
        cx.redraw();
        self.update_narration(cx);
    }

    fn seek_narration(&mut self, seconds: f64) {
        self.narration_request(Request::Seek(seconds));
        self.narration_moved();
    }

    pub(super) fn detect_overlays(&mut self) {
        if std::mem::replace(&mut self.narration.book.checked, true) || !crate::platform::audio::supported() {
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
                cx.toast(cx.l10n.t("readalong-unavailable"), None);
                return;
            }
            _ => return,
        };
        let count = overlays.skipped_clips;
        log::info!("read-along: {} clips, {count} skipped", overlays.timeline.clips.len());
        let unavailable = overlays.timeline.is_empty();
        if count > 0 {
            let id = if unavailable { "readalong-unavailable-skipped" } else { "readalong-skipped" };
            cx.toast(cx.l10n.count(id, count), None);
        } else if unavailable {
            cx.toast(cx.l10n.t("readalong-unavailable"), None);
        }
        if !unavailable {
            self.narration.book.overlays = Some(Arc::new(overlays));
        }
    }
}
