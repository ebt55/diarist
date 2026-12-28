//! The live WebSocket adapter against the real `nemo-speech serve`, gated on
//! `DIARIST_ENGINE_DIR` (an extracted runtime) and `DIARIST_MODELS_DIR`.
//! Both tests are `#[ignore]`d, so a plain `cargo test` reports them skipped;
//! once selected, a missing variable or file fails them and is named.
//!
//! - [`ships_two_distinct_channels`]: what Diarist ships, two sessions at
//!   lookahead 6, each hearing its own known speech (`DIARIST_LIVE_FIXTURE`,
//!   made by `tools/live_fixture/make.py`). Fails on an empty, sparse,
//!   stalled, swapped or cut off channel, on words nobody said, late words,
//!   wrong speaker tags, a failed close or a restart, and reports both
//!   channels whatever breaks.
//! - [`streams_ami_in_real_time`]: the AMI ES2002a mix (`DIARIST_AMI_WAV`,
//!   else where `tools/eval/ami_fetch.py` puts it under
//!   `<models>/../data/samples`), the same audio to every session: the
//!   upstream batching failure's reproduction
//!   (NeMo-Speech.cpp issue 89) and the lookahead measurement of
//!   docs/plans/16 section 5.
//!
//! `cargo test -p diarist-core --test live_ws_gpu -- --ignored --nocapture
//! --exact <test>`. The scoring (`live_ws_gpu/score.rs`) and the runner have
//! unit tests that need nothing and run always.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use diarist_core::engine::{
    EngineEvent, LiveEngine, LiveOpts, NemoWsLiveEngine, ServeConfig, ServeSupervisor,
};
use diarist_core::types::{Channel, JobId};
use serde_json::{json, Value};

#[path = "live_ws_gpu/fixture.rs"]
mod fixture;
#[path = "live_ws_gpu/runner.rs"]
mod runner;
#[path = "live_ws_gpu/runner_tests.rs"]
mod runner_tests;
#[path = "live_ws_gpu/score.rs"]
mod score;
#[path = "live_ws_gpu/score_tests.rs"]
mod score_tests;

use fixture::{Fixture, Side};
use runner::{stream, VramPeak};
use score::{first_word_latencies, percentile, score};

fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find(&p, name) {
                return Some(f);
            }
        } else if p.file_name().is_some_and(|n| n == name) {
            return Some(p);
        }
    }
    None
}

pub fn vram_used_mb() -> Option<u32> {
    let out = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=memory.used", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

/// What both tests take from the environment. Read before anything is
/// launched: what is missing or malformed fails the test and is named.
#[derive(Debug)]
struct Setup {
    engine_dir: PathBuf,
    models: PathBuf,
    asr: PathBuf,
    diar: PathBuf,
    right_context: Option<u32>,
    seconds: Option<u32>,
    sessions: Option<u32>,
    serve_args: Vec<String>,
    log: Option<PathBuf>,
}

type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The process environment; an empty value is no value.
fn env(key: &str) -> Option<OsString> {
    std::env::var_os(key).filter(|v| !v.is_empty())
}

fn folder(env: Env, key: &str) -> Result<PathBuf, String> {
    let dir = PathBuf::from(env(key).ok_or(format!("{key} is not set"))?);
    if !dir.is_dir() {
        return Err(format!("{key}: {} is not a folder", dir.display()));
    }
    Ok(dir)
}

fn whole_number(env: Env, key: &str) -> Result<Option<u32>, String> {
    env(key)
        .map(|v| {
            let v = v.to_string_lossy();
            v.trim()
                .parse()
                .map_err(|_| format!("{key}={v:?} is not a whole number"))
        })
        .transpose()
}

impl Setup {
    fn read(env: Env) -> Result<Self, String> {
        let engine_dir = folder(env, "DIARIST_ENGINE_DIR")?;
        let models = folder(env, "DIARIST_MODELS_DIR")?;
        let model = |name: &str| {
            find(&models, name).ok_or(format!(
                "{name} is not under DIARIST_MODELS_DIR ({})",
                models.display()
            ))
        };
        let asr = match env("DIARIST_LIVE_ASR") {
            Some(name) => model(name.to_string_lossy().trim())
                .map_err(|e| format!("DIARIST_LIVE_ASR: {e}"))?,
            None => model("nemotron-speech-streaming-en-0.6b.q8_0.gguf")
                .or_else(|_| model("nemotron-3.5-asr-streaming-0.6b.q8_0.gguf"))?,
        };
        let sessions = whole_number(env, "DIARIST_LIVE_SESSIONS")?;
        if !matches!(sessions, None | Some(1 | 2)) {
            return Err(format!("DIARIST_LIVE_SESSIONS={sessions:?}: 1 or 2"));
        }
        Ok(Self {
            diar: model("Nemotron-3-Diarization.q8_0.gguf")?,
            asr,
            right_context: whole_number(env, "DIARIST_LIVE_RIGHT_CONTEXT")?,
            seconds: whole_number(env, "DIARIST_LIVE_SECONDS")?,
            sessions,
            serve_args: env("DIARIST_LIVE_SERVE_ARGS")
                .map(|v| {
                    let v = v.to_string_lossy();
                    v.split_whitespace().map(str::to_owned).collect()
                })
                .unwrap_or_default(),
            log: env("DIARIST_LIVE_LOG").map(PathBuf::from),
            engine_dir,
            models,
        })
    }

    /// The app's launch configuration with this run's flags.
    fn config(&self, right_context: Option<u32>) -> ServeConfig {
        let mut cfg = ServeConfig::new(&self.engine_dir, &self.models, &self.asr, &self.diar);
        cfg.log_path = self.log.clone();
        cfg.right_context = right_context;
        cfg.extra_args = self.serve_args.clone();
        cfg
    }

    /// Nemotron 3.5 takes the meeting's language, the EN model none.
    fn multilingual(&self) -> bool {
        self.asr.to_string_lossy().contains("3.5")
    }
}

/// Said before [`serve_args`] wherever they are printed.
const FLAGS: &str =
    "flags Diarist passes (not read back from the server; port 0 stands for a free one)";

/// The server's flags from the function that launches it, every path cut to
/// its last part: the line ends up in reports.
fn serve_args(cfg: &ServeConfig) -> Vec<String> {
    let last_part = |arg: OsString| {
        let arg = arg.to_string_lossy();
        arg.rsplit(['/', '\\']).next().unwrap_or(&arg).to_owned()
    };
    cfg.args(0).into_iter().map(last_part).collect()
}

/// Knobs for the live lookahead measurement (docs/plans/16 section 5);
/// unset, each takes the value in brackets:
/// - `DIARIST_LIVE_RIGHT_CONTEXT`: `ServeConfig::right_context` (no flag:
///   the runtime default, 1 frame, as the app ran live up to 0.1.0-beta.4).
///   The app ships 6 since 0.1.0-beta.5 (both Nemotron entries'
///   `live_right_context`), so `DIARIST_LIVE_RIGHT_CONTEXT=6` tests what
///   it ships;
/// - `DIARIST_LIVE_SECONDS`: seconds of AMI from 0:56 (30);
/// - `DIARIST_LIVE_SESSIONS=2`: a second, undiarized session on the mic
///   channel fed the same audio, as a recording runs two (1);
/// - `DIARIST_LIVE_ASR`: the ASR file name (the EN model, else 3.5);
/// - `DIARIST_LIVE_SERVE_ARGS`: extra `serve` flags, split at spaces, e.g.
///   `--asr.batching.enabled=true`, which the app turns off on Vulkan (none);
/// - `DIARIST_LIVE_LOG`: append the server's log to this file: the only place
///   with its own messages, such as an abort's (not written).
///
/// Prints per session the first-word latency of every utterance (median,
/// p90, max), and the VRAM before, idle and at peak. A frame is sent when its
/// first sample is due, 100 ms before a microphone could have delivered it, so
/// these latencies are 0.1 s below [`ships_two_distinct_channels`]'.
#[test]
#[ignore = "needs DIARIST_ENGINE_DIR, DIARIST_MODELS_DIR and the GPU"]
fn streams_ami_in_real_time() {
    let setup = Setup::read(&env).unwrap_or_else(|e| panic!("{e}"));
    let right_context = setup.right_context;
    let seconds = setup.seconds.unwrap_or(30) as usize;
    let two = setup.sessions == Some(2);
    let ami = std::env::var_os("DIARIST_AMI_WAV")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            // ami_fetch.py's own folder, else where an earlier copy is.
            let samples = setup.models.parent().unwrap().join("data/samples");
            let ami = samples.join("ami/ES2002a.Mix-Headset.wav");
            let earlier = samples.join("ES2002a.Mix-Headset.wav");
            if earlier.is_file() && !ami.is_file() {
                earlier
            } else {
                ami
            }
        });
    let mut r = hound::WavReader::open(&ami)
        .unwrap_or_else(|e| panic!("DIARIST_AMI_WAV: {}: {e}", ami.display()));
    assert_eq!(r.spec().sample_rate, 16_000);
    r.seek(56 * 16_000).unwrap();
    let pcm: Vec<i16> = r
        .samples::<i16>()
        .take(seconds * 16_000)
        .map(|s| s.unwrap())
        .collect();
    assert_eq!(
        pcm.len(),
        seconds * 16_000,
        "DIARIST_LIVE_SECONDS={seconds}: the WAV is shorter"
    );

    let vram_before = vram_used_mb();
    let cfg = setup.config(right_context);
    let extra_args = cfg.extra_args.join(" ");
    let device = cfg.device.clone();
    let sup = ServeSupervisor::new(cfg);
    let t = Instant::now();
    sup.ensure_ready(Duration::from_secs(120)).unwrap();
    let ready_s = t.elapsed().as_secs_f64();
    assert!(sup.status().is_ready());
    let vram_idle = vram_used_mb();
    let engine = NemoWsLiveEngine::new(sup.clone(), setup.multilingual());
    let channels: &[(Channel, bool)] = if two {
        &[(Channel::Loopback, true), (Channel::Mic, false)]
    } else {
        &[(Channel::Loopback, true)]
    };
    let mut sessions = Vec::new();
    for &(channel, diarize) in channels {
        let s = engine
            .open(
                JobId::new(),
                channel,
                LiveOpts {
                    diarize,
                    language: "en".into(),
                },
            )
            .unwrap();
        sessions.push((channel, diarize, s, Vec::<(f64, EngineEvent)>::new()));
    }
    let start = Instant::now();
    let mut vram_peak = vram_idle;
    // Raised only once every session is printed.
    let mut push_failed = None;
    'feed: for (i, frame) in pcm.chunks(1_600).enumerate() {
        let due = start + Duration::from_millis(100 * i as u64);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        for (channel, _, s, events) in &mut sessions {
            if let Err(e) = s.push(frame, i as u64 * 100_000) {
                push_failed = Some(format!("{channel}: push at {:.1} s: {e}", i as f64 / 10.0));
                break 'feed;
            }
            while let Ok(ev) = s.events().try_recv() {
                events.push((start.elapsed().as_secs_f64(), ev));
            }
        }
        if i % 50 == 0 {
            vram_peak = vram_peak.max(vram_used_mb());
        }
    }
    let mut done = Vec::new();
    for (channel, diarize, mut s, mut events) in sessions {
        let (_k, dummy) = std::sync::mpsc::channel();
        let rx = std::mem::replace(s.events(), dummy);
        s.close().unwrap();
        for ev in rx.try_iter() {
            events.push((start.elapsed().as_secs_f64(), ev));
        }
        done.push((channel, diarize, events));
    }
    drop(engine);
    let restarts = sup.restarts();
    sup.stop();

    eprintln!(
        "{device} | extra flags [{extra_args}] | server restarts {restarts} | lookahead {} | {} session(s) | {seconds} s | ready {ready_s:.1} s | VRAM MiB before {vram_before:?} idle {vram_idle:?} peak {vram_peak:?}",
        right_context.map_or("runtime default".into(), |n| n.to_string()),
        done.len(),
    );
    // Not only the extra flags: the app's own rules add some, such as
    // batching off on Vulkan.
    eprintln!("{FLAGS}: {}", serve_args(sup.config()).join(" "));
    // Every session is printed before any is checked: an empty first session
    // must not hide the second one's result.
    let mut pooled = Vec::new();
    let mut checks = Vec::new();
    for (channel, diarize, events) in &done {
        let latencies = first_word_latencies(events);
        // The final of an utterance is its last revision.
        let mut finals: BTreeMap<u32, &Vec<_>> = BTreeMap::new();
        for (_, e) in events {
            if let EngineEvent::Utterance { utt, words, .. } = e {
                finals.insert(*utt, words);
            }
        }
        let words: usize = finals.values().map(|w| w.len()).sum();
        let speakers: std::collections::BTreeSet<String> = finals
            .values()
            .flat_map(|ws| ws.iter().filter_map(|w| w.spk.clone()))
            .collect();
        let tfu = events
            .iter()
            .filter(|(_, e)| matches!(e, EngineEvent::TextFinalUntil { .. }))
            .count();
        let s = |p: f64| percentile(&latencies, p).map_or("-".into(), |v| format!("{v:.2}"));
        eprintln!(
            "{channel}: utterances {} | words {words} | speakers {speakers:?} | TextFinalUntil {tfu} | first-word latency s: first {}, median {}, p90 {}, max {}",
            finals.len(),
            latencies.first().map_or("-".into(), |v| format!("{v:.2}")),
            s(0.5),
            s(0.9),
            s(1.0),
        );
        for ws in finals.values().take(3) {
            eprintln!(
                "  {}",
                ws.iter()
                    .map(|w| format!("{}[{}]", w.text, w.spk.as_deref().unwrap_or("-")))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        checks.push((
            channel,
            *diarize,
            words,
            speakers,
            tfu,
            latencies.first().copied(),
            matches!(events.last(), Some((_, EngineEvent::Done { .. }))),
        ));
        pooled.extend(latencies);
    }
    if done.len() > 1 {
        let s = |p: f64| percentile(&pooled, p).map_or("-".into(), |v| format!("{v:.2}"));
        eprintln!(
            "pooled first-word latency s: median {}, p90 {}, max {} ({} utterances)",
            s(0.5),
            s(0.9),
            s(1.0),
            pooled.len()
        );
    }
    if let Some(e) = push_failed {
        panic!("{e}");
    }
    for (channel, diarize, words, speakers, tfu, first, ended) in checks {
        assert!(words >= 40, "{channel}: {words} words");
        if diarize {
            assert!(!speakers.is_empty() && speakers.iter().all(|s| s.starts_with("spk_")));
        }
        assert!(tfu >= 3, "{channel}");
        let first = first.expect("a first word");
        assert!(
            first < 1.5,
            "{channel}: first word {first:.2} s after it ended"
        );
        assert!(ended, "{channel}: no Done event");
    }
}

/// The lookahead both Nemotron models ship with (`live_right_context` in
/// `manifests/models.json`; [`the_defaults_are_what_ships`]).
const SHIPPED_LOOKAHEAD: u32 = 6;
/// Server and two sessions (docs/plans/16 section 5). Over it is a warning,
/// for the reading counts every process on the GPU. Healthy runs took 989 to
/// 1,725.
const VRAM_BUDGET_MIB: u32 = 2_048;

/// Two sessions at the shipped lookahead, System diarized and Mic not, each
/// with its own speech, sent in real time as the app sends it. Judged per
/// channel against the limits at the top of `live_ws_gpu/score.rs`; every
/// value is printed beside its limit before anything fails.
///
/// `DIARIST_LIVE_FIXTURE` (a folder from `tools/live_fixture/make.py`) is
/// required. Unset, the others take the value in brackets:
/// - `DIARIST_LIVE_SESSIONS=1`: the single-stream control, each channel alone
///   on the server, one after the other, so it takes twice as long (2);
/// - `DIARIST_LIVE_PASSES`: how often the fixture is streamed to one server;
///   the first pass finds it freshly launched, later ones warm (1);
/// - `DIARIST_LIVE_SECONDS`: must be the fixture's length (that length);
/// - `DIARIST_LIVE_RIGHT_CONTEXT` (6), `DIARIST_LIVE_ASR`,
///   `DIARIST_LIVE_SERVE_ARGS`, `DIARIST_LIVE_LOG`: as in
///   [`streams_ami_in_real_time`];
/// - `DIARIST_LIVE_JSON`: also append the result line to this file (none).
///
/// Prints a readable report per channel and pass, then the whole run as one
/// JSON line. Takes the fixture's length per pass, 5 s to load the models and
/// under 1 s to close.
#[test]
#[ignore = "needs DIARIST_ENGINE_DIR, DIARIST_MODELS_DIR, DIARIST_LIVE_FIXTURE and the GPU"]
fn ships_two_distinct_channels() {
    let setup = Setup::read(&env).unwrap_or_else(|e| panic!("{e}"));
    let fx = fixture(&env).unwrap_or_else(|e| panic!("{e}"));
    let passes = whole_number(&env, "DIARIST_LIVE_PASSES")
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or(1);
    assert!(passes > 0, "DIARIST_LIVE_PASSES=0 would test nothing");
    if let Some(s) = setup.seconds {
        assert_eq!(
            s as usize, fx.seconds,
            "DIARIST_LIVE_SECONDS={s}, but DIARIST_LIVE_FIXTURE is {} s long: make one with --seconds {s}",
            fx.seconds
        );
    }

    let sessions = setup.sessions.unwrap_or(2);
    let together: &[&[Side]] = match sessions {
        1 => &[&[Side::System], &[Side::Mic]],
        _ => &[&Side::BOTH],
    };
    let right_context = setup.right_context.unwrap_or(SHIPPED_LOOKAHEAD);
    let cfg = setup.config(Some(right_context));
    let device = cfg.device.clone();
    let vram = VramPeak::start(&device);
    let sup = ServeSupervisor::new(cfg);

    let mut failures: Vec<String> = Vec::new();
    let mut runs: Vec<Value> = Vec::new();
    let t = Instant::now();
    let ready = sup.ensure_ready(Duration::from_secs(120));
    let ready_s = ready.is_ok().then(|| t.elapsed().as_secs_f64());
    let vram_idle = vram.now();
    if let Err(e) = ready {
        failures.push("the server did not start".into());
        eprintln!("raw, not in the JSON: the server did not start: {e}");
    } else {
        let engine = NemoWsLiveEngine::new(sup.clone(), setup.multilingual());
        let mut used_pid = None;
        for pass in 1..=passes {
            for sides in together {
                let pid = sup.pid();
                let server = if pid == used_pid { "warm" } else { "cold" };
                used_pid = pid;
                let mut channels = Vec::new();
                for (side, heard) in stream(&engine, &fx, sides) {
                    let report = score(&fx, side, &heard);
                    eprintln!("\npass {pass}, {server} server, {report}");
                    for f in &report.failures {
                        failures.push(format!("pass {pass} {}: {f}", side.name()));
                    }
                    channels.push(json!(report));
                }
                runs.push(json!({ "pass": pass, "server": server, "channels": channels }));
                // The supervisor looks for a dead server twice a second.
                std::thread::sleep(Duration::from_millis(700));
                if sup.pid() != pid {
                    failures.push(format!("pass {pass}: the server died"));
                }
            }
        }
    }
    let restarts = sup.restarts();
    if restarts > 0 {
        failures.push(format!("{restarts} server restart(s)"));
    }
    sup.stop();
    let vram = vram.stop(vram_idle);
    let over_budget = vram.used().filter(|&m| m > VRAM_BUDGET_MIB).map(|used| {
        format!("GPU memory, all processes, rose by {used} MiB; the budget is {VRAM_BUDGET_MIB}")
    });
    let serve_args = serve_args(sup.config());

    let file = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let gpu = diarist_core::gpu::gpu_info(diarist_core::gpu::device_index(&device));
    let result = json!({
        "test": "ships_two_distinct_channels",
        "pass": failures.is_empty(),
        "failures": failures,
        "warnings": over_budget.iter().collect::<Vec<_>>(),
        "fixture": { "name": fx.name, "seconds": fx.seconds, "sha256": fx.sha256, "source": fx.source },
        "engine": file(&setup.engine_dir),
        "device": device,
        "adapters": diarist_core::gpu::adapters().into_iter().map(|a| a.name).collect::<Vec<_>>(),
        "nvidia_driver": gpu.map(|g| g.driver_version),
        "asr": file(&setup.asr),
        "diarizer": file(&setup.diar),
        "sessions": sessions,
        "lookahead": right_context,
        "serve_args": serve_args,
        "server_restarts": restarts,
        "ready_s": ready_s,
        "vram_mib": vram.json(),
        "runs": runs,
    });
    eprintln!(
        "\n{device} | {sessions} session(s) at a time | lookahead {right_context} | {} s | ready {} s | restarts {restarts} | VRAM MiB {}\n{FLAGS}: {}",
        fx.seconds,
        ready_s.map_or("-".into(), |s| format!("{s:.1}")),
        vram.json(),
        serve_args.join(" "),
    );
    if let Some(warning) = &over_budget {
        eprintln!("warning: {warning}");
    }
    eprintln!("{result}");
    if let Some(path) = env("DIARIST_LIVE_JSON") {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| writeln!(f, "{result}"))
            .unwrap_or_else(|e| panic!("DIARIST_LIVE_JSON: {}: {e}", path.to_string_lossy()));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The fixture `DIARIST_LIVE_FIXTURE` names, sound.
fn fixture(env: Env) -> Result<Fixture, String> {
    let dir = folder(env, "DIARIST_LIVE_FIXTURE")
        .map_err(|e| format!("{e} (make one with tools/live_fixture/make.py)"))?;
    let fx = Fixture::load(&dir)?;
    match fx.problems() {
        p if p.is_empty() => Ok(fx),
        p => Err(format!("DIARIST_LIVE_FIXTURE: {}", p.join("; "))),
    }
}

/// The fixture alone, without the runtime: levels, timing, clipping,
/// overlap, silence and the words that tell the channels apart.
#[test]
#[ignore = "needs DIARIST_LIVE_FIXTURE"]
fn the_fixture_is_sound() {
    let fx = fixture(&env).unwrap_or_else(|e| panic!("{e}"));
    for side in Side::BOTH {
        let speech = fx.voiced(side, fx.of(side)).iter().filter(|v| **v).count() as f64 / 10.0;
        let own = score::distinctive(&fx, side);
        eprintln!(
            "{}: {} scored phrases, {speech:.0} s of speech in {} s, {} distinctive words: {}",
            side.name(),
            fx.scored(side).count(),
            fx.seconds,
            own.len(),
            own.into_iter().take(40).collect::<Vec<_>>().join(" ")
        );
    }
}
