//! Live sessions that take the audio and do not give its words back
//! ([`crate::audio::stall`]), or do not end cleanly: the recording goes on,
//! the user is told, and Stop transcribes again in both post-pass modes.

use super::*;
use crate::audio::echo::synth::{db, monologue};
use crate::audio::feed::Unfinished;
use crate::audio::stall::StallLimits;

/// Limits for the fake tones (one second on, one off), so a stall shows
/// within a few seconds. A word may take the 1.1 s from a tone to the word of
/// its second.
fn short() -> FeedLimits {
    let ms = Duration::from_millis;
    FeedLimits {
        stall: StallLimits {
            missing: ms(500),
            notice: ms(800),
            back: ms(2_000),
            tail: ms(500),
            grace: ms(1_500),
        },
        close: ms(1_000),
    }
}

/// What a scripted session does when it is closed.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ending {
    Done,
    /// An `Error` event instead of `Done`.
    Error,
    /// `close` returns an error and sends nothing.
    Refused,
    /// `close` returns, but no `Done` ever comes.
    NoDone,
    /// `close` neither sends anything nor returns (for longer than any test
    /// waits).
    Hangs,
}

/// A session's behaviour, by the second of audio it was given.
#[derive(Clone, Copy)]
struct Script {
    /// Whether the second gets a word (at its end, over 0.9 s of it).
    says: fn(u64) -> bool,
    /// Whether its words are marked final.
    marks: bool,
    ending: Ending,
}

const HEALTHY: Script = Script {
    says: |_| true,
    marks: true,
    ending: Ending::Done,
};
const DEAD: Script = Script {
    says: |_| false,
    ..HEALTHY
};

struct ScriptSession {
    script: Script,
    job: JobId,
    channel: Channel,
    tx: Sender<EngineEvent>,
    rx: Receiver<EngineEvent>,
    samples: u64,
    utt: u32,
}

impl LiveSession for ScriptSession {
    fn push(&mut self, pcm: &[i16], _pts_us: u64) -> crate::error::Result<()> {
        let sec = self.samples / 16_000;
        self.samples += pcm.len() as u64;
        if self.samples / 16_000 > sec && (self.script.says)(sec) {
            let _ = self.tx.send(EngineEvent::Utterance {
                job_id: self.job.clone(),
                channel: self.channel,
                utt: self.utt,
                rev: 0,
                words: vec![EngineWord {
                    t0_us: sec * 1_000_000,
                    t1_us: sec * 1_000_000 + 900_000,
                    // As long as a real word: the text must be enough for
                    // the sound.
                    text: format!("word{sec}"),
                    conf: None,
                    spk: None,
                }],
            });
            self.utt += 1;
            if self.script.marks {
                let _ = self.tx.send(EngineEvent::TextFinalUntil {
                    job_id: self.job.clone(),
                    channel: self.channel,
                    t_us: sec * 1_000_000 + 900_000,
                });
            }
        }
        Ok(())
    }
    fn events(&mut self) -> &mut Receiver<EngineEvent> {
        &mut self.rx
    }
    fn close(self: Box<Self>) -> crate::error::Result<()> {
        match self.script.ending {
            Ending::Done => {
                let _ = self.tx.send(EngineEvent::Done {
                    job_id: self.job.clone(),
                    stats: JobStats::default(),
                });
            }
            Ending::Error => {
                let _ = self.tx.send(EngineEvent::Error {
                    job_id: self.job.clone(),
                    code: crate::engine::ErrorCode::Other,
                    message: "fake close failure".into(),
                });
            }
            Ending::Refused => return Err(CoreError::Engine("fake refusal".into())),
            Ending::NoDone => {}
            Ending::Hangs => std::thread::sleep(Duration::from_secs(8)),
        }
        Ok(())
    }
}

struct ScriptLive {
    mic: Script,
    loopback: Script,
}

impl LiveEngine for ScriptLive {
    fn open(
        &self,
        job: JobId,
        ch: Channel,
        _: LiveOpts,
    ) -> crate::error::Result<Box<dyn LiveSession>> {
        let (tx, rx) = channel();
        Ok(Box::new(ScriptSession {
            script: if ch == Channel::Mic {
                self.mic
            } else {
                self.loopback
            },
            job,
            channel: ch,
            tx,
            rx,
            samples: 0,
            utt: 0,
        }))
    }
}

/// Records what the user is told.
#[derive(Default)]
struct Told {
    words: Mutex<Vec<WordsUpdate>>,
    degraded: Mutex<Vec<DegradedUpdate>>,
    warnings: Mutex<Vec<LiveWarning>>,
}
impl LiveSink for Told {
    fn words(&self, u: &WordsUpdate) {
        self.words.lock().unwrap().push(u.clone());
    }
    fn degraded(&self, u: &DegradedUpdate) {
        self.degraded.lock().unwrap().push(u.clone());
    }
    fn warning(&self, w: &LiveWarning) {
        self.warnings.lock().unwrap().push(w.clone());
    }
}
impl Told {
    fn of(&self, ch: Channel) -> Vec<DegradedUpdate> {
        let d = self.degraded.lock().unwrap();
        d.iter().filter(|d| d.channel == ch).cloned().collect()
    }
}

struct Rec {
    _dir: tempfile::TempDir,
    ctx: LiveContext,
    store: Arc<SqliteStore>,
    file: Arc<FakeFile>,
    told: Arc<Told>,
    rec: Recorder,
}

/// Starts a recording with the fake tones (one second on, one off).
fn start(mic: Script, loopback: Script, mode: &str) -> Rec {
    start_with(mic, loopback, mode, short(), |_| {})
}

fn start_with(
    mic: Script,
    loopback: Script,
    mode: &str,
    limits: FeedLimits,
    change: impl FnOnce(&mut LiveContext),
) -> Rec {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, store, file) = context(dir.path(), None);
    store.set_setting(settings::POST_PASS_MODE, mode).unwrap();
    ctx.live_engine = Arc::new(ScriptLive { mic, loopback });
    change(&mut ctx);
    let told = Arc::new(Told::default());
    let opts = StartOptions::default();
    let rec = Recorder::start_with(ctx.clone(), opts, told.clone(), limits).unwrap();
    Rec {
        _dir: dir,
        ctx,
        store,
        file,
        told,
        rec,
    }
}

/// Sources that play `signal(channel)` at `speed` times real time.
fn play(
    ctx: &mut LiveContext,
    speed: f64,
    signal: impl Fn(Channel) -> Signal + Send + Sync + 'static,
) {
    let epoch = qpc_now_100ns();
    ctx.sources = Arc::new(move |cfg: CaptureConfig, ring| {
        Ok(
            Box::new(SignalSource::start(epoch, speed, signal(cfg.channel), ring))
                as Box<dyn PacketSource>,
        )
    });
}

/// Continuous speech-like sound, different on each channel.
fn talking(ch: Channel) -> Signal {
    let seed = if ch == Channel::Mic { 7 } else { 8 };
    let (x, _) = monologue(seed, 60 * 16_000, db(-28.0));
    let pcm: Vec<i16> = x.iter().map(|v| (v * 32_768.0) as i16).collect();
    Arc::new(move |n| pcm[n.rem_euclid(pcm.len() as i64) as usize])
}

/// A fresh transcription of both channels became the transcript.
fn assert_transcribed_again(r: &FakeFile, store: &SqliteStore, m: MeetingId, out: &StopOutcome) {
    assert!(out.issues.any(), "clean: {:?}", out.issues);
    assert!(out.post_pass.transcribe, "promoted: {:?}", out.issues);
    let report = out
        .post_pass
        .wait(Duration::from_secs(30))
        .unwrap()
        .unwrap();
    assert!(!report.promoted_live);
    assert_eq!(r.jobs.lock().unwrap().len(), 2);
    let d = store.get_meeting(m).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Done);
    assert_eq!(d.current_run.unwrap().kind, RunKind::PostPass);
    let words = store.get_words(m, i64::MIN, i64::MAX).unwrap();
    assert!(
        words.iter().any(|w| w.text.starts_with('p')),
        "no mic words"
    );
    assert!(
        words.iter().any(|w| w.text.starts_with('q')),
        "no loopback words"
    );
}

#[test]
fn sound_that_only_gets_done_is_transcribed_again_in_both_modes() {
    for mode in ["always", "on_issues"] {
        let r = start(DEAD, DEAD, mode);
        let m = r.rec.meeting_id();
        std::thread::sleep(Duration::from_millis(5_300));
        // The recording goes on; the user is told per channel.
        for ch in [Channel::Mic, Channel::Loopback] {
            let told = r.told.of(ch);
            assert!(told.last().is_some_and(|d| d.degraded), "{ch}: {told:?}");
        }
        assert_eq!(r.rec.status().issues.stalled, 2);
        let out = r.rec.stop().unwrap();
        assert!(out.mic_samples >= 5 * 16_000, "{}", out.mic_samples);
        assert_transcribed_again(&r.file, &r.store, m, &out);
        drop(r.ctx);
    }
}

/// What two sessions on one batching Vulkan server returned (runtime 0.2.0,
/// measured 24 Dec 2026): a couple of words every 10 to 20 s of continuous
/// speech, then a clean `Done`. The stray words must not pass for a
/// transcript.
#[test]
fn a_few_stray_words_are_not_a_transcript() {
    const STRAY: Script = Script {
        says: |s| s % 15 < 2,
        ..HEALTHY
    };
    for (script, clean) in [(HEALTHY, true), (STRAY, false)] {
        let limits = FeedLimits::default();
        let r = start_with(script, script, "on_issues", limits, |ctx| {
            play(ctx, 6.0, talking)
        });
        let m = r.rec.meeting_id();
        std::thread::sleep(Duration::from_millis(7_000));
        let out = r.rec.stop().unwrap();
        assert!(out.mic_samples >= 35 * 16_000, "{}", out.mic_samples);
        if clean {
            assert!(!out.issues.any(), "{:?}", out.issues);
            assert!(!out.post_pass.transcribe);
        } else {
            assert_eq!((out.issues.stalled, out.issues.unfinished), (2, 0));
            assert_transcribed_again(&r.file, &r.store, m, &out);
        }
        drop(r.ctx);
    }
}

#[test]
fn one_stalled_channel_is_noticed_while_the_other_works() {
    let r = start(DEAD, HEALTHY, "on_issues");
    let m = r.rec.meeting_id();
    std::thread::sleep(Duration::from_millis(5_300));
    let told = r.told.of(Channel::Mic);
    let [told] = &told[..] else {
        panic!("{told:?}")
    };
    assert!(told.degraded);
    let reason = "sound, but little or no live text since 0:0";
    assert!(told.reason.starts_with(reason), "{told:?}");
    assert!(r.told.of(Channel::Loopback).is_empty());
    // The healthy channel was left alone.
    assert!(r.rec.status().revisions["loopback"] >= 4);
    let out = r.rec.stop().unwrap();
    assert_eq!((out.issues.stalled, out.issues.unfinished), (1, 0));
    assert_transcribed_again(&r.file, &r.store, m, &out);
    drop(r.ctx);
}

#[test]
fn a_session_that_does_not_end_cleanly_is_an_issue_and_stop_stays_bounded() {
    let engine = |m: &str| CoreError::Engine(m.into()).to_string();
    for (ending, why) in [
        (
            Ending::Error,
            Unfinished::Error("fake close failure".into()),
        ),
        (Ending::Refused, Unfinished::Close(engine("fake refusal"))),
        (Ending::NoDone, Unfinished::NoDone),
        (Ending::Hangs, Unfinished::NoDone),
    ] {
        let r = start(Script { ending, ..HEALTHY }, HEALTHY, "on_issues");
        let m = r.rec.meeting_id();
        std::thread::sleep(Duration::from_millis(2_300));
        let t = Instant::now();
        let out = r.rec.stop().unwrap();
        let took = t.elapsed();
        assert!(
            took < Duration::from_secs(4),
            "{ending:?}: stop took {took:?}"
        );
        // Both channels were drained and reported, and only the mic's failed.
        assert_eq!(out.feed_reports["mic"].unfinished, Some(why));
        assert_eq!(out.feed_reports["loopback"].unfinished, None, "{ending:?}");
        assert_eq!((out.issues.stalled, out.issues.unfinished), (0, 1));
        assert_transcribed_again(&r.file, &r.store, m, &out);
        drop(r.ctx);
    }
}

#[test]
fn words_that_were_never_marked_final_are_an_issue() {
    let r = start(
        Script {
            marks: false,
            ..HEALTHY
        },
        HEALTHY,
        "on_issues",
    );
    let m = r.rec.meeting_id();
    std::thread::sleep(Duration::from_millis(2_300));
    let out = r.rec.stop().unwrap();
    assert_eq!(
        out.feed_reports["mic"].unfinished,
        Some(Unfinished::OpenUtterance)
    );
    assert_eq!((out.issues.stalled, out.issues.unfinished), (0, 1));
    assert_transcribed_again(&r.file, &r.store, m, &out);
    drop(r.ctx);
}

#[test]
fn a_silent_mic_is_not_a_stall() {
    // The mic delivers digital silence and its session no words at all.
    let r = start_with(DEAD, HEALTHY, "on_issues", short(), |ctx| {
        ctx.sources = Arc::new(|cfg: CaptureConfig, ring| {
            let amp = if cfg.channel == Channel::Mic {
                0.0
            } else {
                8_000.0
            };
            Ok(Box::new(FakeSource::start(500.0, amp, ring)) as Box<dyn PacketSource>)
        });
    });
    std::thread::sleep(Duration::from_millis(5_300));
    assert!(r.told.degraded.lock().unwrap().is_empty());
    assert!(r.told.warnings.lock().unwrap().is_empty());
    let out = r.rec.stop().unwrap();
    assert!(!out.issues.any(), "{:?}", out.issues);
    assert!(!out.post_pass.transcribe);
    let report = out
        .post_pass
        .wait(Duration::from_secs(30))
        .unwrap()
        .unwrap();
    assert!(report.promoted_live);
    drop(r.ctx);
}

#[test]
fn a_last_phrase_without_words_is_an_issue() {
    // The words stop after second 3, whose word reaches to 4.9 s; the tone of
    // second 6 gets none. Too short for the other limits.
    let limits = FeedLimits {
        stall: StallLimits {
            missing: Duration::from_secs(4),
            ..short().stall
        },
        ..short()
    };
    let script = Script {
        says: |s| s < 4,
        ..HEALTHY
    };
    let r = start_with(HEALTHY, script, "on_issues", limits, |_| {});
    let m = r.rec.meeting_id();
    std::thread::sleep(Duration::from_millis(6_900));
    assert!(!r.rec.status().issues.any());
    let out = r.rec.stop().unwrap();
    assert_eq!((out.issues.stalled, out.issues.unfinished), (1, 0));
    assert_transcribed_again(&r.file, &r.store, m, &out);
    drop(r.ctx);
}

#[test]
fn mic_words_the_echo_gate_hides_are_not_a_stall() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = echo_context(dir.path());
    store
        .set_setting(settings::POST_PASS_MODE, "on_issues")
        .unwrap();
    let told = Arc::new(Told::default());
    let rec = Recorder::start(ctx.clone(), StartOptions::default(), told.clone()).unwrap();
    // 40 s at four times real time: the echo couples after 20 s.
    std::thread::sleep(Duration::from_millis(10_000));
    let out = rec.stop().unwrap();
    assert!(out.echo_dropped >= 20, "{} hidden", out.echo_dropped);
    assert!(told.degraded.lock().unwrap().is_empty());
    assert!(!out.issues.any(), "{:?}", out.issues);
    assert!(!out.post_pass.transcribe);
    drop(ctx);
}

#[test]
fn returning_words_clear_the_notice_and_the_issue_stays() {
    let script = Script {
        says: |s| s >= 5,
        ..HEALTHY
    };
    let r = start(script, HEALTHY, "on_issues");
    let m = r.rec.meeting_id();
    std::thread::sleep(Duration::from_millis(5_300));
    let told = r.told.of(Channel::Mic);
    assert!(told.last().is_some_and(|d| d.degraded), "{told:?}");
    std::thread::sleep(Duration::from_millis(4_500));
    let told = r.told.of(Channel::Mic);
    let shown: Vec<bool> = told.iter().map(|d| d.degraded).collect();
    assert_eq!(shown, [true, false], "{told:?}");
    let out = r.rec.stop().unwrap();
    assert_eq!(out.issues.stalled, 1);
    assert_transcribed_again(&r.file, &r.store, m, &out);
    drop(r.ctx);
}

#[test]
fn a_stall_whose_post_pass_fails_keeps_the_audio_for_a_retry() {
    let r = start(DEAD, HEALTHY, "on_issues");
    let m = r.rec.meeting_id();
    let folder = r.rec.folder().to_path_buf();
    std::thread::sleep(Duration::from_millis(4_300));
    r.file.fail_next.store(true, Ordering::SeqCst);
    let out = r.rec.stop().unwrap();
    assert!(out.post_pass.transcribe, "promoted: {:?}", out.issues);
    let err = out.post_pass.wait(Duration::from_secs(30)).unwrap();
    assert!(err.unwrap_err().contains("fake crash"));
    let d = r.store.get_meeting(m).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Failed);
    for name in ["mic.wav", "loopback.wav"] {
        let wav = hound::WavReader::open(folder.join(name)).unwrap();
        assert_eq!(u64::from(wav.duration()), out.mic_samples, "{name}");
    }
    let again = rerun_post_pass(&r.ctx, m).unwrap();
    assert!(again.transcribe);
    let report = again.wait(Duration::from_secs(30)).unwrap().unwrap();
    let d = r.store.get_meeting(m).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Done);
    assert_eq!(d.current_run.unwrap().id, report.current_run);
    let words = r.store.get_words(m, i64::MIN, i64::MAX).unwrap();
    assert!(
        words.iter().any(|w| w.text.starts_with('p')),
        "no mic words"
    );
    drop(r.ctx);
}

#[test]
fn a_stall_and_a_stopped_engine_do_not_hide_each_other() {
    let mut f = FeedState::default();
    assert_eq!(f.reason(), None);
    f.no_text_since = Some(3_723_400);
    let stall = "sound, but little or no live text since 1:02:03";
    assert_eq!(f.reason().as_deref(), Some(stall));
    // The engine stops as well: that is what the user needs to know, and the
    // feed catching up does not take it back.
    f.behind = true;
    f.down = Some("gone".into());
    let down = "live transcription stopped: gone";
    assert_eq!(f.reason().as_deref(), Some(down));
    f.behind = false;
    assert_eq!(f.reason().as_deref(), Some(down));
    f.no_text_since = None;
    assert_eq!(f.reason().as_deref(), Some(down));
    // The engine is back, the stall still on.
    f.no_text_since = Some(62_000);
    f.down = None;
    assert!(f.reason().is_some_and(|r| r.ends_with("since 1:02")));
}

#[test]
fn stop_does_not_wait_for_an_engine_that_does_not_answer() {
    /// The server accepts and says nothing.
    struct Mute;
    impl LiveEngine for Mute {
        fn open(
            &self,
            _: JobId,
            _: Channel,
            _: LiveOpts,
        ) -> crate::error::Result<Box<dyn LiveSession>> {
            std::thread::sleep(Duration::from_secs(8));
            Err(CoreError::Engine("fake timeout".into()))
        }
    }
    let r = start_with(HEALTHY, HEALTHY, "on_issues", short(), |ctx| {
        ctx.live_engine = Arc::new(Mute);
    });
    let m = r.rec.meeting_id();
    std::thread::sleep(Duration::from_millis(2_300));
    let t = Instant::now();
    let out = r.rec.stop().unwrap();
    let took = t.elapsed();
    assert!(took < Duration::from_secs(3), "stop took {took:?}");
    // No session ever said it was down, and there are no words.
    assert_eq!((out.issues.engine_down, out.issues.unfinished), (0, 2));
    assert_transcribed_again(&r.file, &r.store, m, &out);
    drop(r.ctx);
}

#[test]
fn words_the_store_refuses_are_an_issue_told_once_per_outage() {
    let r = start(HEALTHY, HEALTHY, "on_issues");
    let m = r.rec.meeting_id();
    let db = rusqlite::Connection::open(r._dir.path().join("diarist.db")).unwrap();
    let refuse = || {
        db.execute_batch(
            "CREATE TRIGGER t BEFORE INSERT ON live_utterances WHEN NEW.channel = 'loopback'
             BEGIN SELECT RAISE(ABORT, 'fake disk full'); END;",
        )
        .unwrap()
    };
    let told = || r.told.warnings.lock().unwrap().clone();
    refuse();
    std::thread::sleep(Duration::from_millis(3_300));
    let first = told();
    let [LiveWarning::Capture { channel, message }] = &first[..] else {
        panic!("{first:?}")
    };
    assert_eq!(*channel, Channel::Loopback);
    assert!(message.contains("fake disk full"), "{message}");
    // Two seconds of words that are stored, then the next outage.
    db.execute_batch("DROP TRIGGER t").unwrap();
    std::thread::sleep(Duration::from_millis(2_000));
    refuse();
    std::thread::sleep(Duration::from_millis(2_000));
    assert_eq!(told().len(), 2, "{:?}", told());
    let out = r.rec.stop().unwrap();
    let i = &out.issues;
    assert_eq!((i.stalled, i.unfinished, i.unsaved), (0, 0, 2));
    // Nothing was wrong with the server.
    assert!(!i.server_in_doubt());
    assert_transcribed_again(&r.file, &r.store, m, &out);
    drop(r.ctx);
}

#[test]
fn a_session_that_went_wrong_puts_the_server_in_doubt() {
    let with = |f: fn(&mut LiveIssues)| {
        let mut i = LiveIssues::default();
        f(&mut i);
        assert_eq!(i.any(), i != LiveIssues::default(), "{i:?}");
        i.server_in_doubt()
    };
    assert!(!with(|_| {}));
    assert!(with(|i| i.stalled = 1));
    assert!(with(|i| i.unfinished = 1));
    assert!(with(|i| i.engine_down = 1));
    // The machine, the devices, the disk.
    assert!(!with(|i| i.degraded = 1));
    assert!(!with(|i| i.gaps = 1));
    assert!(!with(|i| i.jumps = 1));
    assert!(!with(|i| i.unsaved = 1));
}
