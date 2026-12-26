//! `verso-readalong`: the thread that owns the coordinator, and through it the
//! player and the extracted files. It is started for a narrated book at the
//! first request, polls the player about every 180 ms while narration is
//! active, and wakes the UI only when something shown changes. Dropping the
//! `Session` stops narration and removes the files; `join_all` waits for that
//! before the app exits.

use super::coordinator::{Coordinator, Files, State, Status};
use super::extract::Extractor;
use super::overlays::Overlays;
use crate::platform::Waker;
use crate::platform::audio::Adapter;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(180);

static THREADS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

#[derive(Debug)]
pub enum Request {
    /// Start here and Read from here: play from this clip.
    Start(usize),
    Pause,
    Resume,
    Seek(f64),
    Stop,
    /// Ends narration and removes the files, keeping the session (sleep).
    Release,
    /// The audio times at which the passage starting at clip `passage`
    /// reaches further pages.
    Crossings {
        passage: usize,
        times: Vec<f64>,
    },
    /// The time is on screen: report each new second.
    Watch(bool),
    /// Polls now: the script clock has moved.
    #[cfg_attr(not(all(feature = "desktop", debug_assertions)), allow(dead_code))]
    Poll,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Update {
    pub status: Status,
    /// How many of the passage's crossing times have passed.
    pub crossed: usize,
    /// The last request handled.
    pub done: u64,
}

pub struct Session {
    requests: mpsc::Sender<(u64, Request)>,
    updates: mpsc::Receiver<Update>,
    sent: Cell<u64>,
    latest: RefCell<Update>,
}

impl Session {
    pub fn new(book: PathBuf, cache: PathBuf, overlays: Arc<Overlays>, waker: Waker) -> std::io::Result<Self> {
        Self::with(overlays, waker, crate::platform::audio::open, move || Box::new(Extractor::new(book, cache)))
    }

    fn with(
        overlays: Arc<Overlays>,
        waker: Waker,
        player: impl Fn() -> Box<dyn Adapter> + Send + 'static,
        files: impl FnOnce() -> Box<dyn Files> + Send + 'static,
    ) -> std::io::Result<Self> {
        let (requests, received) = mpsc::channel();
        let (send, updates) = mpsc::channel();
        let idle = idle(&overlays);
        let thread = std::thread::Builder::new()
            .name("verso-readalong".into())
            .spawn(move || run(overlays, received, send, waker, player, files()))?;
        let mut threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
        threads.retain(|t| !t.is_finished());
        threads.push(thread);
        log::info!("read-along: playback thread started");
        Ok(Self { requests, updates, sent: Cell::new(0), latest: RefCell::new(idle) })
    }

    pub fn send(&self, request: Request) {
        self.sent.set(self.sent.get() + 1);
        if self.requests.send((self.sent.get(), request)).is_err() {
            log::error!("read-along: the playback thread is gone");
        }
    }

    /// What the coordinator last reported.
    pub fn update(&self) -> Update {
        let mut latest = self.latest.borrow_mut();
        if let Some(update) = self.updates.try_iter().last() {
            *latest = update;
        }
        latest.clone()
    }

    /// A request hasn't been answered yet.
    pub fn pending(&self) -> bool {
        self.update().done < self.sent.get()
    }
}

/// The reader's side of a session with no thread: the requests it sends and
/// the updates it gets, for tests.
#[cfg(test)]
impl Session {
    pub fn stub() -> (Self, mpsc::Receiver<(u64, Request)>, mpsc::Sender<Update>) {
        let (requests, received) = mpsc::channel();
        let (send, updates) = mpsc::channel();
        (Self { requests, updates, sent: Cell::new(0), latest: RefCell::default() }, received, send)
    }
}

/// Waits for every dropped session to stop its player and remove its files.
pub fn join_all() {
    let threads = std::mem::take(&mut *THREADS.lock().unwrap_or_else(|e| e.into_inner()));
    for thread in threads {
        let _ = thread.join();
    }
}

/// Before the first start, only the book's totals are known.
fn idle(overlays: &Overlays) -> Update {
    let status = Status { book: overlays.timeline.book_progress("", 0.0), ..Status::default() };
    Update { status, ..Update::default() }
}

fn run(
    overlays: Arc<Overlays>,
    requests: mpsc::Receiver<(u64, Request)>,
    updates: mpsc::Sender<Update>,
    waker: Waker,
    player: impl Fn() -> Box<dyn Adapter>,
    files: Box<dyn Files>,
) {
    // The coordinator holds the files while it lives.
    let mut files = Some(files);
    let mut coordinator: Option<Coordinator> = None;
    // A failure that ended narration stays until the book is reopened.
    let mut failed: Option<Status> = None;
    let mut crossings: (usize, Vec<f64>) = (usize::MAX, Vec::new());
    let mut watch = false;
    let mut sent = idle(&overlays);
    let mut done = 0;
    loop {
        let received = if coordinator.as_ref().is_some_and(Coordinator::active) {
            match requests.recv_timeout(POLL) {
                Ok(received) => Some(received),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match requests.recv() {
                Ok(received) => Some(received),
                Err(_) => break,
            }
        };
        if let Some((id, request)) = received {
            done = id;
            match request {
                Request::Start(index) => {
                    if coordinator.is_none()
                        && failed.is_none()
                        && let Some(files) = files.take()
                    {
                        coordinator = Some(Coordinator::new(overlays.clone(), player(), files));
                    }
                    if let Some(c) = &mut coordinator
                        && let Err(e) = c.start(index)
                    {
                        log::info!("read-along: {e:#}");
                    }
                }
                Request::Pause => coordinator.iter_mut().for_each(Coordinator::pause),
                Request::Resume => coordinator.iter_mut().for_each(Coordinator::resume),
                Request::Seek(seconds) => coordinator.iter_mut().for_each(|c| c.seek_by(seconds)),
                Request::Stop => coordinator.iter_mut().for_each(Coordinator::stop),
                Request::Release => {
                    if let Some(c) = coordinator.take() {
                        failed = Some(c.status()).filter(|s| s.state == State::Error);
                        files = Some(c.close());
                    }
                }
                Request::Crossings { passage, times } => crossings = (passage, times),
                Request::Watch(on) => watch = on,
                Request::Poll => {}
            }
        }
        if let Some(c) = &mut coordinator {
            c.poll();
        }
        let status = coordinator
            .as_ref()
            .map(Coordinator::status)
            .or_else(|| failed.clone())
            .unwrap_or_else(|| idle(&overlays).status);
        let crossed = status
            .clip
            .filter(|&clip| overlays.timeline.passage(clip) == crossings.0)
            .and(status.position)
            .map_or(0, |position| crossings.1.partition_point(|&t| t <= position));
        let update = Update { status, crossed, done };
        if (sent.status.state, sent.status.clip) != (update.status.state, update.status.clip) {
            log::debug!("read-along: {:?}, clip {:?}", update.status.state, update.status.clip);
        }
        if shows_change(&sent, &update, watch) {
            sent = update.clone();
            if updates.send(update).is_err() {
                break;
            }
            waker.wake();
        }
    }
    if let Some(c) = coordinator {
        c.close();
    }
}

fn shows_change(old: &Update, new: &Update, watch: bool) -> bool {
    let (a, b) = (&old.status, &new.status);
    let second = |s: &Status| s.position.map(|p| p.floor() as i64);
    old.done != new.done
        || old.crossed != new.crossed
        || (a.state, a.clip, a.errors, &a.error) != (b.state, b.clip, b.errors, &b.error)
        || (a.duration, a.speed) != (b.duration, b.speed)
        || watch && second(a) != second(b)
}

impl Status {
    /// Narration is going on, playing or paused.
    pub fn narrating(&self) -> bool {
        matches!(self.state, State::Playing | State::Paused)
    }
}

#[cfg(test)]
mod tests;
