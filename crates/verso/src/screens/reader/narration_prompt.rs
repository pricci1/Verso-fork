//! Why Read along couldn't start or stopped, on a sheet: the messages are too
//! long for a toast. It leaves the narration bar open, so that Start can be
//! pressed again.

use crate::geom::Rect;
use crate::gfx::HAlign;
use crate::i18n::L10n;
use crate::platform::audio::Notice;
use crate::screens::update::sheet;
use crate::ui::gesture::Gesture;
use crate::ui::theme::Theme;
use crate::ui::widget::DrawCx;
use crate::ui::widgets::{Button, ButtonKind, Sheet};

pub(super) struct NarrationPrompt {
    sheet: Sheet,
    message: String,
    text: Rect,
    ok: Button,
}

impl NarrationPrompt {
    /// `error` as the player or the coordinator gave it; `over`: narration
    /// can't be started again until the book is reopened.
    pub fn new(t: &Theme, screen: Rect, error: &str, over: bool, l10n: L10n) -> Self {
        let mut letters = error.chars();
        let mut message: String = letters.next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
        message.push_str(letters.as_str());
        if !message.ends_with('.') {
            message.push('.');
        }
        if over {
            message.push(' ');
            message.push_str(&l10n.t("readalong-reopen"));
        }
        let sheet = sheet(l10n.t("readalong-name"), t.mm(58.0), screen, t);
        let c = sheet.content(t);
        let mut ok = Button::new(l10n.t("common-ok"), ButtonKind::Primary);
        ok.place(Rect::new(c.x, c.bottom() - t.margin - t.button_h, c.w, t.button_h), t);
        let text = Rect { h: ok.rect().y - c.y - t.mm(2.0), ..c };
        Self { sheet, message, text, ok }
    }

    #[cfg(test)]
    pub fn message(&self) -> &str {
        &self.message
    }

    #[cfg(test)]
    pub fn ok_rect(&self) -> Rect {
        self.ok.rect()
    }

    pub fn draw(&self, cx: &mut DrawCx) {
        self.sheet.draw(cx);
        cx.paragraph(&self.message, cx.theme.body, self.text, HAlign::Left);
        self.ok.draw(cx);
    }

    /// True when it should close.
    pub fn on_gesture(&mut self, g: &Gesture) -> bool {
        self.sheet.on_gesture(g) || self.ok.on_gesture(g)
    }
}

/// `notice` in the interface language.
pub(super) fn notice_text(notice: &Notice, l10n: L10n) -> String {
    match &notice.detail {
        Some(detail) => l10n.fmt(notice.id, &[("detail", detail.as_str().into())]),
        None => l10n.t(notice.id).into_owned(),
    }
}

/// The longest messages, for `screens/fit_tests.rs`.
#[cfg(test)]
pub(super) fn fit_samples(
    t: &Theme,
    screen: Rect,
    text: &mut crate::gfx::TextRenderer,
    l10n: L10n,
) -> Vec<crate::ui::fit::Parts> {
    let longest = ["readalong-error-no-bluetooth", "readalong-error-player-stopped", "readalong-error-no-space"];
    longest
        .map(|id| {
            let p = NarrationPrompt::new(t, screen, &l10n.t(id), true, l10n);
            let needed = crate::ui::fit::text_h(text, &p.message, t.body, p.text.w);
            crate::ui::fit::Parts::new("NarrationPrompt", p.sheet.rect(), [p.ok.rect()]).body(p.text, needed)
        })
        .into()
}
