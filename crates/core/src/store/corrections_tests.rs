//! Corrections by hand that a rebuild, a Restore or a new transcription
//! loses (docs/plans/22), one test per case, each on both stores.
//!
//! The tests assert what the user sees (`get_segments`, `get_words` and the
//! speakers of the run shown), never how a correction is stored or which run
//! it is taken from. The cases with a new transcription go through
//! the post-pass itself ([`run_post_pass`], first over the recorded WAVs,
//! then from `playback.flac` as "Process again" does), so the choice of the
//! source run is part of what they check.
//!
//! An assertion that starts with "setup:" is not the case's own: it says the
//! meeting is not what the case needs.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::watched::Watched;
use super::{MemoryStore, NewMeeting, RunStore, SqliteStore, StoreResult};
use crate::audio::wav::WavSink;
use crate::engine::nemo_cli::file_events;
use crate::engine::{Engine, EngineEvent, EngineInfo, EngineWord, FileJob};
use crate::live::{remove_restored_echo, restore_echo_dropped, run_post_pass, PostPassJob};
use crate::pipeline::CancelToken;
use crate::punct::fixture::FixturePunctuator;
use crate::punct::{rebuild_run, Mark, PunctSource, RebuildWhy, WordLabel};
use crate::settings;
use crate::transcript::{
    build_transcript_channels, words_from_engine, SegmentOptions, ME_LABEL, UNKNOWN_LABEL,
};
use crate::types::{
    Channel, EchoDroppedWord, JobId, Meeting, MeetingId, MeetingStatus, RunId, RunKind, RunStatus,
    Source, Speaker, Word,
};

/// Runs `case` on a fresh store of each kind and fails with what each of
/// them said, so a gap in one store does not hide the other's.
fn both(case: fn(Arc<dyn RunStore>)) {
    let stores: [(&str, Arc<dyn RunStore>); 2] = [
        (
            "SqliteStore",
            Arc::new(SqliteStore::open_in_memory().unwrap()),
        ),
        ("MemoryStore", Arc::new(MemoryStore::new())),
    ];
    let mut failed = Vec::new();
    for (name, store) in stores {
        if let Err(e) = catch_unwind(AssertUnwindSafe(|| case(store))) {
            let message = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            failed.push(format!("{name}: {message}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

// ---- what is said ----------------------------------------------------------

/// The pause between two words.
const GAP_MS: u64 = 60;

/// One channel's words, one after another. Every word has a text of its own,
/// so a test names a line or a speaker by a word of theirs.
#[derive(Default)]
struct Script(Vec<EngineWord>);

impl Script {
    /// `(text, length in ms)` words by the speaker `label` ([`ME_LABEL`]:
    /// the mic, whose words carry none).
    fn say(mut self, label: &str, words: &[(&str, u64)]) -> Self {
        for (text, ms) in words {
            let t0_us = self
                .0
                .last()
                .map_or(1_000_000, |w| w.t1_us + GAP_MS * 1_000);
            self.0.push(EngineWord {
                t0_us,
                t1_us: t0_us + ms * 1_000,
                text: (*text).to_owned(),
                conf: None,
                spk: (label != ME_LABEL).then(|| label.to_owned()),
            });
        }
        self
    }

    /// Eleven seconds of talk (`<stem>0`, `<stem>1`, ...): over the 10 s
    /// under which a speaker is not matched to one of another run. The
    /// lengths differ so that two runs line up at one shift only.
    fn talk(self, label: &str, stem: &str) -> Self {
        let lengths = [
            700, 900, 620, 1_040, 800, 560, 980, 740, 860, 680, 1_000, 780, 940,
        ];
        let texts: Vec<String> = (0..lengths.len()).map(|i| format!("{stem}{i}")).collect();
        let words: Vec<(&str, u64)> = texts.iter().map(String::as_str).zip(lengths).collect();
        self.say(label, &words)
    }
}

/// Anna (label `a`) and Bob (label `b`) talk, then Anna says "ship it
/// friday", the line the user corrects.
fn two_people(a: &str, b: &str) -> Vec<EngineWord> {
    Script::default()
        .talk(a, "anna")
        .talk(b, "bob")
        .say(a, &[("ship", 400), ("it", 300), ("friday", 500)])
        .0
}

/// "mhm" by the owner of the mic, from 100 ms into the loopback word `text`.
fn mhm_during(said: &[EngineWord], text: &str) -> EngineWord {
    let word = said.iter().find(|w| w.text == text).unwrap();
    EngineWord {
        t0_us: word.t0_us + 100_000,
        text: "mhm".into(),
        spk: None,
        ..word.clone()
    }
}

/// The words `ms` later.
fn later(words: &[EngineWord], ms: u64) -> Vec<EngineWord> {
    let mut out = words.to_vec();
    for w in &mut out {
        w.t0_us += ms * 1_000;
        w.t1_us += ms * 1_000;
    }
    out
}

// ---- what the user sees and does -------------------------------------------

fn words(store: &dyn RunStore, m: MeetingId) -> Vec<Word> {
    store.get_words(m, i64::MIN, i64::MAX).unwrap()
}

/// The shown word whose text, without the marks punctuation added, is `text`.
fn word(store: &dyn RunStore, m: MeetingId, text: &str) -> Word {
    words(store, m)
        .into_iter()
        .find(|w| w.asr_text() == text)
        .unwrap_or_else(|| panic!("setup: no word {text:?} in the transcript shown"))
}

/// The lines shown, each as its words without the added marks.
fn lines(store: &dyn RunStore, m: MeetingId) -> Vec<String> {
    let words = words(store, m);
    store
        .get_segments(m, 0, u32::MAX)
        .unwrap()
        .iter()
        .map(|line| {
            words
                .iter()
                .filter(|w| w.segment_id == line.id)
                .map(Word::asr_text)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// The speaker shown for the line that holds the word `text`.
fn speaker_of(store: &dyn RunStore, m: MeetingId, text: &str) -> Speaker {
    let line = word(store, m, text).segment_id;
    let shown = store
        .get_segments(m, 0, u32::MAX)
        .unwrap()
        .into_iter()
        .find(|s| s.id == line)
        .unwrap()
        .speaker_id;
    let run = store.get_meeting(m).unwrap().current_run.unwrap().id;
    store
        .run_speakers(run)
        .unwrap()
        .into_iter()
        .find(|s| s.id == shown)
        .unwrap()
}

/// The name the user gave the speaker of the word `text`, if any.
fn name_of(store: &dyn RunStore, m: MeetingId, text: &str) -> Option<String> {
    speaker_of(store, m, text).display_name
}

/// The speakers listed under `name`, each as their words in time order; a
/// talk is shortened to `<stem>*`.
fn named(store: &dyn RunStore, m: MeetingId, name: &str) -> Vec<String> {
    let words = words(store, m);
    let lines = store.get_segments(m, 0, u32::MAX).unwrap();
    let speakers = store.get_meeting(m).unwrap().speakers;
    speakers
        .iter()
        .filter(|s| s.merged_into.is_none() && s.display_name.as_deref() == Some(name))
        .map(|s| {
            let theirs = |w: &&Word| {
                lines
                    .iter()
                    .any(|l| l.id == w.segment_id && l.speaker_id == s.id)
            };
            let mut said: Vec<String> = words
                .iter()
                .filter(theirs)
                .map(|w| {
                    let text = w.asr_text();
                    let stem = text.trim_end_matches(|c: char| c.is_ascii_digit());
                    let mark = if stem == text { "" } else { "*" };
                    format!("{stem}{mark}")
                })
                .collect();
            said.dedup();
            said.join(" ")
        })
        .collect()
}

/// Names the speaker of the word `text` (blank: clears the name).
fn name(store: &dyn RunStore, m: MeetingId, text: &str, name: &str) {
    let speaker = speaker_of(store, m, text).id;
    store.rename_speaker(speaker, name, None).unwrap();
}

/// Moves the line of the word `text` to the speaker of the word `to`.
fn move_line(store: &dyn RunStore, m: MeetingId, text: &str, to: &str) {
    let to = speaker_of(store, m, to).id;
    store
        .reassign_segment(word(store, m, text).segment_id, to)
        .unwrap();
}

/// Splits a line before the word `text`; both halves keep the speaker.
fn split_before(store: &dyn RunStore, m: MeetingId, text: &str) {
    let w = word(store, m, text);
    store.split_segment(w.segment_id, w.id).unwrap();
}

// ---- meetings --------------------------------------------------------------

fn new_meeting(store: &dyn RunStore, status: MeetingStatus) -> Meeting {
    store
        .create_meeting(NewMeeting {
            title: "Corrections".into(),
            source: Source::Live,
            source_path: None,
            language: "en".into(),
            diarize_mic: false,
            started_at: 1_791_000_000_000,
            status,
        })
        .unwrap()
}

/// A finished meeting that shows a post-pass run with these loopback words;
/// one mic word ("echo") was removed from it as echo. No audio: for what
/// works on the stored words.
fn finished(store: &dyn RunStore, loopback: &[EngineWord]) -> MeetingId {
    let m = new_meeting(store, MeetingStatus::Done).id;
    let run = store
        .create_run(
            m,
            RunKind::PostPass,
            serde_json::json!({
                "runtime": "fake 1",
                "echo": {"coupled": true, "dropped": 1, "mode": "auto"},
                "punctuation": {"applied": false, "reason": "no_model"},
            }),
        )
        .unwrap()
        .id;
    let words = words_from_engine(Channel::Loopback, loopback, UNKNOWN_LABEL);
    let transcript =
        build_transcript_channels(vec![(Channel::Loopback, words)], &SegmentOptions::default());
    store.insert_transcript(run, &transcript).unwrap();
    let echo = EchoDroppedWord {
        start_ms: 1_080,
        end_ms: 1_300,
        text: "echo".into(),
        coefficient: 0.8,
        reason: None,
    };
    store.set_echo_dropped(run, &[echo]).unwrap();
    store.finish_run(run, RunStatus::Done).unwrap();
    store.set_current_run(m, run).unwrap();
    m
}

/// A file engine that hears these words.
struct Hears {
    loopback: Vec<EngineWord>,
    mic: Vec<EngineWord>,
}

impl Engine for Hears {
    fn transcribe_file(&self, job: FileJob) -> crate::error::Result<Receiver<EngineEvent>> {
        let (tx, rx) = channel();
        let mic = job.wav_path.file_name().is_some_and(|n| n == "mic.wav");
        let words = if mic { &self.mic } else { &self.loopback };
        for event in file_events(
            &job.job_id,
            Channel::Source,
            words.clone(),
            0,
            Duration::from_millis(1),
            Vec::new(),
        ) {
            tx.send(event).unwrap();
        }
        Ok(rx)
    }
    fn cancel(&self, _: JobId) {}
    fn info(&self) -> EngineInfo {
        EngineInfo {
            runtime: "fake 1".into(),
            ..Default::default()
        }
    }
}

/// A recorded meeting with its audio; the live run is kept.
struct Recorded {
    store: Arc<dyn RunStore>,
    data_root: tempfile::TempDir,
    m: MeetingId,
    folder: PathBuf,
    live: RunId,
    /// What is said on the mic, the same on every run.
    mic: Vec<EngineWord>,
}

/// A meeting as Stop leaves it: the live run with these loopback words is
/// shown, the WAVs (longer than the words) wait for the post-pass. Nothing
/// is said on the mic.
fn recorded(store: Arc<dyn RunStore>, live: &[EngineWord]) -> Recorded {
    recorded_with_mic(store, live, Vec::new())
}

/// [`recorded`], with these words on the mic.
fn recorded_with_mic(
    store: Arc<dyn RunStore>,
    live: &[EngineWord],
    mic: Vec<EngineWord>,
) -> Recorded {
    store.set_setting(settings::ECHO_MODE, "off").unwrap();
    let meeting = new_meeting(&*store, MeetingStatus::Processing);
    let m = meeting.id;
    let ms = (live.last().unwrap().t1_us / 1_000 + 1_000) as i64;
    store
        .finish_meeting(m, meeting.started_at + ms, ms)
        .unwrap();
    let run = store
        .create_run(
            m,
            RunKind::Live,
            serde_json::json!({"runtime": "fake live"}),
        )
        .unwrap()
        .id;
    for (channel, words) in [(Channel::Loopback, live), (Channel::Mic, &mic)] {
        store
            .append_live_utterance(run, channel, 0, 0, words)
            .unwrap();
    }
    store
        .materialise_live_run(run, &SegmentOptions::default())
        .unwrap();
    store.finish_run(run, RunStatus::Done).unwrap();
    store.set_current_run(m, run).unwrap();
    let data_root = tempfile::tempdir().unwrap();
    let folder = data_root.path().join("audio").join(&meeting.uid);
    for wav in ["mic.wav", "loopback.wav"] {
        let mut w = WavSink::create(&folder.join(wav)).unwrap();
        w.write(&vec![100i16; ms as usize * 16]).unwrap();
        w.finalize().unwrap();
    }
    Recorded {
        store,
        data_root,
        m,
        folder,
        live: run,
        mic,
    }
}

impl Recorded {
    /// A new transcription in which the file engine hears `words`: the first
    /// time the post-pass after Stop, over the WAVs; then "Process again",
    /// from the FLAC the first one made. The new run is shown.
    fn transcribe(&self, words: &[EngineWord]) {
        self.transcribe_through(&*self.store, words);
    }

    /// [`Recorded::transcribe`], the post-pass working on `store` (a wrapper
    /// of the meeting's store).
    fn transcribe_through(&self, store: &dyn RunStore, words: &[EngineWord]) {
        let before = store.get_meeting(self.m).unwrap().current_run.unwrap().id;
        store
            .set_meeting_status(self.m, MeetingStatus::Processing)
            .unwrap();
        let job = PostPassJob {
            job_id: JobId::new(),
            meeting: self.m,
            live_run: self.live,
            data_root: self.data_root.path().to_path_buf(),
            folder: self.folder.clone(),
            language: "en".into(),
            diarize_mic: false,
            transcribe: true,
            keep_live_runs: true,
            segment: SegmentOptions::default(),
            punct: PunctSource::None,
            from_flac: self.folder.join("playback.flac").is_file(),
        };
        let engine = Hears {
            loopback: words.to_vec(),
            mic: self.mic.clone(),
        };
        run_post_pass(store, &engine, &job, &CancelToken::default(), &|_| {}).unwrap();
        let shown = store.get_meeting(self.m).unwrap().current_run.unwrap();
        assert!(
            shown.id != before && shown.kind == RunKind::PostPass,
            "setup: the new transcription is shown"
        );
    }
}

// ---- A: a split that keeps the speaker -------------------------------------

/// One line of six words, 60 ms apart, so nothing else splits it.
fn one_line() -> Vec<EngineWord> {
    let words = ["we", "are", "ready", "let", "us", "start"].map(|w| (w, 300));
    Script::default().say("spk_0", &words).0
}

const SPLIT: [&str; 2] = ["we are ready", "let us start"];

/// Adds or removes punctuation (a period after "start").
fn punctuate(store: &dyn RunStore, m: MeetingId, why: RebuildWhy) {
    let model = PunctSource::factory(|| FixturePunctuator::marks(&[("start", Mark::Period)]));
    rebuild_run(store, &model, m, why, &|| false).unwrap();
    let want = match why {
        RebuildWhy::Add => "start.",
        RebuildWhy::Remove => "start",
    };
    assert_eq!(
        word(store, m, "start").text,
        want,
        "setup: punctuation {why:?}"
    );
}

#[test]
fn a1_a_split_line_stays_split_when_punctuation_is_added() {
    both(|store| {
        let m = finished(&*store, &one_line());
        split_before(&*store, m, "let");
        assert_eq!(lines(&*store, m), SPLIT, "setup: the line is split");
        punctuate(&*store, m, RebuildWhy::Add);
        assert_eq!(
            lines(&*store, m),
            SPLIT,
            "the line the user split is one line again after Add punctuation"
        );
    });
}

#[test]
fn a2_a_split_line_stays_split_when_punctuation_is_removed() {
    both(|store| {
        let m = finished(&*store, &one_line());
        punctuate(&*store, m, RebuildWhy::Add);
        split_before(&*store, m, "let");
        assert_eq!(lines(&*store, m), SPLIT, "setup: the line is split");
        punctuate(&*store, m, RebuildWhy::Remove);
        assert_eq!(
            lines(&*store, m),
            SPLIT,
            "the line the user split is one line again after Remove punctuation"
        );
    });
}

#[test]
fn a3_a_split_line_stays_split_on_a_new_transcription() {
    both(|store| {
        // The same words at the same times and labels on every run.
        let said = two_people("spk_0", "spk_1");
        let r = recorded(Arc::clone(&store), &said);
        r.transcribe(&said);
        split_before(&*store, r.m, "it");
        let split = lines(&*store, r.m);
        assert_eq!(
            split[2..],
            ["ship", "it friday"],
            "setup: the line is split"
        );
        r.transcribe(&said);
        assert_eq!(
            lines(&*store, r.m)[2..],
            split[2..],
            "the line the user split is one line again after Process again"
        );
    });
}

// ---- C: a moved line on a new transcription --------------------------------

/// How much earlier the file engine puts every word than the live one (80
/// to 190 ms, docs/research/12, "Word times").
const EARLIER_MS: u64 = 150;

/// The move is made on the finished transcript, so its times are on that
/// clock, but it is replayed as if they were the live run's: 150 ms too
/// early once more, on a run that has the finished one's clock. Words belong
/// to a moved range by their midpoint, so short words at its edges tell:
/// - "it", the line's last word, is 100 ms long: its midpoint is 50 ms
///   before the line's end, past the end moved 150 ms back. It is left
///   behind (as is any last word of 300 ms or less).
/// - "go", Anna's last word before the line, is 100 ms long and ends 60 ms
///   before it: its midpoint is 110 ms before the line's start, inside the
///   range that starts 150 ms early. It is taken along.
///
/// The other words are long enough to stay on their side (engine words are
/// 80 ms long in the median, so real lines have many such edges). Labels and
/// names are the same on every run; only the clock differs.
#[test]
fn c1_a_move_on_the_finished_transcript_covers_the_same_words_again() {
    both(|store| {
        const BOB: [&str; 1] = ["yes let us do it bob*"];
        let said = Script::default()
            .talk("spk_2", "carol")
            .talk("spk_0", "anna")
            .say("spk_0", &[("go", 100)])
            .say(
                "spk_2",
                &[
                    ("yes", 300),
                    ("let", 250),
                    ("us", 200),
                    ("do", 350),
                    ("it", 100),
                ],
            )
            .talk("spk_1", "bob")
            .0;
        let r = recorded(Arc::clone(&store), &later(&said, EARLIER_MS));
        for (word, who) in [("anna0", "Anna"), ("bob0", "Bob"), ("carol0", "Carol")] {
            name(&*store, r.m, word, who);
        }
        r.transcribe(&said);
        // Carol's line goes to Bob.
        move_line(&*store, r.m, "yes", "bob0");
        assert_eq!(named(&*store, r.m, "Bob"), BOB, "setup: the line is Bob's");
        r.transcribe(&said);
        assert_eq!(
            named(&*store, r.m, "Bob"),
            BOB,
            "Bob has other words than the ones the user gave him"
        );
    });
}

/// The move names its target by the finished run's label (`spk_0`, Bob
/// there), which is looked up among the live run's labels, where `spk_0` is
/// Anna: the line goes back to her. Nobody has a name, and every run has the
/// same words at the same times.
#[test]
fn c2_a_move_to_an_unnamed_speaker_does_not_follow_the_live_label() {
    both(|store| {
        let r = recorded(Arc::clone(&store), &two_people("spk_0", "spk_1"));
        // The other way round, as the file engine counts speakers on its own.
        let said = two_people("spk_1", "spk_0");
        r.transcribe(&said);
        let holder = || {
            let id = |w| speaker_of(&*store, r.m, w).id;
            let (line, anna, bob) = (id("ship"), id("anna0"), id("bob0"));
            assert_ne!(anna, bob, "setup: Anna and Bob are two speakers");
            match line {
                l if l == bob => "the speaker it was given to",
                l if l == anna => "the speaker it was taken from",
                _ => "a speaker of its own",
            }
        };
        move_line(&*store, r.m, "ship", "bob0");
        assert_eq!(holder(), "the speaker it was given to", "setup");
        r.transcribe(&said);
        assert_eq!(
            holder(),
            "the speaker it was given to",
            "the moved line is with someone else after Process again"
        );
    });
}

/// The move remembers its target by the name of that moment, "Bob", which
/// nobody has after the rename: the line goes to a new speaker "Bob". Move
/// and rename are both made on the live run, the run the names come from
/// today; on the finished one the new name is lost as well (F2) and hides
/// this. (`carry_over_user_speaker` in `store_conformance.rs` pins the old
/// behaviour.)
#[test]
fn c3_a_moved_line_follows_its_speaker_through_a_rename() {
    both(|store| {
        let said = two_people("spk_0", "spk_1");
        let r = recorded(Arc::clone(&store), &said);
        name(&*store, r.m, "anna0", "Anna");
        name(&*store, r.m, "bob0", "Bob");
        move_line(&*store, r.m, "ship", "bob0");
        name(&*store, r.m, "bob0", "Robert");
        assert_eq!(
            name_of(&*store, r.m, "ship").as_deref(),
            Some("Robert"),
            "setup: the line is Robert's"
        );
        r.transcribe(&said);
        assert_eq!(
            name_of(&*store, r.m, "bob0").as_deref(),
            Some("Robert"),
            "setup: the new name came along"
        );
        assert_eq!(
            name_of(&*store, r.m, "ship").as_deref(),
            Some("Robert"),
            "the line moved to Bob, now Robert, is not Robert's after a new transcription"
        );
    });
}

// ---- D: a move while a rebuild runs ----------------------------------------

/// The rebuild has read the words when the user moves the line, and only
/// checks that the run it read is still shown: it is, so the copy without
/// the move replaces it. A correction made meanwhile is no reason to refuse
/// the switch: the user gets both.
#[test]
fn d_a_line_moved_while_punctuation_is_added_keeps_its_new_speaker() {
    both(|store| {
        let said = Script::default()
            .say("spk_0", &[("so", 300), ("what", 300), ("now", 300)])
            .say("spk_1", &[("ship", 300), ("it", 300), ("friday", 300)])
            .say("spk_0", &[("good", 300)])
            .say("spk_1", &[("bye", 300)])
            .0;
        let m = finished(&*store, &said);
        name(&*store, m, "so", "Anna");
        name(&*store, m, "ship", "Bob");
        let line = word(&*store, m, "ship").segment_id;
        let anna = speaker_of(&*store, m, "so").id;
        // The model is at work: the user moves Bob's line to Anna, once. A
        // panic in here would be taken for the model's, so the result is
        // checked after.
        let moved: Arc<Mutex<Option<StoreResult<()>>>> = Arc::default();
        let hand = (Arc::clone(&store), Arc::clone(&moved));
        let model = PunctSource::factory(move || {
            let (store, moved) = hand.clone();
            FixturePunctuator::new(move |words, _| {
                moved
                    .lock()
                    .unwrap()
                    .get_or_insert_with(|| store.reassign_segment(line, anna));
                let label = |w: &&str| match *w {
                    "friday" => WordLabel::post(Mark::Period),
                    _ => WordLabel::KEEP,
                };
                Ok(words.iter().map(label).collect())
            })
        });
        let result = rebuild_run(&*store, &model, m, RebuildWhy::Add, &|| false);
        assert_eq!(
            *moved.lock().unwrap(),
            Some(Ok(())),
            "setup: the line was moved while the model ran"
        );
        if let Err(e) = result {
            panic!("Add punctuation gave up because a line was moved meanwhile: {e}");
        }
        assert_eq!(
            (
                name_of(&*store, m, "ship").as_deref(),
                word(&*store, m, "friday").text.as_str()
            ),
            (Some("Anna"), "friday."),
            "the line moved to Anna while punctuation was being added is not hers, or has no period"
        );
    });
}

// ---- E: corrections made while echo words are restored ---------------------

/// Whether the echo word is in the transcript shown.
fn has_echo(store: &dyn RunStore, m: MeetingId) -> bool {
    words(store, m).iter().any(|w| w.text == "echo")
}

/// Puts the removed echo word back; returns the restored run.
fn restore(store: &dyn RunStore, m: MeetingId) -> RunId {
    let run = store.get_meeting(m).unwrap().current_run.unwrap().id;
    let restored = restore_echo_dropped(store, &PunctSource::None, run).unwrap();
    assert!(has_echo(store, m), "setup: the echo word is back");
    restored.run
}

/// Restores the removed echo word, lets the user work on the restored
/// transcript, and removes the echo word again.
fn restored_and_removed(store: &dyn RunStore, m: MeetingId, meanwhile: impl Fn()) {
    let restored = restore(store, m);
    meanwhile();
    remove_restored_echo(store, restored).unwrap();
    assert!(!has_echo(store, m), "setup: the echo word is gone again");
}

#[test]
fn e1_a_line_moved_on_the_restored_transcript_stays_moved_without_the_echo_words() {
    both(|store| {
        let m = finished(&*store, &two_people("spk_0", "spk_1"));
        name(&*store, m, "anna0", "Anna");
        name(&*store, m, "bob0", "Bob");
        restored_and_removed(&*store, m, || {
            move_line(&*store, m, "ship", "bob0");
            assert_eq!(
                name_of(&*store, m, "ship").as_deref(),
                Some("Bob"),
                "setup: the line is Bob's"
            );
        });
        assert_eq!(
            name_of(&*store, m, "ship").as_deref(),
            Some("Bob"),
            "the line moved to Bob is not his after \"Remove echo words again\""
        );
    });
}

#[test]
fn e2_a_name_given_on_the_restored_transcript_stays_without_the_echo_words() {
    both(|store| {
        let m = finished(&*store, &two_people("spk_0", "spk_1"));
        restored_and_removed(&*store, m, || {
            name(&*store, m, "anna0", "Anna");
            assert_eq!(
                name_of(&*store, m, "anna0").as_deref(),
                Some("Anna"),
                "setup: the speaker has a name"
            );
        });
        assert_eq!(
            name_of(&*store, m, "anna0").as_deref(),
            Some("Anna"),
            "the name given is gone after \"Remove echo words again\""
        );
    });
}

#[test]
fn e3_a_name_cleared_on_the_restored_transcript_stays_cleared_without_the_echo_words() {
    both(|store| {
        let m = finished(&*store, &two_people("spk_0", "spk_1"));
        name(&*store, m, "anna0", "Anna");
        restored_and_removed(&*store, m, || {
            assert_eq!(
                name_of(&*store, m, "anna0").as_deref(),
                Some("Anna"),
                "setup: the name came along to the restored transcript"
            );
            name(&*store, m, "anna0", "");
            assert_eq!(
                name_of(&*store, m, "anna0"),
                None,
                "setup: the name is cleared"
            );
        });
        assert_eq!(
            name_of(&*store, m, "anna0"),
            None,
            "the cleared name is back after \"Remove echo words again\""
        );
    });
}

// ---- F: names given on the finished transcript -----------------------------

#[test]
fn f1_a_name_given_on_the_finished_transcript_reaches_a_new_transcription() {
    both(|store| {
        let said = two_people("spk_0", "spk_1");
        let r = recorded(Arc::clone(&store), &said);
        r.transcribe(&said);
        name(&*store, r.m, "anna0", "Anna");
        assert_eq!(
            name_of(&*store, r.m, "anna0").as_deref(),
            Some("Anna"),
            "setup: the speaker has a name"
        );
        r.transcribe(&said);
        assert_eq!(
            name_of(&*store, r.m, "anna0").as_deref(),
            Some("Anna"),
            "the name given is gone after Process again"
        );
    });
}

#[test]
fn f2_a_name_changed_on_the_finished_transcript_wins_over_the_live_one() {
    both(|store| {
        let said = two_people("spk_0", "spk_1");
        let r = recorded(Arc::clone(&store), &said);
        name(&*store, r.m, "anna0", "Anna");
        r.transcribe(&said);
        assert_eq!(
            name_of(&*store, r.m, "anna0").as_deref(),
            Some("Anna"),
            "setup: the live name came along"
        );
        name(&*store, r.m, "anna0", "Annette");
        assert_eq!(
            name_of(&*store, r.m, "anna0").as_deref(),
            Some("Annette"),
            "setup: the name is changed"
        );
        r.transcribe(&said);
        assert_eq!(
            name_of(&*store, r.m, "anna0").as_deref(),
            Some("Annette"),
            "the changed name is not the one shown after Process again"
        );
    });
}

#[test]
fn f3_a_name_cleared_on_the_finished_transcript_does_not_come_back() {
    both(|store| {
        let said = two_people("spk_0", "spk_1");
        let r = recorded(Arc::clone(&store), &said);
        name(&*store, r.m, "anna0", "Anna");
        r.transcribe(&said);
        assert_eq!(
            name_of(&*store, r.m, "anna0").as_deref(),
            Some("Anna"),
            "setup: the live name came along"
        );
        name(&*store, r.m, "anna0", "");
        assert_eq!(
            name_of(&*store, r.m, "anna0"),
            None,
            "setup: the name is cleared"
        );
        r.transcribe(&said);
        assert_eq!(
            name_of(&*store, r.m, "anna0"),
            None,
            "the cleared name is back after Process again"
        );
    });
}

// ---- G: moves across channels, line breaks, the last moment ----------------

/// [`two_people`] on the loopback. The mic's owner says "mhm" over the line
/// "ship it friday", after a talk of their own if `talks`. Everybody has a
/// name from the live run on.
fn with_owner(store: Arc<dyn RunStore>, talks: bool) -> (Recorded, Vec<EngineWord>) {
    let said = two_people("spk_0", "spk_1");
    let mut mic = Script::default();
    if talks {
        mic = mic.talk(ME_LABEL, "owner");
    }
    mic.0.push(mhm_during(&said, "it"));
    let r = recorded_with_mic(store, &said, mic.0);
    for (word, who) in [("anna0", "Anna"), ("bob0", "Bob"), ("mhm", "Owner")] {
        name(&*r.store, r.m, word, who);
    }
    (r, said)
}

/// Both moves are of a line recorded on the loopback, also the second one,
/// made while the line was the mic owner's: the "mhm" on the mic between the
/// line's two times is not part of it. Only the last target counts, so the
/// first leaves no second "Owner" behind.
#[test]
fn g1_a_line_moved_on_from_the_mic_owner_leaves_their_own_words_alone() {
    both(|store| {
        let (r, said) = with_owner(Arc::clone(&store), true);
        r.transcribe(&said);
        move_line(&*store, r.m, "ship", "mhm");
        move_line(&*store, r.m, "ship", "bob0");
        let shown = || {
            let of = |who| named(&*store, r.m, who);
            [("Bob", of("Bob")), ("Owner", of("Owner"))]
        };
        let want = [
            ("Bob", vec!["bob* ship it friday".to_owned()]),
            ("Owner", vec!["owner* mhm".to_owned()]),
        ];
        assert_eq!(shown(), want, "setup: the line is Bob's");
        r.transcribe(&said);
        assert_eq!(
            shown(),
            want,
            "after Process again Bob does not have the line he was given, or the mic's owner lost words"
        );
    });
}

/// The target "Owner" is looked for on the line's own channel only, where
/// nobody has that name, so a second "Owner" is made there.
#[test]
fn g2_a_line_moved_to_the_mic_owner_does_not_make_a_second_one() {
    both(|store| {
        const OWNER: [&str; 1] = ["owner* ship it mhm friday"];
        let (r, said) = with_owner(Arc::clone(&store), true);
        r.transcribe(&said);
        move_line(&*store, r.m, "ship", "mhm");
        assert_eq!(
            named(&*store, r.m, "Owner"),
            OWNER,
            "setup: the line is the owner's"
        );
        r.transcribe(&said);
        assert_eq!(
            named(&*store, r.m, "Owner"),
            OWNER,
            "the mic's owner is not one speaker with the moved line after Process again"
        );
    });
}

/// The moved line counts as the owner's talk on the mic when people are
/// matched. Of an owner who only said "mhm" the new run then has too little
/// of that talk: the name goes to nobody, and the line to a new "Owner" on
/// the loopback. The move is made on the live run, the run people are
/// matched from today.
#[test]
fn g2_the_mic_owner_keeps_the_name_when_given_a_line() {
    both(|store| {
        const OWNER: [&str; 1] = ["ship it mhm friday"];
        let (r, said) = with_owner(Arc::clone(&store), false);
        move_line(&*store, r.m, "ship", "mhm");
        assert_eq!(
            named(&*store, r.m, "Owner"),
            OWNER,
            "setup: the line is the owner's"
        );
        r.transcribe(&said);
        assert_eq!(
            (named(&*store, r.m, "Owner"), name_of(&*store, r.m, "mhm")),
            (vec![OWNER[0].to_owned()], Some("Owner".to_owned())),
            "the mic's owner lost the name or the moved line after a new transcription"
        );
    });
}

/// Restore again starts from the transcript without the echo words and
/// deletes the restored one the name was given on.
#[test]
fn g3_a_name_given_on_the_restored_transcript_is_there_after_restore_again() {
    both(|store| {
        let m = finished(&*store, &two_people("spk_0", "spk_1"));
        restored_and_removed(&*store, m, || name(&*store, m, "anna0", "Anna"));
        restore(&*store, m);
        assert_eq!(
            name_of(&*store, m, "anna0").as_deref(),
            Some("Anna"),
            "the name given on the restored transcript is gone after Restore again"
        );
    });
}

#[test]
fn g3_a_line_moved_on_the_restored_transcript_stays_moved_after_restore_again() {
    both(|store| {
        let m = finished(&*store, &two_people("spk_0", "spk_1"));
        name(&*store, m, "anna0", "Anna");
        name(&*store, m, "bob0", "Bob");
        restored_and_removed(&*store, m, || move_line(&*store, m, "ship", "bob0"));
        restore(&*store, m);
        assert_eq!(
            name_of(&*store, m, "ship").as_deref(),
            Some("Bob"),
            "the line moved to Bob is not his after Restore again"
        );
    });
}

/// Moving a line between two lines of its new speaker leaves three lines.
/// The rebuild cuts lines again from the words alone and sees one speaker
/// without a pause.
#[test]
fn g4_a_moved_line_stays_a_line_when_punctuation_is_added() {
    both(|store| {
        const LINES: [&str; 3] = ["we are ready", "let us", "start"];
        let said = Script::default()
            .say("spk_0", &[("we", 300), ("are", 300), ("ready", 300)])
            .say("spk_1", &[("let", 300), ("us", 300)])
            .say("spk_0", &[("start", 300)])
            .0;
        let m = finished(&*store, &said);
        move_line(&*store, m, "let", "we");
        assert_eq!(lines(&*store, m), LINES, "setup: three lines");
        punctuate(&*store, m, RebuildWhy::Add);
        assert_eq!(
            lines(&*store, m),
            LINES,
            "the moved line and its neighbours are one line after Add punctuation"
        );
    });
}

/// The new transcription hears neither the moved line nor the person it was
/// given to, who said one word. The target is made before the words are
/// looked for. Read from the meeting's speaker list, which is what the
/// screen shows: a row the list leaves out is fine.
#[test]
fn g5_a_move_without_its_words_leaves_no_empty_speaker() {
    both(|store| {
        let heard = Script::default()
            .talk("spk_0", "anna")
            .talk("spk_1", "bob")
            .0;
        let mut said = Script(heard.clone());
        said = said.say("spk_2", &[("yes", 300)]);
        said = said.say("spk_0", &[("ship", 400), ("it", 300), ("friday", 500)]);
        let empty_speakers = |target: &str| -> Vec<String> {
            let r = recorded(Arc::clone(&store), &said.0);
            for (word, who) in [("anna0", "Anna"), ("bob0", "Bob"), ("yes", target)] {
                name(&*store, r.m, word, who);
            }
            r.transcribe(&said.0);
            move_line(&*store, r.m, "ship", "yes");
            r.transcribe(&heard);
            let speakers = store.get_meeting(r.m).unwrap().speakers;
            speakers
                .into_iter()
                .filter(|s| s.segment_count == 0)
                .map(|s| s.name)
                .collect()
        };
        assert_eq!(
            [empty_speakers(""), empty_speakers("Carol")],
            [Vec::<String>::new(), Vec::new()],
            "speakers without a line are listed after Process again (the move went to somebody without a name, then to Carol)"
        );
    });
}

/// What the user does at the last moment of the post-pass after Stop, when
/// names and moves are already carried over and the live transcript is still
/// on screen: `hand` runs right before the new run is shown.
fn at_the_last_moment(r: &Recorded, words: &[EngineWord], hand: impl FnOnce() + Send) {
    let hand = Mutex::new(Some(hand));
    let store = Watched::new(&*r.store, |write| {
        if ["set_current_run", "activate", "complete_run"].contains(&write) {
            // Not while it is locked: the hand writes, too.
            let hand = hand.lock().unwrap().take();
            if let Some(hand) = hand {
                hand();
            }
        }
        Ok(())
    });
    r.transcribe_through(&store, words);
    drop(store);
    let came = hand.lock().unwrap().is_none();
    assert!(came, "setup: the user acted before the switch");
}

#[test]
fn g6_a_name_given_at_the_last_moment_of_the_post_pass_is_kept() {
    both(|store| {
        let said = two_people("spk_0", "spk_1");
        let r = recorded(Arc::clone(&store), &said);
        let (s, m) = (Arc::clone(&store), r.m);
        at_the_last_moment(&r, &said, move || name(&*s, m, "anna0", "Anna"));
        assert_eq!(
            name_of(&*store, m, "anna0").as_deref(),
            Some("Anna"),
            "the name given right before the finished transcript was shown is gone"
        );
    });
}

#[test]
fn g6_a_line_moved_at_the_last_moment_of_the_post_pass_stays_moved() {
    both(|store| {
        let said = two_people("spk_0", "spk_1");
        let r = recorded(Arc::clone(&store), &said);
        let (s, m) = (Arc::clone(&store), r.m);
        name(&*store, m, "anna0", "Anna");
        name(&*store, m, "bob0", "Bob");
        at_the_last_moment(&r, &said, move || move_line(&*s, m, "ship", "bob0"));
        assert_eq!(
            name_of(&*store, m, "ship").as_deref(),
            Some("Bob"),
            "the line moved to Bob right before the finished transcript was shown is not his"
        );
    });
}
