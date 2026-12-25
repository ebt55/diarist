//! The runner on a made-up engine, and what the tests read from the
//! environment and print.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use diarist_core::engine::{
    EngineEvent, ErrorCode, JobStats, LiveEngine, LiveOpts, LiveSession, ServeConfig,
};
use diarist_core::error::{CoreError, Result};
use diarist_core::models::Manifest;
use diarist_core::types::{Channel, JobId};

use crate::fixture::Side;
use crate::runner::{stream_at, Pace};
use crate::score::{score, Heard};
use crate::score_tests::small_fixture;
use crate::{serve_args, Setup, SHIPPED_LOOKAHEAD};

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    Open,
    /// Refuses frame 100.
    Push,
    /// Holds frame 100 until Mic has sent everything.
    Block,
    CloseHangs,
}

/// Frames each channel accepted, and whether any was all zero.
type Frames = BTreeMap<Channel, (usize, bool)>;

/// Sends one event per frame and `Done` at close, with a fault on System.
struct FakeEngine {
    fault: Fault,
    frames: Arc<Mutex<Frames>>,
}

struct FakeSession {
    channel: Channel,
    fault: Fault,
    frames: Arc<Mutex<Frames>>,
    tx: Sender<EngineEvent>,
    rx: Receiver<EngineEvent>,
}

impl LiveEngine for FakeEngine {
    fn open(&self, _: JobId, channel: Channel, opts: LiveOpts) -> Result<Box<dyn LiveSession>> {
        assert_eq!(opts.diarize, channel == Channel::Loopback);
        let system = channel == Channel::Loopback;
        let fault = if system { self.fault } else { Fault::None };
        if fault == Fault::Open {
            return Err(CoreError::Engine("refused".into()));
        }
        let (tx, rx) = mpsc::channel();
        Ok(Box::new(FakeSession {
            channel,
            fault,
            frames: Arc::clone(&self.frames),
            tx,
            rx,
        }))
    }
}

impl LiveSession for FakeSession {
    fn push(&mut self, pcm: &[i16], pts_us: u64) -> Result<()> {
        if pts_us == 10_000_000 {
            match self.fault {
                Fault::Push => return Err(CoreError::Engine("gone".into())),
                Fault::Block => {
                    let mic = || self.frames.lock().unwrap().get(&Channel::Mic).map(|f| f.0);
                    let give_up = Instant::now() + Duration::from_secs(20);
                    while mic() != Some(400) {
                        assert!(Instant::now() < give_up, "Mic waits for System");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                _ => {}
            }
        }
        let mut frames = self.frames.lock().unwrap();
        let (n, zero) = frames.entry(self.channel).or_default();
        *n += 1;
        *zero |= pcm.iter().all(|&s| s == 0);
        let _ = self.tx.send(EngineEvent::TextFinalUntil {
            job_id: JobId("t".into()),
            channel: self.channel,
            t_us: pts_us,
        });
        Ok(())
    }

    fn events(&mut self) -> &mut Receiver<EngineEvent> {
        &mut self.rx
    }

    fn close(self: Box<Self>) -> Result<()> {
        if self.fault == Fault::CloseHangs {
            std::thread::sleep(Duration::from_secs(5));
        }
        let _ = self.tx.send(EngineEvent::Done {
            job_id: JobId("t".into()),
            stats: JobStats::default(),
        });
        Ok(())
    }
}

/// Both channels of the small fixture (400 frames) with `fault` on System.
fn run(fault: Fault) -> (Frames, Vec<(Side, Heard)>) {
    let engine = FakeEngine {
        fault,
        frames: Arc::default(),
    };
    let pace = Pace {
        frame: Duration::from_millis(2),
        close: Duration::from_secs(1),
    };
    let heard = stream_at(&engine, &small_fixture(), &Side::BOTH, pace);
    let frames = engine.frames.lock().unwrap().clone();
    (frames, heard)
}

#[test]
fn both_channels_get_all_their_audio_and_no_zero_frame() {
    let (frames, heard) = run(Fault::None);
    for (side, h) in &heard {
        assert_eq!(frames[&side.channel()], (400, false));
        assert_eq!(h.events.len(), 401);
        assert!(h.events.windows(2).all(|w| w[0].0 <= w[1].0));
        assert!(matches!(h.close, Some(Ok(_))) && h.push_error.is_none());
        assert!(h.close_at >= 0.8);
    }
}

#[test]
fn a_fault_on_one_channel_leaves_both_reported() {
    let fx = small_fixture();
    for (fault, why) in [
        (
            Fault::Open,
            "the session did not open: engine error: refused",
        ),
        (
            Fault::Push,
            "the audio at 10.0 s was not accepted: engine error: gone",
        ),
        (Fault::CloseHangs, "closing failed: no answer in 1s"),
    ] {
        let (frames, heard) = run(fault);
        assert_eq!(heard.iter().map(|h| h.0).collect::<Vec<_>>(), Side::BOTH);
        let report = score(&fx, Side::System, &heard[0].1);
        assert!(report.raw.iter().any(|f| f == why), "{:?}", report.raw);
        // The other one is untouched.
        assert_eq!(frames[&Channel::Mic].0, 400);
        assert_eq!(heard[1].1.events.len(), 401);
        assert!(matches!(heard[1].1.close, Some(Ok(_))));
        if fault == Fault::Push {
            assert_eq!(heard[0].1.events.len(), 101);
        }
    }
}

#[test]
fn a_blocked_channel_does_not_hold_up_the_other() {
    let (frames, heard) = run(Fault::Block);
    assert_eq!(frames[&Channel::Mic].0, 400);
    assert_eq!(frames[&Channel::Loopback].0, 400);
    // The hold shows on the channel it happened to: 300 frames of 2 ms.
    assert!(heard[0].1.push_lag > 0.3, "{}", heard[0].1.push_lag);
}

#[test]
fn a_missing_or_malformed_input_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let read = |vars: &[(&str, &str)]| {
        let vars: BTreeMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        Setup::read(&|k| vars.get(k).cloned())
    };
    let here = dir.path().to_str().unwrap();
    let engine = ("DIARIST_ENGINE_DIR", here);
    let models = ("DIARIST_MODELS_DIR", here);
    let err = |vars: &[(&str, &str)]| read(vars).unwrap_err();
    assert_eq!(err(&[models]), "DIARIST_ENGINE_DIR is not set");
    assert_eq!(err(&[engine]), "DIARIST_MODELS_DIR is not set");
    assert!(err(&[("DIARIST_ENGINE_DIR", "Q:/none"), models]).contains("Q:/none is not a folder"));
    assert!(
        err(&[engine, models]).contains("nemotron-3.5-asr-streaming-0.6b.q8_0.gguf is not under")
    );
    std::fs::write(dir.path().join("my.gguf"), "").unwrap();
    let asr = ("DIARIST_LIVE_ASR", "my.gguf");
    assert!(err(&[engine, models, ("DIARIST_LIVE_ASR", "no.gguf")])
        .contains("DIARIST_LIVE_ASR: no.gguf"));
    assert!(err(&[engine, models, asr]).contains("Nemotron-3-Diarization.q8_0.gguf is not under"));
    std::fs::write(dir.path().join("Nemotron-3-Diarization.q8_0.gguf"), "").unwrap();
    let bad = err(&[engine, models, asr, ("DIARIST_LIVE_SESSIONS", "two")]);
    assert_eq!(bad, "DIARIST_LIVE_SESSIONS=\"two\" is not a whole number");
    assert!(err(&[engine, models, asr, ("DIARIST_LIVE_SESSIONS", "3")]).contains("1 or 2"));

    let args = ("DIARIST_LIVE_SERVE_ARGS", " --a=1  --b ");
    let setup = read(&[engine, models, asr, args]).unwrap();
    assert_eq!(setup.serve_args, ["--a=1", "--b"]);
    assert_eq!(
        (setup.sessions, setup.right_context, setup.seconds),
        (None, None, None)
    );

    let no = crate::fixture(&|_| None).err().unwrap();
    assert!(no.starts_with("DIARIST_LIVE_FIXTURE is not set"), "{no}");
    let empty = crate::fixture(&|_| Some(here.into())).err().unwrap();
    assert!(empty.contains("fixture.json"), "{empty}");
}

#[test]
fn the_defaults_are_what_ships() {
    let manifest = Manifest::builtin();
    for name in ["nemotron-en", "nemotron-3.5"] {
        let shipped = manifest.model(name).unwrap().live_right_context;
        assert_eq!(shipped, Some(SHIPPED_LOOKAHEAD), "{name}");
    }
}

#[test]
fn the_flags_shown_are_those_passed_without_a_folder() {
    let mut cfg = ServeConfig::new("E:/eng ine", "E:/m", r"E:\m e\asr.gguf", "E:/m/diar.gguf");
    cfg.right_context = Some(6);
    cfg.extra_args = vec!["--asr.batching.enabled=false".into()];
    let args = serve_args(&cfg).join(" ");
    let start = "--json serve --asr-model asr.gguf --diar-model diar.gguf --device ";
    assert!(args.starts_with(start), "{args}");
    let end = "--asr.streaming.rnnt_right_context 6 --asr.batching.enabled=false";
    assert!(args.ends_with(end), "{args}");
}

/// The result line ends up in reports, and an error can name a folder of
/// this PC: there is what failed, and on the console also why.
#[test]
fn raw_error_text_stays_out_of_the_result_line() {
    let path = || r"cannot open C:\Users\me\a.gguf".to_owned();
    let error = EngineEvent::Error {
        job_id: JobId("t".into()),
        code: ErrorCode::Crash,
        message: path(),
    };
    let fx = small_fixture();
    for heard in [
        Heard {
            open_error: Some(path()),
            ..Heard::default()
        },
        Heard {
            push_error: Some((1.0, path())),
            close: Some(Err(path())),
            events: vec![(1.0, error)],
            ..Heard::default()
        },
    ] {
        let report = score(&fx, Side::Mic, &heard);
        let line = serde_json::to_string(&report).unwrap();
        assert!(
            !line.contains("Users") && !line.contains("a.gguf"),
            "{line}"
        );
        assert!(report.to_string().contains(&path()));
        assert!(!report.raw.is_empty() && report.raw.len() <= report.failures.len());
    }
}
