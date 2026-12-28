//! The engine feed (`docs/01`, "Capture robustness"): a bounded queue of
//! 100 ms frames between a channel's pipeline and its live session, drained
//! by a worker thread that owns the session.
//!
//! The pipeline side ([`FeedTx::offer`]) never blocks: when the queue holds
//! its capacity (10 s by default) the feed drops to record-only and reports
//! [`FeedTransition::Degraded`]; once the worker has drained it below the
//! low-water mark it reports `Recovered` and resumes. The WAV gets every
//! sample either way. The worker ([`spawn_feed_worker`]) gives frames that
//! are exactly zero a 1-LSB dither before the engine (runtime bug #48; the
//! WAV keeps the clean signal), forwards the session's events, and reopens
//! the session when it fails.
//!
//! A session can also take the audio and lose its words without failing. The
//! worker compares the two ([`crate::audio::stall`]) and reports
//! [`FeedNotice::Stall`]; it does not reopen such a session. The failure this
//! was built for is state the server's sessions share, so a new session next
//! to a working one could take that one down too; the recording goes on and is
//! transcribed again after Stop.
//!
//! The feed ends when the pipeline drops its [`FeedTx`]. The worker sees that at
//! once, not only when the queue is empty, and opens no session from then on.
//! It hands over what is queued, closes the session and says how that went
//! ([`FeedReport::unfinished`]). All of it together has [`CLOSE_TIMEOUT`],
//! whatever `open`, `push` or `close` do: [`FeedWorker::join`] leaves a worker
//! that takes longer behind.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::pipeline::Frame;
use crate::audio::stall::{Stall, StallLimits, StallMonitor};
use crate::engine::{EngineEvent, LiveSession};
use crate::error::Result;
use crate::types::Channel;

/// Frames per channel the feed holds before degrading (10 s).
pub const FEED_CAPACITY: usize = 100;
/// Frames below which a degraded feed recovers (2 s).
pub const FEED_RECOVER_BELOW: usize = 20;

/// A change of the feed state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedTransition {
    /// The engine fell behind by the whole queue: record-only.
    Degraded,
    /// The engine caught up: frames flow again.
    Recovered,
}

/// The pipeline dropped its [`FeedTx`].
#[derive(Debug, Clone, Copy)]
struct End {
    at: Instant,
    /// It never dropped a frame.
    whole: bool,
}

/// The pipeline's end of the feed.
pub struct FeedTx {
    tx: SyncSender<Frame>,
    queued: Arc<AtomicUsize>,
    end: Arc<OnceLock<End>>,
    capacity: usize,
    recover_below: usize,
    degraded: bool,
    /// The worker is gone: everything is dropped from now on.
    closed: bool,
    dropped: u64,
}

/// The worker's end of the feed.
pub struct FeedRx {
    rx: Receiver<Frame>,
    queued: Arc<AtomicUsize>,
    end: Arc<OnceLock<End>>,
}

/// A feed holding at most `capacity` frames that recovers below `recover_below`.
pub fn feed(capacity: usize, recover_below: usize) -> (FeedTx, FeedRx) {
    let capacity = capacity.max(1);
    let (tx, rx) = mpsc::sync_channel(capacity);
    let queued = Arc::new(AtomicUsize::new(0));
    let end = Arc::new(OnceLock::new());
    (
        FeedTx {
            tx,
            queued: Arc::clone(&queued),
            end: Arc::clone(&end),
            capacity,
            recover_below: recover_below.min(capacity - 1),
            degraded: false,
            closed: false,
            dropped: 0,
        },
        FeedRx { rx, queued, end },
    )
}

impl FeedTx {
    /// Queues a frame without blocking; returns a state change, if any.
    pub fn offer(&mut self, frame: Frame) -> Option<FeedTransition> {
        if self.closed {
            self.dropped += 1;
            return None;
        }
        let mut change = None;
        if self.degraded {
            if self.queued.load(Ordering::SeqCst) <= self.recover_below {
                self.degraded = false;
                change = Some(FeedTransition::Recovered);
            } else {
                self.dropped += 1;
                return None;
            }
        }
        if self.queued.load(Ordering::SeqCst) >= self.capacity {
            return self.degrade();
        }
        self.queued.fetch_add(1, Ordering::SeqCst);
        match self.tx.try_send(frame) {
            Ok(()) => change,
            Err(TrySendError::Full(_)) => {
                self.queued.fetch_sub(1, Ordering::SeqCst);
                // Recovered and degraded again in one call: report the latter.
                self.degrade()
            }
            Err(TrySendError::Disconnected(_)) => {
                self.queued.fetch_sub(1, Ordering::SeqCst);
                self.closed = true;
                self.degrade()
            }
        }
    }

    fn degrade(&mut self) -> Option<FeedTransition> {
        self.dropped += 1;
        if self.degraded {
            None
        } else {
            self.degraded = true;
            Some(FeedTransition::Degraded)
        }
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// Frames not sent to the engine.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Frames waiting for the worker.
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }
}

impl Drop for FeedTx {
    /// Ends the feed. The channel itself only closes for the worker once the
    /// queue is empty.
    fn drop(&mut self) {
        let _ = self.end.set(End {
            at: Instant::now(),
            whole: self.dropped == 0,
        });
    }
}

impl FeedRx {
    pub fn recv_timeout(&self, d: Duration) -> std::result::Result<Frame, RecvTimeoutError> {
        let f = self.rx.recv_timeout(d)?;
        self.queued.fetch_sub(1, Ordering::SeqCst);
        Ok(f)
    }
}

/// Replaces an all-zero frame with ±1 LSB noise (xorshift); returns whether
/// it did. Frames with any signal are left alone.
pub fn dither_silence(pcm: &mut [i16], state: &mut u32) -> bool {
    if pcm.is_empty() || pcm.iter().any(|&s| s != 0) {
        return false;
    }
    for s in pcm.iter_mut() {
        let mut x = *state | 1;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *state = x;
        *s = if x & 1 == 0 { 1 } else { -1 };
    }
    true
}

/// What the worker reports.
#[derive(Debug, Clone, PartialEq)]
pub enum FeedNotice {
    /// An event from the session (utterances, finals, `Done`, `Error`).
    Engine(EngineEvent),
    /// The session failed or could not be opened; frames are dropped until it reopens.
    Down { reason: String },
    /// The session (re)opened after being down.
    Up { restarts: u32 },
    /// How the session's words match the sound it got, when that changed.
    Stall(Stall),
    /// The session was closed, and words were missing that no `Stall` told.
    StalledAtEnd,
}

/// Why a session did not end cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unfinished {
    /// It ended with an `Error` event.
    Error(String),
    /// `close` failed.
    Close(String),
    /// `Done` did not come (in time).
    NoDone,
    /// `Done` came, but `close` did not return in time.
    Hung,
    /// `Done` came while the last words were not marked final.
    OpenUtterance,
    /// No session was open at the end.
    NotOpen,
    /// The feed worker panicked.
    Panicked,
}

impl std::fmt::Display for Unfinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error(m) => write!(f, "the session failed while closing: {m}"),
            Self::Close(m) => write!(f, "closing the session failed: {m}"),
            Self::NoDone => f.write_str("the session did not confirm its end"),
            Self::Hung => f.write_str("the session did not close in time"),
            Self::OpenUtterance => f.write_str("the last words were never final"),
            Self::NotOpen => f.write_str("no session was open at the end"),
            Self::Panicked => f.write_str("the feed worker panicked"),
        }
    }
}

/// Counters of a finished worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedReport {
    pub frames_pushed: u64,
    pub frames_dithered: u64,
    /// Frames no session took.
    pub frames_lost: u64,
    pub restarts: u32,
    /// Why the feed did not end with a cleanly closed session.
    pub unfinished: Option<Unfinished>,
}

/// Opens a live session for the worker.
pub type SessionOpener = Box<dyn FnMut() -> Result<Box<dyn LiveSession>> + Send>;
/// Receives the worker's notices.
pub type FeedNotify = Arc<dyn Fn(Channel, FeedNotice) + Send + Sync>;

/// What [`FeedWorker::join`] sees of a worker that may not come back.
#[derive(Default)]
struct Progress {
    report: FeedReport,
    /// An `open` is running.
    opening: bool,
}

fn lock(p: &Mutex<Progress>) -> MutexGuard<'_, Progress> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

/// A running feed worker.
pub struct FeedWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    progress: Arc<Mutex<Progress>>,
    queued: Arc<AtomicUsize>,
    end: Arc<OnceLock<End>>,
    close: Duration,
}

/// What [`FeedWorker::join`] waits beyond [`FeedLimits::close`], so that the
/// worker's own account of a close that took too long gets through.
const JOIN_SLACK: Duration = Duration::from_millis(500);

impl FeedWorker {
    /// Waits for the worker to drain the queue (the pipeline dropped its
    /// [`FeedTx`]), close the session and forward its last events: for
    /// [`FeedLimits::close`] from the end of the feed (and half a second),
    /// whatever the session does. An `open` still running then is waited for
    /// as long, but only while it could give the channel all its words: once
    /// a frame was lost, the recording is transcribed again anyway. A worker
    /// that is not waited for any longer closes its session, also one that
    /// opens later, and ends on its own.
    pub fn join(mut self) -> FeedReport {
        let Some(handle) = self.handle.take() else {
            return FeedReport::default();
        };
        let end = self.end.get().copied().unwrap_or(End {
            at: Instant::now(),
            whole: true,
        });
        while !handle.is_finished() {
            let p = lock(&self.progress);
            let in_vain = p.opening && (!end.whole || p.report.frames_lost > 0);
            if in_vain || end.at.elapsed() >= self.close + JOIN_SLACK {
                self.abort();
                let mut report = p.report.clone();
                report.frames_lost += self.queued.load(Ordering::SeqCst) as u64;
                report.unfinished = Some(if p.opening {
                    Unfinished::NotOpen
                } else {
                    Unfinished::NoDone
                });
                return report;
            }
            drop(p);
            std::thread::sleep(Duration::from_millis(5));
        }
        let panicked = handle.join().is_err();
        let mut report = lock(&self.progress).report.clone();
        if panicked {
            report.unfinished = Some(Unfinished::Panicked);
        }
        report
    }

    /// Asks the worker to stop without waiting for the queue to drain.
    pub fn abort(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// How long the end of a feed may take: an `open` that is still running, the
/// queued frames and the session's `close` with its last events.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);

/// What a worker tolerates of its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedLimits {
    pub stall: StallLimits,
    /// See [`CLOSE_TIMEOUT`].
    pub close: Duration,
}

impl Default for FeedLimits {
    fn default() -> Self {
        Self {
            stall: StallLimits::default(),
            close: CLOSE_TIMEOUT,
        }
    }
}

/// Closes `s` and hands `on_event` its last events; returns within `limit`
/// (plus 100 ms), also when `close` does not: its thread is left behind then.
fn close_session(
    mut s: Box<dyn LiveSession>,
    limit: Duration,
    mut on_event: impl FnMut(EngineEvent),
) -> Option<Unfinished> {
    const POLL: Duration = Duration::from_millis(50);
    let (_keep, dummy) = mpsc::channel();
    let events = std::mem::replace(s.events(), dummy);
    let (tx, closed) = mpsc::channel();
    std::thread::spawn(move || {
        // A panic in `close` drops `tx`.
        let _ = tx.send(s.close().map_err(|e| e.to_string()));
    });
    let deadline = Instant::now() + limit;
    // How `close` returned and how the events ended.
    let mut result = None;
    let mut end: Option<std::result::Result<(), Unfinished>> = None;
    while (result.is_none() || end.is_none()) && Instant::now() < deadline {
        if result.is_none() {
            let wait = if end.is_some() { POLL } else { Duration::ZERO };
            result = match closed.recv_timeout(wait) {
                Ok(r) => Some(r),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Err("close panicked".into())),
            };
        }
        if end.is_some() {
            continue;
        }
        match events.recv_timeout(POLL) {
            Ok(ev) => {
                end = match &ev {
                    EngineEvent::Done { .. } => Some(Ok(())),
                    EngineEvent::Error { message, .. } => {
                        Some(Err(Unfinished::Error(message.clone())))
                    }
                    _ => None,
                };
                on_event(ev);
            }
            // Every event was sent before `close` returned.
            Err(RecvTimeoutError::Timeout) if result.is_some() => {
                end = Some(Err(Unfinished::NoDone));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => end = Some(Err(Unfinished::NoDone)),
        }
    }
    match (end, result) {
        (Some(Err(why @ Unfinished::Error(_))), _) => Some(why),
        (_, Some(Err(message))) => Some(Unfinished::Close(message)),
        (Some(Ok(())), Some(Ok(()))) => None,
        (Some(Ok(())), None) => Some(Unfinished::Hung),
        _ => Some(Unfinished::NoDone),
    }
}

/// Starts the worker: frames from `rx` go to the session `open` returns;
/// a session that failed or did not open is opened again `retry_every` after
/// that, until the feed ends; `limits` say when one is reported that does not
/// fail but does not work either.
pub fn spawn_feed_worker(
    channel: Channel,
    rx: FeedRx,
    mut open: SessionOpener,
    notify: FeedNotify,
    retry_every: Duration,
    limits: FeedLimits,
) -> FeedWorker {
    let stop = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(Mutex::new(Progress::default()));
    let mut worker = FeedWorker {
        stop: Arc::clone(&stop),
        handle: None,
        progress: Arc::clone(&progress),
        queued: Arc::clone(&rx.queued),
        end: Arc::clone(&rx.end),
        close: limits.close,
    };
    let handle = std::thread::Builder::new()
        .name(format!("feed-{channel}"))
        .spawn(move || {
            let mut session: Option<Box<dyn LiveSession>> = None;
            // `Down` was reported and no `Up` since.
            let mut down = false;
            let mut ever_up = false;
            let mut dither = 0x9E37_79B9u32 ^ (channel as u32).wrapping_mul(0x85EB_CA6B);
            let mut try_open = |session: &mut Option<Box<dyn LiveSession>>, down: &mut bool| {
                if rx.end.get().is_some() {
                    return;
                }
                lock(&progress).opening = true;
                let opened = open();
                lock(&progress).opening = false;
                // Nobody waits any more: a session goes to its `close` below.
                let late = stop.load(Ordering::SeqCst);
                match opened {
                    Ok(s) => {
                        *session = Some(s);
                        if late {
                            return;
                        }
                        if ever_up {
                            let restarts = {
                                let r = &mut lock(&progress).report;
                                r.restarts += 1;
                                r.restarts
                            };
                            notify(channel, FeedNotice::Up { restarts });
                        } else if *down {
                            notify(channel, FeedNotice::Up { restarts: 0 });
                        }
                        ever_up = true;
                        *down = false;
                    }
                    Err(e) => {
                        if !*down && !late {
                            *down = true;
                            let reason = e.to_string();
                            notify(channel, FeedNotice::Down { reason });
                        }
                    }
                }
            };
            try_open(&mut session, &mut down);
            let mut last_try = Instant::now();
            let mut watch = StallMonitor::new(limits.stall);
            loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let mut failed = None;
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(mut frame) => {
                        // Until a session has taken it.
                        lock(&progress).report.frames_lost += 1;
                        if let Some(s) = session.as_mut() {
                            if dither_silence(&mut frame.pcm, &mut dither) {
                                lock(&progress).report.frames_dithered += 1;
                            }
                            match s.push(&frame.pcm, frame.pts_us) {
                                Ok(()) => {
                                    let r = &mut lock(&progress).report;
                                    r.frames_lost -= 1;
                                    r.frames_pushed += 1;
                                    watch.frame(Instant::now(), &frame);
                                }
                                Err(e) => failed = Some(e.to_string()),
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if let Some(s) = session.as_mut().filter(|_| failed.is_none()) {
                    loop {
                        match s.events().try_recv() {
                            Ok(ev) => {
                                if let EngineEvent::Error { message, .. } = &ev {
                                    failed = Some(message.clone());
                                }
                                let terminal = ev.is_terminal();
                                watch.event(&ev);
                                notify(channel, FeedNotice::Engine(ev));
                                if terminal {
                                    failed.get_or_insert_with(|| "session ended".into());
                                    break;
                                }
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                failed = Some("session event stream closed".into());
                                break;
                            }
                        }
                    }
                    // After the events: what is on its way is not missing.
                    if failed.is_none() {
                        while let Some(stall) = watch.check(Instant::now()) {
                            notify(channel, FeedNotice::Stall(stall));
                        }
                    }
                }
                if let Some(reason) = failed {
                    session = None;
                    down = true;
                    last_try = Instant::now();
                    notify(channel, FeedNotice::Down { reason });
                }
                if session.is_none() && last_try.elapsed() >= retry_every {
                    watch = StallMonitor::new(limits.stall);
                    try_open(&mut session, &mut down);
                    last_try = Instant::now();
                }
            }
            let Some(s) = session.take() else {
                lock(&progress).report.unfinished = Some(Unfinished::NotOpen);
                return;
            };
            // What is left of the time the end has; a worker nobody waits for
            // still closes its session properly.
            let spent = match rx.end.get() {
                Some(end) if !stop.load(Ordering::SeqCst) => end.at.elapsed(),
                _ => Duration::ZERO,
            };
            let mut unfinished = close_session(s, limits.close.saturating_sub(spent), |ev| {
                watch.event(&ev);
                notify(channel, FeedNotice::Engine(ev));
            });
            let end = watch.finish();
            if end.missing {
                notify(channel, FeedNotice::StalledAtEnd);
            }
            if end.open && unfinished.is_none() {
                unfinished = Some(Unfinished::OpenUtterance);
            }
            lock(&progress).report.unfinished = unfinished;
        })
        .expect("spawn feed worker");
    worker.handle = Some(handle);
    worker
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::JobId;

    fn frame(i: u64) -> Frame {
        Frame {
            channel: Channel::Mic,
            start_sample: i * 1_600,
            pts_us: i * 100_000,
            pcm: vec![0; 1_600],
            level: Default::default(),
            gain_db: 0.0,
            raw_peak_dbfs: -100.0,
        }
    }

    #[test]
    fn degrades_when_full_and_recovers_below_low_water() {
        let (mut tx, rx) = feed(5, 2);
        for i in 0..5 {
            assert_eq!(tx.offer(frame(i)), None);
        }
        assert_eq!(tx.offer(frame(5)), Some(FeedTransition::Degraded));
        assert_eq!(tx.offer(frame(6)), None);
        assert!(tx.is_degraded());
        // Drain to 3: still degraded (above the low-water mark).
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_millis(10)).unwrap();
        }
        assert_eq!(tx.offer(frame(7)), None);
        rx.recv_timeout(Duration::from_millis(10)).unwrap();
        assert_eq!(tx.offer(frame(8)), Some(FeedTransition::Recovered));
        assert_eq!(tx.dropped(), 3);
        assert_eq!(tx.queued(), 3);
        // Frame order is kept for what got through.
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(10)).unwrap().pts_us,
            300_000
        );
    }

    #[test]
    fn dither_only_touches_silent_frames() {
        let mut st = 1;
        let mut z = vec![0i16; 1_600];
        assert!(dither_silence(&mut z, &mut st));
        assert!(z.iter().all(|&s| s == 1 || s == -1));
        assert!(z.contains(&1) && z.contains(&-1));
        let mut sig = vec![0i16; 1_600];
        sig[10] = 3;
        assert!(!dither_silence(&mut sig, &mut st));
        assert_eq!(sig.iter().filter(|&&s| s != 0).count(), 1);
    }

    /// A session whose `close` does what the test says.
    struct Closes {
        rx: Receiver<EngineEvent>,
        close: Box<dyn FnOnce() -> Result<()> + Send>,
    }
    impl LiveSession for Closes {
        fn push(&mut self, _: &[i16], _: u64) -> Result<()> {
            Ok(())
        }
        fn events(&mut self) -> &mut Receiver<EngineEvent> {
            &mut self.rx
        }
        fn close(self: Box<Self>) -> Result<()> {
            (self.close)()
        }
    }

    #[test]
    fn a_close_says_how_it_went_and_returns_in_time() {
        let job = || JobId("j".into());
        let done = || EngineEvent::Done {
            job_id: job(),
            stats: Default::default(),
        };
        let error = || EngineEvent::Error {
            job_id: job(),
            code: crate::engine::ErrorCode::Other,
            message: "boom".into(),
        };
        let refuse = || Err(crate::error::CoreError::Engine("no".into()));
        type Close = Box<dyn FnOnce(mpsc::Sender<EngineEvent>) -> Result<()> + Send>;
        let hang = |ev: Option<EngineEvent>| -> Close {
            Box::new(move |tx| {
                let _ = ev.map(|ev| tx.send(ev));
                // Longer than the test runs.
                std::thread::sleep(Duration::from_secs(60));
                Ok(())
            })
        };
        let send = |ev: EngineEvent, r: fn() -> Result<()>| -> Close {
            Box::new(move |tx| {
                let _ = tx.send(ev);
                r()
            })
        };
        let cases: Vec<(Close, Option<Unfinished>)> = vec![
            (send(done(), || Ok(())), None),
            (
                send(error(), || Ok(())),
                Some(Unfinished::Error("boom".into())),
            ),
            (
                send(done(), refuse),
                Some(Unfinished::Close("engine: no".into())),
            ),
            (Box::new(|_| Ok(())), Some(Unfinished::NoDone)),
            (
                Box::new(|_| panic!("fake")),
                Some(Unfinished::Close("close panicked".into())),
            ),
            (hang(None), Some(Unfinished::NoDone)),
            (hang(Some(done())), Some(Unfinished::Hung)),
            (hang(Some(error())), Some(Unfinished::Error("boom".into()))),
        ];
        for (i, (close, expected)) in cases.into_iter().enumerate() {
            let (tx, rx) = mpsc::channel();
            let session = Closes {
                rx,
                close: Box::new(move || close(tx)),
            };
            let t = Instant::now();
            let got = close_session(Box::new(session), Duration::from_millis(400), |_| {});
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "case {i}: {:?}",
                t.elapsed()
            );
            match (&got, &expected) {
                // The message is the error's own wording.
                (Some(Unfinished::Close(m)), Some(Unfinished::Close(_))) => {
                    assert!(m.contains("no") || m == "close panicked", "case {i}: {m}")
                }
                _ => assert_eq!(got, expected, "case {i}"),
            }
        }
    }

    #[test]
    fn a_worker_that_panicked_is_not_a_clean_end() {
        let (tx, rx) = feed(5, 2);
        let (open, began) = begins(|| panic!("fake open"));
        let w = worker(rx, open, FeedLimits::default());
        began.recv().unwrap();
        assert_eq!(end(tx, w).0.unfinished, Some(Unfinished::Panicked));
    }

    /// Takes frames (or, with `stuck`, fails or hangs on them) and counts.
    #[derive(Clone, Default)]
    struct Counts {
        pushed: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
    }
    struct Counting {
        counts: Counts,
        push: Box<dyn Fn() -> Result<()> + Send>,
        tx: mpsc::Sender<EngineEvent>,
        rx: Receiver<EngineEvent>,
    }
    impl LiveSession for Counting {
        fn push(&mut self, _: &[i16], _: u64) -> Result<()> {
            (self.push)()?;
            self.counts.pushed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn events(&mut self) -> &mut Receiver<EngineEvent> {
            &mut self.rx
        }
        fn close(self: Box<Self>) -> Result<()> {
            self.counts.closed.store(true, Ordering::SeqCst);
            let _ = self.tx.send(EngineEvent::Done {
                job_id: JobId("j".into()),
                stats: Default::default(),
            });
            Ok(())
        }
    }
    impl Counts {
        fn session(
            &self,
            push: impl Fn() -> Result<()> + Send + 'static,
        ) -> Result<Box<dyn LiveSession>> {
            let (tx, rx) = mpsc::channel();
            let counts = self.clone();
            Ok(Box::new(Counting {
                counts,
                push: Box::new(push),
                tx,
                rx,
            }))
        }
    }
    fn down<T>() -> Result<T> {
        Err(crate::error::CoreError::Engine("down".into()))
    }
    /// Far longer than an end may take.
    const FOR_EVER: Duration = Duration::from_secs(6);
    fn close_in(ms: u64) -> FeedLimits {
        FeedLimits {
            close: Duration::from_millis(ms),
            ..FeedLimits::default()
        }
    }
    fn worker(rx: FeedRx, open: SessionOpener, limits: FeedLimits) -> FeedWorker {
        let quiet = Arc::new(|_, _| {});
        spawn_feed_worker(
            Channel::Mic,
            rx,
            open,
            quiet,
            Duration::from_millis(50),
            limits,
        )
    }
    /// `open`, and a message each time it begins: a feed that ends before
    /// that is never opened at all.
    fn begins(
        mut open: impl FnMut() -> Result<Box<dyn LiveSession>> + Send + 'static,
    ) -> (SessionOpener, Receiver<()>) {
        let (tx, began) = mpsc::channel();
        let open = Box::new(move || {
            let _ = tx.send(());
            open()
        });
        (open, began)
    }
    /// Ends the feed; what the worker reports and how long that took.
    fn end(tx: FeedTx, worker: FeedWorker) -> (FeedReport, Duration) {
        drop(tx);
        let t = Instant::now();
        let report = worker.join();
        (report, t.elapsed())
    }

    #[test]
    fn a_failed_open_is_retried_after_a_pause() {
        let (mut tx, rx) = feed(FEED_CAPACITY, FEED_RECOVER_BELOW);
        let opens = Arc::new(Mutex::new(Vec::new()));
        let o = Arc::clone(&opens);
        let open: SessionOpener = Box::new(move || {
            let from = Instant::now();
            std::thread::sleep(Duration::from_millis(60));
            o.lock().unwrap().push((from, Instant::now()));
            down()
        });
        let w = worker(rx, open, FeedLimits::default());
        std::thread::sleep(Duration::from_millis(400));
        for i in 0..FEED_CAPACITY as u64 {
            tx.offer(frame(i));
        }
        let (report, took) = end(tx, w);
        assert!(took < Duration::from_millis(500), "{took:?}");
        let opens = opens.lock().unwrap();
        assert!(opens.len() >= 2, "{}", opens.len());
        for w in opens.windows(2) {
            let pause = w[1].0 - w[0].1;
            assert!(pause >= Duration::from_millis(50), "{pause:?}");
        }
        assert_eq!(report.frames_lost, FEED_CAPACITY as u64);
        assert_eq!(report.unfinished, Some(Unfinished::NotOpen));
    }

    #[test]
    fn nothing_is_opened_after_the_end() {
        let (mut tx, rx) = feed(FEED_CAPACITY, FEED_RECOVER_BELOW);
        let opens = Arc::new(AtomicUsize::new(0));
        let o = Arc::clone(&opens);
        // The session is still busy with the first frame when the feed ends,
        // and fails on it then.
        let (fail, gate) = mpsc::channel::<()>();
        let mut gate = Some(gate);
        let (open, began) = begins(move || {
            o.fetch_add(1, Ordering::SeqCst);
            let gate = gate.take();
            Counts::default().session(move || {
                if let Some(gate) = &gate {
                    let _ = gate.recv_timeout(FOR_EVER);
                }
                down()
            })
        });
        // Without a pause the next attempt is due at once, with the rest of
        // the frames still queued.
        let quiet = Arc::new(|_, _| {});
        let limits = FeedLimits::default();
        let w = spawn_feed_worker(Channel::Mic, rx, open, quiet, Duration::ZERO, limits);
        for i in 0..10 {
            tx.offer(frame(i));
        }
        began.recv().unwrap();
        drop(tx);
        fail.send(()).unwrap();
        let report = w.join();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!((report.frames_pushed, report.frames_lost), (0, 10));
        assert_eq!(report.unfinished, Some(Unfinished::NotOpen));
    }

    #[test]
    fn an_open_that_does_not_return_does_not_hold_the_end() {
        let (mut tx, rx) = feed(FEED_CAPACITY, FEED_RECOVER_BELOW);
        let (go, gate) = mpsc::channel::<()>();
        let counts = Counts::default();
        let c = counts.clone();
        let (open, began) = begins(move || {
            let _ = gate.recv_timeout(FOR_EVER);
            c.session(|| Ok(()))
        });
        let w = worker(rx, open, close_in(300));
        for i in 0..10 {
            tx.offer(frame(i));
        }
        began.recv().unwrap();
        let (report, took) = end(tx, w);
        assert!(took < Duration::from_millis(1_500), "{took:?}");
        assert_eq!((report.frames_pushed, report.frames_lost), (0, 10));
        assert_eq!(report.unfinished, Some(Unfinished::NotOpen));
        // The session that opens after all is closed and gets nothing.
        go.send(()).unwrap();
        let t = Instant::now();
        while !counts.closed.load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(2), "never closed");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(counts.pushed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_first_open_that_ends_in_time_still_gets_every_frame() {
        let (mut tx, rx) = feed(FEED_CAPACITY, FEED_RECOVER_BELOW);
        let counts = Counts::default();
        let c = counts.clone();
        let (open, began) = begins(move || {
            std::thread::sleep(Duration::from_millis(300));
            c.session(|| Ok(()))
        });
        let w = worker(rx, open, FeedLimits::default());
        for i in 0..10 {
            tx.offer(frame(i));
        }
        began.recv().unwrap();
        let (report, _) = end(tx, w);
        assert_eq!((report.frames_pushed, report.frames_lost), (10, 0));
        assert_eq!(report.unfinished, None);
        assert!(counts.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn the_end_does_not_wait_for_a_reopen() {
        let (mut tx, rx) = feed(FEED_CAPACITY, FEED_RECOVER_BELOW);
        let mut first = true;
        let open: SessionOpener = Box::new(move || {
            if std::mem::take(&mut first) {
                return Counts::default().session(down);
            }
            std::thread::sleep(FOR_EVER);
            down()
        });
        // Within the limit for an end, but the words of the time without a
        // session are gone whatever this open does.
        let w = worker(rx, open, FeedLimits::default());
        for i in 0..4 {
            tx.offer(frame(i));
            std::thread::sleep(Duration::from_millis(60));
        }
        let (report, took) = end(tx, w);
        assert!(took < Duration::from_millis(500), "{took:?}");
        assert_eq!((report.frames_pushed, report.frames_lost), (0, 4));
        assert_eq!(report.unfinished, Some(Unfinished::NotOpen));
    }

    #[test]
    fn a_push_that_does_not_return_does_not_hold_the_end() {
        let (mut tx, rx) = feed(FEED_CAPACITY, FEED_RECOVER_BELOW);
        let open: SessionOpener = Box::new(|| {
            Counts::default().session(|| {
                std::thread::sleep(FOR_EVER);
                Ok(())
            })
        });
        let w = worker(rx, open, close_in(300));
        for i in 0..4 {
            tx.offer(frame(i));
        }
        std::thread::sleep(Duration::from_millis(100));
        let (report, took) = end(tx, w);
        assert!(took < Duration::from_millis(1_500), "{took:?}");
        assert_eq!((report.frames_pushed, report.frames_lost), (0, 4));
        assert_eq!(report.unfinished, Some(Unfinished::NoDone));
    }
}
