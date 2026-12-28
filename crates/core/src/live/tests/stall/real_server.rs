//! The missing-text check against the real `nemo-speech serve`: a whole
//! recording, from the capture rings to the pass after Stop, with the real
//! supervisor, live engine and limits. Stand-ins are the capture (the two
//! WAVs of a `tools/live_fixture/make.py` folder, in real time) and the file
//! engine, which only has to be asked.
//!
//! Both tests are `#[ignore]`d and need the Vulkan package
//! (`DIARIST_ENGINE_DIR`), `DIARIST_MODELS_DIR`, `DIARIST_LIVE_FIXTURE` and
//! `DIARIST_LIVE_ASR` (the ASR file name); one that is missing fails them.
//! `DIARIST_LIVE_LOG` appends the server's log to a file. About 65 s each:
//!
//! `cargo test -p diarist-core --lib real_server -- --ignored --nocapture`

use super::*;
use crate::engine::{NemoWsLiveEngine, ServeConfig, ServeSnapshot, ServeSupervisor};

/// One server on the GPU at a time, whatever `--test-threads` says.
static GPU: Mutex<()> = Mutex::new(());

fn var(key: &str) -> String {
    let v = std::env::var(key).unwrap_or_default();
    assert!(!v.trim().is_empty(), "{key} is not set");
    v.trim().to_owned()
}

fn model(dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let p = e.path();
        if p.is_dir() {
            model(&p, name)
        } else {
            p.ends_with(name).then_some(p)
        }
    })
}

/// The app's launch configuration for the selected model, plus `extra`.
fn config(extra: &[&str]) -> ServeConfig {
    let models = PathBuf::from(var("DIARIST_MODELS_DIR"));
    let find = |name: &str| {
        model(&models, name).unwrap_or_else(|| panic!("{name} is not under DIARIST_MODELS_DIR"))
    };
    let mut cfg = ServeConfig::new(
        var("DIARIST_ENGINE_DIR"),
        &models,
        find(&var("DIARIST_LIVE_ASR")),
        find("Nemotron-3-Diarization.q8_0.gguf"),
    );
    assert_eq!(cfg.device, "vulkan:0", "DIARIST_ENGINE_DIR: not Vulkan");
    // `live_right_context` of both Nemotron models in manifests/models.json.
    cfg.right_context = Some(6);
    cfg.extra_args = extra.iter().map(|a| (*a).to_owned()).collect();
    cfg.log_path = std::env::var_os("DIARIST_LIVE_LOG").map(PathBuf::from);
    cfg
}

/// What a channel plays, and how many words are said in it.
struct Side {
    pcm: Arc<Vec<i16>>,
    said: usize,
}

/// The fixture's mic and system audio.
fn fixture() -> [Side; 2] {
    let dir = PathBuf::from(var("DIARIST_LIVE_FIXTURE"));
    let json = std::fs::read(dir.join("fixture.json"))
        .unwrap_or_else(|e| panic!("DIARIST_LIVE_FIXTURE: fixture.json: {e}"));
    let doc: serde_json::Value = serde_json::from_slice(&json).unwrap();
    ["mic", "system"].map(|side| {
        let mut wav = hound::WavReader::open(dir.join(format!("{side}.wav")))
            .unwrap_or_else(|e| panic!("DIARIST_LIVE_FIXTURE: {side}.wav: {e}"));
        assert_eq!((wav.spec().sample_rate, wav.spec().channels), (16_000, 1));
        let phrases = doc["phrases"].as_array().unwrap();
        let here = phrases.iter().filter(|p| p["channel"] == side);
        Side {
            pcm: Arc::new(wav.samples::<i16>().map(|s| s.unwrap()).collect()),
            said: here.map(|p| p["at"].as_array().unwrap().len()).sum(),
        }
    })
}

/// The fake file engine; notes how long both WAVs of the recording are each
/// time it is asked (0: gone).
struct Asked {
    file: Arc<dyn Engine>,
    wavs: Arc<Mutex<Vec<[u64; 2]>>>,
}
impl Engine for Asked {
    fn transcribe_file(&self, job: FileJob) -> crate::error::Result<Receiver<EngineEvent>> {
        let wavs = ["mic.wav", "loopback.wav"].map(|name| {
            let wav = hound::WavReader::open(job.wav_path.with_file_name(name));
            wav.map_or(0, |w| u64::from(w.duration()))
        });
        self.wavs.lock().unwrap().push(wavs);
        self.file.transcribe_file(job)
    }
    fn cancel(&self, job: JobId) {
        self.file.cancel(job);
    }
    fn info(&self) -> EngineInfo {
        self.file.info()
    }
}

/// A recording of the fixture, stopped where its audio ends.
struct Recorded {
    /// Its job queue does the pass after Stop, and forgets it when dropped.
    _ctx: LiveContext,
    store: Arc<SqliteStore>,
    file: Arc<FakeFile>,
    told: Arc<Told>,
    asked: Arc<Mutex<Vec<[u64; 2]>>>,
    batching: Option<bool>,
    folder: PathBuf,
    /// What the user was told before Stop, and at which second.
    before_stop: Vec<(f64, DegradedUpdate)>,
    /// When both channels first had the warning at once, before Stop.
    warned: Option<f64>,
    /// Stretches without text counted by then.
    stalled_before_stop: u32,
    out: StopOutcome,
    /// Live words per word said, mic then system.
    kept: [f64; 2],
    /// The server when the recording began, and after Stop.
    server: [ServeSnapshot; 2],
    /// Last: it can only be removed once the database in it is closed.
    _dir: tempfile::TempDir,
}

/// Records the fixture with `extra` server flags. Prints what happened, so
/// that a failed check does not hide it.
fn record(extra: &[&str]) -> Recorded {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = config(extra);
    let batching = cfg.batching();
    let sides = fixture();
    let length = Duration::from_secs_f64(sides[0].pcm.len() as f64 / 16_000.0);
    let supervisor = ServeSupervisor::new(cfg);
    let t = Instant::now();
    supervisor.ensure_ready(Duration::from_secs(120)).unwrap();
    let ready = t.elapsed();
    let at_start = supervisor.status();

    let multilingual = var("DIARIST_LIVE_ASR").contains("3.5");
    let engine = NemoWsLiveEngine::new(supervisor.clone(), multilingual);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let pcm = [&sides[0], &sides[1]].map(|s| Arc::clone(&s.pcm));
    let mut start = Instant::now();
    let r = start_with(
        HEALTHY,
        HEALTHY,
        "on_issues",
        FeedLimits::default(),
        |ctx| {
            ctx.live_engine = Arc::new(engine);
            ctx.live_right_context = Some(6);
            ctx.file_engine = Arc::new(Asked {
                file: Arc::clone(&ctx.file_engine),
                wavs: Arc::clone(&asked),
            });
            start = Instant::now();
            play(ctx, 1.0, move |ch| {
                let pcm = Arc::clone(&pcm[usize::from(ch == Channel::Loopback)]);
                Arc::new(move |n| {
                    let n = usize::try_from(n).ok();
                    n.and_then(|n| pcm.get(n)).copied().unwrap_or(0)
                })
            });
        },
    );
    let mut before_stop = Vec::new();
    while start.elapsed() < length {
        std::thread::sleep(Duration::from_millis(20));
        let told = r.told.degraded.lock().unwrap();
        let at = start.elapsed().as_secs_f64();
        before_stop.extend(told[before_stop.len()..].iter().map(|d| (at, d.clone())));
    }
    // The last few words may come back just before Stop and take the warning
    // away again, so not the last update decides but whether it was shown.
    let mut shown = [false; 2];
    let warned = before_stop.iter().find_map(|(at, d)| {
        shown[usize::from(d.channel == Channel::Loopback)] =
            d.degraded && d.cause == DegradedCause::NoText;
        (shown == [true; 2]).then_some(*at)
    });
    let issues = r.rec.status().issues;
    let folder = r.rec.folder().to_path_buf();
    let t = Instant::now();
    let out = r.rec.stop().unwrap();
    let stop = t.elapsed();
    let after = supervisor.status();
    // As the app retires a server in doubt: after the pass is registered.
    let t = Instant::now();
    supervisor.stop();
    let kill = t.elapsed();

    // The last revision of every utterance.
    let mut live = BTreeMap::new();
    for u in &*r.told.words.lock().unwrap() {
        live.insert((u.channel == Channel::Loopback, u.utt), u.words.len());
    }
    let heard = [false, true].map(|system| {
        let here = live.iter().filter(|((s, _), _)| *s == system);
        here.map(|(_, n)| *n).sum::<usize>()
    });
    eprintln!("\n== {} | batching {batching:?}", var("DIARIST_LIVE_ASR"));
    eprintln!(
        "words mic {} of {}, system {} of {} | server ready in {:.1} s, Stop took {:.2} s, the server's end {:.2} s",
        heard[0], sides[0].said, heard[1], sides[1].said,
        ready.as_secs_f64(), stop.as_secs_f64(), kill.as_secs_f64(),
    );
    match warned {
        Some(at) => eprintln!("both channels warned after {at:.1} s"),
        None => eprintln!("never a warning on both channels"),
    }
    for (at, d) in &before_stop {
        eprintln!("told at {at:.1} s: {d:?}");
    }
    let told = r.told.degraded.lock().unwrap().clone();
    eprintln!("told at Stop: {:?}", &told[before_stop.len()..]);
    eprintln!("warnings: {:?}", r.told.warnings.lock().unwrap());
    eprintln!(
        "issues before Stop: {issues:?}\nissues after Stop:  {:?}",
        out.issues
    );
    eprintln!("reports: {:?}", out.feed_reports);
    eprintln!(
        "transcribed again: {} | server in doubt: {} | restarts {} | {}",
        out.post_pass.transcribe,
        out.server_in_doubt(),
        after.restarts,
        out.message
    );
    Recorded {
        _ctx: r.ctx,
        store: r.store,
        file: r.file,
        told: r.told,
        asked,
        batching,
        folder,
        before_stop,
        warned,
        stalled_before_stop: issues.stalled,
        kept: [0, 1].map(|i| heard[i] as f64 / sides[i].said as f64),
        out,
        server: [at_start, after],
        _dir: r._dir,
    }
}

#[test]
#[ignore = "needs the Vulkan runtime, the models, a fixture and the GPU"]
fn a_server_that_loses_its_words_is_noticed() {
    let r = record(&["--asr.batching.enabled=true"]);
    assert_eq!(r.batching, Some(true));
    // It fails as reported: few words, and nothing else to notice it by.
    assert!(r.kept.iter().all(|k| *k < 0.5), "it works: {:?}", r.kept);
    assert_eq!((r.out.issues.engine_down, r.server[1].restarts), (0, 0));
    assert!(r.server[1].is_ready());

    assert!(r.warned.is_some(), "{:?}", r.before_stop);
    assert!(r.stalled_before_stop > 0);
    assert!(r.out.server_in_doubt());
    assert_transcribed_again(&r.file, &r.store, r.out.meeting_id, &r.out);
    // Whole at every request; replaced by the FLAC once it was done.
    let whole = [r.out.mic_samples, r.out.loopback_samples];
    assert_eq!(*r.asked.lock().unwrap(), [whole, whole]);
    assert!(whole.iter().all(|n| *n > 0));
    let there = ["mic.wav", "loopback.wav", "playback.flac"].map(|f| r.folder.join(f).exists());
    assert_eq!(there, [false, false, true]);
}

#[test]
#[ignore = "needs the Vulkan runtime, the models, a fixture and the GPU"]
fn a_server_that_keeps_its_words_is_left_alone() {
    // The app's own rule: no flag of this test's.
    let r = record(&[]);
    assert_eq!(r.batching, Some(false));
    assert!(r.kept.iter().all(|k| *k > 0.5), "it fails: {:?}", r.kept);

    assert_eq!(*r.told.degraded.lock().unwrap(), []);
    // The public meeting is quiet at times, and that is told once. It says nothing about the text.
    let mut warnings = r.told.warnings.lock().unwrap().clone();
    let told = warnings.len();
    warnings.retain(|w| !matches!(w, LiveWarning::LoopbackQuiet { .. }));
    assert_eq!(warnings, []);
    assert!(told <= 1, "{told} times");
    assert!(!r.out.issues.any(), "{:?}", r.out.issues);
    assert!(!r.out.server_in_doubt());
    assert!(!r.out.post_pass.transcribe);
    let report = r.out.post_pass.wait(Duration::from_secs(30));
    let report = report.unwrap().unwrap();
    assert!(report.promoted_live);
    assert_eq!(report.current_run, r.out.live_run);
    assert_eq!(*r.asked.lock().unwrap(), Vec::<[u64; 2]>::new());
    // The server the next recording may use: the same one, still ready.
    let [before, after] = &r.server;
    assert!(after.is_ready());
    assert_eq!((after.pid, after.restarts), (before.pid, 0));
}
