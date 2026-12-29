//! The narration bar, after KOReadalong's `playbackdialog.lua`. Expanded, it
//! lies over the bottom of the page and hides its last lines: the chapter with
//! fold and close, the track's progress and times, the transport, and a last
//! row that holds the page-turning switch while narrating, Resume and Start
//! over when nothing plays, and the speed controls when the speed opens them.
//! Every row keeps its height, so the bar never changes size. Like the Search
//! bar it folds into the page's bottom bar, or to a short line on the edge
//! when that bar is off.

use super::narration_prompt::notice_text;
use super::readalong::SEEK_SECONDS;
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
use crate::ui::widgets::toggle::draw_pill;
use crate::ui::widgets::{Button, ButtonKind, IconButton, ToggleCell};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BarEvent {
    SeekBack,
    Toggle,
    SeekForward,
    /// The page-turning switch.
    Follow,
    /// Opens or closes the speed controls.
    Speed,
    Fold,
    Unfold,
    Close,
    Stop,
    Resume,
    StartOver,
    Slower,
    ResetSpeed,
    Faster,
}

/// How the bar was left; kept when the screen turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BarState {
    pub folded: bool,
    /// The speed controls are open.
    pub speed: bool,
}

/// What the bar shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct View {
    pub status: Status,
    pub browsing: bool,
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

/// `1×`, `1.5×`, with the language's decimal separator.
fn speed_label(speed: f64, l10n: L10n) -> String {
    let places = usize::from(speed.fract() != 0.0);
    format!("{}×", decimal(speed, places, l10n))
}

/// The times'.
fn time_style(t: &Theme) -> TextStyle {
    t.caption.gray(INK2).tabular()
}

/// The bar's heading: the chapter being heard, else what playback is doing.
pub(super) fn title(view: &View, l10n: L10n) -> String {
    let status = &view.status;
    let id = match status.state {
        State::Playing | State::Paused => {
            let chapter = status.book.chapter.map_or("—".into(), |c| c.to_string());
            let count = status.book.chapter_count.to_string();
            return l10n.fmt("readalong-chapter-of", &[("chapter", chapter.into()), ("count", count.into())]);
        }
        State::Loading => "readalong-loading",
        State::Stopping => "readalong-stopping",
        State::Ended => "readalong-finished",
        State::Error => "readalong-unavailable-state",
        State::Idle => "readalong-ready",
    };
    l10n.t(id).into_owned()
}

/// The track's times and the book's, or why nothing plays and nothing.
pub(super) fn time_line(view: &View, l10n: L10n) -> [String; 2] {
    let status = &view.status;
    if let (Some(error), State::Error | State::Idle) = (&status.error, status.state) {
        return [notice_text(error, l10n), String::new()];
    }
    let (position, duration) = times(status.position, status.duration);
    let (elapsed, total) = times(status.book.elapsed, Some(status.book.duration));
    [
        l10n.fmt("readalong-track-time", &[("position", position.into()), ("duration", duration.into())]),
        l10n.fmt("readalong-book-time", &[("elapsed", elapsed.into()), ("total", total.into())]),
    ]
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
        _ => title(view, l10n),
    };
    (icon, text)
}

/// What the expanded bar's last row holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LastRow {
    Follow,
    Start,
    Speed,
}

fn last_row(view: &View, state: BarState) -> LastRow {
    // Until the session tells the speed, its controls aren't there.
    if state.speed && view.status.speed.is_some() {
        LastRow::Speed
    } else if matches!(view.status.state, State::Idle | State::Ended) {
        LastRow::Start
    } else {
        LastRow::Follow
    }
}

/// Where the expanded bar's rows are.
#[derive(Default)]
struct Rows {
    header: Rect,
    progress: Rect,
    times: Rect,
    last: Rect,
}

pub(super) struct NarrationBar {
    rect: Rect,
    rows: Rows,
    /// The bottom bar's band the folded bar shows in, or None for the edge
    /// line. Set by `draw`.
    band: Option<Rect>,
    /// Where a touch unfolds the folded bar.
    folded_touch: [Rect; 2],
    fold: IconButton,
    close: IconButton,
    speed: Button,
    back: Button,
    play: Button,
    forward: Button,
    stop: Button,
    /// The page-turning switch.
    follow: ToggleCell,
    resume: Button,
    start_over: Button,
    slower: Button,
    normal: Button,
    faster: Button,
    /// The current touch started on the bar.
    owns: bool,
}

impl Default for NarrationBar {
    fn default() -> Self {
        let button = || Button::new("", ButtonKind::Secondary);
        // Placed, and given its words, by `place`.
        let follow = ToggleCell::new("", true, Rect::default(), &Theme::for_dpi(300));
        Self {
            rect: Rect::default(),
            rows: Rows::default(),
            band: None,
            folded_touch: [Rect::default(); 2],
            fold: IconButton::new(Icon::ChevronDown),
            close: IconButton::new(Icon::Close),
            speed: button(),
            back: button(),
            play: button(),
            forward: button(),
            stop: button(),
            follow,
            resume: button(),
            start_over: button(),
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
        let heights = [t.target, t.mm(2.0), line, t.mm(14.0), t.target];
        let height = 2 * pad + heights.iter().sum::<i32>() + 2 * gap;
        self.rect = screen.split_bottom(height).0;
        let content = self.rect.inset_xy(t.margin, pad);
        let mut y = content.y;
        // A gap each side of the transport.
        let [header, progress, times, transport, last] =
            [(0, 0), (1, 0), (2, 0), (3, gap), (4, gap)].map(|(row, above)| {
                y += above + heights[row];
                Rect::new(content.x, y - heights[row], content.w, heights[row])
            });
        self.rows = Rows { header, progress, times, last };

        self.fold.place(Rect::new(header.right() - 2 * t.target - gap, header.y, t.target, t.target));
        self.close.place(Rect::new(header.right() - t.target, header.y, t.target, t.target));
        let [speed, back, play, forward, stop] = <[Rect; 5]>::try_from(transport.columns(5, 0)).expect("five columns");
        self.speed.place(speed.center_box(speed.w, t.target), t);
        self.back.place(back.center_box(t.target, t.target), t);
        self.play.place(play.center_box(transport.h, transport.h), t);
        self.forward.place(forward.center_box(t.target, t.target), t);
        self.stop.place(stop, t);

        // The switch's row, after its book icon.
        let after = t.icon + 2 * gap;
        self.follow.cell = Rect::new(last.x + after, last.y, last.w - after, last.h);
        self.follow.toggle.place(last.right(), last.center().y, t);
        let [resume, start_over] = <[Rect; 2]>::try_from(last.columns(2, gap)).expect("two columns");
        self.resume.place(resume, t);
        self.start_over.place(start_over, t);
        let [slower, normal, faster] = <[Rect; 3]>::try_from(last.columns(3, gap)).expect("three columns");
        self.slower.place(slower, t);
        self.normal.place(normal, t);
        self.faster.place(faster, t);

        let status = &view.status;
        let seekable = status.narrating() && status.duration.is_some();
        self.back.enabled = seekable;
        self.forward.enabled = seekable;
        self.play.enabled = !matches!(status.state, State::Loading | State::Stopping | State::Error);
        self.stop.enabled = status.narrating();
        self.speed.enabled = status.speed.is_some();
        self.speed.label = format!("{}×", decimal(status.speed.unwrap_or(1.0), 1, l10n));
        self.stop.label = l10n.t("readalong-stop").into_owned();
        self.follow.label = l10n.t("readalong-turn-pages");
        self.follow.toggle.on = !view.browsing;
        self.resume.label = l10n.t("readalong-resume").into_owned();
        self.start_over.label = l10n.t("readalong-start-over").into_owned();
        self.slower.label = l10n.t("readalong-slower").into_owned();
        self.normal.label = l10n.t("readalong-normal-speed").into_owned();
        self.faster.label = l10n.t("readalong-faster").into_owned();

        // Only what the last row shows takes touches.
        let last = last_row(view, state);
        self.follow.toggle.enabled = last == LastRow::Follow && status.narrating();
        self.resume.enabled = last == LastRow::Start && view.can_resume;
        self.start_over.enabled = last == LastRow::Start;
        let speed = status.speed.filter(|_| last == LastRow::Speed);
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
            (&mut self.stop, BarEvent::Stop),
            (&mut self.resume, BarEvent::Resume),
            (&mut self.start_over, BarEvent::StartOver),
            (&mut self.slower, BarEvent::Slower),
            (&mut self.normal, BarEvent::ResetSpeed),
            (&mut self.faster, BarEvent::Faster),
        ] {
            if button.on_gesture(g) {
                event = Some(tapped);
            }
        }
        if self.follow.toggle.enabled && self.follow.on_gesture(g).is_some() {
            event = Some(BarEvent::Follow);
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

    /// Speed, Play, the switch and Close.
    #[cfg(test)]
    pub fn buttons(&self) -> [Rect; 4] {
        [self.speed.rect(), self.play.rect(), self.follow.toggle.rect(), self.close.rect()]
    }

    /// The speed controls' Faster, and Start over.
    #[cfg(test)]
    pub fn faster_and_start_over(&self) -> [Rect; 2] {
        [self.faster.rect(), self.start_over.rect()]
    }

    #[cfg(test)]
    pub fn fit_samples(
        t: &Theme,
        screen: Rect,
        text: &mut crate::gfx::TextRenderer,
        l10n: L10n,
    ) -> Vec<crate::ui::fit::Parts> {
        use crate::ui::fit::Parts;
        // Hours of track in a longer book, and every row.
        let status = Status {
            state: State::Playing,
            position: Some(3599.0),
            duration: Some(36_000.0),
            speed: Some(2.5),
            book: crate::readalong::timeline::BookProgress {
                elapsed: Some(3599.0),
                duration: 360_000.0,
                chapter: Some(188),
                chapter_count: 188,
            },
            ..Status::default()
        };
        let view = View { status, ..View::default() };
        let mut bar = Self::default();
        bar.place(t, screen, &view, BarState::default(), l10n);
        let parts = [&bar.speed, &bar.back, &bar.play, &bar.forward, &bar.stop].map(Button::rect);
        let [track, book] = time_line(&view, l10n);
        let style = time_style(t);
        let times_w = (text.width(&track, style) + text.width(&book, style)).ceil() as i32 + t.mm(2.0);
        let mut samples = vec![
            Parts::new("NarrationBar", bar.rect, parts),
            Parts::new("NarrationBar times", bar.rect, []).title(bar.rows.times, times_w),
        ];
        let label_w = bar.follow.toggle.rect().x - bar.follow.cell.x - t.mm(1.2);
        let label = text.width(&bar.follow.label, t.small).ceil() as i32;
        let room = Rect { w: label_w, ..bar.follow.cell };
        samples.push(Parts::new("NarrationBar switch", bar.rect, []).title(room, label));
        for (name, button) in [
            ("NarrationBar Resume", &bar.resume),
            ("NarrationBar Start over", &bar.start_over),
            ("NarrationBar Reset", &bar.normal),
        ] {
            let (room, needed) = button.label_fit(text, t);
            samples.push(Parts::new(name, bar.rect, []).title(room, needed));
        }
        samples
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
        self.draw_header(cx, view);
        self.draw_progress(cx, view);
        self.draw_transport(cx, view, state);
        self.draw_last_row(cx, view, state);
    }

    fn draw_header(&self, cx: &mut DrawCx, view: &View) {
        let (t, header) = (cx.theme, self.rows.header);
        cx.icon(Icon::Headphones, Rect { w: t.icon, ..header }, t.icon, INK);
        let x = header.x + t.icon + t.mm(3.0);
        let room = Rect::new(x, header.y, self.fold.rect().x - x, header.h);
        cx.line(&title(view, cx.l10n), t.heading, room, HAlign::Left);
        self.fold.draw(cx);
        self.close.draw(cx);
    }

    /// The track's progress line, and the times under it.
    fn draw_progress(&self, cx: &mut DrawCx, view: &View) {
        let (t, row) = (cx.theme, self.rows.progress);
        let (rule, heard) = (t.hairline, t.mm(0.8).max(2));
        cx.fill(Rect::new(row.x, row.center().y - rule / 2, row.w, rule), LINE);
        let status = &view.status;
        if let Some((position, duration)) = status.position.zip(status.duration).filter(|&(_, d)| d > 0.0) {
            let w = (f64::from(row.w) * (position / duration).clamp(0.0, 1.0)).round() as i32;
            cx.fill(Rect::new(row.x, row.center().y - heard / 2, w, heard), INK);
        }
        let [track, book] = time_line(view, cx.l10n);
        cx.line(&track, time_style(t), self.rows.times, HAlign::Left);
        cx.line(&book, time_style(t), self.rows.times, HAlign::Right);
    }

    /// The speed, Back, a round Play or Pause, Forward and Stop.
    fn draw_transport(&self, cx: &mut DrawCx, view: &View, state: BarState) {
        let t = cx.theme;
        // A button's colour; pressed, it inverts.
        let ink = |cx: &mut DrawCx, button: &Button| {
            if !button.enabled {
                INK3
            } else if button.is_pressed() {
                let r = button.rect();
                cx.canvas.fill_rounded_rect(r, t.radius, INK_FILL);
                cx.hint(r, RefreshMode::Fast);
                PAPER
            } else {
                INK
            }
        };

        let fg = ink(cx, &self.speed);
        let open = state.speed && view.status.speed.is_some();
        let chevron = if open { Icon::ChevronDown } else { Icon::ChevronUp };
        let (speed, style) = (self.speed.rect(), t.heading.gray(fg));
        let label_w = cx.text.width(&self.speed.label, style).ceil() as i32;
        let gap = t.mm(1.0);
        let x = speed.center().x - (label_w + gap + t.icon_small) / 2;
        cx.line(&self.speed.label, style, Rect::new(x, speed.y, label_w + 2, speed.h), HAlign::Left);
        cx.icon(chevron, Rect::new(x + label_w + gap, speed.y, t.icon_small, speed.h), t.icon_small, fg);

        for (button, icon) in [(&self.back, Icon::SeekBack), (&self.forward, Icon::SeekForward)] {
            let fg = ink(cx, button);
            let r = button.rect();
            cx.icon(icon, r, r.h, fg);
            // Inside the icon's circle, a twenty-fourth below the middle.
            let inside = r.moved(0, r.h / 24);
            cx.line(&decimal(SEEK_SECONDS, 0, cx.l10n), t.button.gray(fg), inside, HAlign::Center);
        }

        let play = self.play.rect();
        let (center, radius) = (play.center(), play.h as f32 / 2.0);
        let fg = if !self.play.enabled {
            cx.canvas.stroke_rounded_rect(play, radius, t.border as f32, LINE);
            INK3
        } else if self.play.is_pressed() {
            cx.canvas.stroke_rounded_rect(play, radius, t.border as f32, INK);
            cx.hint(play, RefreshMode::Fast);
            INK
        } else {
            cx.canvas.fill_circle(center.x as f32, center.y as f32, radius, INK_FILL);
            PAPER
        };
        let icon = if view.status.state == State::Playing { Icon::Pause } else { Icon::Play };
        cx.icon(icon, play, play.h * 2 / 5, fg);

        // Stop: a square over its name.
        let fg = ink(cx, &self.stop);
        let stop = self.stop.rect();
        let line = t.caption.line_height().ceil() as i32;
        let y = stop.center().y - (t.icon + line) / 2;
        cx.icon(Icon::Stop, Rect::new(stop.x, y, stop.w, t.icon), t.icon, fg);
        let style = t.caption.weight(Weight::SemiBold).gray(fg);
        cx.line(&self.stop.label, style, Rect::new(stop.x, y + t.icon, stop.w, line), HAlign::Center);
    }

    fn draw_last_row(&self, cx: &mut DrawCx, view: &View, state: BarState) {
        let (t, row) = (cx.theme, self.rows.last);
        cx.hline(row.y - t.mm(0.75), row.x, row.right(), t.hairline, LINE);
        match last_row(view, state) {
            LastRow::Follow => {
                let ink = if self.follow.toggle.enabled { INK } else { INK3 };
                cx.icon(Icon::BookOpen, Rect { w: t.icon, ..row }, t.icon, ink);
                let room = self.follow.toggle.rect().x - self.follow.cell.x - t.mm(1.2);
                let label = Rect { w: room, ..self.follow.cell };
                let fits = cx.text.width(&self.follow.label, t.body) <= room as f32;
                let style = if fits { t.body } else { t.small };
                cx.line(&self.follow.label, style.gray(ink), label, HAlign::Left);
                draw_pill(cx, self.follow.toggle.rect(), self.follow.toggle.on, self.follow.toggle.enabled);
            }
            LastRow::Start => {
                self.resume.draw(cx);
                self.start_over.draw(cx);
            }
            LastRow::Speed => {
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
                let times = time_line(&View { status, ..View::default() }, l10n);
                times.map(|line| text.width(&line, time_style(&t)))
            };
            let start = width(0.0, 0.0);
            for share in [0.004, 0.04, 0.071, 0.34, 0.41, 0.72, 0.9999] {
                let at = width(duration * share, total * share);
                let still = at.iter().zip(start).all(|(at, start)| (at - start).abs() < 0.01);
                assert!(still, "{share} of {duration}: {at:?} for {start:?}");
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
        assert_eq!(title(&view, l10n), "Chapter 3 of 12");
        assert_eq!(time_line(&view, l10n), ["Track 0:01:01 / 1:00:00", "Book 0:00:01 / 1:02:05"]);
        let folded = compact(&view, l10n);
        assert_eq!(folded, (Icon::Play, "1.5× · 3/12".into()));
        view.status.position = Some(62.0);
        view.status.book.elapsed = Some(2.0);
        assert_eq!(compact(&view, l10n), folded);

        view.status.state = State::Paused;
        assert_eq!(compact(&view, l10n).0, Icon::Pause);

        let error = Some(Notice::with("readalong-error-other", "the player failed"));
        view.status = Status { state: State::Error, error, ..Status::default() };
        assert_eq!(title(&view, l10n), "Unavailable");
        assert_eq!(time_line(&view, l10n), ["the player failed", ""]);
    }
}
