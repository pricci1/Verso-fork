//! One-shot detection after the first page presents. Each Reader owns its
//! result channel, so a closed book cannot deliver a toast to the next book.

use super::{EventCx, Reader};
use crate::library::format::BookFormat;
use crate::readalong::overlays::{self, DeclaredOverlay, Overlays};
use std::sync::mpsc;

pub(super) type Detection = mpsc::Receiver<Result<Option<Overlays>, ()>>;

impl Reader {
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
