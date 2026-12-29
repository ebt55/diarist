//! The end of a recording when something goes wrong: every write of Stop, the
//! post-pass, "Process again" and recovery fails, once or until the next
//! start, or another program has the database. No word, no audio and nothing
//! the user did may be lost, no meeting may stay busy, and what the engine has
//! finished is not asked of it again. Each case on both stores.

use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;

use rusqlite::params;

use super::*;
use crate::audio::flac::{check_copies, decode_i16, encode_stereo, part_path};
use crate::audio::wav::WavSink;
use crate::punct::{Mark, PunctSource};
use crate::store::watched::Watched;
use crate::store::{MemoryStore, Operation, StoreError};
use crate::views::{Corrected, Correction, Refusal, ShownAt};

pub(super) type Shared = Arc<dyn RunStore>;

/// Long enough for both on the loopback to be found again.
const SECONDS: u64 = 24;
/// What the user typed over the word of the fourth second.
const TYPED: &str = "Straße";

pub(super) fn both(case: impl Fn(Shared)) {
    eprintln!("SQLite");
    case(Arc::new(SqliteStore::open_in_memory().unwrap()));
    eprintln!("memory");
    case(Arc::new(MemoryStore::new()));
}

/// `db` behind one that says before every write what it is about to do.
fn watched(
    db: &Shared,
    before: impl Fn(&'static str) -> StoreResult<()> + Send + Sync + 'static,
) -> Shared {
    Arc::new(Watched::new(forever(db), before))
}

/// A context keeps its store, so a test's has to stay.
pub(super) fn forever(db: &Shared) -> &'static dyn RunStore {
    &**Box::leak(Box::new(Arc::clone(db)))
}

/// Writes that fail: the one with the number `nth`, or all from it on.
struct Faults {
    nth: usize,
    for_good: bool,
    /// Until it is set nothing is counted.
    begun: AtomicBool,
    writes: Mutex<Vec<&'static str>>,
}

impl Faults {
    fn new(nth: usize, for_good: bool) -> Arc<Self> {
        Arc::new(Self {
            nth,
            for_good,
            begun: AtomicBool::new(true),
            writes: Mutex::default(),
        })
    }

    fn on(self: &Arc<Self>, db: &Shared) -> Shared {
        let faults = Arc::clone(self);
        watched(db, move |write| {
            if !faults.begun.load(Ordering::SeqCst) {
                return Ok(());
            }
            let mut writes = faults.writes.lock().unwrap();
            writes.push(write);
            let n = writes.len() - 1;
            if n == faults.nth || (faults.for_good && n > faults.nth) {
                return Err(StoreError::Backend("the disk is full".into()));
            }
            Ok(())
        })
    }

    fn writes(&self) -> Vec<&'static str> {
        self.writes.lock().unwrap().clone()
    }
}

/// Every write from the first `write` on fails, as after a crash there.
fn dies_at(db: &Shared, write: &'static str) -> Shared {
    let is_dead = AtomicBool::new(false);
    watched(db, move |name| {
        if name == write {
            is_dead.store(true, Ordering::SeqCst);
        }
        match is_dead.load(Ordering::SeqCst) {
            true => Err(StoreError::Backend("the disk is full".into())),
            false => Ok(()),
        }
    })
}

/// `write` panics once, as a fault in the program would.
fn panics_at(db: &Shared, write: &'static str) -> Shared {
    let is_over = AtomicBool::new(false);
    watched(db, move |name| {
        if name == write && !is_over.swap(true, Ordering::SeqCst) {
            panic!("on purpose");
        }
        Ok(())
    })
}

/// The post-pass engine: a word a second, of two speakers one after the other
/// when it diarizes.
#[derive(Default)]
struct Says {
    jobs: AtomicUsize,
    fails: AtomicBool,
    /// From this second on nobody is heard, if it is not 0.
    until: AtomicU32,
}

impl Says {
    fn words(diarize: bool, seconds: u64) -> Vec<EngineWord> {
        let word = |s: u64| EngineWord {
            t0_us: s * 1_000_000 + 50_000,
            t1_us: s * 1_000_000 + 900_000,
            text: format!("{}{s}", if diarize { 'q' } else { 'p' }),
            conf: None,
            spk: diarize.then(|| format!("spk_{}", s / 12)),
        };
        (0..seconds).map(word).collect()
    }

    fn jobs(&self) -> usize {
        self.jobs.load(Ordering::SeqCst)
    }
}

impl Engine for Says {
    fn transcribe_file(&self, job: FileJob) -> crate::error::Result<Receiver<EngineEvent>> {
        self.jobs.fetch_add(1, Ordering::SeqCst);
        if self.fails.swap(false, Ordering::SeqCst) {
            return Err(CoreError::Engine("no model for this language".into()));
        }
        let wav = hound::WavReader::open(&job.wav_path).unwrap();
        let seconds = match self.until.load(Ordering::SeqCst) {
            0 => wav.duration() / 16_000,
            until => until,
        };
        let words = Self::words(job.diarize, u64::from(seconds));
        let (tx, rx) = channel();
        let (job_id, stats) = (job.job_id.clone(), JobStats::default());
        let _ = tx.send(EngineEvent::Utterance {
            job_id: job.job_id,
            channel: Channel::Source,
            utt: 0,
            rev: 0,
            words,
        });
        let _ = tx.send(EngineEvent::Done { job_id, stats });
        Ok(rx)
    }
    fn cancel(&self, _: JobId) {}
    fn info(&self) -> EngineInfo {
        EngineInfo::default()
    }
}

/// A meeting as Stop leaves it for the post-pass: `processing`, its live run
/// shown, both WAVs. The user has named one of the two and typed over a word.
struct Meet {
    dir: tempfile::TempDir,
    db: Shared,
    says: Arc<Says>,
    events: Arc<Mutex<Vec<JobEvent>>>,
    /// Every context made, because what is queued goes with it.
    contexts: Mutex<Vec<LiveContext>>,
    m: MeetingId,
    live: RunId,
    folder: PathBuf,
}

fn meet(db: &Shared) -> Meet {
    let dir = tempfile::tempdir().unwrap();
    db.set_setting(settings::ECHO_MODE, "off").unwrap();
    let new = NewMeeting {
        title: "Standup".into(),
        source: Source::Live,
        source_path: None,
        language: "en".into(),
        diarize_mic: false,
        started_at: 1_791_000_000_000,
        status: MeetingStatus::Processing,
    };
    let meeting = db.create_meeting(new).unwrap();
    let m = meeting.id;
    let ms = 1_000 * SECONDS as i64;
    db.finish_meeting(m, meeting.started_at + ms, ms).unwrap();
    let info = serde_json::json!({"runtime": "fake live"});
    let live = db.create_run(m, RunKind::Live, info).unwrap().id;
    db.set_run_origin(live, Operation::Record, None).unwrap();
    for channel in [Channel::Mic, Channel::Loopback] {
        let words = Says::words(channel == Channel::Loopback, SECONDS);
        db.append_live_utterance(live, channel, 0, 0, &words)
            .unwrap();
    }
    db.materialise_live_run(live, &SegmentOptions::default())
        .unwrap();
    db.finish_run(live, RunStatus::Done).unwrap();
    db.set_current_run(m, live).unwrap();
    let folder = dir.path().join("audio").join(&meeting.uid);
    for (channel, step) in [("mic", 7), ("loopback", 11)] {
        let mut w = WavSink::create(&folder.join(format!("{channel}.wav"))).unwrap();
        let pcm = (0..SECONDS as i32 * 16_000).map(|n| (n * step % 997) as i16);
        w.write(&pcm.collect::<Vec<_>>()).unwrap();
        w.finalize().unwrap();
    }
    register_wavs(&**db, m, dir.path(), &folder, ms).unwrap();
    let meet = Meet {
        dir,
        db: Arc::clone(db),
        says: Arc::default(),
        events: Arc::default(),
        contexts: Mutex::default(),
        m,
        live,
        folder,
    };
    meet.name("spk_0", "Anna");
    // As the user can between a post-pass that failed and Retry.
    db.set_meeting_status(m, MeetingStatus::Failed).unwrap();
    assert!(matches!(meet.type_over("q3"), Corrected::Applied(_)));
    db.set_meeting_status(m, MeetingStatus::Processing).unwrap();
    meet
}

impl Meet {
    fn ctx(&self, store: Shared) -> LiveContext {
        let events = Arc::clone(&self.events);
        let ctx = LiveContext {
            store,
            queue: Arc::new(JobQueue::new()),
            data_root: self.dir.path().to_path_buf(),
            live_engine: Arc::new(FakeLive),
            file_engine: self.says.clone(),
            sources: Arc::new(|_, _| Err(CoreError::Engine("no capture here".into()))),
            vram_free_mb: Arc::new(|| None),
            min_free_vram_mb: 0,
            min_free_bytes: 0,
            live_engine_info: serde_json::json!({}),
            live_right_context: None,
            on_job_event: Some(Arc::new(move |e| events.lock().unwrap().push(e))),
            punct: PunctSource::None,
        };
        self.contexts.lock().unwrap().push(ctx.clone());
        ctx
    }

    /// The next start of the program, with a store that works again.
    fn next(&self) -> LiveContext {
        self.ctx(Arc::clone(&self.db))
    }

    /// The post-pass that Stop queues.
    fn job(&self, transcribe: bool) -> PostPassJob {
        PostPassJob {
            job_id: JobId::new(),
            meeting: self.m,
            live_run: self.live,
            data_root: self.dir.path().to_path_buf(),
            folder: self.folder.clone(),
            language: "en".into(),
            diarize_mic: false,
            transcribe,
            keep_live_runs: false,
            segment: SegmentOptions::default(),
            punct: match transcribe {
                true => PunctSource::None,
                false => fixture(&[("q1", Mark::Period)]),
            },
            from_flac: false,
        }
    }

    fn post_pass(
        &self,
        store: Shared,
        transcribe: bool,
    ) -> std::result::Result<PostPassReport, String> {
        let handle = submit_post_pass(&self.ctx(store), self.job(transcribe), true);
        handle.wait(Duration::from_secs(60)).unwrap()
    }

    /// The end of the last job.
    fn ended(&self) -> JobEvent {
        let events = self.events.lock().unwrap();
        events.iter().rfind(|e| e.is_terminal()).unwrap().clone()
    }

    fn note(&self) -> Option<String> {
        match self.ended() {
            JobEvent::Done { note, .. } => note,
            other => panic!("ends with {other:?}"),
        }
    }

    fn status(&self) -> MeetingStatus {
        self.db.get_meeting(self.m).unwrap().meeting.status
    }

    fn shown(&self) -> RunId {
        self.db.get_meeting(self.m).unwrap().current_run.unwrap().id
    }

    fn name(&self, label: &str, name: &str) {
        let rows = self.db.run_speakers(self.shown()).unwrap();
        let id = rows.iter().find(|s| s.engine_label == label).unwrap().id;
        self.db.rename_speaker(id, name, None).unwrap();
    }

    /// Types [`TYPED`] over a word.
    fn type_over(&self, word: &str) -> Corrected {
        let page = self.db.transcript_page(self.m, 0, u32::MAX).unwrap();
        let has = |text: &str| text.split(' ').any(|w| w == word);
        let line = page.lines.iter().find(|l| has(&l.text)).unwrap();
        let words = line.text.split(' ');
        let words: Vec<&str> = words.map(|w| if w == word { TYPED } else { w }).collect();
        let at = ShownAt {
            meeting_id: self.m,
            run_id: page.run_id.unwrap(),
            rev: page.rev,
            undo_since: page.rev,
        };
        let change = Correction::EditText {
            line: line.id,
            text: words.join(" "),
        };
        self.db.correct(&at, &change).unwrap()
    }

    /// Whether the words and the work are on screen, and the audio on the
    /// disk, in whichever form.
    fn nothing_is_lost(&self, about: &str) {
        let words = self.db.get_words(self.m, i64::MIN, i64::MAX).unwrap();
        let has = |text: &str| {
            words
                .iter()
                .any(|w| w.asr_text().eq_ignore_ascii_case(text))
        };
        for s in 0..SECONDS {
            let heard = if s == 3 {
                TYPED.into()
            } else {
                format!("q{s}")
            };
            assert!(has(&heard) && has(&format!("p{s}")), "{about}: second {s}");
        }
        assert_eq!(words.len(), 2 * SECONDS as usize, "{about}");
        let detail = self.db.get_meeting(self.m).unwrap();
        let named = |s: &crate::views::SpeakerView| s.display_name.as_deref() == Some("Anna");
        assert!(detail.speakers.iter().any(named), "{about}");
        let tracks = self.db.list_audio_tracks(self.m).unwrap();
        let wavs = ["mic.wav", "loopback.wav"].map(|f| self.folder.join(f).is_file());
        let flac = tracks.iter().any(|t| t.channel == TrackChannel::Playback)
            && self.folder.join("playback.flac").is_file();
        assert!(flac || wavs == [true; 2], "{about}: {tracks:?} {wavs:?}");
    }

    /// The two channels as they were recorded, in turn.
    fn recorded() -> Vec<i16> {
        let n = SECONDS as i32 * 16_000;
        let frame = |n: i32| [(n * 7 % 997) as i16, (n * 11 % 997) as i16];
        (0..n).flat_map(frame).collect()
    }

    /// All of the recording is on the disk, as the FLAC or as both WAVs.
    fn audio_is_whole(&self, about: &str) {
        let recorded = Self::recorded();
        let is_flac = decode_i16(&self.folder.join("playback.flac"))
            .is_ok_and(|(pcm, channels)| channels == 2 && pcm == recorded);
        let are_wavs = ["mic.wav", "loopback.wav"]
            .into_iter()
            .enumerate()
            .all(|(c, f)| {
                let wav = hound::WavReader::open(self.folder.join(f));
                wav.is_ok_and(|mut wav| {
                    let pcm = wav.samples::<i16>().map_while(|s| s.ok());
                    pcm.eq(recorded.iter().skip(c).step_by(2).copied())
                })
            });
        assert!(is_flac || are_wavs, "{about}: the audio is gone");
    }

    /// The names in the folder of its audio.
    fn files(&self) -> Vec<String> {
        let files = std::fs::read_dir(&self.folder).unwrap();
        let name = |f: std::io::Result<std::fs::DirEntry>| f.unwrap().file_name();
        let mut names: Vec<String> = files
            .map(|f| name(f).to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// All is done, and nothing is left for another start.
    fn is_final(&self, about: &str) {
        self.nothing_is_lost(about);
        assert_eq!(self.status(), MeetingStatus::Done, "{about}");
        assert_eq!(self.db.pending_run(self.m).unwrap(), None, "{about}");
        let runs = self.db.list_runs(self.m).unwrap();
        assert!(runs.iter().all(|r| r.status == RunStatus::Done), "{about}");
        let states = self.db.edit_runs(self.shown()).unwrap();
        assert!(
            states
                .iter()
                .all(|r| r.state == crate::types::EditState::Applied),
            "{about}: {states:?}"
        );
        let review = self.db.review(self.m).unwrap();
        assert!(
            review.items.is_empty() && review.names.is_empty(),
            "{about}"
        );
        let tracks = self.db.list_audio_tracks(self.m).unwrap();
        assert_eq!(tracks.len(), 1, "{about}: {tracks:?}");
        assert_eq!(tracks[0].channel, TrackChannel::Playback, "{about}");
        for f in ["mic.wav", "loopback.wav", RERUN_MARKER] {
            assert!(!self.folder.join(f).exists(), "{about}: {f} is left");
        }
        let left = recover(&self.next()).unwrap();
        assert!(left.is_empty(), "{about}: {:?}", left[0].action);
    }

    /// What a start of the program does, up to the end of what it queues.
    fn start(&self) -> Vec<RecoveredMeeting> {
        let done = recover(&self.next()).unwrap();
        for r in done.iter().filter_map(|r| r.post_pass.as_ref()) {
            let _ = r.wait(Duration::from_secs(60)).unwrap();
        }
        done
    }

    /// Goes on where a failed write left the meeting, as the user would: the
    /// program finishes it by itself while it runs or at its next start, and
    /// only one that says it failed needs Retry.
    fn go_on(&self, now: bool, about: &str) {
        self.nothing_is_lost(about);
        let stuck = left_unfinished(&*self.db, &self.ended());
        assert_eq!(
            stuck.is_some(),
            self.status() == MeetingStatus::Processing,
            "{about}: nobody would finish it"
        );
        match stuck.filter(|_| now) {
            Some(failed) => {
                let done = recover_stopped(&self.next(), failed);
                let done = done.unwrap_or_else(|e| panic!("{about}: {e}")).unwrap();
                if let Some(handle) = done.post_pass {
                    let _ = handle.wait(Duration::from_secs(60)).unwrap();
                }
            }
            None => drop(self.start()),
        }
        self.nothing_is_lost(about);
        if self.status() == MeetingStatus::Failed {
            let again = rerun_post_pass(&self.next(), self.m).unwrap();
            again.wait(Duration::from_secs(60)).unwrap().unwrap();
        }
    }
}

#[test]
fn no_failed_write_of_a_post_pass_costs_anything() {
    for (transcribe, for_good) in [(true, false), (true, true), (false, false), (false, true)] {
        both(|db| {
            for failed in 0.. {
                let m = meet(&db);
                let faults = Faults::new(failed, for_good);
                let _ = m.post_pass(faults.on(&db), transcribe);
                let writes = faults.writes();
                let about = format!("{transcribe} {for_good} {failed} {writes:?}");
                if writes.len() <= failed {
                    m.is_final(&about);
                    assert!(failed >= 8, "{about}");
                    break;
                }
                m.go_on(!for_good, &about);
                m.is_final(&about);
                // The engine is not asked for what it has finished, and
                // nothing is shown but the final transcript.
                let is_stored = writes[..failed].contains(&"insert_transcript");
                if is_stored || !transcribe {
                    let run = m.db.get_run(m.shown()).unwrap();
                    assert_eq!(run.kind, RunKind::PostPass, "{about}");
                }
                if is_stored {
                    let asked = if transcribe { 2 } else { 0 };
                    assert_eq!(m.says.jobs(), asked, "{about}");
                }
            }
        });
    }
}

#[test]
fn no_failed_write_of_a_run_again_costs_anything() {
    for for_good in [false, true] {
        both(|db| {
            db.set_setting(settings::KEEP_LIVE_RUNS, "true").unwrap();
            for failed in 0.. {
                let m = meet(&db);
                let first = PostPassJob {
                    keep_live_runs: true,
                    ..m.job(true)
                };
                submit_post_pass(&m.next(), first, true)
                    .wait(Duration::from_secs(60))
                    .unwrap()
                    .unwrap();
                let (first, flac) = (m.shown(), m.folder.join("playback.flac"));
                let bytes = std::fs::read(&flac).unwrap();
                let faults = Faults::new(failed, for_good);
                let ctx = m.ctx(faults.on(&db));
                if let Ok(handle) = rerun_post_pass(&ctx, m.m) {
                    let _ = handle.wait(Duration::from_secs(60)).unwrap();
                }
                let writes = faults.writes();
                let about = format!("{for_good} {failed} {writes:?}");
                let is_stored = writes[..failed.min(writes.len())].contains(&"insert_transcript");
                if writes.len() > failed {
                    m.go_on(!for_good, &about);
                } else {
                    assert!(is_stored && failed >= 5, "{about}");
                }
                m.is_final(&about);
                assert_eq!(std::fs::read(&flac).unwrap(), bytes, "{about}");
                assert_eq!(m.shown() != first, is_stored, "{about}");
                assert!(db.get_run(first).is_ok() && db.get_run(m.live).is_ok());
                if is_stored {
                    assert_eq!(m.says.jobs(), 4, "{about}");
                }
                if writes.len() <= failed {
                    break;
                }
            }
        });
    }
}

/// A meeting is not lost for the rest of the run, nor its transcript for good.
#[test]
fn a_panic_in_a_post_pass_is_a_failure_like_any_other() {
    for write in [
        "set_run_origin",
        "insert_transcript",
        "complete_run",
        "add_audio_track",
        "set_meeting_status",
    ] {
        for now in [true, false] {
            both(|db| {
                let m = meet(&db);
                let ctx = m.ctx(panics_at(&db, write));
                let handle = submit_post_pass(&ctx, m.job(true), true);
                let ended = handle.wait(Duration::from_secs(60)).expect("an answer");
                let why = ended.unwrap_err();
                assert!(why.contains("ended unexpectedly"), "{write}: {why}");
                assert!(matches!(m.ended(), JobEvent::Error { .. }), "{write}");
                m.go_on(now, write);
                m.is_final(write);
                // What was transcribed is kept.
                let was_stored = !["set_run_origin", "insert_transcript"].contains(&write);
                assert_eq!(m.says.jobs(), if was_stored { 2 } else { 4 }, "{write}");
            });
        }
    }
}

/// Else every start would transcribe it again, and end in the same way.
#[test]
fn a_panic_before_the_words_are_stored_costs_one_transcription() {
    for write in ["set_run_origin", "insert_transcript"] {
        both(|db| {
            let faulty = || {
                watched(&db, move |name| {
                    assert_ne!(name, write, "on purpose");
                    Ok(())
                })
            };
            let m = meet(&db);
            m.post_pass(faulty(), true).unwrap_err();
            assert_eq!(m.status(), MeetingStatus::Failed, "{write}");
            m.nothing_is_lost(write);
            let jobs = m.says.jobs();
            for _ in 0..2 {
                assert!(recover(&m.ctx(faulty())).unwrap().is_empty());
            }
            assert_eq!(m.says.jobs(), jobs, "{write}: transcribed again");
            m.go_on(true, write);
            m.is_final(write);
        });
    }
}

/// A meeting that is made again from its FLAC keeps the transcript it had, also
/// if that is the live one.
#[test]
fn a_panic_while_a_meeting_is_made_again_costs_nothing() {
    both(|db| {
        let m = meet(&db);
        let job = PostPassJob {
            punct: PunctSource::None,
            ..m.job(false)
        };
        let handle = submit_post_pass(&m.next(), job, true);
        handle.wait(Duration::from_secs(60)).unwrap().unwrap();
        m.is_final("as recorded");
        let ctx = m.ctx(panics_at(&db, "insert_transcript"));
        let handle = rerun_post_pass(&ctx, m.m).unwrap();
        handle.wait(Duration::from_secs(60)).unwrap().unwrap_err();
        let jobs = m.says.jobs();
        assert_eq!(m.status(), MeetingStatus::Processing);
        m.go_on(true, "again");
        m.is_final("again");
        assert_eq!((m.shown(), m.says.jobs()), (m.live, jobs));
    });
}

/// How far a post-pass got when the program died: every one of its writes from
/// this one on is missing.
const DIED_AT: [&str; 6] = [
    "create_run",
    "insert_transcript",
    "complete_run",
    "add_audio_track",
    "delete_run",
    "set_meeting_status",
];

#[test]
fn no_failed_write_of_a_recovery_costs_anything() {
    std::thread::scope(|s| {
        for died in DIED_AT {
            s.spawn(move || {
                both(|db| {
                    recovers_from(&db, died, false);
                    recovers_from(&db, died, true);
                })
            });
        }
    });
}

fn recovers_from(db: &Shared, died: &'static str, for_good: bool) {
    for failed in 0.. {
        let m = meet(db);
        let _ = m.post_pass(dies_at(db, died), true);
        // A crash writes nothing about itself.
        db.set_meeting_status(m.m, MeetingStatus::Processing)
            .unwrap();
        let jobs = m.says.jobs();
        let faults = Faults::new(failed, for_good);
        let done = recover(&m.ctx(faults.on(db))).unwrap();
        for h in done.iter().filter_map(|r| r.post_pass.as_ref()) {
            let _ = h.wait(Duration::from_secs(60)).unwrap();
        }
        let writes = faults.writes();
        let about = format!("{died} {for_good} {failed} {writes:?}");
        if writes.len() > failed {
            m.nothing_is_lost(&about);
            m.start();
            if m.status() == MeetingStatus::Failed {
                let again = rerun_post_pass(&m.next(), m.m).unwrap();
                again.wait(Duration::from_secs(60)).unwrap().unwrap();
            }
        }
        m.is_final(&about);
        let was_stored = !["create_run", "insert_transcript"].contains(&died);
        if was_stored {
            assert_eq!(m.says.jobs(), jobs, "{about}: asked again");
        }
        if writes.len() <= failed {
            break;
        }
    }
}

/// A recording with the fake sources, on a store of the test's choice.
fn record(dir: &Path, db: Shared, says: &Arc<Says>) -> (LiveContext, Recorder) {
    let (mut ctx, _, _) = context(dir, None);
    (ctx.store, ctx.file_engine) = (db, says.clone());
    let sink = Arc::new(Sink::default());
    let rec = Recorder::start(ctx.clone(), StartOptions::default(), sink).unwrap();
    std::thread::sleep(Duration::from_millis(2_300));
    (ctx, rec)
}

#[test]
fn no_failed_write_of_stop_costs_anything() {
    // Gives how many writes there were.
    let stops = |db: Shared, failed: usize, for_good: bool| {
        db.set_setting(settings::ECHO_MODE, "off").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let says: Arc<Says> = Arc::default();
        let faults = Faults::new(failed, for_good);
        faults.begun.store(false, Ordering::SeqCst);
        let (_ctx, rec) = record(dir.path(), faults.on(&db), &says);
        let (m, folder) = (rec.meeting_id(), rec.folder().to_path_buf());
        faults.begun.store(true, Ordering::SeqCst);
        if let Ok(out) = rec.stop() {
            let _ = out.post_pass.wait(Duration::from_secs(60)).unwrap();
        }
        let n = faults.writes().len();
        let about = format!("{failed} {for_good} of {n}");
        // The next start.
        let (mut next, _, _) = context(dir.path(), None);
        (next.store, next.file_engine) = (Arc::clone(&db), says.clone());
        for r in recover(&next).unwrap() {
            if let Some(handle) = r.post_pass {
                let _ = handle.wait(Duration::from_secs(60)).unwrap();
            }
        }
        if db.get_meeting(m).unwrap().meeting.status == MeetingStatus::Failed {
            let again = rerun_post_pass(&next, m).unwrap();
            again.wait(Duration::from_secs(60)).unwrap().unwrap();
        }
        let d = db.get_meeting(m).unwrap();
        assert_eq!(d.meeting.status, MeetingStatus::Done, "{about}");
        assert_eq!(d.current_run.unwrap().kind, RunKind::PostPass, "{about}");
        let words = db.get_words(m, i64::MIN, i64::MAX).unwrap();
        let words: BTreeSet<String> = words.into_iter().map(|w| w.text).collect();
        assert!(
            words.is_superset(&["p0", "p1", "q0", "q1"].map(String::from).into()),
            "{about}: {words:?}"
        );
        assert!(folder.join("playback.flac").is_file(), "{about}");
        assert!(!folder.join("mic.wav").exists(), "{about}");
        assert!(recover(&next).unwrap().is_empty(), "{about}");
        n
    };
    let each = [
        || Arc::new(SqliteStore::open_in_memory().unwrap()) as Shared,
        || Arc::new(MemoryStore::new()) as Shared,
    ];
    for new in each {
        // In real time, so all at once.
        let n = stops(new(), usize::MAX, false);
        assert!((12..40).contains(&n), "{n} writes");
        std::thread::scope(|s| {
            for (failed, for_good) in (0..n).flat_map(|k| [(k, false), (k, true)]) {
                s.spawn(move || stops(new(), failed, for_good));
            }
        });
    }
}

#[test]
fn a_transcript_that_cannot_be_shown_waits_while_the_audio_is_stored() {
    for transcribe in [true, false] {
        both(|db| {
            let m = meet(&db);
            let refusing: Shared = Arc::new(Watched::refusing(forever(&db)));
            let report = m.post_pass(refusing, transcribe).unwrap();
            let new = report.waiting.expect("it waits");
            assert_eq!(
                (report.current_run, report.live_run_deleted),
                (m.live, false)
            );
            assert_eq!((m.shown(), m.status()), (m.live, MeetingStatus::Done));
            assert_eq!(db.pending_run(m.m).unwrap(), Some(new));
            assert!(m.folder.join("playback.flac").is_file());
            assert!(!m.folder.join("mic.wav").exists());
            assert!(m.note().unwrap().contains("could not be shown"));
            m.nothing_is_lost("waiting");
            let jobs = m.says.jobs();

            // The next start shows it, without the engine.
            let done = m.start();
            assert_eq!(done.len(), 1);
            assert_eq!(done[0].action, RecoveryAction::Finished);
            assert!(done[0].post_pass.is_none());
            assert_eq!((m.shown(), m.says.jobs()), (new, jobs));
            m.is_final("shown");
        });
    }
}

#[test]
fn a_transcript_that_still_cannot_be_shown_is_left_alone() {
    both(|db| {
        let m = meet(&db);
        let refusing: Shared = Arc::new(Watched::refusing(forever(&db)));
        let new = m.post_pass(Arc::clone(&refusing), true).unwrap().waiting;
        for _ in 0..2 {
            // Every start tries once and has nothing to say.
            assert!(recover(&m.ctx(Arc::clone(&refusing))).unwrap().is_empty());
            assert_eq!(db.pending_run(m.m).unwrap(), new);
            assert_eq!((m.shown(), m.status()), (m.live, MeetingStatus::Done));
        }
        // The same if the meeting could not be marked as done either.
        db.set_meeting_status(m.m, MeetingStatus::Processing)
            .unwrap();
        let done = recover(&m.ctx(Arc::clone(&refusing))).unwrap();
        let note = done[0].note.as_deref();
        assert!(note.unwrap().contains("could not be shown"));
        assert_eq!(db.pending_run(m.m).unwrap(), new);
        assert_eq!((m.shown(), m.status()), (m.live, MeetingStatus::Done));
        assert!(finish_waiting(&m.ctx(refusing), m.m).unwrap().is_none());
        assert_eq!(m.says.jobs(), 2);
        m.start();
        m.is_final("shown in the end");
    });
}

#[test]
fn retry_shows_what_waits_without_the_engine() {
    both(|db| {
        let m = meet(&db);
        assert!(finish_waiting(&m.next(), m.m).unwrap().is_none(), "busy");
        let refusing: Shared = Arc::new(Watched::refusing(forever(&db)));
        let new = m.post_pass(refusing, true).unwrap().waiting.unwrap();
        let done = finish_waiting(&m.next(), m.m).unwrap().expect("shown");
        assert!(done.post_pass.is_none());
        assert_eq!((m.shown(), m.says.jobs()), (new, 2));
        m.is_final("Retry");
        // From now on it is the engine that is asked.
        assert!(finish_waiting(&m.next(), m.m).unwrap().is_none());

        // Its words are there, but not even that it is done could be written;
        // and the audio is left, too.
        let m = meet(&db);
        let _ = m.post_pass(dies_at(&db, "complete_run"), true);
        db.set_meeting_status(m.m, MeetingStatus::Failed).unwrap();
        let done = finish_waiting(&m.next(), m.m).unwrap().expect("shown");
        assert_ne!(m.shown(), m.live);
        done.post_pass
            .unwrap()
            .wait(Duration::from_secs(60))
            .unwrap()
            .unwrap();
        assert_eq!(m.says.jobs(), 2);
        m.is_final("Retry with the audio left");
    });
}

#[test]
fn a_crash_after_the_switch_leaves_only_the_audio_work() {
    both(|db| {
        // Before its first write after the switch, and after its last but one.
        for died in [
            "add_audio_track",
            "delete_audio_track",
            "delete_run",
            "set_meeting_status",
        ] {
            let m = meet(&db);
            let _ = m.post_pass(dies_at(&db, died), true);
            db.set_meeting_status(m.m, MeetingStatus::Processing)
                .unwrap();
            let new = m.shown();
            assert_ne!(new, m.live, "{died}");
            let done = m.start();
            assert_eq!(done.len(), 1, "{died}");
            assert_eq!(done[0].action, RecoveryAction::Finished, "{died}");
            assert_eq!((m.shown(), m.says.jobs()), (new, 2), "{died}");
            m.is_final(died);
        }
    });
}

#[test]
fn audio_that_cannot_be_stored_does_not_make_the_transcript_fail() {
    both(|db| {
        let m = meet(&db);
        // Not even a look at the place of the FLAC.
        let flac = m.folder.join("playback.flac");
        std::fs::create_dir(&flac).unwrap();
        let report = m.post_pass(Arc::clone(&db), true).unwrap();
        assert_eq!((report.waiting, m.shown()), (None, report.current_run));
        assert_eq!(m.status(), MeetingStatus::Done);
        assert!(m.note().unwrap().contains("playback.flac"));
        m.nothing_is_lost("no FLAC");
        std::fs::remove_dir(&flac).unwrap();

        // Every other part of the program finds the two WAVs.
        let check = rerun_check(&*db, m.dir.path(), m.m).unwrap();
        assert_eq!((check.audio, check.blocked), (Some(RerunAudio::Wavs), None));
        assert!(db.playback_track(m.m).unwrap().is_some());
        let year = 366 * 86_400_000;
        let plan = crate::retention::plan(&*db, m.dir.path(), 1, 1_791_000_000_000 + year);
        let mut files: Vec<String> = Vec::new();
        for f in plan.unwrap().meetings.into_iter().flat_map(|m| m.files) {
            assert!(f.track_id.is_some(), "{f:?}");
            files.push(f.path.rsplit(['/', '\\']).next().unwrap().to_owned());
        }
        files.sort();
        assert_eq!(files, ["loopback.wav", "mic.wav"]);

        // A start that fails at it as well changes nothing.
        let sizes = |m: &Meet| {
            ["mic.wav", "loopback.wav"].map(|f| std::fs::read(m.folder.join(f)).unwrap())
        };
        let before = sizes(&m);
        let ctx = m.ctx(dies_at(&db, "add_audio_track"));
        let done = recover(&ctx).unwrap();
        let handle = done[0].post_pass.as_ref().unwrap();
        let _ = handle.wait(Duration::from_secs(60)).unwrap();
        assert_eq!(sizes(&m), before);
        m.nothing_is_lost("no FLAC again");
        // The next one does the audio, and no more than that.
        m.start();
        assert_eq!((m.shown(), m.says.jobs()), (report.current_run, 2));
        m.is_final("the audio is stored");
    });
}

#[test]
fn a_meeting_with_its_wavs_left_is_processed_again_from_them() {
    both(|db| {
        db.set_setting(settings::KEEP_LIVE_RUNS, "true").unwrap();
        let m = meet(&db);
        let flac = m.folder.join("playback.flac");
        std::fs::create_dir(&flac).unwrap();
        m.post_pass(Arc::clone(&db), true).unwrap();
        std::fs::remove_dir(&flac).unwrap();
        let first = m.shown();
        let ctx = m.next();
        ctx.queue.set_paused(true);
        let again = rerun_post_pass(&ctx, m.m).unwrap();
        // While it waits for its turn nobody else touches the meeting.
        assert_eq!(m.status(), MeetingStatus::Processing);
        assert!(finish_waiting(&m.next(), m.m).unwrap().is_none());
        assert!(rerun_post_pass(&m.next(), m.m).is_err());
        ctx.queue.set_paused(false);
        let report = again.wait(Duration::from_secs(60)).unwrap().unwrap();
        assert_ne!(report.current_run, first);
        assert_eq!(m.says.jobs(), 4);
        m.is_final("from the WAVs");
    });
}

#[test]
fn a_meeting_with_its_wavs_left_is_deleted_with_them() {
    let dir = tempfile::tempdir().unwrap();
    let db: Shared = Arc::new(SqliteStore::open(dir.path().join("diarist.db")).unwrap());
    // Its folder is where the store looks for it.
    let mut m = meet(&db);
    let folder = dir.path().join("audio").join(m.folder.file_name().unwrap());
    std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
    std::fs::rename(&m.folder, &folder).unwrap();
    (m.dir, m.folder) = (dir, folder);
    std::fs::create_dir(m.folder.join("playback.flac")).unwrap();
    m.post_pass(Arc::clone(&db), true).unwrap();
    assert!(m.folder.join("mic.wav").is_file());
    db.delete_meeting(m.m).unwrap();
    assert!(!m.folder.exists());
}

#[test]
fn a_locked_database_is_waited_for_and_then_the_meeting_is_finished_later() {
    let locks = |db: &Shared, write: &'static str, times: usize| {
        let (tried, open) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (n, unlocked) = (Arc::clone(&tried), Arc::clone(&open));
        let store = watched(db, move |name| {
            let is_on = n.load(Ordering::SeqCst) > 0 || name == write;
            if is_on && !unlocked.load(Ordering::SeqCst) && n.fetch_add(1, Ordering::SeqCst) < times
            {
                return Err(StoreError::Backend("database is locked".into()));
            }
            Ok(())
        });
        (store, open)
    };
    // For a while: nobody notices.
    for write in [
        "create_run",
        "set_run_origin",
        "insert_transcript",
        "complete_run",
    ] {
        both(|db| {
            let m = meet(&db);
            let (store, _) = locks(&db, write, 5);
            m.post_pass(store, true).unwrap();
            assert_eq!(m.note(), None, "{write}");
            m.is_final(write);
        });
    }
    // For longer: the meeting is on a list, and is finished from there.
    for write in [
        "create_run",
        "insert_transcript",
        "complete_run",
        "add_audio_track",
        "set_meeting_status",
    ] {
        both(|db| {
            let m = meet(&db);
            let (store, open) = locks(&db, write, usize::MAX);
            let ctx = m.ctx(store);
            let handle = submit_post_pass(&ctx, m.job(true), true);
            let _ = handle.wait(Duration::from_secs(60)).unwrap();
            assert_eq!(m.status(), MeetingStatus::Processing);
            m.nothing_is_lost(write);
            let stops = FailedStops::default();
            stops.add(left_unfinished(&*ctx.store, &m.ended()).unwrap(), "Standup");
            assert_eq!(stops.views()[0].meeting_id, m.m);
            assert!(stops.active());
            let once = || stops.finish(m.m, |_| Ok(ctx.clone()));
            let waits = [Duration::from_millis(1); 2];
            let last = stops.retry(m.m, &waits, || false, once);
            assert!(
                matches!(&last, Attempt::Failed(e) if e.contains("locked")),
                "{write}"
            );
            open.store(true, Ordering::SeqCst);
            let Attempt::Finished(Some(done)) = once() else {
                panic!("{write}: not finished");
            };
            if let Some(handle) = done.post_pass {
                handle.wait(Duration::from_secs(60)).unwrap().unwrap();
            }
            assert!(stops.views().is_empty());
            let was_stored = !["create_run", "insert_transcript"].contains(&write);
            assert_eq!(m.says.jobs(), if was_stored { 2 } else { 4 }, "{write}");
            m.is_final(write);
        });
    }
}

#[test]
fn a_meeting_that_was_taken_up_again_in_vain_is_left_to_the_user() {
    both(|db| {
        let m = meet(&db);
        let _ = m.post_pass(dies_at(&db, "add_audio_track"), true);
        let stops = FailedStops::default();
        let left = || left_unfinished(&*db, &m.ended()).unwrap();
        stops.add(left(), "Standup");
        assert!(stops.active());
        // The next post-pass ends the same way. Trying for ever could cost a
        // transcription each time.
        let ctx = m.ctx(dies_at(&db, "add_audio_track"));
        let Attempt::Finished(Some(done)) = stops.finish(m.m, |_| Ok(ctx)) else {
            panic!("it was not taken up");
        };
        let handle = done.post_pass.unwrap();
        let _ = handle.wait(Duration::from_secs(60)).unwrap();
        stops.add(left(), "Standup");
        assert!(stops.contains(m.m) && !stops.active());
        // By hand it goes on.
        let Attempt::Finished(Some(done)) = stops.finish(m.m, |_| Ok(m.next())) else {
            panic!("not by hand either");
        };
        wait_for(&[done]);
        m.is_final("by hand");
    });
}

#[test]
fn another_program_with_the_database_costs_a_post_pass_only_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diarist.db");
    let db: Shared = Arc::new(SqliteStore::open(&path).unwrap());
    let m = meet(&db);
    // It takes the database when the transcript is to be stored, and gives it
    // back after the store has waited once in vain.
    let other = Mutex::new(Some(rusqlite::Connection::open(&path).unwrap()));
    let store = watched(&db, move |write| {
        if write != "insert_transcript" {
            return Ok(());
        }
        if let Some(other) = other.lock().unwrap().take() {
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(6_500));
                other.execute_batch("ROLLBACK").unwrap();
            });
        }
        Ok(())
    });
    m.post_pass(store, true).unwrap();
    assert_eq!(m.note(), None);
    m.is_final("unlocked");
}

/// `count` meetings with their audio in the data folder of the first.
fn meetings(db: &Shared, count: usize) -> Vec<Meet> {
    let mut all: Vec<Meet> = (0..count).map(|_| meet(db)).collect();
    let root = all[0].dir.path().join("audio");
    for m in &mut all[1..] {
        let to = root.join(m.folder.file_name().unwrap());
        std::fs::rename(&m.folder, &to).unwrap();
        m.folder = to;
    }
    all
}

fn wait_for(done: &[RecoveredMeeting]) {
    for handle in done.iter().filter_map(|r| r.post_pass.as_ref()) {
        handle.wait(Duration::from_secs(60)).unwrap().unwrap();
    }
}

#[test]
fn one_meeting_that_cannot_be_recovered_does_not_hold_up_the_next() {
    both(|db| {
        let all = meetings(&db, 3);
        // Whichever comes first cannot be written, once.
        let ctx = all[0].ctx(Faults::new(0, false).on(&db));
        let engine = Arc::clone(&ctx.file_engine);
        let mut got = recover_with(&ctx, &|_| Arc::clone(&engine)).unwrap();
        wait_for(&got.done);
        assert_eq!((got.done.len(), got.failed.len()), (2, 1));
        // That one is what it was, and can be tried again without a start.
        let failed = got.failed.remove(0);
        assert!(failed.to_string().contains("the disk is full"));
        let first = all.iter().find(|m| m.m == failed.meeting_id()).unwrap();
        assert_eq!(first.status(), MeetingStatus::Processing);
        let done = recover_stopped(&all[0].next(), failed).unwrap().unwrap();
        wait_for(&[done]);
        for m in &all {
            assert_eq!(m.status(), MeetingStatus::Done);
            assert_eq!(db.get_run(m.shown()).unwrap().kind, RunKind::PostPass);
        }
    });
}

#[test]
fn a_panic_in_the_recovery_of_one_meeting_ends_only_that_one() {
    both(|db| {
        let all = meetings(&db, 3);
        let ctx = all[0].ctx(panics_at(&db, "set_current_run"));
        let engine = Arc::clone(&ctx.file_engine);
        let mut got = recover_with(&ctx, &|_| Arc::clone(&engine)).unwrap();
        wait_for(&got.done);
        assert_eq!((got.done.len(), got.failed.len()), (2, 1));
        let failed = got.failed.remove(0);
        assert!(failed.to_string().contains("ended unexpectedly"));
        let done = recover_stopped(&all[0].next(), failed).unwrap().unwrap();
        wait_for(&[done]);
        for m in &all {
            assert_eq!(m.status(), MeetingStatus::Done);
            assert_eq!(db.get_run(m.shown()).unwrap().kind, RunKind::PostPass);
        }
    });
}

#[test]
fn a_meeting_with_a_damaged_row_fails_alone_at_every_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diarist.db");
    let db: Shared = Arc::new(SqliteStore::open(&path).unwrap());
    let all = meetings(&db, 3);
    let engine_info = |json: &str| {
        let other = rusqlite::Connection::open(&path).unwrap();
        let sql = "UPDATE transcript_runs SET engine_info = ?1 WHERE id = ?2";
        other.execute(sql, params![json, all[1].live.0]).unwrap();
    };
    engine_info("{");
    let ctx = all[0].next();
    let engine = Arc::clone(&ctx.file_engine);
    for start in 0..2 {
        let got = recover_with(&ctx, &|_| Arc::clone(&engine)).unwrap();
        assert_eq!(got.done.len(), if start == 0 { 2 } else { 0 });
        wait_for(&got.done);
        let failed: Vec<MeetingId> = got.failed.iter().map(|f| f.meeting_id()).collect();
        assert_eq!(failed, [all[1].m]);
    }
    engine_info("{}");
    all[1].nothing_is_lost("damaged");
    all[0].start();
    for m in &all {
        assert_eq!(m.status(), MeetingStatus::Done);
        assert_eq!(db.get_run(m.shown()).unwrap().kind, RunKind::PostPass);
    }
}

#[test]
fn a_recording_that_is_not_finished_cannot_be_corrected_but_keeps_its_names() {
    both(|db| {
        let m = meet(&db);
        let busy = Corrected::Refused { why: Refusal::Busy };
        for status in [MeetingStatus::Processing, MeetingStatus::Recording] {
            db.set_meeting_status(m.m, status).unwrap();
            assert_eq!(m.type_over("q7"), busy);
        }
        db.set_meeting_status(m.m, MeetingStatus::Processing)
            .unwrap();
        m.name("spk_1", "Bert");
        m.start();
        m.is_final("finished");
        let detail = db.get_meeting(m.m).unwrap();
        let names: Vec<_> = detail
            .speakers
            .iter()
            .filter_map(|s| s.display_name.clone())
            .collect();
        assert!(names.contains(&"Bert".to_owned()), "{names:?}");
        assert!(matches!(m.type_over("q7"), Corrected::Applied(_)));
    });
}

#[test]
fn what_is_corrected_after_a_failed_post_pass_survives_retry() {
    both(|db| {
        let m = meet(&db);
        m.says.fails.store(true, Ordering::SeqCst);
        assert!(m.post_pass(Arc::clone(&db), true).is_err());
        assert_eq!((m.status(), m.shown()), (MeetingStatus::Failed, m.live));
        assert!(matches!(m.type_over("p9"), Corrected::Applied(_)));
        assert!(finish_waiting(&m.next(), m.m).unwrap().is_none());
        let again = rerun_post_pass(&m.next(), m.m).unwrap();
        again.wait(Duration::from_secs(60)).unwrap().unwrap();
        let words = db.get_words(m.m, i64::MIN, i64::MAX).unwrap();
        let typed = words.iter().filter(|w| w.text == TYPED).count();
        assert_eq!(typed, 2);
        let run = db.get_run(m.shown()).unwrap();
        assert_eq!(
            (run.kind, m.status()),
            (RunKind::PostPass, MeetingStatus::Done)
        );
    });
}

#[test]
fn the_live_run_goes_once_nobody_needs_it() {
    both(|db| {
        let m = meet(&db);
        // Named while it was recorded, and in the end nobody hears him.
        m.name("spk_1", "Bert");
        m.says.until.store(12, Ordering::SeqCst);
        m.post_pass(Arc::clone(&db), true).unwrap();
        assert!(db.needed_as_evidence(m.live).unwrap());
        // The audio was deleted, too, so nothing else keeps the live run.
        let audio = db.list_audio_tracks(m.m).unwrap().remove(0);
        db.delete_audio_track(audio.id).unwrap();
        std::fs::remove_file(m.folder.join("playback.flac")).unwrap();
        for is_needed in [true, false] {
            // The program died before it could say that the meeting is done.
            db.set_meeting_status(m.m, MeetingStatus::Processing)
                .unwrap();
            assert_eq!(m.start()[0].action, RecoveryAction::Finished);
            assert_eq!(db.get_run(m.live).is_ok(), is_needed);
            if let Some(name) = db.review(m.m).unwrap().names.pop() {
                assert_eq!(name.name, "Bert");
                db.dismiss_person(m.m, name.person).unwrap();
            }
        }
    });
}

/// Holds a file as a backup or a virus scanner does: others may read it.
#[cfg(windows)]
fn held(file: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).share_mode(1).open(file).unwrap()
}

#[cfg(windows)]
#[test]
fn a_wav_in_use_at_the_start_is_not_taken_for_gone() {
    both(|db| {
        // Stop did not end, the post-pass did not, or only the audio is left.
        for (status, is_made) in [
            (MeetingStatus::Recording, false),
            (MeetingStatus::Processing, false),
            (MeetingStatus::Processing, true),
            (MeetingStatus::Done, true),
        ] {
            for file in ["mic.wav", "loopback.wav"] {
                let about = format!("{status} {is_made} {file}");
                let m = meet(&db);
                if is_made {
                    let _ = m.post_pass(dies_at(&db, "add_audio_track"), true);
                }
                db.set_meeting_status(m.m, status).unwrap();
                let (shown, jobs) = (m.shown(), m.says.jobs());
                let other = held(&m.folder.join(file));
                let ctx = m.next();
                let engine = Arc::clone(&ctx.file_engine);
                let got = recover_with(&ctx, &|_| Arc::clone(&engine)).unwrap();
                assert!(got.done.is_empty(), "{about}: {:?}", got.done[0].action);
                assert_eq!((m.status(), m.shown()), (status, shown), "{about}");
                m.nothing_is_lost(&about);
                // "Finish now" says which file it is.
                let mut failed = got.failed;
                if status == MeetingStatus::Done {
                    assert!(failed.is_empty(), "{about}: it can be used as it is");
                } else {
                    let again = recover_stopped(&ctx, failed.remove(0)).err().unwrap();
                    let why = again.to_string();
                    assert!(why.contains(&format!("cannot open {file}")), "{why}");
                }
                drop(other);
                m.start();
                m.is_final(&about);
                assert_eq!(m.says.jobs(), if is_made { jobs } else { jobs + 2 });
                let run = db.get_run(m.shown()).unwrap();
                assert_eq!(run.kind, RunKind::PostPass, "{about}");
            }
        }
    });
}

// ---- the power goes ------------------------------------------------------------------

/// The clocks of the two channels, not quite right as they never are.
fn drifting(m: &Meet) {
    let mut anchors = Vec::new();
    for (channel, ppm) in [(Channel::Mic, 180), (Channel::Loopback, -90)] {
        anchors.extend((0..=SECONDS as i64).map(|s| ClockAnchor {
            meeting_id: m.m,
            channel,
            sample_index: s * 16_000,
            qpc_100ns: 5_000 + s * (10_000_000 + 10 * ppm),
        }));
    }
    m.db.add_clock_anchors(&anchors).unwrap();
}

fn said(m: &Meet) -> Vec<(i64, i64, String)> {
    let words = m.db.get_words(m.m, i64::MIN, i64::MAX).unwrap();
    let word = |w: crate::types::Word| (w.start_ms, w.end_ms, w.text);
    words.into_iter().map(word).collect()
}

/// A commit is on the disk only some seconds later, so after a power cut the
/// database can be older than the files.
#[test]
fn a_database_older_than_its_files_costs_no_audio() {
    let mut first: Option<Vec<(i64, i64, String)>> = None;
    for write in [
        "create_run",
        "insert_transcript",
        "complete_run",
        "add_audio_track",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (path, old) = (dir.path().join("diarist.db"), dir.path().join("old.db"));
        let db: Shared = Arc::new(SqliteStore::open(&path).unwrap());
        let m = meet(&db);
        drifting(&m);
        let log = |db: &Path| PathBuf::from(format!("{}-wal", db.display()));
        let copied = AtomicBool::new(false);
        let to = old.clone();
        let store = watched(&db, move |name| {
            if name == write && !copied.swap(true, Ordering::SeqCst) {
                std::fs::copy(&path, &to).unwrap();
                std::fs::copy(log(&path), log(&to)).unwrap();
            }
            Ok(())
        });
        m.post_pass(store, true).unwrap();
        m.is_final("before the power cut");
        let before = said(&m);

        let after: Shared = Arc::new(SqliteStore::open(&old).unwrap());
        let m = Meet { db: after, ..m };
        m.start();
        assert!(m.db.get_run(m.shown()).unwrap().kind == RunKind::PostPass);
        m.is_final(write);
        m.audio_is_whole(write);
        assert_eq!(m.files(), ["playback.flac"], "{write}");
        // Not one word is a millisecond off.
        assert_eq!(said(&m), before, "{write}");
        assert_eq!(first.get_or_insert(before), &said(&m));
        let was_stored = ["complete_run", "add_audio_track"].contains(&write);
        assert_eq!(m.says.jobs(), if was_stored { 2 } else { 4 }, "{write}");
    }
}

/// [`meet`] after a power cut: the FLAC is the recording, and the database
/// knows nothing of it.
fn meet_with_unknown_flac(db: &Shared, status: MeetingStatus) -> Meet {
    let m = meet(db);
    let [mic, lb] = ["mic.wav", "loopback.wav"].map(|f| m.folder.join(f));
    encode_stereo(&mic, &lb, &m.folder.join("playback.flac")).unwrap();
    db.set_meeting_status(m.m, status).unwrap();
    m
}

#[test]
fn the_wavs_come_back_from_an_unknown_flac_wherever_it_is_interrupted() {
    let wavs = ["mic.wav", "loopback.wav"];
    // What the starts before this one left beside the FLAC.
    let left: [(&str, &[(&str, usize)]); 7] = [
        ("nothing", &[]),
        (
            "half of both",
            &[("mic.wav.part.part", 2), ("loopback.wav.part.part", 2)],
        ),
        (
            "one is whole",
            &[("mic.wav.part", 1), ("loopback.wav.part.part", 1)],
        ),
        (
            "both are whole",
            &[("mic.wav.part", 1), ("loopback.wav.part", 1)],
        ),
        (
            "one has its name",
            &[("mic.wav", 1), ("loopback.wav.part", 1)],
        ),
        ("only the other is there", &[("loopback.wav", 1)]),
        (
            "the encoder is at work",
            &[
                ("mic.wav", 1),
                ("loopback.wav", 1),
                ("playback.flac.part", 2),
            ],
        ),
    ];
    both(|db| {
        for status in [MeetingStatus::Recording, MeetingStatus::Processing] {
            for (about, left) in left {
                let m = meet_with_unknown_flac(&db, status);
                let bytes = wavs.map(|f| std::fs::read(m.folder.join(f)).unwrap());
                for f in wavs {
                    std::fs::remove_file(m.folder.join(f)).unwrap();
                }
                for (file, part) in left {
                    let bytes = &bytes[usize::from(file.starts_with("loopback"))];
                    let bytes = &bytes[..bytes.len() / part];
                    std::fs::write(m.folder.join(file), bytes).unwrap();
                }
                assert_eq!(
                    m.start()[0].action,
                    RecoveryAction::PostPassQueued,
                    "{about}"
                );
                m.is_final(about);
                m.audio_is_whole(about);
                assert_eq!(m.files(), ["playback.flac"], "{about}");
                let run = db.get_run(m.shown()).unwrap();
                assert_eq!(run.kind, RunKind::PostPass, "{about}");
            }
        }
    });
}

#[test]
fn at_no_write_is_the_audio_neither_a_whole_flac_nor_both_wavs() {
    both(|db| {
        for nth in 0.. {
            let m = meet_with_unknown_flac(&db, MeetingStatus::Processing);
            for f in ["mic.wav", "loopback.wav"] {
                std::fs::remove_file(m.folder.join(f)).unwrap();
            }
            let faults = Faults::new(nth, true);
            let m = Arc::new(m);
            // Looked at before every read and every write, if a file changed,
            // and then the program dies at one of them.
            let (weak, on) = (Arc::downgrade(&m), faults.on(&db));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let look = move |name| {
                if let Some(m) = weak.upgrade() {
                    let file = |f: String| {
                        let data = std::fs::metadata(m.folder.join(&f)).unwrap();
                        (f, data.len(), data.modified().unwrap())
                    };
                    let now: Vec<_> = m.files().into_iter().map(file).collect();
                    let mut seen = seen.lock().unwrap();
                    if *seen != now {
                        m.audio_is_whole(name);
                        *seen = now;
                    }
                }
                Ok(())
            };
            let store: Shared =
                Arc::new(Watched::reads(forever(&watched(&on, look.clone())), look));
            for r in recover(&m.ctx(store)).unwrap_or_default() {
                if let Some(handle) = r.post_pass {
                    let _ = handle.wait(Duration::from_secs(60)).unwrap();
                }
            }
            let writes = faults.writes();
            let about = format!("{nth} {writes:?}");
            m.audio_is_whole(&about);
            if writes.len() > nth {
                db.set_meeting_status(m.m, MeetingStatus::Processing)
                    .unwrap();
                m.start();
            }
            m.is_final(&about);
            m.audio_is_whole(&about);
            assert_eq!(m.files(), ["playback.flac"], "{about}");
            if writes.len() <= nth {
                assert!(nth >= 8, "{about}");
                break;
            }
        }
    });
}

#[test]
fn a_flac_is_only_replaced_by_a_whole_one() {
    both(|db| {
        let m = meet_with_unknown_flac(&db, MeetingStatus::Processing);
        let flac = m.folder.join("playback.flac");
        let before = std::fs::read(&flac).unwrap();
        // Nothing can be written beside it.
        let blocked = part_path(&flac);
        std::fs::create_dir(&blocked).unwrap();
        m.start();
        assert_eq!(std::fs::read(&flac).unwrap(), before);
        m.nothing_is_lost("not encoded");
        assert!(m.folder.join("mic.wav").is_file());
        std::fs::remove_dir(&blocked).unwrap();
        m.start();
        m.is_final("encoded");
        m.audio_is_whole("encoded");
    });
}

#[test]
fn a_flac_that_is_not_whole_or_not_ours_is_left_alone() {
    both(|db| {
        for (about, status) in [
            ("cut short", MeetingStatus::Processing),
            ("damaged", MeetingStatus::Processing),
            ("another one", MeetingStatus::Processing),
            ("the meeting is done", MeetingStatus::Done),
        ] {
            let m = meet_with_unknown_flac(&db, status);
            let flac = m.folder.join("playback.flac");
            let mut bytes = std::fs::read(&flac).unwrap();
            let half = bytes.len() / 2;
            match about {
                "cut short" => bytes.truncate(half),
                "damaged" => bytes[half] ^= 1,
                _ => {}
            }
            std::fs::write(&flac, &bytes).unwrap();
            let mic = m.folder.join("mic.wav");
            if about == "another one" {
                // Of what is left of the recording it is no copy.
                let mut w = WavSink::create(&mic).unwrap();
                w.write(&[5; 16_000]).unwrap();
                w.finalize().unwrap();
            } else {
                std::fs::remove_file(&mic).unwrap();
            }
            std::fs::remove_file(m.folder.join("loopback.wav")).unwrap();
            let files = m.files();
            let done = m.start();
            if status == MeetingStatus::Done {
                assert!(done.is_empty(), "{about}");
            } else {
                assert_eq!(done[0].action, RecoveryAction::PromotedLive, "{about}");
            }
            assert_eq!((m.files(), m.shown()), (files, m.live), "{about}");
            assert_eq!(std::fs::read(&flac).unwrap(), bytes, "{about}");
        }
    });
}

/// The WAVs go once the database is on the disk with what replaces them.
#[test]
fn the_wavs_stay_until_a_power_cut_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (path, alone) = (dir.path().join("diarist.db"), dir.path().join("alone.db"));
    let db: Shared = Arc::new(SqliteStore::open(&path).unwrap());
    let m = meet(&db);
    let (wav, copied) = (m.folder.join("mic.wav"), Arc::new(AtomicBool::new(false)));
    let (is_copied, from, to) = (Arc::clone(&copied), path.clone(), alone.clone());
    let store = watched(&db, move |write| {
        if write == "flush" {
            assert!(wav.is_file());
        }
        if !wav.is_file() && !is_copied.swap(true, Ordering::SeqCst) {
            // Its log may not have reached the disk.
            std::fs::copy(&from, &to).unwrap();
        }
        Ok(())
    });
    m.post_pass(store, true).unwrap();
    m.is_final("post-pass");
    assert!(copied.load(Ordering::SeqCst));
    let after: Shared = Arc::new(SqliteStore::open(&alone).unwrap());
    let m = Meet { db: after, ..m };
    m.nothing_is_lost("after the power cut");
    assert_eq!(m.db.get_run(m.shown()).unwrap().kind, RunKind::PostPass);
}

/// Another program that reads keeps a part of the database in its log.
#[test]
fn the_wavs_stay_while_another_program_reads_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diarist.db");
    let db: Shared = Arc::new(SqliteStore::open(&path).unwrap());
    let m = meet(&db);
    let other = rusqlite::Connection::open(&path).unwrap();
    let read = || other.query_row("SELECT count(*) FROM meetings", [], |r| r.get::<_, i64>(0));
    other.execute_batch("BEGIN").unwrap();
    read().unwrap();
    let begun = Instant::now();
    let report = m.post_pass(Arc::clone(&db), true).unwrap();
    // Nobody waits for it, and the user has nothing to do.
    assert!(begun.elapsed() < Duration::from_secs(5));
    assert_eq!((m.note(), m.status()), (None, MeetingStatus::Done));
    assert_eq!(m.shown(), report.current_run);
    m.nothing_is_lost("while it reads");
    let wavs = ["mic.wav", "loopback.wav"].map(|f| m.folder.join(f));
    check_copies(&m.folder.join("playback.flac"), wavs.each_ref().map(Some)).unwrap();
    // At this start it still does.
    m.start();
    assert!(wavs.iter().all(|w| w.is_file()));
    assert_eq!(m.status(), MeetingStatus::Done);
    other.execute_batch("ROLLBACK").unwrap();
    m.start();
    m.is_final("afterwards");
    assert_eq!(m.says.jobs(), 2);
}

/// Comparing them with the FLAC takes seconds for an hour of audio, at every
/// start, and they would stay all the same.
#[cfg(windows)]
#[test]
fn the_wavs_are_not_read_while_they_have_to_stay() {
    use std::os::windows::fs::OpenOptionsExt;
    both(|db| {
        let read = || {
            watched(&db, |write| match write {
                "flush" => Err(StoreError::Backend("another program reads it".into())),
                _ => Ok(()),
            })
        };
        let m = meet(&db);
        m.post_pass(read(), true).unwrap();
        let wavs = ["mic.wav", "loopback.wav"].map(|f| m.folder.join(f));
        // Who reads the FLAC now cannot.
        let mut alone = std::fs::OpenOptions::new();
        let flac = alone.read(true).share_mode(0);
        let flac = flac.open(m.folder.join("playback.flac")).unwrap();
        let start = || recover(&m.ctx(read())).unwrap().remove(0).action;
        assert_eq!(start(), RecoveryAction::Finished);
        assert_eq!(m.status(), MeetingStatus::Done);
        // Before a meeting is called done they are compared, once.
        db.set_meeting_status(m.m, MeetingStatus::Processing)
            .unwrap();
        assert_eq!(start(), RecoveryAction::Untouched);
        drop(flac);
        assert_eq!(start(), RecoveryAction::Finished);
        assert_eq!(m.status(), MeetingStatus::Done);
        assert!(wavs.iter().all(|w| w.is_file()));
        m.start();
        m.is_final("afterwards");
    });
}
