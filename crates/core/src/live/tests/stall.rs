//! Live sessions that take the audio and do not give its words back
//! ([`crate::audio::stall`]), or do not end cleanly: the recording goes on,
//! the user is told, and Stop transcribes again in both post-pass modes.

use super::*;
use crate::audio::echo::synth::{db, monologue};
use crate::audio::feed::Unfinished;
use crate::audio::stall::tests::replay;
use crate::audio::stall::{Stall, StallLimits};

mod real_server;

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
            let last = told.last().map(|d| (d.degraded, d.cause));
            assert_eq!(last, Some((true, DegradedCause::NoText)), "{ch}: {told:?}");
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
    // No claim about a time or a cause.
    assert_eq!(told.cause, DegradedCause::NoTextAlone);
    assert_eq!(told.reason, "some sound has no live text");
    assert!(r.told.of(Channel::Loopback).is_empty());
    // The healthy channel was left alone.
    assert!(r.rec.status().revisions["loopback"] >= 4);
    let out = r.rec.stop().unwrap();
    assert_eq!((out.issues.stalled, out.issues.unfinished), (1, 0));
    assert!(out.server_in_doubt());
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
        assert!(out.server_in_doubt(), "{ending:?}");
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
    assert!(!out.server_in_doubt());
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
    let shown: Vec<_> = told.iter().map(|d| (d.degraded, d.cause)).collect();
    let alone = DegradedCause::NoTextAlone;
    assert_eq!(shown, [(true, alone), (false, alone)], "{told:?}");
    assert_eq!(told[1].reason, "");
    // The text need not be back: the talker may only have stopped.
    assert!(alone.over().contains("or the sound has stopped"));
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

/// Hears on both channels what [`HEALTHY`] says, but fails at first.
#[derive(Default)]
struct SecondTime(AtomicBool);

impl Engine for SecondTime {
    fn transcribe_file(&self, job: FileJob) -> crate::error::Result<Receiver<EngineEvent>> {
        if !self.0.swap(true, Ordering::SeqCst) {
            return Err(CoreError::Engine("fake crash".into()));
        }
        let secs = hound::WavReader::open(&job.wav_path).unwrap().duration() / 16_000;
        let word = |s: u64| EngineWord {
            t0_us: s * 1_000_000,
            t1_us: s * 1_000_000 + 900_000,
            text: format!("word{s}"),
            conf: None,
            spk: job.diarize.then(|| "spk_0".to_owned()),
        };
        let (tx, rx) = channel();
        let _ = tx.send(EngineEvent::Utterance {
            job_id: job.job_id.clone(),
            channel: Channel::Source,
            utt: 0,
            rev: 0,
            words: (0..u64::from(secs)).map(word).collect(),
        });
        let _ = tx.send(EngineEvent::Done {
            job_id: job.job_id,
            stats: JobStats::default(),
        });
        Ok(rx)
    }
    fn cancel(&self, _: JobId) {}
    fn info(&self) -> EngineInfo {
        EngineInfo::default()
    }
}

#[test]
fn what_the_user_did_is_still_there_when_the_missing_text_comes() {
    let r = start_with(DEAD, HEALTHY, "on_issues", short(), |ctx| {
        ctx.store.set_setting(settings::ECHO_MODE, "off").unwrap();
        ctx.file_engine = Arc::new(SecondTime::default());
    });
    let m = r.rec.meeting_id();
    let live = r.store.get_meeting(m).unwrap().current_run.unwrap().id;
    std::thread::sleep(Duration::from_millis(4_300));
    let speakers = r.store.run_speakers(live).unwrap();
    // On one of their lines, as the live view does it.
    let them = speakers.iter().find(|s| s.channel == Channel::Loopback);
    r.store
        .rename_speaker_at(them.unwrap().id, "Anna", 1_000, 1_900)
        .unwrap();
    let out = r.rec.stop().unwrap();
    assert!(out.post_pass.transcribe, "promoted: {:?}", out.issues);
    let first = out.post_pass.wait(Duration::from_secs(30)).unwrap();
    assert!(first.unwrap_err().contains("fake crash"));

    // The live transcript is all there is. A word of it is put right.
    let page = r.store.transcript_page(m, 0, u32::MAX).unwrap();
    let line = page.lines.iter().find(|l| l.text.contains("word2"));
    let line = line.unwrap();
    let at = crate::views::ShownAt {
        meeting_id: m,
        run_id: page.run_id.unwrap(),
        rev: page.rev,
        undo_since: page.rev,
    };
    let change = crate::views::Correction::EditText {
        line: line.id,
        text: line.text.replace("word2", "Straße"),
    };
    let done = r.store.correct(&at, &change).unwrap();
    assert!(matches!(done, crate::views::Corrected::Applied(_)));

    let again = rerun_post_pass(&r.ctx, m).unwrap();
    again.wait(Duration::from_secs(30)).unwrap().unwrap();
    let lines = r.store.get_segments(m, 0, u32::MAX).unwrap();
    let said = |channel: Channel, text: &str| {
        let mut on = lines.iter().filter(|l| l.channel == channel);
        on.any(|l| l.text.contains(text))
    };
    assert!(said(Channel::Mic, "word2"), "the missing text: {lines:?}");
    assert!(said(Channel::Loopback, "Straße") && !said(Channel::Loopback, "word2"));
    let d = r.store.get_meeting(m).unwrap();
    assert_ne!(d.current_run.unwrap().id, live);
    let mut names = d.speakers.iter().filter_map(|s| s.display_name.as_deref());
    assert_eq!(names.next(), Some("Anna"));
    drop(r.ctx);
}

/// What `feeds` tells the sink: channel and cause, none when it ended.
fn tell(
    feeds: &mut Feeds,
    ch: Channel,
    change: impl FnOnce(&mut FeedState),
) -> Vec<(Channel, Option<DegradedCause>)> {
    let told = feeds.change(ch, change);
    told.iter()
        .map(|u| (u.channel, u.degraded.then_some(u.cause)))
        .collect()
}

#[test]
fn a_stall_and_a_stopped_engine_do_not_hide_each_other() {
    use DegradedCause::{Down, NoTextAlone};
    let mic = Channel::Mic;
    let f = &mut Feeds::default();
    let stalled = |f: &mut FeedState| f.stall = Stall::Noticed;
    assert_eq!(tell(f, mic, stalled), [(mic, Some(NoTextAlone))]);
    // The engine stops as well: that is what the user needs to know, and the
    // feed catching up does not take it back.
    let stopped = |f: &mut FeedState| {
        f.behind = true;
        f.down = Some("gone".into());
    };
    assert_eq!(tell(f, mic, stopped), [(mic, Some(Down))]);
    assert!(tell(f, mic, |f| f.behind = false).is_empty());
    assert!(tell(f, mic, |f| f.stall = Stall::Fine).is_empty());
    // The engine is back, the stall still on.
    assert!(tell(f, mic, stalled).is_empty());
    assert_eq!(tell(f, mic, |f| f.down = None), [(mic, Some(NoTextAlone))]);
    assert_eq!(tell(f, mic, |f| f.stall = Stall::Fine), [(mic, None)]);
}

#[test]
fn text_missing_on_the_other_channel_makes_a_note_a_warning() {
    use DegradedCause::{NoText, NoTextAlone};
    let (mic, system) = (Channel::Mic, Channel::Loopback);
    let f = &mut Feeds::default();
    let to = |stall: Stall| move |f: &mut FeedState| f.stall = stall;
    // What counts as an issue is not shown by itself, also not twice.
    assert!(tell(f, mic, to(Stall::Missing)).is_empty());
    assert!(tell(f, system, to(Stall::Missing)).is_empty());
    let warned = [(mic, Some(NoText)), (system, Some(NoText))];
    assert_eq!(tell(f, system, to(Stall::Noticed)), warned);
    assert!(tell(f, mic, to(Stall::Noticed)).is_empty());
    // The mic has its text again: the system audio's is a note.
    let note = [(mic, None), (system, Some(NoTextAlone))];
    assert_eq!(tell(f, mic, to(Stall::Fine)), note);
    assert_eq!(tell(f, mic, to(Stall::Missing)), warned);
    // The one with the notice of its own has its text again: the other, which
    // has not, stays on screen until it has.
    let note = [(mic, Some(NoTextAlone)), (system, None)];
    assert_eq!(tell(f, system, to(Stall::Fine)), note);
    assert_eq!(tell(f, mic, to(Stall::Fine)), [(mic, None)]);
}

/// Words said per 5 s in the minute two sessions on one batching Vulkan server
/// lost (runtime 0.2.0, EN model, 24 Dec 2026).
const SYSTEM_SAID: [usize; 12] = [13, 16, 14, 9, 5, 3, 20, 19, 11, 0, 16, 13];
const MIC_SAID: [usize; 12] = [0, 0, 10, 6, 9, 5, 0, 4, 8, 8, 0, 10];

/// What the user is told, and when, while both channels' monitors report
/// `mic` and `system`.
fn told_over(
    mic: Vec<(f64, Stall)>,
    system: Vec<(f64, Stall)>,
) -> Vec<(f64, Channel, Option<DegradedCause>)> {
    let mut seen: Vec<(f64, Channel, Stall)> = Vec::new();
    seen.extend(mic.into_iter().map(|(t, s)| (t, Channel::Mic, s)));
    seen.extend(system.into_iter().map(|(t, s)| (t, Channel::Loopback, s)));
    seen.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut feeds = Feeds::default();
    let mut told = Vec::new();
    for (t, ch, stall) in seen {
        let now = tell(&mut feeds, ch, |f| f.stall = stall);
        told.extend(now.into_iter().map(|(ch, cause)| (t, ch, cause)));
    }
    told
}

#[test]
fn the_recorded_failure_is_a_warning_on_both_channels() {
    // The words that came back, at the times they had in that run.
    let at = |times: &[f64]| -> Vec<(f64, f64)> { times.iter().map(|t| (*t, t + 0.3)).collect() };
    let system = replay(21, &SYSTEM_SAID, |_| at(&[30.0, 59.1, 59.4]));
    let mic = replay(22, &MIC_SAID, |_| at(&[23.6, 44.2, 44.5, 55.4]));
    // The mic says too little for a notice of its own.
    assert_eq!(mic.first().map(|m| m.1), Some(Stall::Missing), "{mic:?}");
    assert!(mic.iter().all(|m| m.1 != Stall::Noticed), "{mic:?}");
    let told = told_over(mic, system);
    let Some(&(first, ..)) = told.first() else {
        panic!("nothing told")
    };
    eprintln!("warned after {first:.1} s: {told:?}");
    assert!((25.0..50.0).contains(&first), "{told:?}");
    let warned = Some(DegradedCause::NoText);
    let now: Vec<_> = told.iter().filter(|t| t.0 == first).collect();
    assert_eq!(now.len(), 2, "{told:?}");
    // Never the note, on either channel.
    assert!(told.iter().all(|t| t.2 == warned), "{told:?}");
}

#[test]
fn typing_beside_a_channel_with_its_text_stays_a_note() {
    // Sound without words on the mic, and a far side that is transcribed.
    let mic = replay(21, &SYSTEM_SAID, |_| Vec::new());
    let system = replay(22, &MIC_SAID, |words| words);
    assert!(system.is_empty(), "{system:?}");
    let told = told_over(mic, system);
    assert!(!told.is_empty());
    let note = (Channel::Mic, Some(DegradedCause::NoTextAlone));
    assert!(told.iter().all(|t| (t.1, t.2) == note), "{told:?}");
}

#[test]
fn the_message_after_stop_gives_a_reason_only_where_it_decided() {
    let after = |on_issues: bool, f: fn(&mut LiveIssues)| {
        let mut i = LiveIssues::default();
        f(&mut i);
        stopped_message(on_issues, &i)
    };
    let finalizing = "Recording stopped. Finalizing the transcript…";
    let incomplete: [fn(&mut LiveIssues); 5] = [
        |i| i.stalled = 1,
        |i| i.degraded = 1,
        |i| i.engine_down = 1,
        |i| i.unfinished = 1,
        |i| i.unsaved = 1,
    ];
    for issue in incomplete {
        // Every recording is transcribed again: typing is no news.
        assert_eq!(after(false, issue), finalizing);
        assert!(after(true, issue).contains("live text may be incomplete"));
    }
    assert_eq!(after(false, |_| {}), finalizing);
    assert!(after(true, |_| {}).contains("the live transcript is kept"));
    // A gap is the recording's, not the live text's.
    assert_eq!(after(true, |i| i.gaps = 1), finalizing);
}

#[test]
fn stop_does_not_wait_for_an_engine_that_does_not_answer() {
    /// `open` fails after so long.
    struct Closed(Duration);
    impl LiveEngine for Closed {
        fn open(
            &self,
            _: JobId,
            _: Channel,
            _: LiveOpts,
        ) -> crate::error::Result<Box<dyn LiveSession>> {
            std::thread::sleep(self.0);
            Err(CoreError::Engine("fake timeout".into()))
        }
    }
    // The server accepts and says nothing; it refuses at once.
    for (after, down) in [(8, 0), (0, 2)] {
        let r = start_with(HEALTHY, HEALTHY, "on_issues", short(), |ctx| {
            ctx.live_engine = Arc::new(Closed(Duration::from_secs(after)));
        });
        let m = r.rec.meeting_id();
        std::thread::sleep(Duration::from_millis(2_300));
        let t = Instant::now();
        let out = r.rec.stop().unwrap();
        let took = t.elapsed();
        assert!(took < Duration::from_secs(3), "stop took {took:?}");
        // There are no words, whether or not a session said it was down.
        assert_eq!((out.issues.engine_down, out.issues.unfinished), (down, 2));
        // One that never said so may just have been starting.
        assert_eq!(out.server_in_doubt(), down > 0);
        assert_transcribed_again(&r.file, &r.store, m, &out);
        drop(r.ctx);
    }
}

/// Waits for `done`, for as long as a test may take.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let t = Instant::now();
    while !done() {
        assert!(t.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn words_the_store_refuses_are_an_issue_told_once_per_outage() {
    let r = start(HEALTHY, HEALTHY, "on_issues");
    let m = r.rec.meeting_id();
    let db = rusqlite::Connection::open(r._dir.path().join("diarist.db")).unwrap();
    let refuse = || {
        db.execute_batch(
            "CREATE TRIGGER t BEFORE INSERT ON live_utterances
             BEGIN SELECT RAISE(ABORT, 'fake disk full'); END;",
        )
        .unwrap()
    };
    let told = || r.told.warnings.lock().unwrap().clone();
    refuse();
    // Each channel is told of once, whether the store refused its words or
    // was left alone after it had refused the other's.
    std::thread::sleep(Duration::from_millis(3_300));
    let first = told();
    let mut channels = Vec::new();
    for w in &first {
        let LiveWarning::Capture { channel, message } = w else {
            panic!("{first:?}")
        };
        assert!(message.contains("fake disk full"), "{message}");
        channels.push(*channel);
    }
    assert_eq!(channels.len(), 2, "{channels:?}");
    assert_ne!(channels[0], channels[1]);
    assert!(r.rec.status().revisions.is_empty());
    // Words are stored again after the pause; the next outage is told again.
    db.execute_batch("DROP TRIGGER t").unwrap();
    wait_until("words of both channels are stored", || {
        r.rec.status().revisions.len() == 2
    });
    refuse();
    wait_until("the second outage is told", || told().len() == 4);
    let out = r.rec.stop().unwrap();
    let i = &out.issues;
    assert_eq!((i.stalled, i.unfinished, i.unsaved), (0, 0, 4));
    // Nothing was wrong with the server.
    assert!(!out.server_in_doubt());
    assert_transcribed_again(&r.file, &r.store, m, &out);
    drop(r.ctx);
}

/// `finish` with the context of the tests; the meeting's title is "Standup".
fn try_once(stops: &FailedStops, m: MeetingId, ctx: &LiveContext) -> Attempt {
    stops.finish(m, |title| {
        assert_eq!(title, "Standup");
        Ok(ctx.clone())
    })
}

/// What a try that queued the post-pass did.
fn queued(attempt: Attempt) -> RecoveredMeeting {
    match attempt {
        Attempt::Finished(Some(r)) => {
            assert_eq!(r.action, RecoveryAction::PostPassQueued);
            r
        }
        Attempt::Finished(None) => panic!("nothing to finish"),
        Attempt::Failed(e) => panic!("{e}"),
        Attempt::Busy => panic!("busy"),
        Attempt::Unknown => panic!("unknown"),
    }
}

/// The failed Stop's meeting got its final transcript, made once.
fn assert_finished(store: &SqliteStore, m: MeetingId, done: &RecoveredMeeting) {
    assert_eq!(done.meeting_id, m);
    let post_pass = done.post_pass.as_ref().unwrap();
    let report = post_pass.wait(Duration::from_secs(30)).unwrap().unwrap();
    assert!(!report.promoted_live);
    let d = store.get_meeting(m).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Done);
    assert_eq!(d.current_run.unwrap().id, report.current_run);
    let words = store.get_words(m, i64::MIN, i64::MAX).unwrap();
    for channel in ['p', 'q'] {
        assert!(words.iter().any(|w| w.text.starts_with(channel)));
    }
}

#[test]
fn a_locked_database_does_not_hold_stop() {
    let r = start(HEALTHY, HEALTHY, "on_issues");
    let (m, folder) = (r.rec.meeting_id(), r.rec.folder().to_path_buf());
    wait_until("words of both channels are stored", || {
        r.rec.status().revisions.len() == 2
    });
    let db = rusqlite::Connection::open(r._dir.path().join("diarist.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    // Ten words and more, each of which would wait 5 s for the database.
    std::thread::sleep(Duration::from_millis(5_300));
    // Let go in the end, so that a Stop that waits for them all ends as well.
    let (unlock, wait) = channel::<()>();
    let unlocked = std::thread::spawn(move || {
        let _ = wait.recv_timeout(Duration::from_secs(75));
        db.execute_batch("ROLLBACK").unwrap();
    });
    let t = Instant::now();
    let out = r.rec.stop();
    let took = t.elapsed();
    // The write under way, then the clock anchors of both channels and
    // Stop's own first write, 5 s each: they share one connection. One more
    // word may be tried in between.
    assert!(took < Duration::from_secs(30), "stop took {took:?}");
    // It fails, and the meeting can be finished from its audio, by the next
    // launch if nothing else does.
    let failed = out.err().unwrap();
    assert_eq!(failed.meeting_id(), m);
    let meetings = r.store.list_meetings().unwrap();
    let meeting = meetings.iter().find(|x| x.id == m).unwrap();
    assert!(needs_recovery(&*r.store, r._dir.path(), meeting));
    for ch in ["mic", "loopback"] {
        let wav = hound::WavReader::open(folder.join(format!("{ch}.wav"))).unwrap();
        assert!(wav.duration() >= 5 * 16_000, "{ch}: {}", wav.duration());
    }

    // The lock lasts: every try ends after one wait for the database, and in
    // the end nothing tries again by itself.
    let stops = FailedStops::default();
    stops.add(failed, "Standup");
    let view = || stops.views().pop().unwrap();
    assert!(view().retrying && stops.active());
    let waits = [Duration::from_millis(1); 2];
    let mut tries = 0;
    let t = Instant::now();
    let last = stops.retry(
        m,
        &waits,
        || false,
        || {
            tries += 1;
            try_once(&stops, m, &r.ctx)
        },
    );
    let took = t.elapsed();
    assert!(took < Duration::from_secs(15), "two tries took {took:?}");
    assert_eq!(tries, 2);
    let Attempt::Failed(why) = last else {
        panic!("finished with the database locked")
    };
    assert!(why.contains("locked"), "{why}");
    let v = view();
    assert_eq!(
        (v.meeting_id, v.error, v.title.as_str()),
        (m, why, "Standup")
    );
    assert!(!v.retrying && !v.finishing && !stops.active());
    let d = r.store.get_meeting(m).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Recording);
    assert!(r.ctx.queue.queued().is_empty() && r.file.jobs.lock().unwrap().is_empty());

    // The lock ends during a try: that one finishes the meeting. Once.
    let _ = unlock.send(());
    let done = queued(try_once(&stops, m, &r.ctx));
    unlocked.join().unwrap();
    assert!(stops.views().is_empty());
    assert!(matches!(try_once(&stops, m, &r.ctx), Attempt::Unknown));
    assert_finished(&r.store, m, &done);
    assert_eq!(r.file.jobs.lock().unwrap().len(), 2);
    drop(r.ctx);
}

/// A recording "Standup" whose Stop failed at the first write of `what`, as
/// it would with a locked database but at once; the store works again.
fn failed_stop(what: &str) -> (Rec2, StopFailed) {
    let r = start(HEALTHY, HEALTHY, "always");
    wait_until("words of both channels are stored", || {
        r.rec.status().revisions.len() == 2
    });
    let db = rusqlite::Connection::open(r._dir.path().join("diarist.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER t BEFORE {what} BEGIN SELECT RAISE(ABORT, 'fake lock'); END;"
    ))
    .unwrap();
    let failed = r.rec.stop().err().unwrap();
    assert!(failed.to_string().contains("fake lock"), "{failed}");
    db.execute_batch("DROP TRIGGER t").unwrap();
    let rest = Rec2 {
        ctx: r.ctx,
        store: r.store,
        file: r.file,
        _dir: r._dir,
    };
    (rest, failed)
}

/// [`Rec`] without its recorder.
struct Rec2 {
    ctx: LiveContext,
    store: Arc<SqliteStore>,
    file: Arc<FakeFile>,
    _dir: tempfile::TempDir,
}

#[test]
fn finishing_a_failed_stop_leaves_a_running_recording_alone() {
    let (r, failed) = failed_stop("UPDATE ON meetings");
    let m = failed.meeting_id();
    let stops = FailedStops::default();
    stops.add(failed, "Standup");
    // Another recording starts before the first one is finished.
    let told = Arc::new(Told::default());
    let opts = StartOptions::default();
    let rec = Recorder::start_with(r.ctx.clone(), opts, told, short()).unwrap();
    let (n, run) = (rec.meeting_id(), rec.run_id());
    wait_until("the new recording has words of both channels", || {
        rec.status().revisions.len() == 2
    });
    assert!(matches!(try_once(&stops, n, &r.ctx), Attempt::Unknown));

    let done = queued(try_once(&stops, m, &r.ctx));
    let job = done.post_pass.as_ref().unwrap().job_id.clone();
    // The new one goes on: nothing finished its meeting, its run or its audio.
    let d = r.store.get_meeting(n).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Recording);
    assert_eq!((d.meeting.ended_at, d.meeting.duration_ms), (None, None));
    assert_eq!(d.current_run.unwrap().id, run);
    let live = r.store.get_run(run).unwrap();
    assert_eq!((live.status, live.finished_at), (RunStatus::Running, None));
    assert!(r.store.list_audio_tracks(n).unwrap().is_empty());
    let before = rec.status().revisions;
    wait_until("its words go on", || {
        let now = rec.status().revisions;
        before.iter().all(|(ch, n)| now[ch] > *n)
    });
    // The post-pass of the first one waits for its end.
    assert!(r.ctx.queue.is_paused());
    assert_eq!(r.ctx.queue.queued(), [job]);
    assert!(r.file.jobs.lock().unwrap().is_empty());

    let out = rec.stop().unwrap();
    assert!(!out.issues.any(), "{:?}", out.issues);
    assert_finished(&r.store, m, &done);
    let report = out.post_pass.wait(Duration::from_secs(30)).unwrap();
    assert!(!report.unwrap().promoted_live);
    let d = r.store.get_meeting(n).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Done);
    assert_eq!(r.file.jobs.lock().unwrap().len(), 4);
}

#[test]
fn a_stop_that_failed_late_is_finished_from_there() {
    // The meeting is `processing` already, and nothing is queued for it.
    let (r, failed) = failed_stop("INSERT ON audio_tracks");
    let m = failed.meeting_id();
    let d = r.store.get_meeting(m).unwrap();
    assert_eq!(d.meeting.status, MeetingStatus::Processing);
    assert!(r.ctx.queue.queued().is_empty());
    let done = recover_stopped(&r.ctx, failed).unwrap().unwrap();
    assert_eq!(done.was, MeetingStatus::Processing);
    assert_finished(&r.store, m, &done);
    assert_eq!(r.file.jobs.lock().unwrap().len(), 2);
}

#[test]
fn a_wav_in_use_is_not_taken_for_gone() {
    use std::os::windows::fs::OpenOptionsExt;
    for (what, status) in [
        ("UPDATE ON meetings", MeetingStatus::Recording),
        ("INSERT ON audio_tracks", MeetingStatus::Processing),
    ] {
        let (r, failed) = failed_stop(what);
        let m = failed.meeting_id();
        let stops = FailedStops::default();
        stops.add(failed, "Standup");
        let uid = r.store.get_meeting(m).unwrap().meeting.uid;
        let wav = r.ctx.data_root.join("audio").join(uid).join("loopback.wav");
        // A backup program reads it and lets nobody write (FILE_SHARE_READ).
        let mut options = std::fs::OpenOptions::new();
        let held = options.read(true).share_mode(1).open(&wav).unwrap();
        let Attempt::Failed(why) = try_once(&stops, m, &r.ctx) else {
            panic!("finished without the audio")
        };
        assert!(why.contains("loopback.wav"), "{why}");
        assert_eq!(r.store.get_meeting(m).unwrap().meeting.status, status);
        drop(held);
        let done = queued(try_once(&stops, m, &r.ctx));
        assert_finished(&r.store, m, &done);
    }
}

#[test]
fn two_tries_at_once_finish_a_meeting_once() {
    let (r, failed) = failed_stop("UPDATE ON meetings");
    let m = failed.meeting_id();
    let stops = FailedStops::default();
    stops.add(failed, "Standup");
    // A try that cannot begin, and one that ends in a panic, change nothing.
    let no_engine = stops.finish(m, |_| Err("no engine".into()));
    assert!(matches!(no_engine, Attempt::Failed(e) if e == "no engine"));
    assert_eq!(stops.views()[0].error, "no engine");
    assert!(matches!(
        stops.finish(m, |_| panic!("on purpose")),
        Attempt::Failed(_)
    ));
    assert!(!stops.finishing(m) && stops.contains(m));

    let (begun, first) = channel();
    let (go_on, wait) = channel::<()>();
    let done = std::thread::scope(|s| {
        let (stops, ctx) = (&stops, r.ctx.clone());
        let one = s.spawn(move || {
            stops.finish(m, |_| {
                begun.send(()).unwrap();
                wait.recv().unwrap();
                Ok(ctx)
            })
        });
        first.recv().unwrap();
        assert!(stops.finishing(m) && stops.views()[0].finishing);
        assert!(matches!(try_once(stops, m, &r.ctx), Attempt::Busy));
        go_on.send(()).unwrap();
        queued(one.join().unwrap())
    });
    assert!(matches!(try_once(&stops, m, &r.ctx), Attempt::Unknown));
    assert_finished(&r.store, m, &done);
    assert_eq!(r.file.jobs.lock().unwrap().len(), 2);
}

#[test]
fn retries_wait_for_a_recording_and_end_with_the_meeting() {
    let m = MeetingId(7);
    let failed = || StopFailed::new(m, CoreError::Engine("fake".into()));
    let waits = [Duration::from_millis(1); 3];
    let stops = FailedStops::default();
    // Nothing is tried while another recording runs.
    let polls = std::cell::Cell::new(0);
    let hold = || {
        polls.set(polls.get() + 1);
        polls.get() < 3
    };
    stops.add(failed(), "");
    let last = stops.retry(m, &waits, hold, || {
        assert!(polls.get() >= 3);
        stops.finish(m, |_| Err("locked".into()))
    });
    assert!(matches!(last, Attempt::Failed(e) if e == "locked"));
    assert!(stops.contains(m) && !stops.active());
    // The user was faster, or deleted the meeting: no more tries.
    let mut tries = 0;
    let last = stops.retry(
        m,
        &waits,
        || false,
        || {
            tries += 1;
            Attempt::Unknown
        },
    );
    assert!(matches!(last, Attempt::Unknown));
    assert_eq!(tries, 1);
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _, _) = context(dir.path(), None);
    assert!(recover_stopped(&ctx, failed()).unwrap().is_none());
}

#[test]
fn everything_but_a_device_change_is_an_issue() {
    let any = |f: fn(&mut LiveIssues)| {
        let mut i = LiveIssues::default();
        f(&mut i);
        i.any()
    };
    assert!(!any(|_| {}));
    assert!(!any(|i| i.device_changes = 1));
    assert!(any(|i| i.degraded = 1));
    assert!(any(|i| i.engine_down = 1));
    assert!(any(|i| i.restarts = 1));
    assert!(any(|i| i.gaps = 1));
    assert!(any(|i| i.jumps = 1));
    assert!(any(|i| i.stalled = 1));
    assert!(any(|i| i.unfinished = 1));
    assert!(any(|i| i.unsaved = 1));
}
