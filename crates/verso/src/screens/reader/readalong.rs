//! One-shot detection after the first page presents. Each Reader owns its
//! result channel, so a closed book cannot deliver a toast to the next book.
//! Narration geometry is keyed to the presented page and never enters the
//! page cache or the annotation store.

use super::{EventCx, Reader};
use crate::document::TextLine;
use crate::document::thread::{Command, ReadAlongQuery, ReadAlongResult};
use crate::geom::Rect;
use crate::library::format::BookFormat;
use crate::platform::RefreshMode;
use crate::readalong::overlays::{self, DeclaredOverlay, Overlays};
use crate::store::NarrationMark;
use std::sync::mpsc;

pub(super) type Detection = mpsc::Receiver<Result<Option<Overlays>, ()>>;

#[derive(Default)]
pub(super) struct Narration {
    pub clip: Option<usize>,
    pub page: Option<(u64, usize)>,
    id: u64,
    pending: bool,
    boxes: Vec<(Rect, Option<TextLine>)>,
    pub marks: Vec<Rect>,
}

impl Reader {
    pub(super) fn update_narration(&mut self, cx: &mut EventCx) {
        if self.narration.clip.is_none() {
            return;
        }
        let page = self
            .shown
            .as_ref()
            .filter(|p| p.generation == self.cache.generation && !self.trying && !self.laying_out)
            .map(|p| (p.generation, p.number));
        if self.narration.page.is_some() && page != self.narration.page {
            self.reset_narration_page(cx);
        }
        if self.narration.page.is_none()
            && let Some((generation, number)) = page
            && let Some(i) = self.narration.clip
            && let Some(clips) = self.readalong.as_ref().and_then(|o| o.timeline.clips.get(i..))
            && let Some((clip, rest)) = clips.split_first()
        {
            let next = rest
                .iter()
                .take_while(|c| c.spine_index == clip.spine_index && c.text_path == clip.text_path)
                .find(|c| c.text_fragment != clip.text_fragment)
                .cloned();
            self.narration.page = Some((generation, number));
            self.narration.pending = true;
            self.worker.send(Command::ReadAlong {
                generation,
                id: self.narration.id,
                query: ReadAlongQuery::Resolve { clip: clip.clone(), next },
            });
        }
        self.paint_narration(cx);
    }

    pub(super) fn reset_narration_page(&mut self, cx: &mut EventCx) {
        self.narration.id += 1;
        self.narration.page = None;
        self.narration.pending = false;
        self.narration.boxes.clear();
        self.paint_narration(cx);
    }

    pub(super) fn narration_busy(&self) -> bool {
        self.narration.pending
    }

    pub(super) fn narration_reply(&mut self, generation: u64, id: u64, result: ReadAlongResult, cx: &mut EventCx) {
        self.update_narration(cx);
        let Some((shown_generation, page)) = self.narration.page else { return };
        if generation != shown_generation || id != self.narration.id {
            return;
        }
        match result {
            ReadAlongResult::Resolve(Some(range)) => self.worker.send(Command::ReadAlong {
                generation,
                id,
                query: ReadAlongQuery::PassageRects { page, range },
            }),
            ReadAlongResult::Resolve(None) => self.narration.pending = false,
            ReadAlongResult::PassageRects(boxes) => {
                self.narration.pending = false;
                self.narration.boxes = boxes.unwrap_or_default();
                self.paint_narration(cx);
            }
            _ => (),
        }
    }

    fn paint_narration(&mut self, cx: &mut EventCx) {
        let thickness = cx.theme.mm(0.2).max(1);
        let boxes = &self.narration.boxes;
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
        if marks != self.narration.marks {
            for &rect in self
                .narration
                .marks
                .iter()
                .filter(|r| !marks.contains(r))
                .chain(marks.iter().filter(|r| !self.narration.marks.contains(r)))
            {
                cx.refresh(rect, RefreshMode::Ui);
            }
            self.narration.marks = marks;
        }
    }

    pub(super) fn detect_overlays(&mut self) {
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
            Ok(_) => self.overlay_detection = Some(rx),
            Err(error) => log::warn!("couldn't start read-along detection: {error}"),
        }
    }

    pub(super) fn receive_overlays(&mut self, cx: &mut EventCx) {
        let Some(rx) = &self.overlay_detection else { return };
        let result = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            result => result.ok(),
        };
        self.overlay_detection = None;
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
        self.readalong = Some(overlays);
    }
}
