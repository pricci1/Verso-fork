//! Read along's mark and Follow, against a stand-in playback session: the
//! test plays the parts of `verso-readalong` and `verso-book`.

use super::super::reading_mark::{dot_center, dot_radius, y_to_bp};
use super::*;
use crate::document::TextRange;
use crate::document::thread::{Passage, ReadAlongQuery, ReadAlongResult};
use crate::platform::audio::Notice;
use crate::readalong::coordinator::{State, Status};
use crate::readalong::crossing::Pages;
use crate::readalong::overlays::{Clip, Overlays};
use crate::readalong::place::{Narration, Place};
use crate::readalong::timeline::Timeline;
use crate::readalong::worker::{Request, Session, Update};
use crate::screens::reader::narration_bar::{BarEvent, NarrationBar};
use crate::store::{MarginSide, ReadingMark};
use std::sync::mpsc;

/// What the reader last asked `verso-book` for.
#[derive(Debug, PartialEq)]
enum Asked {
    Passage(usize),
    Rects(usize),
    Page(usize),
    /// The clip to start at from this page.
    FindOnPage(usize),
    /// The clip holding the selection that starts here.
    FindSelected(Position),
}

struct Book {
    r: Reader,
    theme: Theme,
    commands: mpsc::Receiver<Command>,
    requests: mpsc::Receiver<(u64, Request)>,
    updates: mpsc::Sender<Update>,
    status: Status,
    crossed: usize,
    answered: u64,
    /// Every request playback got.
    sent: Vec<Request>,
    /// The ID of the newest `verso-book` query.
    query: u64,
    /// The rectangles redrawn without a page refresh.
    marked: Vec<Rect>,
    /// The worker's playback period.
    period: u64,
}

impl Book {
    /// Four passages in one audio file, on a 10-page book open at page 0.
    fn new(name: &str) -> Self {
        let (mut r, commands) = test_reader(name);
        r.pages = 10;
        r.layout = LayoutState::Idle { trying: false };
        r.shown = Some(test_page(1, 0));
        let clips = [(0.0, 1.0), (1.0, 2.0), (2.0, 4.0), (4.0, 5.0)];
        let clips = clips.iter().enumerate().map(|(i, &(clip_begin, clip_end))| Clip {
            text_path: "text.xhtml".into(),
            text_fragment: i.to_string(),
            spine_index: 0,
            audio_path: "a.wav".into(),
            clip_begin,
            clip_end,
        });
        let overlays =
            Overlays { timeline: Timeline::new(clips.collect()).unwrap(), content_hash: [0; 32], skipped_clips: 0 };
        let (session, requests, updates) = Session::stub();
        r.narration.book.overlays = Some(Arc::new(overlays));
        r.narration.book.session = Some(Rc::new(session));
        Self {
            r,
            theme: Theme::for_dpi(150),
            commands,
            requests,
            updates,
            status: Status::default(),
            crossed: 0,
            answered: 0,
            sent: Vec::new(),
            query: 0,
            marked: Vec::new(),
            period: 0,
        }
    }

    fn event(&mut self, f: impl FnOnce(&mut Reader, &mut EventCx)) {
        let r = &mut self.r;
        let (updates, _) = refreshes(&self.theme, |cx| f(r, cx));
        let screen = Rect::new(0, 0, 600, 800);
        self.marked.extend(updates.iter().filter(|u| u.mode == RefreshMode::Ui && u.rect != screen).map(|u| u.rect));
    }

    /// The worker answers everything it was sent with the current status.
    fn report(&mut self) {
        for (id, request) in self.requests.try_iter() {
            self.answered = id;
            self.sent.push(request);
        }
        let update = self.update();
        self.r.narration.book.session.as_ref().unwrap().set_current(update.clone());
        self.updates.send(update).unwrap();
        self.event(|r, cx| r.update_narration(cx));
    }

    fn update(&self) -> Update {
        Update { status: self.status.clone(), crossed: self.crossed, done: self.answered, period: self.period }
    }

    fn bar(&mut self, event: BarEvent) {
        self.event(|r, cx| r.on_narration_bar(event, cx));
    }

    /// The book's record, once the position writer has caught up.
    fn record(&mut self) -> Option<Narration> {
        self.r.persistence.flush().unwrap();
        self.r.store.book(&self.r.id).readalong
    }

    /// The saved place's clip and time.
    fn place(&mut self) -> Option<(usize, f64)> {
        self.record()?.place.map(|p| (p.clip, p.audio_time))
    }

    /// Shows `page` of the book.
    fn on_page(mut self, page: usize) -> Self {
        self.r.target = page;
        self.r.shown = Some(test_page(1, page));
        self
    }

    /// Follows the narration to clip `clip`, whose passage is on `page`.
    fn follow(&mut self, clip: usize, page: usize) {
        self.play(State::Playing, Some(clip), 0);
        assert_eq!(self.asked(), [Asked::Passage(clip)]);
        self.passage(page, &[]);
        self.report();
        assert_eq!(self.asked(), [Asked::Rects(page)]);
        self.rects(100);
        assert_eq!(self.asked(), [Asked::Page(page)]);
        self.arrive(page);
    }

    fn play(&mut self, state: State, clip: Option<usize>, crossed: usize) {
        (self.status.state, self.status.clip, self.crossed) = (state, clip, crossed);
        self.report();
    }

    fn asked(&mut self) -> Vec<Asked> {
        let mut asked = Vec::new();
        for command in self.commands.try_iter() {
            match command {
                Command::ReadAlong { id, query, .. } => {
                    self.query = id;
                    match query {
                        ReadAlongQuery::Passage { clip, .. } => asked.push(Asked::Passage(clip)),
                        ReadAlongQuery::PassageRects { page, .. } => asked.push(Asked::Rects(page)),
                        ReadAlongQuery::FindOnPage { page, .. } => asked.push(Asked::FindOnPage(page)),
                        ReadAlongQuery::FindSelected { range, .. } => asked.push(Asked::FindSelected(range.start)),
                        _ => panic!("unexpected query"),
                    }
                }
                // Other pages are asked for ahead of time.
                Command::Page { number, .. } if number == self.r.target => asked.push(Asked::Page(number)),
                _ => {}
            }
        }
        asked
    }

    fn reply(&mut self, result: ReadAlongResult) {
        let (generation, id) = (self.r.cache.generation, self.query);
        self.event(|r, cx| r.receive(Reply::ReadAlong { generation, id, result }, cx));
    }

    /// The passage's text is found on these pages.
    fn passage(&mut self, first: usize, breaks: &[(f64, usize)]) {
        let last = breaks.last().map_or(first, |b| b.1);
        let range = TextRange { start: Position("a".into()), end: Position("b".into()) };
        let pages = Some(Pages { first, last, breaks: breaks.to_vec() });
        self.reply(ReadAlongResult::Passage(Some(Passage { range, pages })));
    }

    fn rects(&mut self, y: i32) {
        self.reply(ReadAlongResult::PassageRects(Some(vec![(Rect::new(80, y, 200, 20), None)])));
    }

    fn arrive(&mut self, number: usize) {
        self.event(|r, cx| r.receive(Reply::Page(test_page(1, number)), cx));
        // The frame with it reaches the screen.
        self.r.after_present();
    }

    fn marks(&self) -> Vec<i32> {
        let page = self.r.shown.as_ref().unwrap();
        self.r.narration_marks((page.generation, page.number)).iter().map(|r| r.y).collect()
    }

    /// Gets clip `clip` playing and marked at `y` on the page it starts on.
    fn narrate(&mut self, clip: usize, y: i32) {
        self.play(State::Playing, Some(clip), 0);
        assert_eq!(self.asked(), [Asked::Passage(clip)]);
        let page = self.r.shown.as_ref().unwrap().number;
        self.passage(page, &[]);
        self.report();
        assert_eq!(self.asked(), [Asked::Rects(page)]);
        self.rects(y);
        assert_eq!(self.marks(), [y]);
    }

    fn browsing(&self) -> bool {
        self.r.narration.book.browsing
    }

    fn bar_open(&mut self) {
        self.event(|r, cx| r.open_narration_bar(cx));
    }
}

#[test]
fn a_passage_keeps_its_mark_until_the_next_one_is_ready() {
    let mut book = Book::new("narration-mark");
    book.narrate(0, 100);
    book.marked.clear();

    book.play(State::Playing, Some(1), 0);
    assert_eq!(book.asked(), [Asked::Passage(1)]);
    assert_eq!(book.marks(), [100]);
    book.passage(0, &[]);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(0)]);
    assert_eq!((book.marks(), book.marked.len()), (vec![100], 0));
    book.rects(300);
    assert_eq!(book.marks(), [300]);
    // Once: the old mark and the new one.
    assert_eq!(book.marked.iter().map(|r| r.y).collect::<Vec<_>>(), [100, 300]);

    // A passage that can't be read loses the mark; playback goes on.
    book.marked.clear();
    book.play(State::Playing, Some(2), 0);
    assert_eq!(book.asked(), [Asked::Passage(2)]);
    book.reply(ReadAlongResult::Passage(None));
    book.report();
    assert_eq!((book.marks().len(), book.marked.len()), (0, 1));
    assert_eq!(book.asked(), []);
    assert!(book.sent.iter().all(|r| !matches!(r, Request::Stop | Request::Pause)));

    // Follow picks up at the next one, fetching its mark before turning.
    book.play(State::Playing, Some(3), 0);
    assert_eq!(book.asked(), [Asked::Passage(3)]);
    book.passage(2, &[]);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(2)]);
    book.rects(500);
    assert_eq!(book.asked(), [Asked::Page(2)]);
    book.arrive(2);
    assert_eq!(book.marks(), [500], "the new page shows with its mark");
    assert!(!book.browsing());

    // Gaps, stop and the end clear it.
    book.play(State::Playing, None, 0);
    assert!(book.marks().is_empty());
}

#[test]
fn follow_turns_at_crossings_and_a_readers_turn_suspends_it() {
    let mut book = Book::new("narration-follow");
    book.play(State::Playing, Some(2), 0);
    assert_eq!(book.asked(), [Asked::Passage(2)]);
    // Half the passage is on the next page: its clip runs from 2 to 4 s.
    book.passage(0, &[(0.5, 1), (0.75, 2)]);
    book.report();
    assert!(
        book.sent.iter().any(|r| matches!(r, Request::Crossings { passage: 2, times } if times == &[3.0, 3.5])),
        "{:?}",
        book.sent
    );
    assert_eq!(book.asked(), [Asked::Rects(0)]);
    book.rects(700);

    book.play(State::Playing, Some(2), 1);
    assert_eq!(book.asked(), [Asked::Rects(1)]);
    book.rects(100);
    assert_eq!(book.asked(), [Asked::Page(1)]);
    book.arrive(1);
    assert_eq!((book.marks(), book.browsing()), (vec![100], false));

    // Turning ahead within the passage keeps following, without a turn back.
    book.event(|r, cx| r.step(1, cx));
    assert_eq!(book.asked(), [Asked::Page(2)]);
    book.arrive(2);
    assert_eq!(book.asked(), [Asked::Rects(2)]);
    book.rects(200);
    book.play(State::Playing, Some(2), 1);
    assert_eq!((book.asked(), book.browsing()), (vec![], false));

    // Turning back suspends it, and the crossing no longer turns.
    book.event(|r, cx| r.step(-1, cx));
    assert!(book.browsing());
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(1)]);
    book.rects(100);
    book.play(State::Paused, Some(2), 2);
    assert_eq!((book.asked(), book.browsing()), (vec![], true));

    // Return goes to the page the estimate gives, not the passage's first.
    book.r.return_to_narration();
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(2)]);
    book.rects(200);
    assert_eq!(book.r.shown.as_ref().unwrap().number, 2);
    assert_eq!((book.marks(), book.browsing()), (vec![200], false));

    // A turn out of the passage suspends it; stopping resumes following.
    book.event(|r, cx| r.step(1, cx));
    book.arrive(3);
    assert!(book.browsing());
    book.play(State::Idle, None, 0);
    assert!(!book.browsing());
}

#[test]
fn follow_waits_for_an_open_menu_and_a_relayout_finds_the_passage_again() {
    let mut book = Book::new("narration-relayout");
    book.narrate(0, 100);

    book.event(|r, cx| r.menu(cx));
    book.play(State::Playing, Some(1), 0);
    assert_eq!(book.asked(), [Asked::Passage(1)]);
    book.passage(4, &[]);
    book.report();
    // No turn under the menu; the passage isn't on this page.
    assert_eq!(book.asked(), [Asked::Rects(0)]);
    book.reply(ReadAlongResult::PassageRects(Some(vec![])));
    assert!(book.marks().is_empty());
    book.r.overlay = Overlay::None;
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(4)]);
    book.rects(100);
    assert_eq!(book.asked(), [Asked::Page(4)]);
    book.arrive(4);

    // Nor under the Top Drawer or a prompt, which the app draws itself.
    book.r.set_covered(true);
    book.play(State::Playing, Some(2), 0);
    book.asked();
    book.passage(7, &[]);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(4)]);
    book.reply(ReadAlongResult::PassageRects(Some(vec![])));
    assert_eq!(book.asked(), [], "turned while covered");
    book.r.set_covered(false);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(7)]);
    book.rects(100);
    assert_eq!(book.asked(), [Asked::Page(7)]);
    book.arrive(7);

    // Paused, so no new clip will ask: the new layout has to.
    book.play(State::Paused, Some(2), 0);
    book.asked();
    book.r.cache.reset(2);
    book.r.shown = Some(test_page(2, 7));
    book.report();
    assert!(book.marks().is_empty());
    assert_eq!(book.asked(), [Asked::Passage(2)]);
    book.passage(6, &[]);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(6)]);
}

/// The margin bar's (x, top, height), one per bar.
fn bars(book: &Book) -> Vec<(i32, i32, i32)> {
    let page = book.r.shown.as_ref().unwrap();
    book.r.narration_marks((page.generation, page.number)).iter().map(|r| (r.x, r.y, r.h)).collect()
}

#[test]
fn the_margin_bar_sits_beside_each_page_of_a_spread_that_shows_the_passage() {
    let mut book = Book::new("narration-spread");
    book.r.columns = 2;
    let side = book.r.page_geometry(book.theme.dpi).side;
    // Two lines at the foot of the left page and one at the top of the right.
    let lines = [(side, 700), (side + 10, 730), (300 + side, 40)];
    book.narrate(0, 100);
    book.play(State::Playing, Some(1), 0);
    book.asked();
    book.passage(0, &[]);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(0)]);
    let boxes = lines.map(|(x, y)| (Rect::new(x, y, 100, 20), None));
    book.reply(ReadAlongResult::PassageRects(Some(boxes.to_vec())));
    let got = bars(&book);
    let [left, right] = <[_; 2]>::try_from(got.clone()).unwrap_or_else(|_| panic!("two bars: {got:?}"));
    assert_eq!((left.1, left.2), (700, 50));
    assert_eq!((right.1, right.2), (40, 20));
    assert!(left.0 >= 0 && left.0 < side, "in the left page's margin: {got:?}");
    assert!(right.0 >= 300 && right.0 < 300 + side, "in the right page's margin: {got:?}");
    remove_store("narration-spread");
}

#[test]
fn a_right_to_left_books_margin_bar_is_on_the_right() {
    let mut book = Book::new("narration-rtl");
    book.r.page_progression = Some(crate::library::PageProgression::Rtl);
    let side = book.r.page_geometry(book.theme.dpi).side;
    book.narrate(0, 100);
    // A line reaching the right margin.
    book.play(State::Playing, Some(1), 0);
    book.asked();
    book.passage(0, &[]);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(0)]);
    let line = Rect::new(side + 40, 100, 600 - 2 * side - 40, 20);
    book.reply(ReadAlongResult::PassageRects(Some(vec![(line, None)])));
    let [(x, y, h)] = <[_; 1]>::try_from(bars(&book)).unwrap();
    assert_eq!((y, h), (100, 20));
    assert!(x >= line.right() && x < 600, "right of the text: {x}");
    remove_store("narration-rtl");
}

fn frame(r: &mut Reader, theme: &Theme) -> Vec<u8> {
    use crate::gfx::{Canvas, IconRenderer, TextRenderer};
    let (mut canvas, mut text, mut icons) = (Canvas::new(600, 800), TextRenderer::new(), IconRenderer::default());
    let mut hints = vec![];
    r.draw(&mut DrawCx::english(&mut canvas, &mut text, &mut icons, theme, &mut hints));
    canvas.gray_data().to_vec()
}

fn selected() -> crate::document::Selection {
    crate::document::Selection {
        range: TextRange { start: Position("word".into()), end: Position("end".into()) },
        text: "two words".into(),
        rects: vec![Rect::new(100, 100, 80, 20)],
        start_page: 0,
        start_visible: true,
        end_visible: true,
        start_rtl: false,
        end_rtl: false,
        context: None,
        offset: None,
    }
}

#[test]
fn the_menu_opens_the_bar_and_only_sleep_and_close_end_playback_with_it() {
    let mut book = Book::new("narration-bar");
    book.event(|r, cx| r.menu(cx));
    let Overlay::Menu(menu) = &book.r.overlay else { panic!("no menu") };
    let button = menu.read_along_rect().expect("a narrated book's menu").center();
    tap_at(&mut book.r, &book.theme, button);
    assert!(matches!(book.r.overlay, Overlay::None) && book.r.narration.book.bar.is_some());

    // Play with nothing loaded starts from the page.
    draw_reader(&mut book.r, &book.theme);
    let [_, play, _, _] = book.r.narration.controls.buttons();
    tap_at(&mut book.r, &book.theme, play.center());
    assert_eq!(book.asked(), [Asked::FindOnPage(0)]);
    book.reply(ReadAlongResult::Found(Some(2)));
    book.report();
    assert!(book.sent.iter().any(|r| matches!(r, Request::Start(2))), "{:?}", book.sent);

    // A sheet over the bar closes it; narration goes on.
    book.play(State::Playing, Some(2), 0);
    book.sent.clear();
    book.event(|r, cx| r.menu(cx));
    // The first frame under the sheet is already without the bar, so the
    // panel refreshes once.
    let first = frame(&mut book.r, &book.theme);
    book.report();
    assert!(frame(&mut book.r, &book.theme) == first, "the bar showed under the menu");
    assert!(book.r.narration.book.bar.is_none());
    assert!(book.sent.iter().all(|r| matches!(r, Request::Watch(_) | Request::Crossings { .. })), "{:?}", book.sent);

    book.r.on_sleep();
    book.report();
    assert!(book.sent.iter().any(|r| matches!(r, Request::Release)));
    book.r.close().unwrap();
    book.requests.try_iter().for_each(drop);
    assert_eq!(book.requests.try_recv().unwrap_err(), mpsc::TryRecvError::Disconnected);
    remove_store("narration-bar");
}

#[test]
fn the_bars_last_row_holds_start_over_the_switch_or_the_speed_controls() {
    let mut book = Book::new("narration-rows");
    book.status.position = Some(0.25);
    book.status.duration = Some(5.0);
    book.status.speed = Some(1.0);
    book.bar_open();
    let tap = |book: &mut Book, button: fn(&NarrationBar) -> Rect| {
        draw_reader(&mut book.r, &book.theme);
        let at = button(&book.r.narration.controls).center();
        tap_at(&mut book.r, &book.theme, at);
    };
    // Nothing plays: the row starts narration.
    book.report();
    tap(&mut book, |bar| bar.faster_and_start_over()[1]);
    assert_eq!(book.asked(), [Asked::FindOnPage(0)]);
    book.narrate(0, 100);
    tap(&mut book, |bar| bar.buttons()[2]);
    assert!(book.browsing(), "switched off");
    tap(&mut book, |bar| bar.buttons()[2]);
    assert!(!book.browsing(), "and on again");
    tap(&mut book, |bar| bar.buttons()[0]);
    tap(&mut book, |bar| bar.faster_and_start_over()[0]);
    assert_eq!(book.record().unwrap().speed, Some(1.1));
    tap(&mut book, |bar| bar.buttons()[3]);
    assert!(book.r.narration.book.bar.is_none());
    remove_store("narration-rows");
}

#[test]
fn read_from_here_is_offered_on_the_card_and_passage_bar_of_a_narrated_book() {
    use crate::screens::dictionary::{SelectionAction, Tab};
    let mut book = Book::new("narration-from-here");
    let theme = Theme::for_dpi(150);
    for card in [true, false] {
        book.r.selection.selected = Some(selected());
        book.event(|r, cx| if card { r.lookup("words", Tab::Dictionary, cx) } else { r.open_passage_actions(cx) });
        let button = match &book.r.overlay {
            Overlay::Lookup(lookup) => lookup.read_from_here_rect().expect("on the card"),
            Overlay::SelectionActions(bar) => bar.cell(SelectionAction::ReadFromHere),
            _ => panic!("nothing opened"),
        };
        tap_at(&mut book.r, &theme, button.center());
        assert!(matches!(book.r.overlay, Overlay::None) && book.r.selection.selected.is_none());
        assert_eq!(book.asked(), [Asked::FindSelected(Position("word".into()))]);
        book.reply(ReadAlongResult::Found(Some(3)));
        book.report();
        assert!(matches!(book.sent.pop(), Some(Request::Start(3))), "{:?}", book.sent);
    }

    // Without narration neither the menu nor the card offers it.
    book.r.narration.book.overlays = None;
    book.event(|r, cx| r.menu(cx));
    let Overlay::Menu(menu) = &book.r.overlay else { panic!("no menu") };
    assert_eq!(menu.read_along_rect(), None);
    book.r.selection.selected = Some(selected());
    book.event(|r, cx| r.lookup("words", Tab::Dictionary, cx));
    let Overlay::Lookup(lookup) = &book.r.overlay else { panic!("no card") };
    assert_eq!(lookup.read_from_here_rect(), None);
    remove_store("narration-from-here");
}

#[test]
fn a_confirmed_place_is_saved_paused_when_due_and_at_barriers() {
    remove_store("narration-place");
    let mut book = Book::new("narration-place");
    book.status.position = Some(0.25);
    book.play(State::Playing, Some(0), 0);
    assert_eq!(book.place(), None, "not before the passage is read");
    assert_eq!(book.asked(), [Asked::Passage(0)]);
    book.passage(0, &[]);
    assert_eq!(book.place(), Some((0, 0.25)));
    let place = book.record().unwrap().place.unwrap();
    assert_eq!(place.xpointers, [Position("a".into()), Position("b".into())]);

    // Playing, not before it's due.
    book.status.position = Some(0.5);
    book.report();
    assert_eq!(book.place(), Some((0, 0.25)));
    book.period = 1;
    book.report();
    assert_eq!(book.place(), Some((0, 0.5)));
    book.status.position = Some(0.75);
    book.play(State::Paused, Some(0), 0);
    assert_eq!(book.place(), Some((0, 0.75)));
    book.play(State::Playing, Some(0), 0);

    // With the bar folded nothing reports the time: sleep reads the player.
    book.status.position = Some(0.9);
    book.r.narration.book.session.as_ref().unwrap().set_current(book.update());
    book.r.on_sleep();
    assert_eq!(book.place(), Some((0, 0.9)));
    // What was sent before sleep doesn't come back over it.
    book.status.position = Some(0.1);
    book.updates.send(book.update()).unwrap();
    book.event(|r, cx| r.update_narration(cx));
    assert_eq!(book.place(), Some((0, 0.9)));
    remove_store("narration-place");
}

/// With Settings or another screen over the book, the reader hears nothing
/// from playback or `verso-book` while narration goes on.
#[test]
fn sleep_and_exit_save_where_the_player_is_while_the_reader_is_covered() {
    for quit in [false, true] {
        for ended in [false, true] {
            remove_store("narration-covered");
            let mut book = Book::new("narration-covered");
            book.status.position = Some(0.25);
            book.narrate(0, 100);
            assert_eq!(book.place(), Some((0, 0.25)));
            book.r.set_covered(true);
            book.status.state = if ended { State::Ended } else { State::Playing };
            book.status.clip = (!ended).then_some(2);
            book.status.position = (!ended).then_some(3.0);
            book.r.narration.book.session.as_ref().unwrap().set_current(book.update());
            // Heard there, the place is kept up as playback goes.
            book.status.position = (!ended).then_some(3.5);
            book.period = 1;
            book.updates.send(book.update()).unwrap();
            book.r.on_covered_background();
            assert_eq!(book.place(), (!ended).then_some((2, 3.5)), "ended {ended}");
            book.status.position = (!ended).then_some(3.75);
            book.r.narration.book.session.as_ref().unwrap().set_current(book.update());
            if quit {
                book.r.on_quit().unwrap();
            } else {
                book.r.on_sleep();
            }
            assert_eq!(book.place(), (!ended).then_some((2, 3.75)), "quit {quit}, ended {ended}");
            // The place has no text, and Resume takes it as it is.
            if !ended {
                book.r.set_covered(false);
                book.bar_open();
                book.play(State::Idle, None, 0);
                book.asked();
                book.bar(BarEvent::Resume);
                assert_eq!(book.asked(), [Asked::Passage(2)]);
                book.passage(0, &[]);
                book.report();
                assert!(matches!(book.sent.last(), Some(Request::ResumeAt(2, t)) if *t == 3.75), "{:?}", book.sent);
            }
            remove_store("narration-covered");
        }
    }
}

#[test]
fn stop_start_over_and_the_end_clear_the_place_and_keep_the_speed() {
    remove_store("narration-clear");
    let mut book = Book::new("narration-clear");
    book.status.position = Some(0.25);
    book.narrate(0, 100);
    book.event(|r, cx| r.open_narration_bar(cx));
    book.bar(BarEvent::Faster);
    book.bar(BarEvent::Faster);
    book.report();
    assert!(book.sent.iter().any(|r| matches!(r, Request::Speed(s) if *s == 1.2)), "{:?}", book.sent);
    let narration = book.record().unwrap();
    assert_eq!((narration.place.map(|p| p.clip), narration.speed), (Some(0), Some(1.2)));

    book.bar(BarEvent::Stop);
    // Still playing as far as the reader has heard.
    book.updates.send(book.update()).unwrap();
    book.event(|r, cx| r.update_narration(cx));
    assert_eq!(book.record(), Some(Narration { place: None, speed: Some(1.2) }));

    book.report();
    book.play(State::Paused, Some(0), 0);
    assert_eq!(book.place(), Some((0, 0.25)));
    book.play(State::Idle, None, 0);
    book.asked();
    book.bar(BarEvent::StartOver);
    assert_eq!(book.asked(), [Asked::FindOnPage(0)]);
    book.reply(ReadAlongResult::Found(Some(1)));
    assert_eq!(book.place(), None);
    book.report();
    assert!(matches!(book.sent.last(), Some(Request::Start(1))), "{:?}", book.sent);

    book.status.position = Some(1.5);
    book.play(State::Paused, Some(1), 0);
    book.asked();
    book.passage(0, &[]);
    assert_eq!(book.place(), Some((1, 1.5)));
    book.play(State::Ended, None, 0);
    assert_eq!(book.record(), Some(Narration { place: None, speed: Some(1.2) }));
    book.bar(BarEvent::ResetSpeed);
    assert_eq!(book.record(), None);
    remove_store("narration-clear");
}

#[test]
fn resume_checks_the_saved_text_and_falls_back_to_start_here() {
    let mut book = Book::new("narration-resume");
    let overlays = book.r.narration.book.overlays.clone().unwrap();
    let range = |start: &str| TextRange { start: Position(start.into()), end: Position("b".into()) };
    let place = |start: &str| Place::new(&overlays, 2, &range(start), 3.0);

    book.r.narration.book.saved = place("a");
    book.bar_open();
    book.bar(BarEvent::Resume);
    assert_eq!(book.asked(), [Asked::Passage(2)]);
    book.passage(0, &[]);
    book.report();
    assert!(book.sent.iter().any(|r| matches!(r, Request::ResumeAt(2, t) if *t == 3.0)), "{:?}", book.sent);

    // The passage's text moved under the same clips.
    book.r.narration.book.saved = place("x");
    book.bar(BarEvent::Resume);
    assert_eq!(book.asked(), [Asked::Passage(2)]);
    book.passage(0, &[]);
    assert!(book.r.narration.book.saved.is_none());
    assert_eq!(book.asked(), [Asked::FindOnPage(0)]);

    // The clips changed: not even the passage is read.
    book.r.narration.book.saved = place("a").map(|p| Place { content_hash: "other".into(), ..p });
    book.bar(BarEvent::Resume);
    assert!(book.r.narration.book.saved.is_none());
    assert_eq!(book.asked(), [Asked::FindOnPage(0)]);
    remove_store("narration-resume");
}

#[test]
fn only_a_turn_playback_carries_onto_the_last_page_finishes_the_book() {
    let status = |book: &mut Book| {
        book.r.persistence.flush().unwrap();
        let state = book.r.store.book(&book.r.id);
        (state.finished, state.rereading)
    };
    // Starting elsewhere and Return to narration are jumps.
    remove_store("narration-jumps");
    let mut book = Book::new("narration-jumps");
    book.follow(0, 9);
    assert_eq!(status(&mut book), (false, false));
    book.event(|r, cx| r.step(-1, cx));
    book.arrive(8);
    assert!(book.browsing());
    book.report();
    book.asked();
    book.r.return_to_narration();
    book.report();
    book.rects(100);
    book.report();
    assert_eq!(book.r.shown.as_ref().unwrap().number, 9);
    assert_eq!(status(&mut book), (false, false));
    remove_store("narration-jumps");

    remove_store("narration-reread");
    let mut book = Book::new("narration-reread").on_page(4);
    book.r.finished = true;
    book.narrate(0, 100);
    book.follow(1, 5);
    assert_eq!((book.r.finished, book.r.rereading), (true, true), "a re-read, as with the reader's own turn");
    remove_store("narration-reread");
    remove_store("narration-finished");
    let mut book = Book::new("narration-finished").on_page(8);
    book.narrate(0, 100);
    book.follow(1, 9);
    assert_eq!(status(&mut book), (true, false));
    remove_store("narration-finished");
    // With notes left out, the last main page finishes it, and Follow goes on
    // into them.
    remove_store("narration-notes");
    let mut book = Book::new("narration-notes").on_page(5);
    book.r.bars.hidden = crate::reader::hidden::Hidden::default().with_pages(10, std::iter::once(7..10));
    book.narrate(0, 100);
    book.follow(1, 6);
    assert_eq!(status(&mut book), (true, false));
    // Not `follow`: the page after was already asked for ahead.
    book.play(State::Playing, Some(2), 0);
    assert_eq!(book.asked(), [Asked::Passage(2)]);
    book.passage(7, &[]);
    book.report();
    assert_eq!(book.asked(), [Asked::Rects(7)]);
    book.rects(100);
    book.arrive(7);
    assert_eq!((book.r.shown.as_ref().unwrap().number, book.marks()), (7, vec![100]));
    remove_store("narration-notes");
}

#[test]
fn follow_waits_for_a_newer_position_card_and_taking_it_is_a_jump() {
    use super::super::offer::Answer;
    for go in [false, true] {
        remove_store("narration-card");
        let mut book = Book::new("narration-card");
        book.bar_open();
        book.narrate(0, 100);
        book.r.bars.opened = book.r.cache.generation;
        book.r.offer.shown(1, 0);
        // Another device's place arrives while page 0 is read aloud.
        let remote = crate::sync::Remote { percent: Some(0.9), timestamp: 1, ..Default::default() };
        book.event(|r, cx| r.offer_server(remote, 0, cx));
        assert!(book.r.card_visible(), "shown over the page, not under the bar");
        book.play(State::Playing, Some(1), 0);
        assert_eq!(book.asked(), [Asked::Passage(1)]);
        book.passage(1, &[]);
        book.report();
        // Marked where it is: no turn to page 1 under the card.
        assert_eq!(book.asked(), [Asked::Rects(0)]);
        book.rects(100);
        let answer = if go { Answer::Go } else { Answer::Stay };
        book.event(|r, cx| r.offer_answer(answer, Some(cx)));
        if go {
            book.arrive(9);
            book.report();
            assert!(book.browsing(), "a jump suspends Follow");
            assert_eq!(book.r.shown.as_ref().unwrap().number, 9);
        } else {
            book.report();
            assert_eq!(book.asked(), [Asked::Rects(1)]);
            book.rects(100);
            book.arrive(1);
            assert_eq!(book.r.shown.as_ref().unwrap().number, 1);
        }
        remove_store("narration-card");
    }
}

#[test]
fn a_follow_turn_clears_the_reading_mark_either_way_and_returning_keeps_it() {
    let mark = || ReadingMark { side: MarginSide::Left, y_bp: 100, page_position: Position("page-0".into()) };
    remove_store("narration-dot-turns");
    let mut book = Book::new("narration-dot-turns").on_page(5);
    book.narrate(0, 100);
    for (clip, page) in [(1, 6), (2, 3)] {
        book.r.reading_mark.mark = Some(mark());
        book.follow(clip, page);
        assert!(book.r.reading_mark.mark.is_none(), "turned to page {page}");
    }
    // Looking elsewhere and coming back are jumps.
    book.event(|r, cx| r.step(-1, cx));
    book.arrive(2);
    book.report();
    book.asked();
    book.r.reading_mark.mark = Some(mark());
    book.r.return_to_narration();
    book.report();
    book.rects(100);
    book.report();
    assert_eq!(book.r.shown.as_ref().unwrap().number, 3);
    assert!(book.r.reading_mark.mark.is_some());
    remove_store("narration-dot-turns");
}

#[test]
fn the_margin_bar_breaks_around_a_reading_mark_beside_it() {
    remove_store("narration-dot");
    let mut book = Book::new("narration-dot");
    book.play(State::Playing, Some(0), 0);
    book.asked();
    book.passage(0, &[]);
    book.report();
    book.asked();
    book.reply(ReadAlongResult::PassageRects(Some(vec![(Rect::new(80, 100, 200, 200), None)])));
    let (screen, geometry) = (book.r.screen, book.r.page_geometry(book.theme.dpi));
    let mark = ReadingMark {
        side: MarginSide::Left,
        y_bp: y_to_bp(200, screen, &geometry),
        page_position: book.r.shown.as_ref().unwrap().position.clone(),
    };
    let dot = dot_center(&mark, screen, &geometry, &book.theme);
    let [(x, top, height)] = <[_; 1]>::try_from(bars(&book)).unwrap();
    book.r.reading_mark.mark = Some(mark);
    let pixels = frame(&mut book.r, &book.theme);
    let ink = |y: i32| pixels[(y * 600 + x) as usize] < 128;
    let radius = dot_radius(&book.theme);
    assert!((dot.x - radius..=dot.x + radius).contains(&x), "the dot sits where the bar runs");
    assert!(ink(top) && ink(top + height - 1));
    assert!(!ink(dot.y - radius - 1) && !ink(dot.y + radius + 1), "paper between them");
    remove_store("narration-dot");
}

#[test]
fn a_failed_start_explains_itself_over_the_bar() {
    let mut book = Book::new("narration-prompt");
    book.bar_open();
    let message = |book: &Book| match &book.r.overlay {
        Overlay::Narration(prompt) => prompt.message().to_owned(),
        _ => panic!("no prompt"),
    };
    let fail = |book: &mut Book, state, error: Notice| {
        book.status.error = Some(error);
        book.status.errors += 1;
        book.play(state, None, 0);
    };
    fail(&mut book, State::Idle, Notice::new("readalong-error-player-stopped"));
    assert_eq!(message(&book), "Read along stopped unexpectedly. Press Play to try again.");
    assert!(book.r.narration.book.bar.is_some(), "Start is still there");
    draw_reader(&mut book.r, &book.theme);
    let Overlay::Narration(prompt) = &book.r.overlay else { panic!("no prompt") };
    let ok = prompt.ok_rect().center();
    tap_at(&mut book.r, &book.theme, ok);
    assert!(matches!(book.r.overlay, Overlay::None));

    // Once claimed, only reopening helps.
    fail(&mut book, State::Error, Notice::with("readalong-error-seek", "broken"));
    assert_eq!(message(&book), "Couldn’t move in the audio: broken. Reopen the book to try again.");
    remove_store("narration-prompt");
}
