//! `verso-readalong`: the thread that owns the coordinator, and through it the
//! player and the extracted files. It is started for a narrated book at the
//! first request, polls the player about every 180 ms while narration is
//! active, and wakes the UI only when something shown changes, and every
//! `SAVE_EVERY` while playing, for the reader to save the place. Dropping the
//! `Session` stops narration and removes the files; `join_all` waits for that
//! before the app exits. While narration plays it holds off Automatic
//! Wi-Fi's off and keeps the Kindle from its idle sleep.

use super::coordinator::{Coordinator, Files, State, Status};
use super::extract::Extractor;
use super::overlays::Overlays;
use super::place::SAVE_EVERY;
use crate::platform::audio::Adapter;
use crate::platform::wifi::Keeper;
use crate::platform::{Waker, awake};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(180);
/// Well under the shortest idle timeout.
const POSTPONE_SLEEP: Duration = Duration::from_secs(60);
/// How long sleep waits for the player to let go.
const RELEASE_WAIT: Duration = Duration::from_secs(3);

static THREADS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

#[derive(Debug)]
pub enum Request {
    /// Start here and Read from here: play from this clip.
    Start(usize),
    /// Resume: play this clip from this time in its audio.
    ResumeAt(usize, f64),
    Speed(f64),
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
    /// Counts the `SAVE_EVERY` periods of playback: the place is due again.
    pub period: u64,
}

pub struct Session {
    requests: mpsc::Sender<(u64, Request)>,
    updates: mpsc::Receiver<Update>,
    sent: Cell<u64>,
    latest: RefCell<Update>,
    /// The player as last polled, sent or not.
    current: Arc<Mutex<Update>>,
    /// How long `settle` waits.
    wait: Duration,
}

impl Session {
    pub fn new(
        book: PathBuf,
        cache: PathBuf,
        overlays: Arc<Overlays>,
        speed: f64,
        waker: Waker,
        wifi: Arc<Keeper>,
    ) -> std::io::Result<Self> {
        let files = move || Box::new(Extractor::new(book, cache)) as Box<dyn Files>;
        Self::with(overlays, speed, waker, wifi, crate::platform::audio::open, files)
    }

    fn with(
        overlays: Arc<Overlays>,
        speed: f64,
        waker: Waker,
        wifi: Arc<Keeper>,
        player: impl Fn() -> Box<dyn Adapter> + Send + 'static,
        files: impl FnOnce() -> Box<dyn Files> + Send + 'static,
    ) -> std::io::Result<Self> {
        let (requests, received) = mpsc::channel();
        let (send, updates) = mpsc::channel();
        let idle = idle(&overlays, None);
        let current = Arc::new(Mutex::new(idle.clone()));
        let published = current.clone();
        let thread = std::thread::Builder::new()
            .name("verso-readalong".into())
            .spawn(move || run(overlays, speed, received, send, published, waker, wifi, player, files()))?;
        let mut threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
        threads.retain(|t| !t.is_finished());
        threads.push(thread);
        log::info!("read-along: playback thread started");
        // Request 1 is the player's answer about speed, which `run` gives
        // unasked: the session is pending until then.
        let (sent, latest) = (Cell::new(1), RefCell::new(idle));
        Ok(Self { requests, updates, sent, latest, current, wait: RELEASE_WAIT })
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

    /// Where the player is now, without waiting: up to a poll old.
    pub fn current(&self) -> Update {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The ID of the last request sent; an update whose `done` has reached it
    /// reflects that request.
    pub fn sent(&self) -> u64 {
        self.sent.get()
    }

    /// Waits for the last request to be done, for sleep: a `Release` must
    /// reach the player before the device stops. False if it took too long.
    pub fn settle(&self) -> bool {
        let deadline = Instant::now() + self.wait;
        while self.pending() {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.updates.recv_timeout(left) {
                Ok(update) => *self.latest.borrow_mut() = update,
                Err(_) => return false,
            }
        }
        true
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
        let (sent, latest, current) = (Cell::new(0), RefCell::default(), Default::default());
        let session = Self { requests, updates, sent, latest, current, wait: Duration::ZERO };
        (session, received, send)
    }

    /// What `current` answers from here on.
    pub fn set_current(&self, update: Update) {
        *self.current.lock().unwrap() = update;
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
fn idle(overlays: &Overlays, speed: Option<f64>) -> Update {
    let status = Status { book: overlays.timeline.book_progress("", 0.0), speed, ..Status::default() };
    Update { status, ..Update::default() }
}

#[allow(clippy::too_many_arguments)]
fn run(
    overlays: Arc<Overlays>,
    mut speed: f64,
    requests: mpsc::Receiver<(u64, Request)>,
    updates: mpsc::Sender<Update>,
    current: Arc<Mutex<Update>>,
    waker: Waker,
    wifi: Arc<Keeper>,
    player: impl Fn() -> Box<dyn Adapter>,
    files: Box<dyn Files>,
) {
    let mut wifi_stays = None;
    let mut postponed: Option<Instant> = None;
    // The coordinator holds the files while it lives.
    let mut files = Some(files);
    let mut coordinator: Option<Coordinator> = None;
    // A failure that ended narration stays until the book is reopened.
    let mut failed: Option<Status> = None;
    let mut crossings: (usize, Vec<f64>) = (usize::MAX, Vec::new());
    let mut watch = false;
    let mut supports_speed = player().supports_speed();
    let mut sent = Update { done: 1, ..idle(&overlays, supports_speed.then_some(speed)) };
    current.lock().unwrap_or_else(|e| e.into_inner()).clone_from(&sent);
    if updates.send(sent.clone()).is_err() {
        return;
    }
    waker.wake();
    let mut saved = Instant::now();
    let (mut done, mut period) = (1, 0);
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
            if matches!(request, Request::Start(_) | Request::ResumeAt(..))
                && coordinator.is_none()
                && failed.is_none()
                && let Some(files) = files.take()
            {
                let mut new = Coordinator::new(overlays.clone(), player(), files);
                new.set_speed(speed);
                coordinator = Some(new);
            }
            match request {
                Request::Start(index) => {
                    if let Some(c) = &mut coordinator
                        && let Err(e) = c.start(index)
                    {
                        log::info!("read-along: {e:#}");
                    }
                }
                Request::ResumeAt(index, position) => {
                    if let Some(c) = &mut coordinator
                        && let Err(e) = c.resume_at(index, position)
                    {
                        log::info!("read-along: {e:#}");
                    }
                }
                Request::Speed(to) => {
                    speed = to;
                    coordinator.iter_mut().for_each(|c| c.set_speed(to));
                }
                Request::Pause => coordinator.iter_mut().for_each(Coordinator::pause),
                Request::Resume => coordinator.iter_mut().for_each(Coordinator::resume),
                Request::Seek(seconds) => coordinator.iter_mut().for_each(|c| c.seek_by(seconds)),
                Request::Stop => coordinator.iter_mut().for_each(Coordinator::stop),
                Request::Release => {
                    if let Some(c) = coordinator.take() {
                        // What the last track showed stands until the next.
                        supports_speed = c.status().speed.is_some();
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
            .unwrap_or_else(|| idle(&overlays, supports_speed.then_some(speed)).status);
        let crossed = status
            .clip
            .filter(|&clip| overlays.timeline.passage(clip) == crossings.0)
            .and(status.position)
            .map_or(0, |position| crossings.1.partition_point(|&t| t <= position));
        // Playing, or between two files of it.
        let playing = matches!(status.state, State::Loading | State::Playing | State::Stopping);
        if !playing {
            (wifi_stays, postponed) = (None, None);
        } else {
            wifi_stays.get_or_insert_with(|| wifi.block_off());
            if postponed.is_none_or(|at| at.elapsed() >= POSTPONE_SLEEP) {
                if let Err(e) = awake::postpone_sleep() {
                    log::warn!("read-along: couldn't put off the idle sleep: {e:#}");
                }
                postponed = Some(Instant::now());
            }
        }
        if status.state == State::Playing && saved.elapsed() >= SAVE_EVERY {
            saved = Instant::now();
            period += 1;
        }
        let update = Update { status, crossed, done, period };
        current.lock().unwrap_or_else(|e| e.into_inner()).clone_from(&update);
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
        || old.period != new.period
        || old.crossed != new.crossed
        || (a.state, a.clip, a.errors, &a.error) != (b.state, b.clip, b.errors, &b.error)
        || (a.duration, a.speed) != (b.duration, b.speed)
        // Paused, the position settles or seeks rarely, and is saved.
        || b.state == State::Paused && a.position != b.position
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
