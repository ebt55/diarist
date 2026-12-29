//! What the user did to a live transcript, through the end of its recording:
//! the post-pass, "Process again", and what is done in between, with a
//! microphone and a loopback file. Each case on both stores.
//!
//! What is said is made of [`Talk`]; the engine hears what the test says.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::commands_tests::{both as both_desks, Db, Desk};
use super::switch_tests::{new_meeting, somebody, word_at, Meet, Talk, ONLY_ONE, TWO};
use super::watched::Watched;
use super::{Operation, RunStore};
use crate::engine::nemo_cli::file_events;
use crate::engine::{Engine, EngineEvent, EngineInfo, EngineWord, FileJob};
use crate::error::Result;
use crate::live::{restore_echo_dropped, run_post_pass, PostPassJob, PostPassReport};
use crate::pipeline::CancelToken;
use crate::punct::fixture::FixturePunctuator;
use crate::punct::{rebuild_run, Mark, PunctSource, RebuildWhy, WordLabel};
use crate::settings;
use crate::transcript::SegmentOptions;
use crate::types::{
    Channel, EchoDroppedWord, EditState, JobId, MeetingStatus, RunId, RunKind, RunStatus,
};

use Channel::{Loopback, Mic};

/// The end of everything said here.
const SECONDS: usize = 37;

fn spoken(channel: Channel, lines: &[Talk]) -> Vec<Vec<EngineWord>> {
    let lines = lines.iter().filter(|l| l.0 == channel);
    let word = |label: &str, n: i64| EngineWord {
        t0_us: 500_000 * n as u64,
        t1_us: 500_000 * n as u64 + 450_000,
        text: word_at(channel, n),
        conf: Some(0.9),
        spk: (channel == Loopback).then(|| label.to_owned()),
    };
    let line = |l: &Talk| (2 * l.2..2 * l.3).map(|n| word(l.1, n)).collect();
    lines.map(line).collect()
}

/// Hears `says` on both channels.
struct Hears {
    says: Mutex<Vec<Talk>>,
}

impl Engine for Hears {
    fn transcribe_file(&self, job: FileJob) -> Result<Receiver<EngineEvent>> {
        let is_mic = job.wav_path.file_name().is_some_and(|n| n == "mic.wav");
        let channel_of = if is_mic { Mic } else { Loopback };
        let words = spoken(channel_of, &self.says.lock().unwrap()).concat();
        let (tx, rx) = channel();
        let wall = Duration::from_millis(1);
        for e in file_events(&job.job_id, Channel::Source, words, 0, wall, Vec::new()) {
            tx.send(e).unwrap();
        }
        Ok(rx)
    }
    fn cancel(&self, _: JobId) {}
    fn info(&self) -> EngineInfo {
        EngineInfo::default()
    }
}

/// A meeting whose recording has ended, with its live transcript on screen.
struct Tape {
    meet: Meet,
    live: RunId,
    engine: Hears,
    dir: tempfile::TempDir,
}

impl std::ops::Deref for Tape {
    type Target = Meet;
    fn deref(&self) -> &Meet {
        &self.meet
    }
}

impl std::ops::DerefMut for Tape {
    fn deref_mut(&mut self) -> &mut Meet {
        &mut self.meet
    }
}

fn both(case: impl Fn(Tape)) {
    both_desks(|d| case(Tape::new(d.db)));
}

impl Tape {
    fn new(db: Db) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = db.store();
        store.set_setting(settings::ECHO_MODE, "off").unwrap();
        let m = new_meeting(store);
        let ms = 1_000 * SECONDS as i64;
        store.finish_meeting(m, 1_791_000_000_000 + ms, ms).unwrap();
        let info = serde_json::json!({});
        let live = store.create_run(m, RunKind::Live, info).unwrap().id;
        store.set_run_origin(live, Operation::Record, None).unwrap();
        for channel in [Mic, Loopback] {
            for (utt, words) in (0..).zip(spoken(channel, &TWO)) {
                let added = store.append_live_utterance(live, channel, utt, 0, &words);
                added.unwrap();
            }
        }
        store
            .materialise_live_run(live, &SegmentOptions::default())
            .unwrap();
        store.finish_run(live, RunStatus::Done).unwrap();
        store.set_current_run(m, live).unwrap();
        let tape = Self {
            meet: Meet {
                d: Desk::open(db, m, live),
            },
            live,
            engine: Hears {
                says: Mutex::new(TWO.to_vec()),
            },
            dir,
        };
        for channel in ["mic", "loopback"] {
            let wav = tape.folder().join(format!("{channel}.wav"));
            let mut w = crate::audio::wav::WavSink::create(&wav).unwrap();
            w.write(&vec![0i16; SECONDS * 16_000]).unwrap();
            w.finalize().unwrap();
        }
        tape
    }

    fn folder(&self) -> PathBuf {
        let uid = self.store().get_meeting(self.m).unwrap().meeting.uid;
        self.dir.path().join("audio").join(uid)
    }

    fn job(&self) -> PostPassJob {
        PostPassJob {
            job_id: JobId::new(),
            meeting: self.m,
            live_run: self.live,
            data_root: self.dir.path().to_path_buf(),
            folder: self.folder(),
            language: "en".into(),
            diarize_mic: false,
            transcribe: true,
            keep_live_runs: false,
            segment: SegmentOptions::default(),
            punct: PunctSource::None,
            from_flac: false,
        }
    }

    /// Runs `job` with `store`, which is that of the meeting or one around it.
    fn run_on(&self, store: &dyn RunStore, job: &PostPassJob) -> PostPassReport {
        store
            .set_meeting_status(self.m, MeetingStatus::Processing)
            .unwrap();
        let token = CancelToken::default();
        let report = run_post_pass(store, &self.engine, job, &token, &|_| {}).unwrap();
        let status = store.get_meeting(self.m).unwrap().meeting.status;
        assert_eq!(status, MeetingStatus::Done);
        report
    }

    /// Runs `job`; the screen shows what came of it.
    fn go(&mut self, job: &PostPassJob) -> PostPassReport {
        let report = self.run_on(self.store(), job);
        self.meet.d.run = report.current_run;
        self.meet.d.reopen();
        self.no_two_rows_of_one_person();
        report
    }

    fn process_again(&mut self) -> PostPassReport {
        let job = PostPassJob {
            from_flac: true,
            ..self.job()
        };
        self.go(&job)
    }

    /// One of each kind, on both channels: names, a merge, typed text, lines
    /// moved, split and joined.
    fn work(&mut self) {
        self.name(1, "Anna");
        self.name(13, "Bert");
        self.retype("w0", "Straße");
        let d = &mut self.meet.d;
        d.apply(d.split("w30", None));
        d.apply(d.give("w31", somebody("Dana")));
        self.retype("m50", "Übung");
        let d = &mut self.meet.d;
        d.apply(d.join("w62"));
        assert_eq!(d.edits().len(), 6, "a join with a move is two");
    }

    /// Types `new` over a word.
    fn retype(&mut self, word: &str, new: &str) {
        let d = &mut self.meet.d;
        let line = d.screen.lines[d.n(word)].0.text.clone();
        d.apply(d.edit(word, &line.replace(word, new)));
    }

    /// Who says what, without the marks a punctuator sets.
    fn said(&self) -> Vec<String> {
        let texts = self.texts().into_iter();
        texts
            .map(|l| l.replace(['.', ','], "").to_lowercase())
            .collect()
    }
}

/// A period behind every word, and which words it was asked about.
fn model() -> (PunctSource, Arc<Mutex<BTreeSet<String>>>) {
    let asked: Arc<Mutex<BTreeSet<String>>> = Arc::default();
    let heard = Arc::clone(&asked);
    let source = PunctSource::factory(move || {
        let heard = Arc::clone(&heard);
        FixturePunctuator::new(move |words, _| {
            let words = words.iter().map(|w| w.to_lowercase());
            heard.lock().unwrap().extend(words.clone());
            Ok(words.map(|_| WordLabel::post(Mark::Period)).collect())
        })
    });
    (source, asked)
}

fn all_applied(t: &Tape) {
    let states = t.states().into_iter();
    assert!(
        states.clone().all(|(state, _)| state == EditState::Applied),
        "{:?}",
        states.collect::<Vec<_>>()
    );
    assert!(t.review().is_empty() && t.unresolved().is_empty());
}

#[test]
fn what_was_done_on_the_live_transcript_is_on_every_one_after_it() {
    both(|mut t| {
        t.work();
        let before = t.said();
        let report = t.go(&t.job());
        assert!(!report.promoted_live && report.live_run_deleted);
        assert_eq!(report.waiting, None);
        let switch = report.switch.unwrap();
        assert_eq!(
            (switch.applied, switch.waiting, switch.unresolved),
            (6, 0, 0)
        );
        assert_eq!(t.said(), before);
        all_applied(&t);

        // More of it on the final transcript, and somebody is two after all.
        t.retype("w70", "Ende");
        let d = &mut t.meet.d;
        let bert = d.speaker("spk_1");
        let dana = d.screen.lines[d.n("w31")].0.speaker_id;
        d.db.store().merge_speakers(dana, bert).unwrap();
        d.reopen();
        let before = t.said();
        let first = t.run;

        let report = t.process_again();
        assert_ne!(report.current_run, first);
        assert!(!report.live_run_deleted);
        assert_eq!(t.said(), before);
        assert!(t.said().iter().any(|l| l.ends_with("ende w71")));
        assert_eq!(t.who(16), "Bert");
        all_applied(&t);

        // The model hears one of them no more, and nobody on the mic: what has
        // no place is in Review, and nothing is without a state (`Desk`).
        *t.engine.says.lock().unwrap() = ONLY_ONE[..2].to_vec();
        let report = t.process_again();
        let switch = report.switch.unwrap();
        assert!(switch.waiting > 0, "{switch:?}");
        assert_eq!(switch.check + switch.waiting, t.review().len());
        assert_eq!(switch.unresolved, t.unresolved().len());
        assert!(t.unresolved_names().contains(&"Bert".to_owned()));
        assert_eq!(t.states().len(), 7);
        assert!(t.said()[0].starts_with("anna: straße w1"));

        // And it is all back with the words. Only somebody without a name is
        // looked for on no transcript but the last: what was typed over their
        // words is offered in Review.
        *t.engine.says.lock().unwrap() = TWO.to_vec();
        t.process_again();
        let mut said = t.said();
        let me = said.iter_mut().find(|l| l.starts_with("me: ")).unwrap();
        *me = me.replace("m50", "übung");
        assert_eq!(said, before);
        assert!(t.unresolved().is_empty());
        let items = t.review();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].mine.as_deref(), Some("Übung"));
    });
}

#[test]
fn a_promoted_live_run_is_made_from_what_the_models_heard() {
    both(|mut t| {
        t.work();
        let before = t.said();
        let (punct, asked) = model();
        let job = PostPassJob {
            transcribe: false,
            punct,
            ..t.job()
        };
        let report = t.go(&job);
        assert!(report.promoted_live && report.current_run != t.live);
        // The model is asked about what was heard, and no typed word.
        let asked = asked.lock().unwrap().clone();
        assert!(asked.contains("w0") && asked.contains("m50"), "{asked:?}");
        assert!(!asked.contains("straße") && !asked.contains("übung"));
        assert_eq!(t.said(), before);
        all_applied(&t);
        // The user's text is as it was typed; the model's got its marks.
        let texts = t.texts().join("\n");
        assert!(texts.contains("Straße W1") || texts.contains("Straße w1"));
        assert!(texts.contains("W70."), "{texts}");
        let run = t.store().get_run(t.run).unwrap();
        assert_eq!(run.engine_info["promoted_live"].as_i64(), Some(t.live.0));

        t.process_again();
        assert_eq!(t.said(), before);
        all_applied(&t);
    });
}

#[test]
fn what_is_done_between_two_transcriptions_does_not_cost_a_correction() {
    both(|mut t| {
        t.work();
        t.go(&t.job());
        // The echo gate took two words where nobody else talks on the mic.
        let echo = [(1_000, "whiskey"), (1_300, "xray")];
        let echo = echo.map(|(start_ms, text)| EchoDroppedWord {
            start_ms,
            end_ms: start_ms + 250,
            text: text.into(),
            coefficient: 0.8,
            reason: None,
        });
        t.store().set_echo_dropped(t.run, &echo).unwrap();
        let before = t.said();
        let shows = |t: &mut Tape, run: RunId| {
            t.meet.d.run = run;
            t.meet.d.reopen();
        };
        let (punct, _) = model();
        let done = rebuild_run(t.store(), &punct, t.m, RebuildWhy::Add, &|| false).unwrap();
        shows(&mut t, done.run.unwrap());
        assert_eq!(t.said(), before);
        let done = restore_echo_dropped(t.store(), &punct, t.run).unwrap();
        shows(&mut t, done.run);
        let line = t.meet.d.edit("whiskey", "Wiskey xray");
        t.meet.d.apply(line);
        all_applied(&t);

        // The new transcription has no echo words: what was typed over them
        // waits, and all else is as it was.
        t.process_again();
        assert_eq!(t.said(), before);
        let items = t.review();
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].state, items[0].line), (EditState::Unplaced, None));
    });
}

#[test]
fn the_live_run_stays_as_long_as_something_needs_it() {
    both(|mut t| {
        // Somebody who says nothing in the end was named while it recorded.
        t.name(13, "Bert");
        *t.engine.says.lock().unwrap() = ONLY_ONE.to_vec();
        let live = t.live;
        // The switch does not come off, so the new run waits.
        let refusing = Watched::refusing(t.db.store());
        let report = t.run_on(&refusing, &t.job());
        drop(refusing);
        let new = report.waiting.unwrap();
        assert_eq!((report.current_run, report.live_run_deleted), (live, false));
        assert!(report.note.is_some() && report.switch.is_none());
        assert_eq!(t.store().pending_run(t.m).unwrap(), Some(new));
        // The audio is done, and the meeting shows what it did.
        let folder = t.folder();
        assert!(folder.join("playback.flac").is_file());
        assert!(!folder.join("mic.wav").exists() && !folder.join("loopback.wav").exists());
        t.meet.d.reload();
        assert_eq!(t.who(13), "Bert");

        // Shown, it has nobody for the name: the live run is all there is of him.
        t.show(new);
        assert_eq!(t.unresolved_names(), ["Bert"]);
        assert!(t.store().needed_as_evidence(live).unwrap());
        let person = t.unresolved()[0].person;
        t.store().dismiss_person(t.m, person).unwrap();
        assert!(!t.store().needed_as_evidence(live).unwrap());
    });
}
