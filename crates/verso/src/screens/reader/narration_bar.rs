//! The narration bar, after KOReadalong's `playbackdialog.lua`. Expanded, it
//! lies over the bottom of the page and hides its last lines: the status, a
//! row with the speed, the transport in one pill and More, and the panel the
//! speed or More opens. Like the Search
//! bar it folds into the page's bottom bar, or to a short line on the edge
//! when that bar is off.

use super::narration_prompt::notice_text;
use crate::geom::{Point, Rect};
use crate::gfx::{HAlign, Icon, TextStyle, Weight};
use crate::i18n::L10n;
use crate::platform::RefreshMode;
use crate::readalong::coordinator::{State, Status};
use crate::readalong::place::SPEEDS;
use crate::screens::format::decimal;
use crate::ui::gesture::{Direction, Gesture};
use crate::ui::theme::{INK, INK_FILL, INK2, INK3, LINE, PAPER, Theme};
use crate::ui::widget::DrawCx;
use crate::ui::widgets::{Button, ButtonKind, IconButton};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BarEvent {
    SeekBack,
    Toggle,
    SeekForward,
    Follow,
    More,
    /// Opens or closes the speed controls.
    Speed,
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

/// What is open under the main row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Panel {
    More,
    Speed,
}

/// How the bar was left; kept when the screen turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BarState {
    pub folded: bool,
    pub panel: Option<Panel>,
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
fn time(seconds: Option<f64>, hours: bool) -> String {
    let Some(seconds) = seconds.filter(|s| s.is_finite() && *s >= 0.0) else { return "—".into() };
    let s = seconds as u64;
    let (h, m, s) = (s / 3600, s % 3600 / 60, s % 60);
    if h > 0 || hours { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// A time counting towards `whole`, and `whole`: the first takes the second's
/// shape, hours and leading zeros included, so that in tabular digits the line
/// holds still as it counts.
fn times(now: Option<f64>, whole: Option<f64>) -> (String, String) {
    let whole = time(whole, false);
    let mut counted = time(now, whole.matches(':').count() == 2);
    if now.is_some() {
        counted.insert_str(0, &"0".repeat(whole.len().saturating_sub(counted.len())));
    }
    (counted, whole)
}

fn state_label(view: &View, l10n: L10n) -> Cow<'static, str> {
    l10n.t(match (view.status.state, view.browsing) {
        (State::Playing, false) => "readalong-playing",
        (State::Playing, true) => "readalong-playing-browsing",
        (State::Paused, false) => "readalong-paused",
        (State::Paused, true) => "readalong-paused-browsing",
        (State::Loading, _) => "readalong-loading",
        (State::Stopping, _) => "readalong-stopping",
        (State::Ended, _) => "readalong-finished",
        (State::Error, _) => "readalong-unavailable-state",
        (State::Idle, _) => "readalong-ready",
    })
}

/// `1×`, `1.5×`, with the language's decimal separator.
fn speed_label(speed: f64, l10n: L10n) -> String {
    let places = usize::from(speed.fract() != 0.0);
    format!("{}×", decimal(speed, places, l10n))
}

/// The second status line's.
fn time_style(t: &Theme) -> TextStyle {
    t.caption.gray(INK2).tabular()
}

/// The two status lines of the expanded bar.
pub(super) fn status_lines(view: &View, l10n: L10n) -> [String; 2] {
    let status = &view.status;
    let mut first = state_label(view, l10n).into_owned();
    let chapter = status.book.chapter.map_or("—".into(), |c| c.to_string());
    let count = status.book.chapter_count.to_string();
    first += " · ";
    first += &l10n.fmt("readalong-chapter", &[("chapter", chapter.into()), ("count", count.into())]);
    let second = match (&status.error, status.state) {
        (Some(error), State::Error | State::Idle) => notice_text(error, l10n),
        _ => {
            let (position, duration) = times(status.position, status.duration);
            let (elapsed, total) = times(status.book.elapsed, Some(status.book.duration));
            l10n.fmt(
                "readalong-times",
                &[
                    ("position", position.into()),
                    ("duration", duration.into()),
                    ("elapsed", elapsed.into()),
                    ("total", total.into()),
                ],
            )
        }
    };
    [first, second]
}

/// The folded bar: it changes only with the state, speed and chapter.
pub(super) fn compact(view: &View, l10n: L10n) -> (Icon, String) {
    let status = &view.status;
    let icon = match status.state {
        State::Playing => Icon::Play,
        State::Paused => Icon::Pause,
        _ => Icon::Headphones,
    };
    let text = match status.book.chapter {
        Some(chapter) if status.narrating() => {
            let speed = status.speed.map_or(String::new(), |s| format!("{} · ", speed_label(s, l10n)));
            format!("{speed}{chapter}/{}", status.book.chapter_count)
        }
        _ if status.narrating() => l10n.t("readalong-name").into_owned(),
        _ => state_label(view, l10n).into_owned(),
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
    speed: Button,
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
        let button = || Button::new("", ButtonKind::Secondary);
        Self {
            rect: Rect::default(),
            lines: [Rect::default(); 2],
            band: None,
            folded_touch: [Rect::default(); 2],
            speed: button(),
            back: button(),
            play: button(),
            forward: button(),
            follow: button(),
            more: button(),
            fold: IconButton::new(Icon::ChevronDown),
            close: IconButton::new(Icon::Close),
            stop: button(),
            resume: button(),
            start: button(),
            start_over: button(),
            returning: button(),
            slower: button(),
            normal: button(),
            faster: button(),
            owns: false,
        }
    }
}

impl NarrationBar {
    /// Lays the expanded bar out and sets what its buttons say.
    fn place(&mut self, t: &Theme, screen: Rect, view: &View, state: BarState, l10n: L10n) {
        let (pad, gap) = (t.mm(1.5), t.mm(1.5));
        let line = t.caption.line_height().ceil() as i32;
        let status = &view.status;
        let more = state.panel == Some(Panel::More);
        // Without speed support its controls aren't there.
        let speed_panel = state.panel == Some(Panel::Speed) && status.speed.is_some();
        let rows = 1 + if more { 3 } else { i32::from(speed_panel) };
        let height = 2 * pad + 2 * line + rows * (t.target + gap);
        self.rect = screen.split_bottom(height).0;
        let content = self.rect.inset_xy(t.margin, pad);
        self.lines = [0, 1].map(|i| Rect::new(content.x, content.y + i * line, content.w, line));
        let row = |i: i32| Rect::new(content.x, content.y + 2 * line + gap + i * (t.target + gap), content.w, t.target);

        // The speed, the transport and More, a little apart.
        let main = row(0);
        let apart = t.mm(3.0);
        self.speed.place(Rect { w: 2 * main.h, ..main }, t);
        self.more.place(Rect { x: main.right() - main.h, w: main.h, ..main }, t);
        let x = main.x + 2 * main.h + apart;
        let transport = Rect { x, w: main.right() - main.h - apart - x, ..main };
        let [back, play, forward] = <[Rect; 3]>::try_from(transport.columns(3, 0)).expect("three columns");
        self.back.place(back, t);
        self.play.place(play, t);
        self.forward.place(forward, t);

        let first = row(1);
        let icons = 2 * (t.target + gap);
        self.follow.place(Rect { w: first.w - icons, ..first }, t);
        self.fold.place(Rect::new(first.right() - 2 * t.target - gap, first.y, t.target, t.target));
        self.close.place(Rect::new(first.right() - t.target, first.y, t.target, t.target));
        let [resume, start, start_over] = <[Rect; 3]>::try_from(row(2).columns(3, gap)).expect("three columns");
        self.resume.place(resume, t);
        self.start.place(start, t);
        self.start_over.place(start_over, t);
        let [stop, returning] = <[Rect; 2]>::try_from(row(3).columns(2, gap)).expect("two columns");
        self.stop.place(stop, t);
        self.returning.place(returning, t);
        let [slower, normal, faster] = <[Rect; 3]>::try_from(row(1).columns(3, gap)).expect("three columns");
        self.slower.place(slower, t);
        self.normal.place(normal, t);
        self.faster.place(faster, t);

        let seekable = status.narrating() && status.duration.is_some();
        self.back.enabled = seekable;
        self.forward.enabled = seekable;
        self.speed.enabled = status.speed.is_some();
        self.speed.label = format!("{}×", decimal(status.speed.unwrap_or(1.0), 1, l10n));
        self.back.label = l10n.t("readalong-seek-back").into_owned();
        self.forward.label = l10n.t("readalong-seek-forward").into_owned();
        self.stop.label = l10n.t("readalong-stop").into_owned();
        self.resume.label = l10n.t("readalong-resume").into_owned();
        self.start.label = l10n.t("readalong-start-here").into_owned();
        self.start_over.label = l10n.t("readalong-start-over").into_owned();
        self.slower.label = l10n.t("readalong-slower").into_owned();
        self.normal.label = l10n.t("readalong-normal-speed").into_owned();
        self.faster.label = l10n.t("readalong-faster").into_owned();
        self.returning.label = l10n.t("readalong-return").into_owned();
        self.play.enabled = !matches!(status.state, State::Loading | State::Stopping | State::Error);
        self.follow.label =
            l10n.t(if view.browsing { "readalong-follow-off" } else { "readalong-follow-on" }).into_owned();
        self.follow.enabled = status.narrating() && more;
        self.fold.enabled = more;
        self.close.enabled = more;
        let idle = matches!(status.state, State::Idle | State::Ended) && more;
        self.stop.enabled = status.narrating() && more;
        self.resume.enabled = idle && view.can_resume;
        self.start.enabled = idle;
        self.start_over.enabled = idle;
        self.returning.enabled = view.can_return && more;
        let speed = status.speed.filter(|_| speed_panel);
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
            (&mut self.speed, BarEvent::Speed),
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

    /// Speed, Play, More and, in More's panel, Close.
    #[cfg(test)]
    pub fn buttons(&self) -> [Rect; 4] {
        [self.speed.rect(), self.play.rect(), self.more.rect(), self.close.rect()]
    }

    /// The speed controls' Faster.
    #[cfg(test)]
    pub fn faster(&self) -> Rect {
        self.faster.rect()
    }

    /// `bottom_bar`: the page's bottom bar band, or None when that bar is off.
    pub fn draw(&mut self, cx: &mut DrawCx, view: &View, state: BarState, bottom_bar: Option<Rect>, screen: Rect) {
        let t = cx.theme;
        self.place(t, screen, view, state, cx.l10n);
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
        let [first, second] = status_lines(view, cx.l10n);
        cx.line(&first, t.caption.weight(Weight::SemiBold).gray(INK), self.lines[0], HAlign::Center);
        cx.line(&second, time_style(t), self.lines[1], HAlign::Center);
        self.draw_main_row(cx, view.status.state == State::Playing);
        match state.panel {
            Some(Panel::More) => {
                for button in [&self.follow, &self.resume, &self.start, &self.start_over, &self.stop, &self.returning] {
                    button.draw(cx);
                }
                self.fold.draw(cx);
                self.close.draw(cx);
            }
            Some(Panel::Speed) if view.status.speed.is_some() => {
                for button in [&self.slower, &self.normal, &self.faster] {
                    button.draw(cx);
                }
            }
            _ => {}
        }
    }

    /// The speed and More as pills of their own, and between them Back, Play
    /// or Pause and Forward sharing one, its middle filled.
    fn draw_main_row(&self, cx: &mut DrawCx, playing: bool) {
        let t = cx.theme;
        let border = t.border as f32;
        let (back, forward) = (self.back.rect(), self.forward.rect());
        let transport = Rect { w: forward.right() - back.x, ..back };
        for (rect, enabled) in [
            (self.speed.rect(), self.speed.enabled),
            (transport, self.back.enabled || self.play.enabled || self.forward.enabled),
            (self.more.rect(), true),
        ] {
            let ink = if enabled { INK } else { LINE };
            cx.canvas.stroke_rounded_rect(rect, rect.h as f32 / 2.0, border, ink);
        }
        // A pressed part inverts inside its pill's outline.
        let part = |cx: &mut DrawCx, button: &Button| {
            if !button.enabled {
                INK3
            } else if button.is_pressed() {
                let inside = button.rect().inset(2 * t.border);
                cx.canvas.fill_rounded_rect(inside, inside.h as f32 / 2.0, INK_FILL);
                cx.hint(button.rect(), RefreshMode::Fast);
                PAPER
            } else {
                INK
            }
        };
        for button in [&self.speed, &self.back, &self.forward] {
            let fg = part(cx, button);
            cx.line(&button.label, t.button.gray(fg), button.rect(), HAlign::Center);
        }
        let fg = part(cx, &self.more);
        cx.icon(Icon::Ellipsis, self.more.rect(), t.icon, fg);
        // The other way round: filled until it is pressed.
        let play = self.play.rect();
        let fg = if !self.play.enabled {
            INK3
        } else if self.play.is_pressed() {
            cx.hint(play, RefreshMode::Fast);
            INK
        } else {
            cx.fill(play, INK_FILL);
            PAPER
        };
        cx.icon(if playing { Icon::Pause } else { Icon::Play }, play, t.icon_small, fg);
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

        let (icon, text) = compact(view, cx.l10n);
        let width = cx.text.width(&text, bold).ceil() as i32;
        let glyph = square(band.center().x - (chevron + gap + width) / 2);
        cx.icon(icon, glyph, chevron, INK);
        let text_x = glyph.right() + gap;
        cx.line_measured(&text, bold, Rect::new(text_x, band.y, band.right() - text_x, band.h));

        let label = cx.l10n.t("search-show-bar");
        let label_w = cx.text.width(&label, bold).ceil() as i32;
        let up = square(band.right() - chevron);
        let label_x = up.x - gap - label_w;
        cx.line_measured(&label, bold, Rect::new(label_x, band.y, band.right() - label_x, band.h));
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
    use crate::platform::audio::Notice;
    use crate::readalong::timeline::BookProgress;

    #[test]
    fn the_time_line_holds_its_width_as_it_counts() {
        let (t, l10n) = (Theme::for_dpi(300), L10n::default());
        let mut text = crate::gfx::TextRenderer::new();
        // A track and a book each side of an hour.
        for (duration, total) in [(1772.0, 50_834.0), (5000.0, 2000.0)] {
            let mut width = |position: f64, elapsed: f64| {
                let book = BookProgress { elapsed: Some(elapsed), duration: total, ..BookProgress::default() };
                let status = Status { position: Some(position), duration: Some(duration), book, ..Status::default() };
                let [_, line] = status_lines(&View { status, ..View::default() }, l10n);
                text.width(&line, time_style(&t))
            };
            let start = width(0.0, 0.0);
            for share in [0.004, 0.04, 0.071, 0.34, 0.41, 0.72, 0.9999] {
                let at = width(duration * share, total * share);
                assert!((at - start).abs() < 0.01, "{share} of {duration}: {at} for {start}");
            }
        }
    }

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
        let l10n = L10n::default();
        assert_eq!(
            status_lines(&view, l10n),
            ["Playing · Narrated chapter 3/12", "Track 0:01:01 / 1:00:00 · Book 0:00:01 / 1:02:05"]
        );
        let folded = compact(&view, l10n);
        assert_eq!(folded, (Icon::Play, "1.5× · 3/12".into()));
        view.status.position = Some(62.0);
        view.status.book.elapsed = Some(2.0);
        assert_eq!(compact(&view, l10n), folded);

        view.browsing = true;
        view.status.state = State::Paused;
        assert_eq!(status_lines(&view, l10n)[0], "Paused · browsing · Narrated chapter 3/12");
        assert_eq!(compact(&view, l10n).0, Icon::Pause);

        let error = Some(Notice::with("readalong-error-other", "the player failed"));
        view.status = Status { state: State::Error, error, ..Status::default() };
        assert_eq!(status_lines(&view, l10n), ["Unavailable · Narrated chapter —/0", "the player failed"]);
    }
}
