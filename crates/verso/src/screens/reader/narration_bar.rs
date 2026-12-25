//! The narration bar, after KOReadalong's `playbackdialog.lua`. Expanded, it
//! lies over the bottom of the page and hides its last lines. Like the Search
//! bar it folds into the page's bottom bar, or to a short line on the edge
//! when that bar is off.

use crate::geom::{Point, Rect};
use crate::gfx::{HAlign, Icon, Weight};
use crate::readalong::coordinator::{State, Status};
use crate::readalong::place::SPEEDS;
use crate::ui::gesture::{Direction, Gesture};
use crate::ui::theme::{INK, INK2, PAPER, Theme};
use crate::ui::widget::DrawCx;
use crate::ui::widgets::{Button, ButtonKind, IconButton};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BarEvent {
    SeekBack,
    Toggle,
    SeekForward,
    Follow,
    More,
    Fold,
    Unfold,
    Close,
    Stop,
    Resume,
    StartHere,
    StartOver,
    Return,
    Slower,
    ResetSpeed,
    Faster,
}

/// How the bar was left; kept when the screen turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BarState {
    pub folded: bool,
    pub more: bool,
}

/// What the bar shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct View {
    pub status: Status,
    pub browsing: bool,
    pub can_return: bool,
    /// A listening place is saved.
    pub can_resume: bool,
}

/// `m:ss`, `h:mm:ss`, or `—` when unknown.
fn time(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds.filter(|s| s.is_finite() && *s >= 0.0) else { return "—".into() };
    let s = seconds as u64;
    let (h, m, s) = (s / 3600, s % 3600 / 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

fn state_label(view: &View) -> &'static str {
    match (view.status.state, view.browsing) {
        (State::Playing, false) => "Playing",
        (State::Playing, true) => "Playing · browsing",
        (State::Paused, false) => "Paused",
        (State::Paused, true) => "Paused · browsing",
        (State::Loading, _) => "Loading…",
        (State::Stopping, _) => "Stopping…",
        (State::Ended, _) => "Finished",
        (State::Error, _) => "Unavailable",
        (State::Idle, _) => "Ready",
    }
}

/// The two status lines of the expanded bar.
pub(super) fn status_lines(view: &View) -> [String; 2] {
    let status = &view.status;
    let mut first = state_label(view).to_owned();
    if let Some(speed) = status.speed {
        first += &format!(" · {speed}×");
    }
    let chapter = status.book.chapter.map_or("—".into(), |c| c.to_string());
    first += &format!(" · Narrated chapter {chapter}/{}", status.book.chapter_count);
    let second = match (&status.error, status.state) {
        (Some(error), State::Error | State::Idle) => error.clone(),
        _ => format!(
            "Track {} / {} · Book {} / {}",
            time(status.position),
            time(status.duration),
            time(status.book.elapsed),
            time(Some(status.book.duration))
        ),
    };
    [first, second]
}

/// The folded bar: it changes only with the state, speed and chapter.
pub(super) fn compact(view: &View) -> (Icon, String) {
    let status = &view.status;
    let icon = match status.state {
        State::Playing => Icon::Play,
        State::Paused => Icon::Pause,
        _ => Icon::Headphones,
    };
    let text = match status.book.chapter {
        Some(chapter) if status.narrating() => {
            let speed = status.speed.map_or(String::new(), |s| format!("{s}× · "));
            format!("{speed}{chapter}/{}", status.book.chapter_count)
        }
        _ if status.narrating() => "Read along".into(),
        _ => state_label(view).into(),
    };
    (icon, text)
}

pub(super) struct NarrationBar {
    rect: Rect,
    lines: [Rect; 2],
    /// The bottom bar's band the folded bar shows in, or None for the edge
    /// line. Set by `draw`.
    band: Option<Rect>,
    /// Where a touch unfolds the folded bar.
    folded_touch: [Rect; 2],
    back: Button,
    play: Button,
    forward: Button,
    follow: Button,
    more: Button,
    fold: IconButton,
    close: IconButton,
    stop: Button,
    resume: Button,
    start: Button,
    start_over: Button,
    returning: Button,
    slower: Button,
    normal: Button,
    faster: Button,
    /// The current touch started on the bar.
    owns: bool,
}

impl Default for NarrationBar {
    fn default() -> Self {
        let button = |label: &str| Button::new(label, ButtonKind::Secondary);
        Self {
            rect: Rect::default(),
            lines: [Rect::default(); 2],
            band: None,
            folded_touch: [Rect::default(); 2],
            back: button("−15 s"),
            play: Button::new("Start here", ButtonKind::Primary),
            forward: button("+15 s"),
            follow: button("Follow on"),
            more: button("More"),
            fold: IconButton::new(Icon::ChevronDown),
            close: IconButton::new(Icon::Close),
            stop: button("Stop"),
            resume: button("Resume"),
            start: button("Start here"),
            start_over: button("Start over"),
            returning: button("Return to narration"),
            slower: button("−0.1×"),
            normal: button("Reset"),
            faster: button("+0.1×"),
            owns: false,
        }
    }
}

impl NarrationBar {
    /// Lays the expanded bar out and sets what its buttons say.
    fn place(&mut self, t: &Theme, screen: Rect, view: &View, state: BarState) {
        let (pad, gap) = (t.mm(1.5), t.mm(1.5));
        let line = t.caption.line_height().ceil() as i32;
        // Without speed support its row isn't there.
        let rows = 2 + if state.more { 2 + i32::from(view.status.speed.is_some()) } else { 0 };
        let height = 2 * pad + 2 * line + rows * (t.target + gap);
        self.rect = screen.split_bottom(height).0;
        let content = self.rect.inset_xy(t.margin, pad);
        self.lines = [0, 1].map(|i| Rect::new(content.x, content.y + i * line, content.w, line));
        let row = |i: i32| Rect::new(content.x, content.y + 2 * line + gap + i * (t.target + gap), content.w, t.target);

        let [back, play, forward] = <[Rect; 3]>::try_from(row(0).columns(3, gap)).expect("three columns");
        self.back.place(back, t);
        self.play.place(play, t);
        self.forward.place(forward, t);

        let second = row(1);
        let icons = 2 * (t.target + gap);
        let [follow, more] =
            <[Rect; 2]>::try_from(Rect { w: second.w - icons, ..second }.columns(2, gap)).expect("two columns");
        self.follow.place(follow, t);
        self.more.place(more, t);
        self.fold.place(Rect::new(second.right() - 2 * t.target - gap, second.y, t.target, t.target));
        self.close.place(Rect::new(second.right() - t.target, second.y, t.target, t.target));

        let [resume, start, start_over] = <[Rect; 3]>::try_from(row(2).columns(3, gap)).expect("three columns");
        self.resume.place(resume, t);
        self.start.place(start, t);
        self.start_over.place(start_over, t);
        let [stop, returning] = <[Rect; 2]>::try_from(row(3).columns(2, gap)).expect("two columns");
        self.stop.place(stop, t);
        self.returning.place(returning, t);
        let [slower, normal, faster] = <[Rect; 3]>::try_from(row(4).columns(3, gap)).expect("three columns");
        self.slower.place(slower, t);
        self.normal.place(normal, t);
        self.faster.place(faster, t);

        let status = &view.status;
        let seekable = status.narrating() && status.duration.is_some();
        self.back.enabled = seekable;
        self.forward.enabled = seekable;
        self.play.label = match status.state {
            State::Playing => "Pause",
            State::Paused => "Play",
            State::Loading => "Loading…",
            State::Stopping => "Stopping…",
            State::Error => "Unavailable",
            State::Idle | State::Ended => "Start here",
        }
        .into();
        self.play.enabled = !matches!(status.state, State::Loading | State::Stopping | State::Error);
        self.follow.label = if view.browsing { "Follow off" } else { "Follow on" }.into();
        self.follow.enabled = status.narrating();
        self.more.label = if state.more { "Less" } else { "More" }.into();
        let idle = matches!(status.state, State::Idle | State::Ended) && state.more;
        self.stop.enabled = status.narrating() && state.more;
        self.resume.enabled = idle && view.can_resume;
        self.start.enabled = idle;
        self.start_over.enabled = idle;
        self.returning.enabled = view.can_return && state.more;
        let speed = status.speed.filter(|_| state.more);
        // A player loading or gone can't change it.
        let settable = !matches!(status.state, State::Loading | State::Stopping | State::Error);
        self.slower.enabled = settable && speed.is_some_and(|s| s > *SPEEDS.start());
        self.normal.enabled = settable && speed.is_some_and(|s| s != 1.0);
        self.faster.enabled = settable && speed.is_some_and(|s| s < *SPEEDS.end());
    }

    /// Returns whether the bar owns this touch.
    pub fn on_gesture(&mut self, g: &Gesture, state: BarState) -> (bool, Option<BarEvent>) {
        if let Gesture::Down(p) = *g {
            self.owns = if state.folded { self.on_folded(p) } else { self.rect.contains(p) };
        }
        if !self.owns {
            return (false, None);
        }
        if g.ends_touch() {
            self.owns = false;
        }
        if state.folded {
            let unfold = matches!(g, Gesture::Tap(_) | Gesture::Swipe { dir: Direction::Up, .. });
            return (true, unfold.then_some(BarEvent::Unfold));
        }
        let mut event = None;
        for (button, tapped) in [
            (&mut self.back, BarEvent::SeekBack),
            (&mut self.play, BarEvent::Toggle),
            (&mut self.forward, BarEvent::SeekForward),
            (&mut self.follow, BarEvent::Follow),
            (&mut self.more, BarEvent::More),
            (&mut self.stop, BarEvent::Stop),
            (&mut self.resume, BarEvent::Resume),
            (&mut self.start, BarEvent::StartHere),
            (&mut self.start_over, BarEvent::StartOver),
            (&mut self.returning, BarEvent::Return),
            (&mut self.slower, BarEvent::Slower),
            (&mut self.normal, BarEvent::ResetSpeed),
            (&mut self.faster, BarEvent::Faster),
        ] {
            if button.on_gesture(g) {
                event = Some(tapped);
            }
        }
        if self.fold.on_gesture(g) || matches!(g, Gesture::Swipe { dir: Direction::Down, .. }) {
            event = Some(BarEvent::Fold);
        }
        if self.close.on_gesture(g) {
            event = Some(BarEvent::Close);
        }
        (true, event)
    }

    fn on_folded(&self, p: Point) -> bool {
        self.folded_touch.iter().any(|r| r.contains(p))
    }

    #[cfg(test)]
    pub fn buttons(&self) -> [Rect; 3] {
        [self.play.rect(), self.follow.rect(), self.fold.rect()]
    }

    /// `bottom_bar`: the page's bottom bar band, or None when that bar is off.
    pub fn draw(&mut self, cx: &mut DrawCx, view: &View, state: BarState, bottom_bar: Option<Rect>, screen: Rect) {
        let t = cx.theme;
        self.place(t, screen, view, state);
        if state.folded {
            self.band = bottom_bar;
            match self.band {
                Some(band) => self.draw_band(cx, view, band, screen),
                None => {
                    let (w, h) = (t.mm(30.0), t.mm(1.0));
                    let edge = Rect::new(screen.center().x - w / 2, screen.bottom() - h, w, h);
                    cx.canvas.fill_rounded_rect(edge, edge.h as f32 / 2.0, INK);
                    cx.fill(Rect::new(edge.x, edge.y + h / 2, edge.w, h - h / 2), INK);
                    let touch =
                        Rect::new(screen.center().x - t.target, screen.bottom() - t.target, 2 * t.target, t.target);
                    self.folded_touch = [touch; 2];
                }
            }
            return;
        }
        cx.fill(self.rect, PAPER);
        cx.hline(self.rect.y, self.rect.x, self.rect.right(), t.border, INK);
        let [first, second] = status_lines(view);
        cx.line(&first, t.caption.weight(Weight::SemiBold).gray(INK), self.lines[0], HAlign::Center);
        cx.line(&second, t.caption.gray(INK2), self.lines[1], HAlign::Center);
        for button in [&self.back, &self.play, &self.forward, &self.follow, &self.more] {
            button.draw(cx);
        }
        self.fold.draw(cx);
        self.close.draw(cx);
        if state.more {
            for button in [&self.resume, &self.start, &self.start_over, &self.stop, &self.returning] {
                button.draw(cx);
            }
            if view.status.speed.is_some() {
                for button in [&self.slower, &self.normal, &self.faster] {
                    button.draw(cx);
                }
            }
        }
    }

    /// The compact status in the middle of the bottom bar's band, Show bar on
    /// its right.
    fn draw_band(&mut self, cx: &mut DrawCx, view: &View, band: Rect, screen: Rect) {
        let t = cx.theme;
        let bold = t.caption.weight(Weight::SemiBold).gray(INK);
        let gap = t.mm(1.0);
        let chevron = ((t.caption.size * 1.25).round() as i32).min(band.h);
        let square = |x: i32| Rect::new(x, band.y + (band.h - chevron) / 2, chevron, chevron);
        cx.fill(band, PAPER);

        let (icon, text) = compact(view);
        let width = cx.text.width(&text, bold).ceil() as i32;
        let glyph = square(band.center().x - (chevron + gap + width) / 2);
        cx.icon(icon, glyph, chevron, INK);
        let text_x = glyph.right() + gap;
        cx.line_measured(&text, bold, Rect::new(text_x, band.y, band.right() - text_x, band.h));

        let label = "Show bar";
        let label_w = cx.text.width(label, bold).ceil() as i32;
        let up = square(band.right() - chevron);
        let label_x = up.x - gap - label_w;
        cx.line_measured(label, bold, Rect::new(label_x, band.y, band.right() - label_x, band.h));
        cx.icon(Icon::ChevronUp, up, chevron, INK);

        // A target tall from the screen's bottom, over the last line.
        let target = |x: i32, w: i32| Rect::new(x, screen.bottom() - t.target, w, t.target);
        let status_w = (text_x + width - glyph.x).max(t.target);
        self.folded_touch =
            [target(band.center().x - status_w / 2, status_w), target(label_x - gap, band.right() - label_x + gap)];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readalong::timeline::BookProgress;

    #[test]
    fn the_folded_status_ignores_the_clock() {
        let book = BookProgress { elapsed: Some(1.0), duration: 3725.0, chapter: Some(3), chapter_count: 12 };
        let status = Status {
            state: State::Playing,
            position: Some(61.4),
            duration: Some(3600.0),
            speed: Some(1.5),
            book,
            ..Status::default()
        };
        let mut view = View { status, ..View::default() };
        assert_eq!(
            status_lines(&view),
            ["Playing · 1.5× · Narrated chapter 3/12", "Track 1:01 / 1:00:00 · Book 0:01 / 1:02:05"]
        );
        let folded = compact(&view);
        assert_eq!(folded, (Icon::Play, "1.5× · 3/12".into()));
        view.status.position = Some(62.0);
        view.status.book.elapsed = Some(2.0);
        assert_eq!(compact(&view), folded);

        view.browsing = true;
        view.status.state = State::Paused;
        assert_eq!(status_lines(&view)[0], "Paused · browsing · 1.5× · Narrated chapter 3/12");
        assert_eq!(compact(&view).0, Icon::Pause);

        view.status = Status { state: State::Error, error: Some("the player failed".into()), ..Status::default() };
        assert_eq!(status_lines(&view), ["Unavailable · Narrated chapter —/0", "the player failed"]);
    }
}
