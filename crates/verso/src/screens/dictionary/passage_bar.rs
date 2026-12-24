//! The floating bar beside a selected passage. A long-press on Highlight
//! turns its cells into the style picker until a choice or a touch outside.
use super::{
    style_picker::{Picked, StylePicker},
    tabs::too_long,
};
use crate::{
    annotations::Mark,
    geom::Rect,
    gfx::{HAlign, Icon, Weight},
    platform::RefreshMode,
    ui::{
        gesture::Gesture,
        theme::{INK, INK_FILL, INK3, LINE, PAPER, Theme},
        widget::{DrawCx, Press, PressEvent},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionAction {
    Dismiss,
    Dictionary,
    Wikipedia,
    Translate,
    Search,
    Highlight,
    /// Highlight was long-pressed: open the style picker (`pick_style`).
    PickStyle,
    /// Save the highlight with what was picked.
    HighlightAs(Mark),
    Note,
    Extend,
    /// Narrate from the passage, in a narrated book.
    ReadFromHere,
}

/// The bar's cells, left to right; the first is the primary action.
const SELECTION_ACTIONS: [(Icon, &str, SelectionAction); 7] = [
    (Icon::Highlighter, "Highlight", SelectionAction::Highlight),
    (Icon::Pencil, "Note", SelectionAction::Note),
    (Icon::Search, "Search", SelectionAction::Search),
    (Icon::BookOpen, "Dict", SelectionAction::Dictionary),
    (Icon::Globe, "Wiki", SelectionAction::Wikipedia),
    (Icon::Transfer, "Translate", SelectionAction::Translate),
    (Icon::Extend, "Extend", SelectionAction::Extend),
];

/// The eighth cell, in a narrated book.
const READ_FROM_HERE: (Icon, &str, SelectionAction) = (Icon::Headphones, "From here", SelectionAction::ReadFromHere);

/// The actions for a selected passage: a floating card of seven cells beside
/// the selection, in the pop-up menu's style, leaving the page open. With
/// Read from here it is wider, or two rows of four where eight cells would be
/// narrower than seven are.
pub struct SelectionActions {
    rect: Rect,
    cells: Vec<(Rect, (Icon, &'static str, SelectionAction))>,
    /// The passage is too long for Wikipedia: Wiki is gray and ignores taps.
    long: bool,
    pressed: Option<usize>,
    press: Press,
    /// A touch started outside the card.
    outside: bool,
    /// In place of the cells after a long-press on Highlight.
    picker: Option<StylePicker>,
}
impl SelectionActions {
    /// Below `selection` (the passage's bounding box) if there's room,
    /// otherwise above it, leaving room for the handles; a passage that
    /// fills the page gets the bar at the bottom margin.
    pub fn new(t: &Theme, screen: Rect, selection: Rect, text: &str, narrated: bool) -> Self {
        let m = t.margin;
        let actions: Vec<_> = SELECTION_ACTIONS.into_iter().chain(narrated.then_some(READ_FROM_HERE)).collect();
        let seven = (screen.w - 2 * m).min(t.mm(115.0));
        let count = actions.len() as i32;
        let wide = (seven - 2 * t.border) / SELECTION_ACTIONS.len() as i32 * count + 2 * t.border;
        let (w, cols) = match narrated {
            false => (seven, count),
            true if wide <= screen.w - 2 * m => (wide, count),
            true => (seven, count / 2),
        };
        let rows = count / cols;
        let row_h = t.mm(11.5);
        let h = rows * (row_h - 2 * t.border) + 2 * t.border;
        let clearance = t.mm(4.5);
        let x = (selection.center().x - w / 2).clamp(screen.x + m, screen.right() - m - w);
        let (below, above) = (selection.bottom() + clearance, selection.y - clearance - h);
        let y = if below + h <= screen.bottom() - m {
            below
        } else if above >= screen.y + m {
            above
        } else {
            screen.bottom() - m - h
        };
        let rect = Rect::new(x, y, w, h);
        let inner = rect.inset(t.border);
        let (cell_w, cell_h) = (inner.w / cols, inner.h / rows);
        let cells = actions
            .into_iter()
            .enumerate()
            .map(|(i, action)| {
                let (col, row) = (i as i32 % cols, i as i32 / cols);
                let (x, y) = (inner.x + col * cell_w, inner.y + row * cell_h);
                // The last cell of each row and column takes the remainder.
                let w = if col + 1 == cols { inner.right() - x } else { cell_w };
                let h = if row + 1 == rows { inner.bottom() - y } else { cell_h };
                (Rect::new(x, y, w, h), action)
            })
            .collect();
        Self { rect, cells, long: too_long(text), pressed: None, press: Press::default(), outside: false, picker: None }
    }
    #[cfg(test)]
    pub(crate) fn rect(&self) -> Rect {
        self.rect
    }
    /// Shows the style picker in the cells' place, `mark` selected; `color`
    /// screens also pick a colour.
    pub fn pick_style(&mut self, t: &Theme, mark: Mark, color: bool) {
        let mut picker = StylePicker::new(mark, color);
        picker.place(t, self.rect.inset_xy(t.border + t.mm(1.2), t.border + t.mm(0.8)));
        self.picker = Some(picker);
    }
    #[cfg(test)]
    pub(crate) fn picker(&self) -> Option<&StylePicker> {
        self.picker.as_ref()
    }
    fn enabled(&self, i: usize) -> bool {
        !self.long || self.cells[i].1.2 != SelectionAction::Wikipedia
    }
    /// The area the bar covers, including its shadow.
    pub fn bounds(&self, t: &Theme) -> Rect {
        self.rect.union(&self.rect.moved(t.mm(1.0), t.mm(1.0)))
    }
    /// Where each action is, for tests.
    #[cfg(test)]
    pub(crate) fn cell(&self, action: SelectionAction) -> Rect {
        self.cells.iter().find(|(_, (_, _, a))| *a == action).expect("an action of the bar").0
    }
    fn radius(t: &Theme) -> f32 {
        t.mm(2.2) as f32
    }
    /// What shows: the pressed cell, or the style picker.
    pub fn visual_state(&self) -> (Option<usize>, bool) {
        (self.pressed.filter(|_| self.press.is_down()), self.picker.is_some())
    }
    pub fn on_gesture(&mut self, g: &Gesture) -> Option<SelectionAction> {
        if let Some(picker) = &mut self.picker {
            return match picker.on_gesture(g)? {
                Picked::Mark(mark) => Some(SelectionAction::HighlightAs(mark)),
                Picked::Close => {
                    self.picker = None;
                    None
                }
            };
        }
        if let Gesture::Down(p) = *g {
            self.outside = !self.rect.contains(p);
            self.pressed = self.cells.iter().position(|(r, _)| r.contains(p)).filter(|&i| self.enabled(i));
        }
        if self.outside {
            // Any touch that starts outside dismisses the selection when it ends.
            return g.ends_touch().then_some(SelectionAction::Dismiss);
        }
        let i = self.pressed?;
        let (cell, (_, _, action)) = self.cells[i];
        let event = match self.press.on_gesture(g, cell) {
            // While the finger is still down, like a long-press on a book;
            // the press ends, so lifting it does nothing more.
            Some(PressEvent::LongPress) if action == SelectionAction::Highlight => {
                self.press = Press::default();
                Some(SelectionAction::PickStyle)
            }
            // Elsewhere a long-press is a slow tap.
            Some(PressEvent::Tap | PressEvent::LongPressEnd) => Some(action),
            _ => None,
        };
        if !self.press.is_down() {
            self.pressed = None;
        }
        event
    }
    /// Fills a cell, rounding only the corners that lie in the card's.
    fn fill_cell(&self, cx: &mut DrawCx, r: Rect, gray: u8) {
        let t = cx.theme;
        let radius = Self::radius(t) - t.border as f32;
        cx.canvas.fill_rounded_rect(r, radius, gray);
        let inner = self.rect.inset(t.border);
        let c = (radius.ceil() as i32).min(r.w / 2).min(r.h / 2);
        for (left, top) in [(true, true), (false, true), (true, false), (false, false)] {
            let outer_x = if left { r.x == inner.x } else { r.right() == inner.right() };
            let outer_y = if top { r.y == inner.y } else { r.bottom() == inner.bottom() };
            if !(outer_x && outer_y) {
                let x = if left { r.x } else { r.right() - c };
                let y = if top { r.y } else { r.bottom() - c };
                cx.fill(Rect::new(x, y, c, c), gray);
            }
        }
    }
    pub fn draw(&self, cx: &mut DrawCx) {
        let t = cx.theme;
        let (r, radius) = (self.rect, Self::radius(t));
        cx.canvas.fill_rounded_rect(r.moved(t.mm(1.0), t.mm(1.0)), radius, cx.shadow_gray());
        cx.canvas.fill_rounded_rect(r, radius, PAPER);
        if let Some(picker) = &self.picker {
            picker.draw(cx);
            cx.canvas.stroke_rounded_rect(r, radius, t.border as f32, INK);
            return;
        }
        let label_style = t.caption.weight(Weight::SemiBold);
        let (icon, gap) = (t.icon_small, t.mm(0.9));
        let label_h = label_style.line_height().ceil() as i32;
        let inner = self.rect.inset(t.border);
        for (i, &(cell, (glyph, label, _))) in self.cells.iter().enumerate() {
            let primary = i == 0;
            let pressed = self.pressed == Some(i) && self.press.is_down();
            // Pressed cells invert, like buttons.
            let fg = if primary != pressed {
                self.fill_cell(cx, cell, INK_FILL);
                PAPER
            } else if self.enabled(i) {
                INK
            } else {
                INK3
            };
            if pressed {
                cx.hint(cell, RefreshMode::Fast);
            }
            // No line beside the filled primary cell.
            if i != 1 && cell.x > inner.x {
                cx.fill(Rect::new(cell.x - t.hairline / 2, cell.y, t.hairline, cell.h), LINE);
            }
            if cell.y > inner.y {
                cx.fill(Rect::new(cell.x, cell.y - t.hairline / 2, cell.w, t.hairline), LINE);
            }
            let top = cell.y + (cell.h - icon - gap - label_h) / 2;
            cx.icon(glyph, Rect::new(cell.x, top, cell.w, icon), icon, fg);
            let text = Rect::new(cell.x + t.mm(0.5), top + icon + gap, cell.w - t.mm(1.0), label_h);
            cx.line(label, label_style.gray(fg), text, HAlign::Center);
        }
        cx.canvas.stroke_rounded_rect(r, radius, t.border as f32, INK);
    }
}
