//! Changing the run shown (`store::switch`, `store::names`), each case on both
//! stores: what the user did to a meeting is there on every run it shows
//! after that, or in Review.
//!
//! The meetings here are made of [`Talk`]: at the same second the same word is
//! said, so a new transcription has it too, whoever it hears.

use std::collections::{BTreeMap, BTreeSet};

use super::commands_tests::{
    assert_built, both as both_desks, logged, old_move, retyped, Db, Desk, Dice, FailAfter, Screen,
};
use super::corrections::{CorrectionBackend, EditRow, GivenName, SpeakerRow};
use super::{
    names, switch, Activation, Completion, Expect, NewMeeting, NewSegment, NewSpeaker,
    NewTranscript, NewWord, NotShown, Operation, RunStore, SqliteStore, Store, StoreError,
    StoreResult, SwitchReport,
};
use crate::corrections::{ClosedBy, Reason};
use crate::types::{
    Channel, EditKind, EditState, MeetingId, MeetingStatus, RunId, RunKind, RunStatus, Source,
    Speaker, SpeakerId,
};
use crate::views::{Corrected, Correction, MoveTarget, Refusal, ShownAt, UnresolvedName};

use Channel::{Loopback, Mic};
use Operation::{EchoRestore, PostPass, ProcessAgain, PromoteLive, Punctuate, Unpunctuate};

// ---- what is said ------------------------------------------------------------------

/// A line: its channel, its speaker, and from which second to which.
pub(super) type Talk = (Channel, &'static str, i64, i64);

/// The word of a channel at a time. There are two in each second.
pub(super) fn word_at(channel: Channel, half_seconds: i64) -> String {
    let stem = if channel == Mic { "m" } else { "w" };
    format!("{stem}{half_seconds}")
}

pub(super) fn talk(lines: &[Talk]) -> NewTranscript {
    spoken_later(lines, 0)
}

/// The same with every word `ms` later.
pub(super) fn spoken_later(lines: &[Talk], ms: i64) -> NewTranscript {
    let mut out = NewTranscript::default();
    for &(channel, label, from, to) in lines {
        let same = |s: &NewSpeaker| (s.channel, s.engine_label.as_str()) == (channel, label);
        let speaker = out.speakers.iter().position(same).unwrap_or_else(|| {
            out.speakers.push(NewSpeaker {
                channel,
                engine_label: label.into(),
                display_name: None,
                color: None,
                needs_review: false,
            });
            out.speakers.len() - 1
        });
        let words: Vec<i64> = (2 * from..2 * to).collect();
        let texts: Vec<String> = words.iter().map(|n| word_at(channel, *n)).collect();
        for (n, text) in words.iter().zip(&texts) {
            out.words.push(NewWord {
                segment: out.segments.len(),
                start_ms: 500 * n + ms,
                end_ms: 500 * n + 450 + ms,
                text: text.clone(),
                confidence: Some(0.9),
                raw_label: Some(label.into()),
                margin: None,
                overlap: false,
                raw_text: None,
            });
        }
        out.segments.push(NewSegment {
            speaker,
            channel: None,
            start_ms: 1_000 * from + ms,
            end_ms: 1_000 * to - 50 + ms,
            text: texts.join(" "),
        });
    }
    out
}

/// Two on the loopback who talk long enough to be found again, and "me".
pub(super) const TWO: [Talk; 6] = [
    (Loopback, "spk_0", 0, 12),
    (Loopback, "spk_1", 12, 24),
    (Mic, "me", 24, 27),
    (Loopback, "spk_0", 27, 30),
    (Loopback, "spk_1", 30, 33),
    (Loopback, "spk_0", 33, 36),
];

/// The same talk, the labels the other way round.
pub(super) const SWAPPED: [Talk; 6] = [
    (Loopback, "spk_1", 0, 12),
    (Loopback, "spk_0", 12, 24),
    (Mic, "me", 24, 27),
    (Loopback, "spk_1", 27, 30),
    (Loopback, "spk_0", 30, 33),
    (Loopback, "spk_1", 33, 36),
];

/// Only the first of the two is there.
pub(super) const ONLY_ONE: [Talk; 5] = [
    (Loopback, "spk_0", 0, 12),
    (Loopback, "spk_0", 24, 30),
    (Mic, "me", 24, 27),
    (Loopback, "spk_0", 30, 33),
    (Loopback, "spk_0", 33, 36),
];
/// The same with the other one.
const ONE_LEFT: [Talk; 6] = [
    ONLY_ONE[0],
    (Loopback, "spk_1", 12, 24),
    ONLY_ONE[1],
    ONLY_ONE[2],
    ONLY_ONE[3],
    ONLY_ONE[4],
];

// ---- meetings ----------------------------------------------------------------------

pub(super) fn both(case: impl Fn(Meet)) {
    both_desks(|d| case(Meet::new(d.db, &TWO)));
}

/// A meeting and its screen.
pub(super) struct Meet {
    pub d: Desk,
}

impl std::ops::Deref for Meet {
    type Target = Desk;
    fn deref(&self) -> &Desk {
        &self.d
    }
}

impl std::ops::DerefMut for Meet {
    fn deref_mut(&mut self) -> &mut Desk {
        &mut self.d
    }
}

pub(super) fn new_meeting(store: &dyn RunStore) -> MeetingId {
    let new = NewMeeting {
        title: "Switch".into(),
        source: Source::Live,
        source_path: None,
        language: "en".into(),
        diarize_mic: false,
        started_at: 1_791_000_000_000,
        status: MeetingStatus::Done,
    };
    store.create_meeting(new).unwrap().id
}

/// A run that is not shown yet and still running.
pub(super) fn add(
    store: &dyn RunStore,
    m: MeetingId,
    transcript: &NewTranscript,
    made: (Operation, Option<RunId>),
) -> RunId {
    let info = serde_json::json!({});
    let run = store.create_run(m, RunKind::PostPass, info).unwrap().id;
    store.set_run_origin(run, made.0, made.1).unwrap();
    store.insert_transcript(run, transcript).unwrap();
    run
}

impl Meet {
    pub fn new(db: Db, lines: &[Talk]) -> Self {
        let m = new_meeting(db.store());
        let run = add(db.store(), m, &talk(lines), (PostPass, None));
        db.store().finish_run(run, RunStatus::Done).unwrap();
        db.store().set_current_run(m, run).unwrap();
        Self {
            d: Desk::open(db, m, run),
        }
    }

    pub fn store(&self) -> &dyn RunStore {
        self.d.db.store()
    }

    pub fn add(&self, lines: &[Talk], made: (Operation, Option<RunId>)) -> RunId {
        let run = add(self.store(), self.m, &talk(lines), made);
        self.store().finish_run(run, RunStatus::Done).unwrap();
        run
    }

    /// Shows a run and reads the screen again.
    pub fn show(&mut self, run: RunId) -> SwitchReport {
        let before = self.screen.rev;
        let answer = self.store().activate(self.m, run, Expect::Run(self.run));
        let Activation::Shown(report) = answer.unwrap() else {
            panic!("not shown");
        };
        assert_eq!(report.rev, before + 1);
        self.d.run = run;
        self.d.reopen();
        self.no_two_rows_of_one_person();
        report
    }

    /// Another transcription.
    pub fn transcribe(&mut self, lines: &[Talk]) -> SwitchReport {
        let run = self.add(lines, (ProcessAgain, None));
        self.show(run)
    }

    /// A run of the same transcription, made from the one shown.
    pub fn rebuild(&mut self, lines: &[Talk]) -> SwitchReport {
        let run = self.add(lines, (Punctuate, Some(self.run)));
        self.show(run)
    }

    pub fn no_two_rows_of_one_person(&self) {
        let read = |b: &mut dyn CorrectionBackend| b.speakers(self.run);
        let rows = self.db.transact(self.m, read).unwrap();
        let mut persons: Vec<i64> = rows.iter().map(|s| s.person.unwrap()).collect();
        let n = persons.len();
        persons.sort_unstable();
        persons.dedup();
        assert_eq!(persons.len(), n);
    }

    // ---- what is on screen

    /// Who has the word that is said at this second.
    pub fn who(&self, second: i64) -> String {
        self.who_on(Loopback, second)
    }

    pub fn who_on(&self, channel: Channel, second: i64) -> String {
        let word = word_at(channel, 2 * second);
        let line = &self.screen.lines[self.n(&word)].0;
        line.speaker_name.clone()
    }

    /// The speaker row the line at this second has.
    pub fn row_at(&self, channel: Channel, second: i64) -> Speaker {
        let id = self.screen.lines[self.n(&word_at(channel, 2 * second))]
            .0
            .speaker_id;
        self.rows().into_iter().find(|s| s.id == id).unwrap()
    }

    pub fn at_second(&self, second: i64) -> SpeakerId {
        self.row_at(Loopback, second).id
    }

    pub fn w(&self, second: i64) -> String {
        word_at(Loopback, 2 * second)
    }

    pub fn name(&mut self, second: i64, name: &str) {
        let id = self.at_second(second);
        self.store().rename_speaker(id, name, None).unwrap();
        self.d.reload();
    }

    /// Names the speaker of a line from that line.
    pub fn name_from_line(&mut self, second: i64, name: &str) {
        let (id, line) = (self.at_second(second), self.line(&self.w(second)));
        let store = self.store();
        store.rename_speaker(id, name, Some(line)).unwrap();
        self.d.reload();
    }

    pub fn move_line(&mut self, second: i64, to: MoveTarget) {
        let change = self.d.give(&self.w(second), to);
        self.d.apply(change);
    }

    pub fn unresolved(&self) -> Vec<UnresolvedName> {
        self.store().review(self.m).unwrap().names
    }

    pub fn unresolved_names(&self) -> Vec<String> {
        self.unresolved().into_iter().map(|n| n.name).collect()
    }

    /// State and reason of every correction, and whether it is in Review.
    pub fn states(&self) -> Vec<(EditState, Option<String>)> {
        let rows = self.store().edit_runs(self.run).unwrap().into_iter();
        rows.map(|r| (r.state, r.reason)).collect()
    }
}

pub(super) fn somebody(name: &str) -> MoveTarget {
    MoveTarget::New {
        name: Some(name.into()),
    }
}

pub(super) fn is_shown(done: StoreResult<Activation>) -> bool {
    matches!(done.unwrap(), Activation::Shown(_))
}

// ---- what is expected ----------------------------------------------------------------

#[test]
fn the_first_run_is_shown_without_a_change() {
    for db in Db::each() {
        let store = db.store();
        let m = new_meeting(store);
        // The empty run of a recording that starts.
        store
            .set_meeting_status(m, MeetingStatus::Recording)
            .unwrap();
        let live = store
            .create_run(m, RunKind::Live, serde_json::json!({}))
            .unwrap()
            .id;
        assert!(is_shown(store.activate(m, live, Expect::Nothing)));
        let page = store.transcript_page(m, 0, 9).unwrap();
        assert_eq!((page.run_id, page.rev, page.total), (Some(live), 0, 0));
        // Again: nothing to do.
        let before = db.whole(m);
        store.set_current_run(m, live).unwrap();
        assert_eq!(db.whole(m), before);
    }
}

#[test]
fn another_run_than_expected_is_an_answer_and_changes_nothing() {
    both(|mut m| {
        m.name(0, "Anna");
        let (a, b) = (m.run, m.add(&SWAPPED, (ProcessAgain, None)));
        let c = m.add(&TWO, (ProcessAgain, None));
        let before = m.db.whole(m.m);
        let refused = |expect| match m.store().activate(m.m, b, expect).unwrap() {
            Activation::Refused(why) => why,
            other => panic!("{other:?}"),
        };
        assert_eq!(refused(Expect::Nothing), NotShown::Other(Some(a)));
        assert_eq!(refused(Expect::Run(c)), NotShown::Other(Some(a)));
        assert_eq!(m.db.whole(m.m), before);

        // Not while the meeting is recorded or processed, unless whatever is
        // shown may go.
        for status in [MeetingStatus::Recording, MeetingStatus::Processing] {
            m.store().set_meeting_status(m.m, status).unwrap();
            assert_eq!(refused(Expect::Run(a)), NotShown::Busy);
        }
        let other = new_meeting(m.store());
        let foreign = m.store().activate(other, b, Expect::Anything);
        assert!(matches!(foreign, Err(StoreError::Invalid(_))));
        let missing = m.store().activate(m.m, RunId(4_242), Expect::Anything);
        assert!(matches!(missing, Err(StoreError::NotFound { .. })));
        assert!(is_shown(m.store().activate(m.m, b, Expect::Anything)));
    });
}

// ---- a run of the same transcription ------------------------------------------------------

/// Everything there is, on a rebuild and back.
#[test]
fn a_rebuild_has_every_name_and_correction() {
    both(|mut m| {
        m.name_from_line(0, "Anna");
        m.name(12, "Bob");
        m.name(12, "");
        let (anna, bob) = (m.at_second(0), m.at_second(12));
        m.store().set_speaker_color(anna, "#112233").unwrap();
        m.store().mark_reviewed(bob).unwrap();
        m.reload();
        let w = |s: i64| word_at(Loopback, 2 * s);
        let edit = m.edit(&w(3), "one two three");
        m.apply(edit);
        let split = m.split(&w(15), None);
        m.apply(split);
        let split = m.split(&w(28), Some(somebody("Dana")));
        m.apply(split);
        let join = m.join(&w(30));
        m.apply(join);
        m.move_line(34, MoveTarget::Speaker(anna));
        // Somebody without a line is still offered.
        m.move_line(12, somebody("Eve"));
        m.apply(Correction::Undo);

        let (first, before) = (m.run, m.screen.plain());
        let speakers = |m: &Meet| -> Vec<_> {
            let rows = m.rows().into_iter();
            let all = rows.map(|s| {
                let times = (s.name_anchor_start_ms, s.name_anchor_end_ms);
                let named = (s.engine_label, s.display_name, s.color);
                (s.channel, named, s.needs_review, times)
            });
            let mut all: Vec<_> = all.collect();
            all.sort();
            all
        };
        let rows = speakers(&m);
        assert!(rows.iter().any(|r| r.1 .1.as_deref() == Some("Eve")));
        let report = m.rebuild(&TWO);
        assert_eq!((report.check, report.waiting, report.unresolved), (0, 0, 0));
        assert_eq!(m.screen.plain(), before);
        assert_eq!(speakers(&m), rows);

        // A change there is on the first one, too, when it is shown again.
        m.name(12, "Robert");
        let edit = m.edit(&w(18), "four five");
        m.apply(edit);
        m.apply(Correction::Undo);
        let undone = m.screen.plain();
        let edit = m.edit(&w(18), "four five");
        m.apply(edit);
        let after = m.screen.plain();
        assert_ne!(after, undone);
        m.show(first);
        assert_eq!(m.screen.plain(), after);
        assert_eq!(m.who(13), "Robert");
    });
}

#[test]
fn a_rebuild_keeps_merges_and_unmerges() {
    both(|mut m| {
        m.name(0, "Anna");
        let (anna, other) = (m.at_second(0), m.at_second(12));
        m.store().merge_speakers(other, anna).unwrap();
        m.reload();
        let edit = m.edit(&m.w(20), "typed in the merged one");
        m.apply(edit);
        let first = m.run;
        m.rebuild(&TWO);
        assert_eq!([m.who(0), m.who(31)], ["Anna", "Anna"]);
        assert_eq!(m.states(), [(EditState::Applied, None)]);

        // Taken apart on the rebuild, they are apart on the first run, too.
        let rows = m.rows();
        let merged = rows.iter().find(|s| s.merged_into.is_some()).unwrap();
        assert_eq!(merged.engine_label, "spk_1");
        m.store().unmerge_speaker(merged.id).unwrap();
        m.reload();
        m.show(first);
        assert_eq!([m.who(0), m.who(31)], ["Anna", "Speaker 2"]);
        assert!(m.rows().iter().all(|s| s.merged_into.is_none()));
    });
}

/// "me" is only there while the echo words are.
#[test]
fn restored_echo_words_get_their_speaker_back() {
    both(|mut m| {
        let first = m.run;
        let with_echo: Vec<Talk> = TWO.into_iter().chain([(Mic, "echo", 40, 43)]).collect();
        let restored = m.add(&with_echo, (EchoRestore, Some(first)));
        m.show(restored);
        let echo = m.row_at(Mic, 41).id;
        m.store().rename_speaker(echo, "Olga", None).unwrap();
        // Anna's lines are hers now.
        let anna = m.at_second(0);
        m.store().merge_speakers(anna, echo).unwrap();
        m.reload();
        m.show(first);
        assert_eq!(m.who(0), "Olga");
        assert_eq!(m.unresolved_names(), Vec::<String>::new());

        let again = m.add(&with_echo, (EchoRestore, Some(first)));
        m.show(again);
        assert_eq!([m.who(0), m.who_on(Mic, 41)], ["Olga", "Olga"]);
        assert_eq!(m.row_at(Mic, 41).engine_label, "echo");
        let olgas = m.rows().into_iter();
        let olgas = olgas.filter(|s| s.display_name.as_deref() == Some("Olga"));
        assert_eq!(olgas.filter(|s| s.merged_into.is_none()).count(), 1);
    });
}

/// Without a merge nobody needs her on the run without the echo words. She is
/// named when they are back.
#[test]
fn a_name_on_restored_echo_words_comes_back_with_them() {
    both(|mut m| {
        let first = m.run;
        let with_echo: Vec<Talk> = TWO.into_iter().chain([(Mic, "echo", 40, 43)]).collect();
        let restored = m.add(&with_echo, (EchoRestore, Some(first)));
        m.show(restored);
        let echo = m.row_at(Mic, 41).id;
        m.store().rename_speaker(echo, "Olga", None).unwrap();
        m.reload();
        m.show(first);
        assert_eq!(m.unresolved_names(), ["Olga"]);
        assert!(m.store().needed_as_evidence(restored).unwrap());
        let again = m.add(&with_echo, (EchoRestore, Some(first)));
        m.show(again);
        assert_eq!(m.who_on(Mic, 41), "Olga");
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        assert!(!m.store().needed_as_evidence(restored).unwrap());
    });
}

/// A label can have been somebody else on an earlier run. No run has two rows
/// of one person, so the second one is somebody who is them.
#[test]
fn a_person_who_is_there_already_is_not_there_twice() {
    both(|mut m| {
        m.name(0, "Anna");
        let first = m.run;
        let with_echo: Vec<Talk> = TWO.into_iter().chain([(Mic, "echo", 40, 43)]).collect();
        let earlier = m.add(&with_echo, (EchoRestore, Some(first)));
        let same_person = |b: &mut dyn CorrectionBackend| {
            let labelled = |rows: Vec<SpeakerRow>, label: &str| {
                let mut rows = rows.into_iter();
                rows.find(|s| s.speaker.engine_label == label).unwrap()
            };
            let anna = labelled(b.speakers(first)?, "spk_0");
            let mut echo = labelled(b.speakers(earlier)?, "echo");
            echo.person = anna.person;
            b.write_speaker(&echo)
        };
        m.db.transact(m.m, same_person).unwrap();
        let again = m.add(&with_echo, (EchoRestore, Some(first)));
        // This looks at the persons of all rows, too.
        m.show(again);
        assert_eq!([m.who(0), m.who_on(Mic, 41)], ["Anna", "Anna"]);
    });
}

/// Which runs are of one transcription, as they record it now and as runs from
/// before that say it.
#[test]
fn runs_made_from_another_one_are_of_its_transcription() {
    for db in Db::each() {
        let store = db.store();
        let m = new_meeting(store);
        let add =
            |info: serde_json::Value| store.create_run(m, RunKind::PostPass, info).unwrap().id;
        let none = || serde_json::json!({});
        let live = add(none());
        let again = add(none());
        let promoted = add(serde_json::json!({ "promoted_live": live.0 }));
        let old = add(serde_json::json!({
            "promoted_live": live.0, "punctuation": { "rebuilt_from": promoted.0 },
        }));
        let old_echo = add(serde_json::json!({ "echo": { "restored_from": again.0 } }));
        // What it is made from is recorded, so what it inherited says nothing.
        let punctuated = add(serde_json::json!({ "echo": { "restored_from": again.0 } }));
        store
            .set_run_origin(punctuated, Punctuate, Some(old))
            .unwrap();
        let plain = add(none());
        store
            .set_run_origin(plain, Unpunctuate, Some(punctuated))
            .unwrap();
        let processed = add(none());
        store
            .set_run_origin(processed, ProcessAgain, Some(plain))
            .unwrap();
        let of = |run: RunId| {
            let read = |b: &mut dyn CorrectionBackend| Ok(switch::transcription(&b.runs(m)?, run));
            db.transact(m, read).unwrap()
        };
        for run in [live, promoted, old, punctuated, plain] {
            assert_eq!(of(run), live);
        }
        assert_eq!([of(again), of(old_echo)], [again, again]);
        // Of all that is said there, the nearest.
        let read = |b: &mut dyn CorrectionBackend| {
            let runs = b.runs(m)?;
            let old = runs.iter().find(|r| r.id == old).unwrap();
            Ok(switch::made_from(&runs, old))
        };
        assert_eq!(db.transact(m, read).unwrap(), Some(promoted));
        assert_eq!(of(processed), processed);
        // Of the runs made from one that is gone.
        store.delete_run(live).unwrap();
        assert_eq!([of(promoted), of(plain)], [live, live]);
        let foreign = new_meeting(store);
        let foreign = store.create_run(foreign, RunKind::File, none()).unwrap().id;
        let bad = store.set_run_origin(plain, Punctuate, Some(foreign));
        assert!(matches!(bad, Err(StoreError::Invalid(_))));
    }
}

// ---- another transcription -------------------------------------------------------------------

#[test]
fn people_keep_their_names_whatever_their_labels_are() {
    both(|mut m| {
        m.name(0, "Alex");
        m.name(12, "Alex");
        let (one, two) = (m.at_second(0), m.at_second(12));
        m.store().set_speaker_color(one, "#111111").unwrap();
        m.store().set_speaker_color(two, "#222222").unwrap();
        m.reload();
        // To the second Alex, who is Robert by now.
        m.move_line(28, MoveTarget::Speaker(two));
        let report = m.transcribe(&SWAPPED);
        assert_eq!(report.matched.len(), 2);
        assert_eq!(report.shift_ms.get(&Loopback), Some(&0));
        let row = |second| {
            let s = m.row_at(Loopback, second);
            (s.engine_label, s.display_name.unwrap(), s.color.unwrap())
        };
        let is = |label: &str, color: &str| (label.to_owned(), "Alex".to_owned(), color.to_owned());
        assert_eq!(row(0), is("spk_1", "#111111"));
        assert_eq!(row(12), is("spk_0", "#222222"));
        assert_eq!(row(28), row(12));
        m.name(12, "Robert");
        m.transcribe(&TWO);
        assert_eq!(
            [m.who(0), m.who(12), m.who(28)],
            ["Alex", "Robert", "Robert"]
        );
        m.name(12, "");
        m.transcribe(&SWAPPED);
        assert_eq!([m.who(0), m.who(12)], ["Alex", "Speaker 1"]);
    });
}

/// The clocks of two transcriptions differ a little.
#[test]
fn a_name_given_from_a_line_moves_with_the_clock() {
    both(|mut m| {
        m.name_from_line(12, "Bob");
        let run = add(
            m.store(),
            m.m,
            &spoken_later(&SWAPPED, 160),
            (ProcessAgain, None),
        );
        let report = m.show(run);
        assert_eq!(report.shift_ms.get(&Loopback), Some(&160));
        let bob = m.row_at(Loopback, 12);
        assert_eq!(bob.display_name.as_deref(), Some("Bob"));
        let times = (bob.name_anchor_start_ms, bob.name_anchor_end_ms);
        assert_eq!(times, (Some(12_160), Some(24_110)));
    });
}

/// Bob's line was moved to Anna and she is named there. The model still hears
/// Bob, and he does not become Anna, whether or not the move is undone.
#[test]
fn a_name_given_on_a_moved_line_stays_with_its_speaker() {
    for undo in [false, true] {
        both(|mut m| {
            let anna = m.at_second(0);
            m.name(12, "Bob");
            m.move_line(31, MoveTarget::Speaker(anna));
            m.name_from_line(31, "Anna");
            if undo {
                m.apply(Correction::Undo);
            }
            m.transcribe(&SWAPPED);
            assert_eq!([m.who(0), m.who(12)], ["Anna", "Bob"]);
            assert_eq!(m.who(31), if undo { "Bob" } else { "Anna" });
        });
    }
}

#[test]
fn somebody_nobody_hears_any_more_has_only_the_lines_moved_to_them() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &ONE_LEFT);
        m.name(12, "Bob");
        let bob = m.at_second(12);
        m.move_line(31, MoveTarget::Speaker(bob));
        // One that will wait: nobody says these words again.
        let anna = m.at_second(0);
        m.name(0, "Anna");
        m.move_line(13, MoveTarget::Speaker(anna));
        let report = m.transcribe(&ONLY_ONE);
        assert_eq!((report.applied, report.waiting), (1, 1));
        assert_eq!([m.who(0), m.who(31)], ["Anna", "Bob"]);
        // He has a row for that line, and still nobody is sure to be him.
        let only_moved = m.row_at(Loopback, 31);
        assert!(only_moved.engine_label.starts_with("user_"));
        assert_eq!(report.created, [only_moved.id]);
        let names = m.unresolved();
        assert_eq!(names.len(), 1);
        assert_eq!(
            (names[0].name.as_str(), names[0].channel),
            ("Bob", Loopback)
        );
        assert_eq!(
            (names[0].start_ms, names[0].end_ms),
            (Some(12_000), Some(23_950))
        );
        assert_eq!(report.unresolved, 1);

        // On the next one he is there again.
        let mut back = ONE_LEFT;
        for l in back.iter_mut().filter(|l| l.0 == Loopback) {
            l.1 = if l.1 == "spk_0" { "spk_1" } else { "spk_0" };
        }
        m.transcribe(&back);
        assert_eq!([m.who(0), m.who(14), m.who(31)], ["Anna", "Anna", "Bob"]);
        let bob = m.row_at(Loopback, 31);
        assert_eq!(bob.engine_label, "spk_0");
        assert!(bob.needs_review, "found on an older run");
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

#[test]
fn a_waiting_move_makes_no_speaker() {
    both(|mut m| {
        m.name(12, "Bob");
        m.move_line(13, somebody("Dana"));
        m.transcribe(&ONLY_ONE);
        assert_eq!(m.states().len(), 1);
        assert_eq!(m.states()[0].0, EditState::Unplaced);
        let names: Vec<_> = m.rows().into_iter().map(|s| s.display_name).collect();
        assert_eq!(names, [None, None]);
        // Dana is nobody a model heard.
        assert_eq!(m.unresolved_names(), ["Bob"]);
        m.transcribe(&SWAPPED);
        assert_eq!(m.who(13), "Dana");
    });
}

/// "Ann" says little, and one transcription hears somebody without a name
/// there, whom it hears elsewhere too.
#[test]
fn a_short_speaker_can_be_somebody_without_a_name_and_come_apart_again() {
    let short = [
        (Loopback, "spk_0", 0, 14),
        (Loopback, "spk_1", 14, 17),
        (Loopback, "spk_2", 17, 30),
    ];
    let joined = [(Loopback, "spk_0", 0, 17), (Loopback, "spk_1", 17, 30)];
    both_desks(|d| {
        let mut m = Meet::new(d.db, &short);
        m.name(15, "Ann");
        let report = m.transcribe(&joined);
        assert_eq!([m.who(0), m.who(15)], ["Ann", "Ann"]);
        assert_eq!(report.needs_review, [m.at_second(0)]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        let people = m.people();
        let ann = people.iter().find(|p| p.same_as.is_some()).unwrap();
        assert_eq!(ann.name, GivenName::Set("Ann".into()));

        // Heard apart again: the name is one speaker's, the other is nobody
        // known.
        m.transcribe(&short);
        let named: Vec<_> = m
            .rows()
            .into_iter()
            .filter_map(|s| s.display_name)
            .collect();
        assert_eq!(named, ["Ann"]);
        assert_eq!([m.who(0), m.who(15)], ["Speaker 1", "Ann"]);
        assert!(m.row_at(Loopback, 15).needs_review);
    });
}

/// It is not enough that nobody has the name: the user must have done nothing
/// to the speaker.
#[test]
fn a_name_does_not_go_to_a_speaker_the_user_touched() {
    let short = [(Loopback, "spk_0", 0, 14), (Loopback, "spk_1", 14, 17)];
    let joined = [(Loopback, "spk_0", 0, 17)];
    for touch in ["#0a0a0a", "Carl", "cleared"] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &short);
            m.name(15, "Ann");
            let first = m.at_second(0);
            match touch {
                "cleared" => {
                    m.name(0, "Carl");
                    m.name(0, "");
                }
                "Carl" => m.name(0, "Carl"),
                color => m.store().set_speaker_color(first, color).unwrap(),
            }
            m.reload();
            m.transcribe(&joined);
            assert_ne!(m.who(0), "Ann", "{touch}");
            assert_eq!(m.unresolved_names(), ["Ann"], "{touch}");
        });
    }
}

/// A new transcription hears both, and they are merged again. What was
/// corrected in their lines does not wait for them, and unmerging works as
/// before. That goes for every transcription.
#[test]
fn merged_speakers_stay_merged() {
    both(|mut m| {
        m.name(0, "Anna");
        m.name(12, "Annie");
        let (anna, annie) = (m.at_second(0), m.at_second(12));
        m.store().set_speaker_color(anna, "#123456").unwrap();
        // Made before the merge, by the one who is merged.
        m.reload();
        let edit = m.edit(&m.w(20), "w24 typed in her line");
        m.apply(edit);
        m.store().merge_speakers(annie, anna).unwrap();
        m.reload();
        let edit = m.edit(&m.w(31), "w60 w61 w62 typed in the other one");
        m.apply(edit);
        let first = m.run;
        let report = m.transcribe(&SWAPPED);
        assert_eq!((report.applied, report.waiting), (2, 0));
        assert_eq!([m.who(0), m.who(12), m.who(31)], ["Anna", "Anna", "Anna"]);
        let rows = m.rows();
        let row = |label: &str| rows.iter().find(|s| s.engine_label == label).unwrap();
        let (one, other) = (row("spk_1"), row("spk_0"));
        assert_eq!((one.merged_into, other.merged_into), (None, Some(one.id)));
        assert_eq!((one.needs_review, other.needs_review), (false, false));
        assert_eq!(one.color.as_deref(), Some("#123456"));
        assert_eq!(m.unresolved_names(), Vec::<String>::new());

        m.store().unmerge_speaker(other.id).unwrap();
        m.reload();
        let apart = ["Anna", "Annie"];
        assert_eq!([m.who(0), m.who(12)], apart);
        m.transcribe(&TWO);
        assert_eq!([m.who(0), m.who(12)], apart);
        m.show(first);
        assert_eq!([m.who(0), m.who(12)], apart);
    });
}

/// Of three merged ones, the one they were merged into is not heard: whoever of
/// the others said most is that person.
#[test]
fn three_merged_speakers_are_one_without_the_first() {
    both_desks(|d| {
        let three = [
            (Loopback, "spk_0", 0, 12),
            (Loopback, "spk_1", 12, 24),
            (Loopback, "spk_2", 24, 40),
        ];
        let mut m = Meet::new(d.db, &three);
        for (second, name) in [(0, "Anna"), (12, "Bea"), (24, "Cleo")] {
            m.name(second, name);
        }
        let who = [0, 12, 24].map(|second| m.at_second(second));
        m.store().merge_speakers(who[2], who[1]).unwrap();
        m.store().merge_speakers(who[1], who[0]).unwrap();
        m.reload();
        m.transcribe(&three[1..]);
        assert_eq!([m.who(12), m.who(24)], ["Anna", "Anna"]);
        let rows = m.rows();
        let root = rows.iter().find(|s| s.merged_into.is_none()).unwrap();
        assert_eq!((rows.len(), root.engine_label.as_str()), (2, "spk_2"));
        // And with all of them again. Nobody was asked who the first one is.
        m.transcribe(&three);
        assert_eq!([m.who(12), m.who(24)], ["Anna", "Anna"]);
        assert_eq!(m.who(0), "Anna");
        let marked = m.rows().into_iter().filter(|s| s.needs_review);
        assert_eq!(
            marked.map(|s| s.engine_label).collect::<Vec<_>>(),
            ["spk_0"]
        );
        // The second one is still herself.
        let bea = m.rows().into_iter().find(|s| s.engine_label == "spk_1");
        m.store().unmerge_speaker(bea.unwrap().id).unwrap();
        m.reload();
        assert_eq!([m.who(0), m.who(12), m.who(24)], ["Anna", "Bea", "Anna"]);
    });
}

/// The transcription hears the first one's words as the other one's. Without
/// the merge that would be a surprise.
#[test]
fn a_merged_speaker_counts_as_the_other_one_for_a_correction() {
    // The line at 27 s is said by the other one now.
    let mut said = TWO;
    said[3].1 = "spk_1";
    for merge in [false, true] {
        both(|mut m| {
            let edit = m.edit(&m.w(28), "one two three four five six");
            m.apply(edit);
            if merge {
                let (one, other) = (m.at_second(0), m.at_second(12));
                m.store().merge_speakers(other, one).unwrap();
                m.reload();
            }
            m.transcribe(&said);
            let want = match merge {
                true => (EditState::Applied, None),
                false => (EditState::Unplaced, Some("speaker".to_owned())),
            };
            assert_eq!(m.states(), [want]);
            // It is stored, for the run after this one.
            m.transcribe(&said);
            let still = m.states()[0].0 == EditState::Applied;
            assert_eq!(still, merge);
        });
    }
}

#[test]
fn a_merged_speaker_who_is_gone_is_not_listed() {
    both(|mut m| {
        m.name(0, "Anna");
        m.name(12, "Annie");
        let (anna, annie) = (m.at_second(0), m.at_second(12));
        m.store().merge_speakers(annie, anna).unwrap();
        m.reload();
        m.transcribe(&ONLY_ONE);
        assert_eq!(m.who(0), "Anna");
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

// ---- names without a speaker --------------------------------------------------------------

/// Two on the loopback who are gone afterwards, both named alike.
pub(super) const THREE: [Talk; 4] = [
    (Loopback, "spk_0", 0, 14),
    (Loopback, "spk_1", 14, 17),
    (Loopback, "spk_2", 20, 23),
    (Loopback, "spk_0", 24, 27),
];
pub(super) const ONE: [Talk; 2] = [(Loopback, "spk_0", 0, 14), (Loopback, "spk_0", 24, 27)];

fn two_lost(db: Db) -> (Meet, RunId) {
    let mut m = Meet::new(db, &THREE);
    let first = m.run;
    m.name(15, "Alex");
    m.name(21, "Alex");
    m.transcribe(&ONE);
    (m, first)
}

#[test]
fn a_name_without_a_speaker_is_given_to_one() {
    both_desks(|d| {
        let (mut m, first) = two_lost(d.db);
        let lost = m.unresolved();
        let names: Vec<_> = lost.iter().map(|n| (n.name.as_str(), n.start_ms)).collect();
        assert_eq!(
            names,
            [("Alex", Some(14_000)), ("Alex", Some(20_000))],
            "one by one"
        );
        assert!(m.store().needed_as_evidence(first).unwrap());

        let to = m.at_second(0);
        let rev = m.screen.rev;
        m.store().give_person(m.m, lost[0].person, to).unwrap();
        m.reload();
        assert_eq!((m.who(0), m.screen.rev), ("Alex".to_owned(), rev + 1));
        assert_eq!(m.unresolved()[..], lost[1..]);
        // Given is given.
        let again = m.store().give_person(m.m, lost[0].person, to);
        assert!(matches!(again, Err(StoreError::Invalid(_))));
        let nobody = m.store().give_person(m.m, 4_242, to);
        assert!(matches!(nobody, Err(StoreError::NotFound { .. })));
        let elsewhere = m.store().run_speakers(first).unwrap()[0].id;
        let elsewhere = m.store().give_person(m.m, lost[1].person, elsewhere);
        assert!(matches!(elsewhere, Err(StoreError::Invalid(_))));

        m.store().dismiss_person(m.m, lost[1].person).unwrap();
        m.reload();
        assert_eq!(m.unresolved(), []);
        assert!(!m.store().needed_as_evidence(first).unwrap());
        // Nobody asks again, also when he is heard again.
        m.transcribe(&THREE);
        assert_eq!(
            [m.who(0), m.who(15), m.who(21)],
            ["Alex", "Speaker 2", "Speaker 3"]
        );
        assert_eq!(m.unresolved(), []);
    });
}

/// Lines that were moved to somebody go with them to the speaker who is that
/// one, and what waited because of it has its place.
#[test]
fn the_lines_of_a_person_go_with_them() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &THREE);
        m.name(15, "Bob");
        let bob = m.at_second(15);
        m.move_line(25, MoveTarget::Speaker(bob));
        m.transcribe(&ONE);
        assert_eq!([m.who(0), m.who(25)], ["Speaker 1", "Bob"]);
        let moved_only = m.at_second(25);
        let bob = m.unresolved()[0].person;
        let to = m.at_second(0);
        m.store().give_person(m.m, bob, to).unwrap();
        m.reload();
        assert_eq!([m.at_second(0), m.at_second(25)], [to, to]);
        assert_eq!(m.who(25), "Bob");
        // The row that was only there for the line has none, and is not listed.
        assert!(m.screen.speakers.iter().all(|s| s.id != moved_only));
        let all = m.store().all_speakers(m.m).unwrap();
        assert!(all.iter().all(|s| s.id != moved_only));
        // The next transcription has one speaker for the two.
        m.transcribe(&ONE);
        assert_eq!([m.who(0), m.who(25)], ["Bob", "Bob"]);
        m.transcribe(&THREE);
        let named: Vec<_> = m
            .rows()
            .into_iter()
            .filter_map(|s| s.display_name)
            .collect();
        assert_eq!(named, ["Bob"]);
    });
}

/// A person who was lost is not looked for on a speaker who has a name.
#[test]
fn a_lost_name_does_not_take_the_place_of_another() {
    both(|mut m| {
        m.name(12, "Bob");
        m.transcribe(&ONLY_ONE);
        assert_eq!(m.unresolved_names(), ["Bob"]);
        // Somebody new at Bob's times gets a name of their own.
        let (first, second) = (m.run, m.add(&SWAPPED, (ProcessAgain, None)));
        let anna = m.row_at(Loopback, 0).id;
        m.store().rename_speaker(anna, "Anna", None).unwrap();
        m.reload();
        let other = [
            (Loopback, "spk_0", 0, 24),
            (Mic, "me", 24, 27),
            (Loopback, "spk_0", 27, 36),
        ];
        m.transcribe(&other);
        assert_eq!(m.who(0), "Anna");
        assert_eq!(m.unresolved_names(), ["Bob"]);
        m.show(second);
        assert_eq!([m.who(0), m.who(12)], ["Anna", "Bob"]);
        assert!(!m.store().needed_as_evidence(first).unwrap());
    });
}

/// Whoever is there has no name, and their run is not the one the name was
/// seen on last.
#[test]
fn a_lost_name_that_is_found_is_looked_at() {
    both_desks(|d| {
        let anna = (Loopback, "spk_0", 0, 11);
        let mut m = Meet::new(d.db, &[anna, (Loopback, "spk_1", 12, 36)]);
        m.name(12, "Bob");
        m.transcribe(&[anna]);
        assert_eq!(m.unresolved_names(), ["Bob"]);
        assert!(!m.row_at(Loopback, 0).needs_review);
        m.transcribe(&[(Loopback, "spk_0", 0, 36)]);
        let found = m.row_at(Loopback, 0);
        assert_eq!(found.display_name.as_deref(), Some("Bob"));
        assert!(found.needs_review);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

#[test]
fn a_run_is_kept_while_something_needs_it() {
    both(|mut m| {
        m.name(12, "Bob");
        let first = m.run;
        assert!(m.store().needed_as_evidence(first).unwrap(), "it is shown");
        m.transcribe(&SWAPPED);
        assert!(!m.store().needed_as_evidence(first).unwrap());
        let second = m.run;
        m.transcribe(&ONLY_ONE);
        // Either of the two is enough.
        for run in [first, second] {
            assert!(!m.store().needed_as_evidence(run).unwrap());
        }
        m.store().delete_run(first).unwrap();
        assert!(m.store().needed_as_evidence(second).unwrap());
        let missing = m.store().needed_as_evidence(first);
        assert!(matches!(missing, Err(StoreError::NotFound { .. })));
    });
}

// ---- moves from before corrections had places ------------------------------------------------

#[test]
fn an_old_move_becomes_a_correction_on_another_transcription() {
    both(|mut m| {
        m.name(12, "Bob");
        let (anna, bob) = (m.at_second(0), m.at_second(12));
        let line = |m: &Meet, second| m.line(&m.w(second));
        let (first, second, third) = (line(&m, 28), line(&m, 31), line(&m, 34));
        let moves = [(first, bob), (second, anna), (third, bob), (third, anna)];
        let made: Vec<i64> = moves
            .into_iter()
            .map(|(line, to)| m.db.transact(m.m, |b| old_move(b, line, to)).unwrap())
            .collect();
        m.reload();
        let legacy = (EditState::Unplaced, Some("legacy".to_owned()));
        assert_eq!(m.states(), vec![legacy.clone(); 4]);
        assert!(m.review().is_empty(), "they are part of the transcript");

        // A rebuild has them already. Its words say whom the model heard.
        let mut rebuilt = talk(&[
            TWO[0],
            TWO[1],
            TWO[2],
            (Loopback, "spk_1", 27, 30),
            (Loopback, "spk_0", 30, 33),
            TWO[5],
        ]);
        for (w, heard) in rebuilt.words.iter_mut().zip(talk(&TWO).words) {
            w.raw_label = heard.raw_label;
        }
        let rebuilt = add(m.store(), m.m, &rebuilt, (Punctuate, Some(m.run)));
        m.show(rebuilt);
        assert_eq!(m.states(), vec![legacy; 4]);
        assert!(m.review().is_empty());
        assert_eq!([m.who(28), m.who(31)], ["Bob", "Speaker 1"]);

        // On another transcription each is where it was, by person. The third
        // was replaced by the fourth.
        let report = m.transcribe(&SWAPPED);
        assert_eq!((report.applied, report.waiting), (3, 0));
        let closed: Vec<_> = m.edits().into_iter().map(|e| (e.id, e.closed_by)).collect();
        let placed = Some(ClosedBy::Placed);
        let want = [None, None, placed, None];
        assert_eq!(closed, made.into_iter().zip(want).collect::<Vec<_>>());
        assert_eq!([m.who(0), m.who(12)], ["Speaker 2", "Bob"]);
        assert_eq!(
            [m.who(28), m.who(31), m.who(34)],
            ["Bob", "Speaker 2", "Speaker 2"]
        );
        // They are corrections like any other from here on.
        let transcript = m.screen.plain();
        m.rebuild(&SWAPPED);
        assert_eq!(m.screen.plain(), transcript);
    });
}

#[test]
fn an_old_move_whose_words_are_gone_waits_in_review() {
    both(|mut m| {
        let bob = m.at_second(12);
        let line = m.line(&m.w(28));
        let id = m.db.transact(m.m, |b| old_move(b, line, bob)).unwrap();
        // The transcript shown is not the one it was made on.
        let not_there = |b: &mut dyn CorrectionBackend| {
            let mut e = b.edits(m.m)?.remove(0);
            (e.start_ms, e.end_ms) = (90_000, 93_000);
            b.put_edit(&e)
        };
        m.db.transact(m.m, not_there).unwrap();
        m.reload();
        let report = m.transcribe(&SWAPPED);
        assert_eq!((report.applied, report.waiting), (0, 1));
        let items = m.review();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!((item.edit, item.kind), (id, EditKind::Reassign));
        assert_eq!((item.start_ms, item.end_ms), (90_000, 93_000));
        assert_eq!(item.reason, Some(Reason::Words));
        // It can be placed by hand like any other.
        let line = m.line(&m.w(34));
        let words = &m.screen.lines[m.n(&m.w(34))].1;
        let spot = crate::views::Spot::Words {
            from: words[0].id,
            to: words[0].id,
        };
        let place = Correction::PlaceHere {
            edit: id,
            line,
            spot,
        };
        assert_eq!(m.apply(place).review, 0);
        assert_eq!(m.who(34), m.who(12));
    });
}

/// The names of a line that was moved then do not say who is who.
#[test]
fn an_old_name_anchor_on_an_old_move_is_not_followed() {
    both(|mut m| {
        let anna = m.at_second(0);
        let line = m.line(&m.w(31));
        m.db.transact(m.m, |b| old_move(b, line, anna)).unwrap();
        m.reload();
        m.name(12, "Bob");
        m.store()
            .rename_speaker_at(anna, "Anna", 30_000, 32_950)
            .unwrap();
        m.reload();
        m.transcribe(&SWAPPED);
        assert_eq!([m.who(0), m.who(12), m.who(31)], ["Anna", "Bob", "Anna"]);
    });
}

/// Nor do its words: they are part of the transcript, under the speaker they
/// were given to.
#[test]
fn the_words_of_an_old_move_do_not_say_who_is_who() {
    let talk = |anna, bob| -> [Talk; 3] {
        [
            (Loopback, anna, 0, 11),
            (Loopback, bob, 12, 30),
            (Loopback, bob, 31, 44),
        ]
    };
    both_desks(|d| {
        let mut m = Meet::new(d.db, &talk("spk_0", "spk_1"));
        m.name(0, "Anna");
        m.name(31, "Bob");
        // Most of what Anna has now was said by Bob.
        let (anna, line) = (m.at_second(0), m.line(&m.w(12)));
        m.db.transact(m.m, |b| old_move(b, line, anna)).unwrap();
        m.reload();
        m.transcribe(&talk("spk_1", "spk_0"));
        assert_eq!([m.who(0), m.who(12), m.who(31)], ["Anna", "Anna", "Bob"]);
    });
}

// ---- reasons ------------------------------------------------------------------------------------

/// What is stored of a correction is what the rules say, also of one that was
/// never on any run that is left.
#[test]
fn stored_reasons_are_those_of_the_rules() {
    both(|mut m| {
        let edit = m.edit(&m.w(13), "typed");
        m.apply(edit);
        let split = m.split(&m.w(31), None);
        m.apply(split);
        let first = m.run;
        m.transcribe(&[ONLY_ONE[0], ONLY_ONE[2]]);
        // `check` compares every state and reason with the rules.
        assert!(m.states().iter().all(|s| s.0 == EditState::Unplaced));
        let second = m.run;
        m.store().delete_run(second).unwrap();
        m.store().set_current_run(m.m, first).unwrap();
        m.d.run = first;
        m.reopen();
        assert!(m.states().iter().all(|s| s.0 == EditState::Applied));
    });
}

/// The run shown is gone. People and corrections are looked for from what is
/// left.
#[test]
fn a_run_is_shown_after_the_one_before_was_deleted() {
    both(|mut m| {
        m.name(12, "Bob");
        let edit = m.edit(&m.w(13), "typed");
        m.apply(edit);
        let first = m.run;
        m.transcribe(&TWO);
        let second = m.run;
        let new = m.add(&SWAPPED, (ProcessAgain, None));
        m.store().delete_run(second).unwrap();
        assert!(is_shown(m.store().activate(m.m, new, Expect::Nothing)));
        m.d.run = new;
        m.reopen();
        assert_eq!(m.who(31), "Bob");
        assert_eq!(m.states(), [(EditState::Applied, None)]);
        assert!(!m.store().needed_as_evidence(first).unwrap());
    });
}

// ---- finished runs -------------------------------------------------------------------------------

impl Meet {
    pub fn status(&self, run: RunId) -> RunStatus {
        self.store().get_run(run).unwrap().status
    }

    pub fn running(&self, lines: &[Talk], made: (Operation, Option<RunId>)) -> RunId {
        add(self.store(), self.m, &talk(lines), made)
    }

    pub fn exists(&self, run: RunId) -> bool {
        self.store().get_run(run).is_ok()
    }
}

#[test]
fn a_finished_run_is_shown() {
    both(|mut m| {
        m.name(0, "Anna");
        let run = m.running(&SWAPPED, (ProcessAgain, None));
        let done = m.store().complete_run(m.m, run, Expect::Anything).unwrap();
        assert!(matches!(done, Completion::Shown(_)), "{done:?}");
        assert_eq!(m.status(run), RunStatus::Done);
        assert_eq!(m.store().pending_run(m.m).unwrap(), None);
        m.d.run = run;
        m.reopen();
        assert_eq!(m.who(0), "Anna");
        // The live run at Stop is the one that is shown already.
        let done = m.store().complete_run(m.m, run, Expect::Nothing).unwrap();
        assert!(matches!(done, Completion::Shown(_)), "{done:?}");
        assert_eq!(m.store().pending_run(m.m).unwrap(), None);
    });
}

#[test]
fn a_transcription_that_cannot_be_shown_waits() {
    both(|mut m| {
        m.name(0, "Anna");
        let shown = m.run;
        let before = m.screen.clone();
        let complete = |m: &Meet, run| m.store().complete_run(m.m, run, Expect::Nothing).unwrap();
        let first = m.running(&SWAPPED, (PostPass, None));
        let why = NotShown::Other(Some(shown));
        assert_eq!(complete(&m, first), Completion::Pending(why.clone()));
        m.reload();
        assert_eq!(m.screen, before);
        assert_eq!(m.status(first), RunStatus::Done);
        assert_eq!(m.store().pending_run(m.m).unwrap(), Some(first));
        assert!(m.store().needed_as_evidence(first).unwrap());

        // Only the newest one waits. A promoted live run is one, too.
        let second = m.running(&SWAPPED, (PromoteLive, Some(shown)));
        assert_eq!(complete(&m, second), Completion::Pending(why));
        assert!(!m.exists(first));
        assert_eq!(m.store().pending_run(m.m).unwrap(), Some(second));

        // A rebuild of what is shown leaves it alone, and so does a refusal.
        m.rebuild(&TWO);
        assert_eq!(m.store().pending_run(m.m).unwrap(), Some(second));

        // "Finish the switch."
        m.show(second);
        assert_eq!(m.store().pending_run(m.m).unwrap(), None);
        assert_eq!(m.who(0), "Speaker 2", "the labels are another's here");
    });
}

#[test]
fn a_waiting_run_goes_when_a_newer_transcription_is_shown() {
    both(|mut m| {
        let waiting = m.running(&SWAPPED, (PostPass, None));
        let done = m.store().complete_run(m.m, waiting, Expect::Nothing);
        assert!(matches!(done, Ok(Completion::Pending(_))));
        m.transcribe(&SWAPPED);
        assert!(!m.exists(waiting));
        assert_eq!(m.store().pending_run(m.m).unwrap(), None);
    });
}

#[test]
fn a_rebuild_that_came_too_late_is_deleted() {
    both(|mut m| {
        let first = m.run;
        let rebuild = |m: &Meet| m.running(&TWO, (Punctuate, Some(first)));
        let complete = |m: &Meet, run| {
            let done = m.store().complete_run(m.m, run, Expect::Run(first));
            done.unwrap()
        };
        let run = rebuild(&m);
        m.store()
            .set_meeting_status(m.m, MeetingStatus::Processing)
            .unwrap();
        assert_eq!(complete(&m, run), Completion::Deleted(NotShown::Busy));
        assert!(!m.exists(run));
        m.store()
            .set_meeting_status(m.m, MeetingStatus::Done)
            .unwrap();
        let run = rebuild(&m);
        m.transcribe(&SWAPPED);
        let why = NotShown::Other(Some(m.run));
        assert_eq!(complete(&m, run), Completion::Deleted(why));
        assert!(!m.exists(run));
        assert_eq!(m.store().pending_run(m.m).unwrap(), None);
    });
}

// ---- failures ------------------------------------------------------------------------------------

/// A meeting with a bit of everything, and a new transcription of it.
fn a_bit_of_everything(db: Db) -> (Meet, RunId) {
    let mut m = Meet::new(db, &THREE);
    m.name(0, "Anna");
    m.name(15, "Bob");
    m.name(21, "Cleo");
    let anna = m.at_second(0);
    let line = m.line(&m.w(21));
    m.db.transact(m.m, |b| old_move(b, line, anna)).unwrap();
    m.reload();
    m.move_line(15, MoveTarget::Speaker(anna));
    let split = m.split(&m.w(25), Some(somebody("Dana")));
    m.apply(split);
    let edit = m.edit(&m.w(3), "typed here");
    m.apply(edit);
    let run = m.running(&TWO, (ProcessAgain, None));
    (m, run)
}

#[test]
fn a_switch_that_fails_half_way_changes_nothing() {
    both_desks(|d| {
        let (mut m, run) = a_bit_of_everything(d.db);
        // One that waits goes too.
        let waiting = m.running(&SWAPPED, (PostPass, None));
        let newer = m.running(&TWO, (ProcessAgain, None));
        let done = m.store().complete_run(m.m, waiting, Expect::Nothing);
        assert!(matches!(done, Ok(Completion::Pending(_))));
        m.reload();
        let (id, shown) = (m.m, m.run);
        let fail = |m: &mut Meet, run: RunId| {
            m.d.run = shown;
            let before = m.db.whole(id);
            for n in 0.. {
                let go = |b: &mut dyn CorrectionBackend| {
                    let (left, once) = (n, false);
                    let mut b = FailAfter { b, left, once };
                    switch::activate(&mut b, id, run, Expect::Anything)
                };
                if m.db.transact(id, go).is_ok() {
                    m.d.run = run;
                    m.reload();
                    return n;
                }
                assert_eq!(m.db.whole(id), before, "write {n}");
            }
            unreachable!()
        };
        let writes = fail(&mut m, newer);
        assert!(writes > 10, "{writes}");
        assert!(!m.exists(waiting) && m.exists(run));
        // Back, where the lines are written anew.
        let (d, back) = (&mut m, shown);
        let before = d.db.whole(id);
        for n in 0.. {
            let go = |b: &mut dyn CorrectionBackend| {
                let (left, once) = (n, false);
                let mut b = FailAfter { b, left, once };
                switch::activate(&mut b, id, back, Expect::Anything)
            };
            if d.db.transact(id, go).is_ok() {
                assert!(n > 5, "{n}");
                break;
            }
            assert_eq!(d.db.whole(id), before, "write {n}");
        }
    });
}

#[test]
fn a_run_whose_switch_fails_is_done_and_waits() {
    both_desks(|d| {
        let (m, run) = a_bit_of_everything(d.db);
        let older = m.running(&SWAPPED, (PostPass, None));
        m.store().complete_run(m.m, older, Expect::Nothing).unwrap();
        let id = m.m;
        // One write fails and no other.
        let complete = |b: &mut dyn CorrectionBackend, left: usize| {
            let mut b = FailAfter {
                b,
                left,
                once: true,
            };
            switch::complete_run(&mut b, id, run, Expect::Anything)
        };
        let shown = |m: &Meet| {
            let speakers: Vec<_> = m.rows();
            (Screen::open(m.store(), id), m.people(), m.edits(), speakers)
        };
        let before = shown(&m);
        let whole = m.db.whole(id);
        let mut pending = 0;
        for n in 0.. {
            // Taken back to try the next one.
            let mut answer = None;
            let tried = m.db.transact(id, |b| {
                b.savepoint(id)?;
                let done = complete(b, n);
                let failed = done.is_err();
                answer = Some(done);
                if failed {
                    b.keep()?;
                    return Err(StoreError::Backend("as it would be".into()));
                }
                let states = b.runs(id)?.into_iter();
                let states: Vec<_> = states.map(|r| (r.id, r.pending)).collect();
                let speakers = b.speakers(m.run)?;
                b.take_back()?;
                Ok((states, speakers))
            });
            assert_eq!(m.db.whole(id), whole, "write {n}");
            match answer.unwrap() {
                // Before or after the switch itself: all of it is taken back.
                Err(_) => assert!(tried.is_err()),
                Ok(Completion::Pending(NotShown::Failed(why))) => {
                    assert_eq!(why, "storage error: no space left");
                    let (runs, _) = tried.unwrap();
                    assert_eq!(runs, [(m.run, false), (run, true)], "write {n}");
                    pending += 1;
                }
                Ok(Completion::Shown(_)) => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(pending > 10, "{pending}");
        // For good: the meeting shows what it showed, and the switch can be
        // finished later.
        let done = m.db.transact(id, |b| complete(b, 6)).unwrap();
        assert!(matches!(done, Completion::Pending(_)));
        assert_eq!(shown(&m), before);
        assert_eq!(m.status(run), RunStatus::Done);
        assert_eq!(m.store().pending_run(id).unwrap(), Some(run));
        assert!(!m.exists(older));
        let mut m = m;
        m.show(run);
        assert_eq!(m.who(0), "Anna");
        assert_eq!(m.store().pending_run(id).unwrap(), None);
    });
}

/// Such as the live run at Stop. A run that waits is deleted by the next
/// transcription, and this one is on the screen.
#[test]
fn the_run_that_is_shown_never_waits() {
    both(|m| {
        let run = m.run;
        let shown = |m: &Meet| {
            assert_eq!(m.store().pending_run(m.m).unwrap(), None);
            assert_eq!(
                m.store().get_meeting(m.m).unwrap().current_run.unwrap().id,
                run
            );
        };
        let marked = |b: &mut dyn CorrectionBackend| b.set_pending(run, true);
        // After its transaction failed as a whole, with a mark or without.
        let locked = StoreError::Backend("database is locked".into());
        for is_marked in [false, true] {
            let kept = m.db.transact(m.m, |b| {
                if is_marked {
                    marked(b)?;
                }
                switch::keep_finished(b, m.m, run, &locked)
            });
            assert!(matches!(kept, Ok(Completion::Shown(_))), "{kept:?}");
            assert_eq!(m.status(run), RunStatus::Done);
            shown(&m);
        }
        // Something in it fails.
        let done = m.db.transact(m.m, |b| {
            marked(b)?;
            // After the run is finished and the savepoint is made.
            let mut b = FailAfter {
                b,
                left: 2,
                once: true,
            };
            switch::complete_run(&mut b, m.m, run, Expect::Nothing)
        });
        assert!(matches!(done, Ok(Completion::Shown(_))), "{done:?}");
        shown(&m);
        // "Show the new transcript", when it is there already.
        m.db.transact(m.m, marked).unwrap();
        assert!(is_shown(m.store().activate(m.m, run, Expect::Run(run))));
        shown(&m);
    });
}

/// What was made from the run shown is not kept without being shown, and what
/// belongs to another meeting is not touched.
#[test]
fn a_run_that_is_not_kept_is_left_as_it_was() {
    both(|mut m| {
        m.name(0, "Anna");
        let first = m.run;
        m.rebuild(&TWO);
        let rebuild = m.run;
        let edit = m.edit(&m.w(3), "typed here");
        m.apply(edit);
        m.show(first);
        m.db.write_base(rebuild, "{}");
        let other = new_meeting(m.store());
        let theirs = add(m.store(), other, &talk(&TWO), (ProcessAgain, None));
        let waiting = add(m.store(), other, &talk(&TWO), (ProcessAgain, None));
        let done = m.store().complete_run(other, waiting, Expect::Run(m.run));
        assert!(matches!(done, Ok(Completion::Pending(_))));
        for run in [rebuild, theirs] {
            let done = m.store().complete_run(m.m, run, Expect::Anything);
            assert!(done.is_err() && m.exists(run), "{run}: {done:?}");
        }
        assert_eq!(m.status(theirs), RunStatus::Running);
        assert_eq!(m.store().pending_run(m.m).unwrap(), None);
        assert_eq!(m.store().pending_run(other).unwrap(), Some(waiting));
    });
}

/// The switch fails, and then the run cannot be kept either.
#[test]
fn what_failed_first_is_said() {
    let db = Db::each().into_iter().next().unwrap();
    let mut m = Meet::new(db, &TWO);
    m.name(0, "Anna");
    let run = m.running(&SWAPPED, (ProcessAgain, None));
    let Db::Sqlite(store) = &m.db else {
        panic!("the first one is SQLite");
    };
    for (n, what) in ["UPDATE ON speakers", "UPDATE ON transcript_runs"]
        .iter()
        .enumerate()
    {
        let only = if n == 1 { "WHEN NEW.pending = 1" } else { "" };
        store.execute(&format!(
            "CREATE TRIGGER fail_{n} BEFORE {what} {only} BEGIN
                SELECT RAISE(ABORT, 'failure {n}');
            END"
        ));
    }
    let done = m.store().complete_run(m.m, run, Expect::Anything);
    let why = done.unwrap_err().to_string();
    assert!(why.contains("failure 0"), "{why}");
}

#[test]
fn a_person_is_given_and_dismissed_as_a_whole() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &THREE);
        m.name(15, "Bob");
        m.name(21, "Cleo");
        let bob = m.at_second(15);
        m.move_line(25, MoveTarget::Speaker(bob));
        m.transcribe(&ONE);
        let (id, to) = (m.m, m.at_second(0));
        let lost: Vec<i64> = m.unresolved().iter().map(|n| n.person).collect();
        let writes = m.fail_each_write(|b| names::give(b, id, lost[0], to));
        assert!(writes >= 5, "{writes}");
        m.fail_each_write(|b| names::dismiss(b, id, lost[1]));
    });
}

// ---- at the same time ------------------------------------------------------------------------------

/// Something else changes the meeting while a switch is on its way: it is there
/// afterwards, or was refused.
#[test]
fn what_happens_during_a_switch_is_not_lost() {
    const ROUNDS: usize = 24;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("race.db");
    let first = SqliteStore::open(&path).unwrap();
    let second = SqliteStore::open(&path).unwrap();
    let (mut came_first, mut came_late) = (0, 0);
    for round in 0..ROUNDS {
        let m = new_meeting(&first);
        let run = add(&first, m, &talk(&TWO), (PostPass, None));
        first.set_current_run(m, run).unwrap();
        let new = add(&first, m, &talk(&SWAPPED), (ProcessAgain, None));
        // An edit to take back.
        let screen = Screen::open(&second, m);
        let edit = |s: &Screen, line: usize, text: &str| Correction::EditText {
            line: s.lines[line].0.id,
            text: text.into(),
        };
        let at = |s: &Screen| ShownAt {
            meeting_id: m,
            run_id: s.run,
            rev: s.rev,
            undo_since: 0,
        };
        let done = second.correct(&at(&screen), &edit(&screen, 1, "typed first"));
        assert!(matches!(done, Ok(Corrected::Applied(_))));
        let screen = Screen::open(&second, m);
        let anna = screen.lines[0].0.speaker_id;
        let start = std::sync::Barrier::new(2);
        let answer = std::thread::scope(|scope| {
            let switch = scope.spawn(|| {
                start.wait();
                // At other moments of the switch each time.
                std::thread::sleep(std::time::Duration::from_micros(150 * (round / 3) as u64));
                assert!(is_shown(first.activate(m, new, Expect::Anything)));
            });
            start.wait();
            let answer = match round % 3 {
                0 => second.correct(&at(&screen), &edit(&screen, 3, "typed late")),
                1 => second.correct(&at(&screen), &Correction::Undo),
                _ => {
                    second.rename_speaker(anna, "Anna", None).unwrap();
                    // Names are given by person, not by what is on screen.
                    Ok(Corrected::Refused {
                        why: Refusal::NoChange,
                    })
                }
            };
            switch.join().unwrap();
            answer.unwrap()
        });
        let shown = Screen::open(&second, m);
        assert_eq!(shown.run, new);
        let has = |text: &str| shown.lines.iter().any(|(l, _)| l.text == text);
        match (round % 3, &answer) {
            (0, Corrected::Applied(_)) => assert!(has("typed late") && has("typed first")),
            (1, Corrected::Applied(_)) => assert!(!has("typed first")),
            (0 | 1, Corrected::Stale { run_id, .. }) => {
                assert_eq!(*run_id, Some(new));
                assert!(has("typed first") && !has("typed late"));
            }
            _ => assert_eq!(shown.lines[0].0.speaker_name, "Anna"),
        }
        match &answer {
            Corrected::Applied(_) => came_first += 1,
            Corrected::Stale { .. } => came_late += 1,
            _ => {}
        }
        let rows = |b: &mut dyn CorrectionBackend| {
            assert_built(b, m, new);
            Ok(())
        };
        first.transact(rows).unwrap();
    }
    println!("{came_first} before the switch, {came_late} after it");
    assert_eq!(came_first + came_late, 2 * ROUNDS / 3);
}

/// The switch has the lock, and what the user does waits for it: a name, a
/// merge and "reviewed" reach the run that is shown then, a correction is
/// stale.
#[test]
fn what_waits_for_a_switch_comes_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late.db");
    let ours = SqliteStore::open(&path).unwrap();
    let theirs = SqliteStore::open(&path).unwrap();
    type Late = fn(&SqliteStore, &ShownAt, &[Speaker]) -> StoreResult<Option<Corrected>>;
    let late: [Late; 5] = [
        |s, _, who| s.rename_speaker(who[0].id, "Anna", None).map(|()| None),
        |s, _, who| s.merge_speakers(who[1].id, who[0].id).map(|()| None),
        |s, _, who| s.mark_reviewed(who[0].id).map(|()| None),
        |s, at, _| s.correct(at, &Correction::Undo).map(Some),
        |s, at, who| {
            // Of the run before, as the screen still has it.
            let line = s.run_segments(at.run_id)?[0].id;
            let to = MoveTarget::Speaker(who[1].id);
            s.correct(at, &Correction::Move { line, to }).map(Some)
        },
    ];
    for (n, late) in late.iter().enumerate() {
        let m = new_meeting(&ours);
        let first = add(&ours, m, &talk(&TWO), (PostPass, None));
        ours.set_current_run(m, first).unwrap();
        let screen = Screen::open(&ours, m);
        let at = ShownAt {
            meeting_id: m,
            run_id: first,
            rev: screen.rev,
            undo_since: 0,
        };
        let edit = Correction::EditText {
            line: screen.lines[4].0.id,
            text: "typed".into(),
        };
        assert!(matches!(
            ours.correct(&at, &edit),
            Ok(Corrected::Applied(_))
        ));
        let at = ShownAt { rev: 1, ..at };
        let new = add(&ours, m, &talk(&SWAPPED), (ProcessAgain, None));
        // The one who talks first, and the other one.
        let who = |run| -> Vec<Speaker> {
            let lines = ours.run_segments(run).unwrap();
            let rows = ours.run_speakers(run).unwrap();
            let row = |line: usize| rows.iter().find(|s| s.id == lines[line].speaker_id);
            [0, 1].map(|line| row(line).unwrap().clone()).to_vec()
        };
        let (old, has_lock) = (who(first), std::sync::Barrier::new(2));
        let answer = std::thread::scope(|s| {
            let switch = s.spawn(|| {
                let show = |b: &mut dyn CorrectionBackend| {
                    has_lock.wait();
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    switch::activate(b, m, new, Expect::Anything)
                };
                assert!(is_shown(ours.transact(show)));
            });
            has_lock.wait();
            let answer = late(&theirs, &at, &old).unwrap();
            switch.join().unwrap();
            answer
        });
        let (before, now) = (who(first), who(new));
        let rev = ours.transcript_page(m, 0, 1).unwrap().rev;
        match n {
            0 => {
                let names = [&before[0], &now[0]].map(|s| s.display_name.as_deref());
                assert_eq!(names, [Some("Anna"); 2]);
            }
            1 => {
                let merged = [&before[1], &now[1]].map(|s| s.merged_into);
                assert_eq!(merged, [Some(before[0].id), Some(now[0].id)]);
            }
            2 => assert!(!now[0].needs_review),
            _ => {
                let run_id = Some(new);
                assert_eq!(answer, Some(Corrected::Stale { run_id, rev: 2 }));
            }
        }
        assert_eq!(rev, if n < 3 { 3 } else { 2 });
        let built = |b: &mut dyn CorrectionBackend| {
            assert_built(b, m, new);
            Ok(())
        };
        ours.transact(built).unwrap();
    }
}

/// A name given on the run that has just been left is a name of the person.
#[test]
fn a_name_given_on_the_run_before_is_on_the_one_shown() {
    both(|mut m| {
        // The persons are there from the first switch on.
        let anna = m.at_second(0);
        m.transcribe(&SWAPPED);
        m.store().rename_speaker(anna, "Anna", None).unwrap();
        m.reload();
        assert_eq!(m.who(0), "Anna");
    });
}

// ---- many runs ---------------------------------------------------------------------------------------

/// What five transcriptions of one meeting can hear.
const HEARD: [&[Talk]; 5] = [&TWO, &SWAPPED, &ONLY_ONE, &THREE, &SHORT];
const SHORT: [Talk; 5] = [
    (Loopback, "spk_0", 0, 11),
    (Loopback, "spk_2", 11, 13),
    (Loopback, "spk_1", 13, 25),
    (Mic, "me", 25, 27),
    (Loopback, "spk_0", 27, 36),
];

/// A command without ids, for both stores.
#[derive(Debug, Clone)]
enum Order {
    Edit(usize, String),
    Move(usize, Option<usize>),
    Split(usize, usize),
    Join(usize),
    Undo,
    Restore(usize),
    Discard,
    Name(usize, &'static str),
    Merge(usize, usize),
    Unmerge(usize),
    Give(usize),
    Dismiss,
}

impl Order {
    fn random(dice: &mut Dice, m: &Meet, typed: &mut usize) -> Self {
        let line = dice.roll(m.screen.lines.len());
        let words = &m.screen.lines[line].1;
        let speaker = dice.roll(m.rows().len());
        match dice.roll(16) {
            0..=3 => Order::Edit(line, retyped(dice, words, typed)),
            4 | 5 => Order::Move(line, (dice.roll(4) > 0).then_some(speaker)),
            6 => Order::Split(line, dice.roll(words.len())),
            7 => Order::Join(line),
            8 => Order::Undo,
            9 => Order::Restore(line),
            10 => Order::Discard,
            11 | 12 => Order::Name(speaker, ["Anna", "Bob", "Anna", ""][dice.roll(4)]),
            13 => Order::Merge(speaker, dice.roll(m.rows().len())),
            14 => Order::Unmerge(speaker),
            _ if dice.roll(3) == 0 => Order::Dismiss,
            _ => Order::Give(speaker),
        }
    }

    fn is_about_people(&self) -> bool {
        use Order::{Dismiss, Give, Merge, Name, Unmerge};
        matches!(self, Name(..) | Merge(..) | Unmerge(_) | Give(_) | Dismiss)
    }

    /// Whether it did something.
    fn on(&self, m: &mut Meet) -> bool {
        let rows = m.rows();
        let line = |n: usize| m.screen.lines[n].0.id;
        let change = match self {
            Order::Edit(n, text) => Correction::EditText {
                line: line(*n),
                text: text.clone(),
            },
            Order::Move(n, to) => Correction::Move {
                line: line(*n),
                to: match to {
                    Some(n) => MoveTarget::Speaker(rows[*n].id),
                    None => somebody("Dana"),
                },
            },
            Order::Split(n, word) => Correction::Split {
                line: line(*n),
                before: m.screen.lines[*n].1[*word].id,
                to: None,
            },
            Order::Join(n) => Correction::Join { line: line(*n) },
            Order::Undo => Correction::Undo,
            Order::Restore(n) => Correction::Restore {
                line: line(*n),
                also: Vec::new(),
            },
            Order::Discard => match m.review().first() {
                Some(item) => Correction::Discard { edit: item.edit },
                None => return false,
            },
            _ => {
                let store = m.store();
                let lost = m.unresolved().into_iter().next().map(|n| n.person);
                let done = match (self, lost) {
                    (Order::Name(n, name), _) => {
                        let id = rows[*n].id;
                        let theirs = m.screen.lines.iter().find(|(l, _)| l.speaker_id == id);
                        store.rename_speaker(id, name, theirs.map(|(l, _)| l.id))
                    }
                    (Order::Merge(a, b), _) => store.merge_speakers(rows[*a].id, rows[*b].id),
                    (Order::Unmerge(n), _) => store.unmerge_speaker(rows[*n].id),
                    (Order::Give(n), Some(lost)) => store.give_person(m.m, lost, rows[*n].id),
                    (Order::Dismiss, Some(lost)) => store.dismiss_person(m.m, lost),
                    _ => return false,
                };
                m.reload();
                return done.is_ok();
            }
        };
        matches!(m.command(&change), Corrected::Applied(_))
    }
}

/// Whether the corrections that were in the lines still are. Who somebody is
/// takes none out, but for a join of two lines that are two speakers' now.
fn only_joins_wait(m: &Meet, counting: &BTreeSet<i64>) -> bool {
    let now = m.db.counting(m.run);
    let edits = m.edits();
    let action = |id: &i64| edits.iter().find(|e| e.id == *id).unwrap().action_id;
    let rows = m.store().edit_runs(m.run).unwrap().into_iter();
    let apart = rows.filter(|r| r.reason.as_deref() == Some("speakers"));
    let apart: BTreeSet<i64> = apart.map(|r| action(&r.edit_id)).collect();
    let mut gone = counting.difference(&now);
    gone.all(|id| apart.contains(&action(id)))
}

/// Five runs one after the other, with commands between them. Every command and
/// every switch checks that the lines, the states and the search are what the
/// base and the corrections make (`Desk::check`).
fn five_runs(seed: u64) -> BTreeMap<&'static str, usize> {
    let mut meets = Db::each().map(|db| Meet::new(db, &TWO));
    for m in &mut meets {
        m.sample = 16;
    }
    let (mut dice, mut typed) = (Dice(seed), 0);
    let mut orders: Vec<String> = Vec::new();
    let mut count = BTreeMap::new();
    // What was heard on each run, and the one shown.
    let (mut runs, mut shown) = (vec![0], 0);
    for _ in 0..5 {
        for _ in 0..4 {
            let order = Order::random(&mut dice, &meets[0], &mut typed);
            orders.push(format!("{order:?}"));
            let counting = meets.each_ref().map(|m| m.db.counting(m.run));
            let done = meets.each_mut().map(|m| order.on(m));
            assert_eq!(done[0], done[1], "seed {seed}: {orders:?}");
            if order.is_about_people() {
                let stay = |n: usize| only_joins_wait(&meets[n], &counting[n]);
                assert!(stay(0) && stay(1), "seed {seed}: {orders:?}");
            }
            let plain = meets.each_ref().map(|m| m.plain());
            assert_eq!(plain[0], plain[1], "seed {seed}: {orders:?}");
            if done[0] {
                *count.entry("commands").or_default() += 1;
            }
        }
        // Another transcription, a rebuild of the run shown, or an older run.
        let (mut kind, older) = (dice.roll(4), dice.roll(runs.len()));
        if kind == 3 && older == shown {
            kind = 0;
        }
        let heard = match kind {
            2 => runs[shown],
            _ => dice.roll(HEARD.len()),
        };
        orders.push(format!("switch {kind} {heard} {older}"));
        let reports = meets.each_mut().map(|m| match kind {
            0 | 1 => m.transcribe(HEARD[heard]),
            2 => m.rebuild(HEARD[heard]),
            _ => {
                let all = m.store().list_runs(m.m).unwrap();
                m.show(all[older].id)
            }
        });
        if kind == 3 {
            shown = older;
        } else {
            (shown, runs) = (runs.len(), [runs, vec![heard]].concat());
        }
        let plain = meets.each_ref().map(|m| m.plain());
        assert_eq!(plain[0], plain[1], "seed {seed}: {orders:?}");
        let lists = meets.each_ref().map(|m| m.unresolved_names());
        assert_eq!(lists[0], lists[1], "seed {seed}: {orders:?}");
        let r = &reports[0];
        for (what, n) in [
            ("applied", r.applied),
            ("check", r.check),
            ("waiting", r.waiting),
            ("unresolved", r.unresolved),
        ] {
            *count.entry(what).or_default() += n;
        }
    }
    count
}

#[test]
fn five_runs_in_a_row_keep_every_correction() {
    const SEQUENCES: u64 = 600;
    const THREADS: u64 = 4;
    let mut all: BTreeMap<&str, usize> = BTreeMap::new();
    std::thread::scope(|scope| {
        let part = |t: u64| {
            let seeds = (t..SEQUENCES).step_by(THREADS as usize);
            move || seeds.map(five_runs).collect::<Vec<_>>()
        };
        let threads: Vec<_> = (0..THREADS).map(|t| scope.spawn(part(t))).collect();
        for count in threads.into_iter().flat_map(|t| t.join().unwrap()) {
            for (what, n) in count {
                *all.entry(what).or_default() += n;
            }
        }
    });
    println!("{all:?}");
    for what in ["commands", "applied", "check", "waiting", "unresolved"] {
        assert!(all.get(what).copied().unwrap_or(0) > 100, "{what}: {all:?}");
    }
}

/// The JSON with its `n`th number replaced by words; `None`: it has fewer.
fn spoiled(json: &str, n: usize) -> Option<String> {
    fn spoil(v: &mut serde_json::Value, left: &mut usize) -> bool {
        use serde_json::Value::{Array, Number, Object};
        match v {
            Number(_) if *left == 0 => {
                *v = "typed by Anna".into();
                true
            }
            Number(_) => {
                *left -= 1;
                false
            }
            Array(all) => all.iter_mut().any(|v| spoil(v, left)),
            Object(all) => all.values_mut().any(|v| spoil(v, left)),
            _ => false,
        }
    }
    let (mut json, mut left) = (serde_json::from_str(json).unwrap(), n);
    spoil(&mut json, &mut left).then(|| json.to_string())
}

/// Reads and changes a meeting in every way; gives the errors.
fn use_it(m: &Meet, other: RunId) -> Vec<String> {
    let store = m.store();
    let line = m.screen.lines[0].0.id;
    let text = "typed again".to_owned();
    let who = m.screen.lines[0].0.speaker_id;
    let done = [
        store.review(m.m).map(drop),
        store.heard(m.run).map(drop),
        store.needed_as_evidence(other).map(drop),
        store
            .correct(&m.at(), &Correction::EditText { line, text })
            .map(drop),
        store.rename_speaker(who, "Bob", Some(line)),
        store.activate(m.m, other, Expect::Anything).map(drop),
        store.complete_run(m.m, m.run, Expect::Anything).map(drop),
    ];
    let errors = done.into_iter().filter_map(Result::err);
    errors.map(|e| e.to_string()).collect()
}

/// What the user typed, and whom they named, is neither in the log nor in an
/// error, also when what is stored of it is damaged.
#[test]
fn no_words_and_no_names_are_logged() {
    let errors = std::cell::RefCell::new(Vec::new());
    let mut log = logged(|| {
        (0..20).for_each(|seed| drop(five_runs(seed)));
        both(|mut m| {
            m.name(0, "Anna");
            let edit = m.edit(&m.w(3), "typed by me");
            m.apply(edit);
            m.move_line(13, somebody("Dana"));
            let first = m.run;
            let read = |b: &mut dyn CorrectionBackend| Ok((b.base(first)?.unwrap(), b.edits(m.m)?));
            let (base, edits) = m.db.transact(m.m, read).unwrap();
            m.transcribe(&SWAPPED);
            let second = m.run;
            m.show(first);
            for bad in (0..30).map_while(|n| spoiled(&base, n)) {
                m.db.write_base(first, &bad);
                errors.borrow_mut().extend(use_it(&m, second));
            }
            m.db.write_base(first, &base);
            for e in &edits {
                for payload in (0..30).map_while(|n| spoiled(&e.payload, n)) {
                    let bad = EditRow {
                        payload,
                        ..e.clone()
                    };
                    m.db.transact(m.m, |b| b.put_edit(&bad)).unwrap();
                    errors.borrow_mut().extend(use_it(&m, second));
                }
                m.db.transact(m.m, |b| b.put_edit(e)).unwrap();
            }
        });
    });
    let errors = errors.into_inner();
    println!("{} lines, {} errors", log.len(), errors.len());
    assert!(log.len() > 100 && errors.len() > 50);
    log.extend(errors);
    for line in log {
        let secret = ["typed", "Anna", "Bob", "Dana"];
        assert!(!secret.iter().any(|w| line.contains(w)), "{line}");
    }
}
