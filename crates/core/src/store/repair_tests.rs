//! When something went wrong before: a panic in a command, lines that are not
//! what the corrections make, rows nobody can read. The meeting goes on, and
//! no other meeting notices. Each case on both stores.

use std::panic::{catch_unwind, AssertUnwindSafe};

use super::commands_tests::{as_stored, both, Desk, NOTHING_LIKE_IT, SAID};
use super::corrections::{CorrectionBackend, NewLine};
use super::{NewMeeting, NewSegment, NewSpeaker, NewTranscript, NewWord, StoreResult};
use crate::protocol::EngineWord;
use crate::types::{Channel, EditState, MeetingStatus, RunKind, Source};
use crate::views::{Corrected, Correction, MoveTarget, SeqShift, Spot};

use Channel::{Loopback, Mic};

fn meeting(status: MeetingStatus) -> NewMeeting {
    NewMeeting {
        title: "Repair".into(),
        source: Source::Live,
        source_path: None,
        language: "en".into(),
        diarize_mic: false,
        started_at: 0,
        status,
    }
}

#[test]
fn a_panic_in_a_command_takes_nothing_with_it() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        let store = d.db.store();
        let recorded = store.create_meeting(meeting(MeetingStatus::Recording));
        let info = serde_json::json!({});
        let live = store.create_run(recorded.unwrap().id, RunKind::Live, info);
        let live = live.unwrap().id;

        let before = d.db.whole(d.m);
        let line = d.line("alpha");
        let command = |b: &mut dyn CorrectionBackend| -> StoreResult<()> {
            b.set_rev(d.m, 77)?;
            b.savepoint(d.m)?;
            b.remove_line(line)?;
            panic!("on purpose, in a rule")
        };
        let ended = catch_unwind(AssertUnwindSafe(|| d.db.transact(d.m, command)));
        assert!(ended.is_err());
        assert_eq!(d.db.whole(d.m), before);

        // The recording of another meeting goes on, and so does this one.
        let word = EngineWord {
            t0_us: 0,
            t1_us: 300_000,
            text: "still".into(),
            conf: None,
            spk: None,
        };
        store
            .append_live_utterance(live, Loopback, 0, 0, &[word])
            .unwrap();
        assert_eq!(store.list_live_utterances(live).unwrap().len(), 1);
        d.apply(d.edit("alpha", "alfa bravo charlie delta."));
    });
}

// ---- lines that are not what the corrections make ----------------------------------

/// Something writes to the lines of a run past its corrections.
type Damage = fn(&mut dyn CorrectionBackend, &Desk) -> StoreResult<()>;

fn rewritten(
    b: &mut dyn CorrectionBackend,
    d: &Desk,
    change: impl FnOnce(&mut NewLine),
) -> StoreResult<()> {
    let mut line = as_stored(b, d.m, d.run, 5)?;
    change(&mut line);
    b.write_line(&line).map(|_| ())
}

/// One of everything a line has.
const DAMAGES: [(&str, Damage); 9] = [
    ("a line less", |b, d| b.remove_line(d.screen.lines[5].0.id)),
    ("a line more", |b, d| {
        rewritten(b, d, |l| (l.id, l.seq) = (None, 6))
    }),
    ("another number", |b, d| {
        let shift = SeqShift {
            from: 5,
            to: 6,
            by: 3,
        };
        b.shift_lines(d.run, &[shift])
    }),
    ("another channel", |b, d| {
        rewritten(b, d, |l| l.channel = Mic)
    }),
    ("an earlier start", |b, d| {
        rewritten(b, d, |l| l.start_ms -= 1)
    }),
    ("a later end", |b, d| rewritten(b, d, |l| l.end_ms += 1)),
    ("another speaker", |b, d| {
        let speakers = b.speakers(d.run)?.into_iter();
        let mut first = speakers.filter(|s| s.speaker.engine_label == "spk_0");
        let to = first.next().unwrap().speaker.id;
        rewritten(b, d, |l| l.speaker = to)
    }),
    ("another text", |b, d| {
        rewritten(b, d, |l| l.text = "sierra WRONG uniform victor".into())
    }),
    ("other words", |b, d| {
        rewritten(b, d, |l| {
            l.words[1].0.text = "WRONG".into();
            l.text = "sierra WRONG uniform victor".into();
        })
    }),
];

#[test]
fn whatever_is_wrong_with_a_line_is_repaired_before_a_command() {
    for (what, damage) in DAMAGES {
        both(|mut d| {
            d.apply(d.edit("india", "hotel indigo juliet kilo"));
            let before = d.screen.clone();
            d.db.transact(d.m, |b| damage(b, &d)).unwrap();
            let edit = d.edit("lima", "lima mike november");
            let answer = d.db.store().correct(&d.at(), &edit).unwrap();
            let (run_id, rev) = (Some(d.run), before.rev + 1);
            assert_eq!(answer, Corrected::Stale { run_id, rev }, "{what}");
            d.reload();
            assert_eq!(d.screen.plain(), before.plain(), "{what}");
            d.apply(edit);
        });
    }
}

/// Then nobody knows which line on screen has which words of the model.
#[test]
fn lines_with_something_wrong_have_no_original() {
    for (what, damage) in DAMAGES {
        both(|mut d| {
            d.apply(d.edit("india", "hotel indigo juliet kilo"));
            let original = |d: &Desk| d.db.store().original_words(d.m).unwrap().lines;
            assert_eq!(original(&d).len(), 1);
            d.db.transact(d.m, |b| damage(b, &d)).unwrap();
            assert!(original(&d).is_empty(), "{what}");
        });
    }
}

/// The older commands have no screen that asks again.
#[test]
fn the_older_move_and_split_go_on_after_a_repair() {
    let broken = |d: &mut Desk| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        let (_, damage) = DAMAGES[8];
        d.db.transact(d.m, |b| damage(b, d)).unwrap();
    };
    both(|mut d| {
        broken(&mut d);
        let (line, to) = (d.line("lima"), d.speaker("spk_1"));
        d.db.store().reassign_segment(line, to).unwrap();
        d.reload();
        assert_eq!(d.texts()[3], "Speaker 2: lima mike november oscar");
        assert_eq!(d.texts()[5], "Speaker 2: sierra tango uniform victor");
    });
    both(|mut d| {
        broken(&mut d);
        let (line, word) = (d.line("lima"), d.word("november"));
        let half = d.db.store().split_segment(line, word).unwrap();
        d.reload();
        assert_eq!(d.line("november"), half);
        assert_eq!(d.texts()[3], "Speaker 1: lima mike");
        assert_eq!(d.texts()[6], "Speaker 2: sierra tango uniform victor");
    });
}

#[test]
fn a_line_without_words_is_not_stored() {
    both(|d| {
        let store = d.db.store();
        let m = store
            .create_meeting(meeting(MeetingStatus::Done))
            .unwrap()
            .id;
        let run = store
            .create_run(m, RunKind::File, serde_json::json!({}))
            .unwrap()
            .id;
        let line = |start_ms: i64, text: &str| NewSegment {
            speaker: 0,
            channel: None,
            start_ms,
            end_ms: start_ms + 500,
            text: text.into(),
        };
        let word = |segment, start_ms: i64, text: &str| NewWord {
            segment,
            start_ms,
            end_ms: start_ms + 500,
            text: text.into(),
            confidence: None,
            raw_label: None,
            margin: None,
            overlap: false,
            raw_text: None,
        };
        let heard = NewTranscript {
            speakers: vec![NewSpeaker {
                channel: Loopback,
                engine_label: "spk_0".into(),
                display_name: None,
                color: None,
                needs_review: false,
            }],
            segments: vec![
                line(0, ""),
                line(1_000, "one"),
                line(2_000, "gone"),
                line(3_000, "two"),
            ],
            words: vec![word(1, 1_000, "one"), word(3, 3_000, "two")],
        };
        store.insert_transcript(run, &heard).unwrap();
        store.set_current_run(m, run).unwrap();
        let mut d = Desk::open(d.db, m, run);
        assert_eq!(d.texts(), ["Speaker 1: one", "Speaker 1: two"]);
        let numbers: Vec<i64> = d.screen.lines.iter().map(|(l, _)| l.seq).collect();
        assert_eq!(numbers, [0, 1]);
        d.apply(d.edit("two", "too"));
        assert_eq!(d.texts(), ["Speaker 1: one", "Speaker 1: too"]);
    });
}

// ---- corrections nobody can read --------------------------------------------------------

/// Three corrections, the second one of them of "india".
fn three(d: &mut Desk) -> i64 {
    d.apply(d.edit("alpha", "alfa bravo charlie delta."));
    d.apply(d.edit("india", "hotel indigo juliet kilo"));
    let to = MoveTarget::Speaker(d.speaker("spk_1"));
    d.apply(d.give("lima", to));
    d.edits()[1].id
}

const WITHOUT: [&str; 4] = [
    "Speaker 1: alfa bravo charlie delta.",
    "Me: echo foxtrot golf",
    "Speaker 2: hotel india juliet kilo",
    "Speaker 2: lima mike november oscar",
];

#[test]
fn a_correction_that_cannot_be_read_is_left_out() {
    // Damaged, and from a newer version.
    for payload in ["{", r#"{"v":99,"anything":[]}"#] {
        both(|mut d| {
            let id = three(&mut d);
            let damage = |b: &mut dyn CorrectionBackend| {
                let mut e = b.edits(d.m)?.swap_remove(1);
                e.payload = payload.into();
                b.put_edit(&e)
            };
            d.db.transact(d.m, damage).unwrap();
            let state = |d: &Desk| {
                let mut rows = d.db.store().edit_runs(d.run).unwrap().into_iter();
                rows.find(|r| r.edit_id == id).unwrap().state
            };

            // Its line is the model's again, and the rest goes on.
            let edit = d.edit("papa", "papa romeo");
            let answer = d.db.store().correct(&d.at(), &edit).unwrap();
            assert!(matches!(answer, Corrected::Stale { .. }));
            d.reload();
            assert_eq!(d.texts()[..4], WITHOUT);
            assert_eq!(state(&d), EditState::Unplaced);
            assert!(d.review().is_empty());
            d.apply(edit);
            d.apply(Correction::Undo);
            d.apply(d.edit("india", "hotel indiana juliet kilo"));

            // On another transcription, too, and nothing of it is lost.
            d.hear(&SAID);
            assert_eq!(d.texts()[0], WITHOUT[0]);
            assert_eq!(d.texts()[2], "Speaker 2: hotel indiana juliet kilo");
            assert_eq!(state(&d), EditState::Unplaced);
            d.hear(&NOTHING_LIKE_IT);
            let items = d.review();
            assert!(!items.is_empty() && items.iter().all(|i| i.edit != id));
            assert_eq!(d.edits()[1].payload, payload);
        });
    }
}

/// The correction itself can be read, so the user can place it again.
#[test]
fn a_correction_whose_place_cannot_be_read_waits() {
    both(|mut d| {
        let id = three(&mut d);
        let damage = |b: &mut dyn CorrectionBackend| {
            let mut r = b.edit_runs(d.run)?.swap_remove(1);
            r.place = Some("{".into());
            b.put_edit_run(d.m, &r)
        };
        d.db.transact(d.m, damage).unwrap();
        let answer = d.db.store().correct(&d.at(), &Correction::Undo).unwrap();
        assert!(matches!(answer, Corrected::Stale { .. }));
        d.reload();
        assert_eq!(d.texts()[..4], WITHOUT);
        let items = d.review();
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].edit, items[0].state), (id, EditState::Unplaced));
        assert_eq!(items[0].mine.as_deref(), Some("indigo"));

        // Another run finds its own place for it.
        let first = d.run;
        d.hear(&SAID);
        assert_eq!(d.texts()[2], "Speaker 2: hotel indigo juliet kilo");
        d.db.store().set_current_run(d.m, first).unwrap();
        d.run = first;
        d.reopen();
        assert_eq!(d.texts()[2], "Speaker 2: hotel indigo juliet kilo");
    });
    both(|mut d| {
        let id = three(&mut d);
        let damage = |b: &mut dyn CorrectionBackend| {
            let mut r = b.edit_runs(d.run)?.swap_remove(1);
            r.place = Some("{".into());
            b.put_edit_run(d.m, &r)
        };
        d.db.transact(d.m, damage).unwrap();
        d.db.store().correct(&d.at(), &Correction::Undo).unwrap();
        d.reload();
        let word = d.word("india");
        let place = Correction::PlaceHere {
            edit: id,
            line: d.line("india"),
            spot: Spot::Words {
                from: word,
                to: word,
            },
        };
        assert_eq!(d.apply(place).review, 0);
        assert_eq!(d.texts()[2], "Speaker 2: hotel indigo juliet kilo");
    });
}
