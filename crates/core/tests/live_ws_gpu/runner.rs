//! Streams the fixture to live sessions as the app does, and reads how much
//! memory the GPU has in use.
//!
//! Each channel has its own sending thread, as in a recording: a `push` can
//! block for 10 s, and one channel's must not hold up the other's audio.
//! Each also has a thread that only receives, so an event's arrival time
//! owes nothing to the 100 ms sending rhythm.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use diarist_core::audio::feed::dither_silence;
use diarist_core::engine::{EngineEvent, LiveEngine, LiveOpts, LiveSession};
use diarist_core::gpu;
use diarist_core::types::JobId;
use serde_json::{json, Value};

use crate::fixture::{Fixture, Side, FRAME};
use crate::score::Heard;

/// How a lane is timed; tests run it faster.
#[derive(Clone, Copy)]
pub struct Pace {
    pub frame: Duration,
    /// Give up on a `close` that has not returned by then (the adapter's own
    /// limits add up to 20 s).
    pub close: Duration,
}

pub const REAL_TIME: Pace = Pace {
    frame: Duration::from_millis(100),
    close: Duration::from_secs(30),
};

/// Streams `sides` at the same time, one session each, and returns what each
/// did. A channel that fails to open, send or close never stops another.
pub fn stream(engine: &dyn LiveEngine, fx: &Fixture, sides: &[Side]) -> Vec<(Side, Heard)> {
    stream_at(engine, fx, sides, REAL_TIME)
}

pub fn stream_at(
    engine: &dyn LiveEngine,
    fx: &Fixture,
    sides: &[Side],
    pace: Pace,
) -> Vec<(Side, Heard)> {
    let open = |side: Side| {
        let opts = LiveOpts {
            diarize: side == Side::System,
            language: "en".into(),
        };
        engine.open(JobId::new(), side.channel(), opts)
    };
    let sessions: Vec<_> = sides.iter().map(|&side| (side, open(side))).collect();
    let start = Instant::now();
    std::thread::scope(|scope| {
        let lanes: Vec<_> = sessions
            .into_iter()
            .map(|(side, session)| {
                let lane = session
                    .map(|s| scope.spawn(move || lane(s, fx.pcm(side), start, pace)))
                    .map_err(|e| e.to_string());
                (side, lane)
            })
            .collect();
        lanes
            .into_iter()
            .map(|(side, lane)| {
                let heard = match lane {
                    Ok(lane) => lane.join().unwrap_or_else(|_| Heard {
                        close: Some(Err("the sending thread panicked".into())),
                        ..Heard::default()
                    }),
                    Err(e) => Heard {
                        open_error: Some(e),
                        ..Heard::default()
                    },
                };
                (side, heard)
            })
            .collect()
    })
}

/// One channel: sends frame `i` when its last sample would have been
/// captured, then closes. Stops sending at the first refused frame.
fn lane(mut session: Box<dyn LiveSession>, pcm: &[i16], start: Instant, pace: Pace) -> Heard {
    let (_keep, dummy) = mpsc::channel();
    let events = std::mem::replace(session.events(), dummy);
    let closed = AtomicBool::new(false);
    let mut heard = Heard::default();
    std::thread::scope(|scope| {
        let collector = scope.spawn(|| collect(events, start, &closed));
        let mut dither = 0x9E37_79B9u32;
        for (i, frame) in pcm.chunks(FRAME).enumerate() {
            let due = start + pace.frame * (i as u32 + 1);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            // As the app's feed worker does (runtime bug 48).
            let mut frame = frame.to_vec();
            dither_silence(&mut frame, &mut dither);
            if let Err(e) = session.push(&frame, i as u64 * 100_000) {
                heard.push_error = Some((i as f64 / 10.0, e.to_string()));
                break;
            }
            heard.push_lag = heard.push_lag.max(due.elapsed().as_secs_f64());
        }
        heard.close_at = start.elapsed().as_secs_f64();
        let (tx, closing) = mpsc::channel();
        let t = Instant::now();
        std::thread::spawn(move || {
            let _ = tx.send(session.close().map_err(|e| e.to_string()));
        });
        heard.close = Some(match closing.recv_timeout(pace.close) {
            Ok(r) => r.map(|()| t.elapsed().as_secs_f64()),
            Err(RecvTimeoutError::Timeout) => Err(format!("no answer in {:?}", pace.close)),
            Err(RecvTimeoutError::Disconnected) => Err("close panicked".into()),
        });
        closed.store(true, Ordering::SeqCst);
        heard.events = collector.join().unwrap_or_default();
    });
    heard
}

/// Takes every event as it arrives, until the session hangs up, or is
/// closed and has nothing more.
fn collect(
    events: Receiver<EngineEvent>,
    start: Instant,
    closed: &AtomicBool,
) -> Vec<(f64, EngineEvent)> {
    let mut out = Vec::new();
    loop {
        let last_call = closed.load(Ordering::SeqCst);
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(e) => out.push((start.elapsed().as_secs_f64(), e)),
            Err(RecvTimeoutError::Timeout) if !last_call => {}
            Err(_) => return out,
        }
    }
}

// ---- GPU memory ---------------------------------------------------------------------

/// Samples one NVIDIA GPU's memory four times a second on its own thread.
pub struct VramPeak {
    index: u32,
    before: Option<u32>,
    peak: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

/// MiB in use on the whole GPU, by every process; `None` where it cannot
/// be read, which is every GPU but NVIDIA's. On a machine with several
/// GPUs a Vulkan device may be another one than `gpu` names.
#[derive(Debug)]
pub struct Vram {
    pub gpu: Option<String>,
    pub before: Option<u32>,
    pub idle: Option<u32>,
    pub peak: Option<u32>,
}

fn used(index: u32) -> Option<u32> {
    let r = gpu::nvml_vram(index)?;
    Some(r.total_mb?.saturating_sub(r.free_mb))
}

impl VramPeak {
    /// For `device` (`cuda:N`; other devices are taken for GPU 0).
    pub fn start(device: &str) -> Self {
        let index = gpu::device_index(device);
        let (peak, stop) = (
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (p, s) = (Arc::clone(&peak), Arc::clone(&stop));
        Self {
            index,
            before: used(index),
            peak,
            stop,
            thread: std::thread::spawn(move || {
                while !s.load(Ordering::SeqCst) {
                    p.fetch_max(used(index).unwrap_or(0), Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(250));
                }
            }),
        }
    }

    pub fn now(&self) -> Option<u32> {
        used(self.index)
    }

    pub fn stop(self, idle: Option<u32>) -> Vram {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.thread.join();
        Vram {
            gpu: gpu::gpu_info(self.index).map(|g| g.name),
            before: self.before,
            idle,
            peak: Some(self.peak.load(Ordering::SeqCst)).filter(|&p| p > 0),
        }
    }
}

impl Vram {
    /// What the server and its sessions took at most.
    pub fn used(&self) -> Option<u32> {
        Some(self.peak?.saturating_sub(self.before?))
    }

    pub fn json(&self) -> Value {
        let mib = |v: Option<u32>| v.map_or(json!("not measured"), |m| json!(m));
        json!({
            "before": mib(self.before),
            "idle": mib(self.idle),
            "peak": mib(self.peak),
            "of": self.gpu.as_ref().map(|g| format!("{g}, every process, by NVML")),
        })
    }
}
