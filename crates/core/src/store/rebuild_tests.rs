//! Corrections, names and merges on a run that is made from another one:
//! punctuation added and removed, echo words put back and removed again, in
//! a meeting with both channels. Each case on both stores.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::commands_tests::{add_run, both as both_desks, old_move, transcript, Desk, SAID};
use super::watched::Watched;
use super::{Expect, NewSpeaker, Operation, RunStore, StoreError, StoreResult};
use crate::error::{CoreError, Result};
use crate::live::{remove_restored_echo, restore_echo_dropped};
use crate::pipeline::recover_interrupted_imports;
use crate::punct::fixture::FixturePunctuator;
use crate::punct::rebuild::testing::rows;
use crate::punct::rebuild::{is_meeting_changed, meeting_changed};
use crate::punct::{rebuild_run, Mark, PunctReason, PunctSource, RebuildWhy, WordLabel};
use crate::types::{Channel, EchoDroppedWord, EditState, MeetingId, MeetingStatus, RunId};
use crate::views::{Corrected, Correction, MoveTarget};

use Channel::{Loopback, Mic};
use Step::{Add, Remove, RemoveEcho, Restore};

// ---- a meeting and what is done with it ----------------------------------------

/// What the echo gate took from the mic: in the pause between two lines, so
/// it is a line of its own when it is back.
const ECHO: [(i64, &str); 2] = [(3_000, "whiskey"), (3_300, "xray")];
const ECHO_LINE: &str = "Me: whiskey xray";

struct Meet {
    d: Desk,
    /// Every word the model was asked about, without case.
    asked: Arc<Mutex<BTreeSet<String>>>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Add,
    Remove,
    Restore,
    RemoveEcho,
}

/// Every step from every state it can be done in.
const PATH: [Step; 9] = [
    Add, Remove, Restore, RemoveEcho, Restore, Remove, Add, RemoveEcho, Add,
];

/// Gives the run shown then.
fn take(
    store: &dyn RunStore,
    model: &PunctSource,
    m: MeetingId,
    shown: RunId,
    step: Step,
) -> Result<RunId> {
    let rebuild = |why| {
        let done = rebuild_run(store, model, m, why, &|| false)?;
        Ok(done.run.expect("a new run"))
    };
    match step {
        Add => rebuild(RebuildWhy::Add),
        Remove => rebuild(RebuildWhy::Remove),
        Restore => Ok(restore_echo_dropped(store, model, shown)?.run),
        RemoveEcho => remove_restored_echo(store, shown),
    }
}

fn both(case: impl Fn(Meet)) {
    both_desks(|d| {
        let words = ECHO.map(|(start_ms, text)| EchoDroppedWord {
            start_ms,
            end_ms: start_ms + 250,
            text: text.into(),
            coefficient: 0.8,
            reason: None,
        });
        d.db.store().set_echo_dropped(d.run, &words).unwrap();
        case(Meet {
            d,
            asked: Arc::default(),
        });
    });
}

impl Meet {
    /// Puts a period behind every word, so a word it was not meant for shows.
    fn model(&self) -> PunctSource {
        let asked = Arc::clone(&self.asked);
        PunctSource::factory(move || {
            let asked = Arc::clone(&asked);
            FixturePunctuator::new(move |words, _| {
                let words = words.iter().map(|w| w.to_lowercase());
                asked.lock().unwrap().extend(words.clone());
                Ok(words.map(|_| WordLabel::post(Mark::Period)).collect())
            })
        })
    }

    fn go(&mut self, step: Step) {
        let run = take(self.db.store(), &self.model(), self.m, self.run, step);
        self.shows(run.unwrap());
    }

    /// The screen reads again; the checks of [`Desk`] run.
    fn shows(&mut self, run: RunId) {
        self.d.run = run;
        self.d.reopen();
    }

    /// Who says what: the user's words letter for letter, the model's without
    /// marks and capitals. Without the line of echo words.
    fn said(&self) -> Vec<String> {
        let lines = self.screen.lines.iter().map(|(l, words)| {
            let word = |w: &crate::types::Word| match w.edited {
                true => w.text.clone(),
                false => w.asr_text().to_lowercase(),
            };
            let words: Vec<String> = words.iter().map(word).collect();
            format!("{}: {}", l.speaker_name, words.join(" "))
        });
        lines.filter(|l| l != ECHO_LINE).collect()
    }

    fn has_echo(&self) -> bool {
        self.texts()
            .iter()
            .any(|l| l.to_lowercase().contains("whiskey"))
    }
}

/// Corrections, one after the other.
type Fix = &'static [fn(&Desk) -> Correction];

/// One of each kind, on both channels and across them.
const FIXES: [(&str, Fix); 10] = [
    ("text", &[|d| d.edit("india", "hotel IndiGo, juliet kilo")]),
    (
        "text at both ends, and less of it",
        &[|d| d.edit("lima", "So lima oscar (und Co")],
    ),
    (
        "text on the mic",
        &[|d| d.edit("golf", "echo foxtrot 10:30")],
    ),
    ("split", &[|d| d.split("november", None)]),
    (
        "move to the other channel",
        &[|d| d.give("india", MoveTarget::Speaker(d.speaker("me")))],
    ),
    ("move to somebody new", &[|d| d.give("lima", dana())]),
    ("split with a move", &[|d| d.split("tango", Some(dana()))]),
    ("join with a move", &[|d| d.join("india")]),
    (
        "join",
        &[
            |d| d.give("lima", MoveTarget::Speaker(d.speaker("spk_1"))),
            |d| d.join("india"),
        ],
    ),
    (
        "all of it",
        &[
            |d| d.edit("india", "hotel IndiGo, juliet kilo"),
            |d| d.split("juliet", Some(dana())),
            |d| d.edit("golf", "echo foxtrot 10:30"),
            |d| d.split("foxtrot", None),
            |d| d.join("lima"),
            |d| {
                d.edit(
                    "tango",
                    "lima mike november oscar sierra tango victor UNIFORM",
                )
            },
            |d| d.join("alpha"),
            |d| d.give("papa", MoveTarget::Speaker(d.speaker("spk_0"))),
        ],
    ),
];
/// All words that are typed in them, as the model would see them.
const TYPED: [&str; 7] = ["indigo", "indigo,", "so", "(und", "und", "co", "10:30"];

fn dana() -> MoveTarget {
    MoveTarget::New {
        name: Some("Dana".into()),
    }
}

// ---- the same corrections on every run ---------------------------------------------

#[test]
fn every_correction_is_on_every_run_made_from_the_one_shown() {
    for (what, fix) in FIXES {
        both(|mut m| {
            for change in fix {
                let change = change(&m);
                m.apply(change);
            }
            let said = m.said();
            for (n, step) in PATH.into_iter().enumerate() {
                m.go(step);
                assert_eq!(m.said(), said, "{what}, step {n}: {step:?}");
                assert!(m.review().is_empty(), "{what}, step {n}: {step:?}");
                let restored = PATH[..=n]
                    .iter()
                    .rev()
                    .find(|s| [Restore, RemoveEcho].contains(s));
                assert_eq!(m.has_echo(), restored == Some(&Restore));
            }
            let asked = m.asked.lock().unwrap();
            assert!(asked.contains("hotel") && asked.contains("whiskey"));
            assert!(TYPED.iter().all(|w| !asked.contains(*w)), "{asked:?}");
        });
    }
}

#[test]
fn marks_are_for_the_words_of_the_model_only() {
    both(|mut m| {
        let change = m.edit("india", "hotel IndiGo juliet kilo");
        m.apply(change);
        m.go(Add);
        assert_eq!(m.texts()[2], "Speaker 2: Hotel. IndiGo Juliet. Kilo.");
        // The model's word is behind it, with its mark.
        let line = m.line("IndiGo");
        let also = Vec::new();
        m.apply(Correction::Restore { line, also });
        assert_eq!(m.texts()[2], "Speaker 2: Hotel. India. Juliet. Kilo.");
    });
}

/// What the models heard is the same before and after the corrections, and
/// that is what a run is made from.
#[test]
fn a_run_is_read_as_the_models_heard_it() {
    both(|mut m| {
        let heard = m.db.store().heard(m.run).unwrap();
        let said: Vec<&str> = heard
            .channels
            .iter()
            .flat_map(|c| &c.words)
            .map(|w| w.text.as_str())
            .collect();
        assert_eq!(said.len(), 22);
        for change in FIXES[9].1.iter().take(3) {
            let change = change(&m);
            m.apply(change);
            assert_eq!(m.db.store().heard(m.run).unwrap(), heard);
        }
        let missing = m.db.store().heard(RunId(424_242));
        assert!(matches!(missing, Err(StoreError::NotFound { .. })));
    });
}

#[test]
fn every_run_says_what_made_it() {
    both(|mut m| {
        let mut runs = vec![m.run];
        for step in [Add, Remove, Restore] {
            m.go(step);
            runs.push(m.run);
        }
        let made = m.db.transact(m.m, |b| b.runs(m.m)).unwrap();
        let made: Vec<_> = made.iter().map(|r| (r.id, r.operation, r.parent)).collect();
        let by = [
            Operation::Punctuate,
            Operation::Unpunctuate,
            Operation::EchoRestore,
        ];
        assert_eq!(made[0], (runs[0], None, None));
        for (n, by) in by.into_iter().enumerate() {
            assert_eq!(made[n + 1], (runs[n + 1], Some(by), Some(runs[n])));
        }
    });
}

// ---- echo words in the middle of a correction -------------------------------------------

/// The restored word stands between two words the user typed over. Whatever
/// becomes of the text there, it is back when the word is gone again.
#[test]
fn an_echo_word_inside_a_correction_does_not_cost_it() {
    both(|mut m| {
        let word = EchoDroppedWord {
            start_ms: 1_060,
            end_ms: 1_090,
            text: "whiskey".into(),
            coefficient: 0.8,
            reason: None,
        };
        m.db.store().set_echo_dropped(m.run, &[word]).unwrap();
        let change = m.edit("golf", "echo Fox Golf");
        m.apply(change);
        let said = m.said();
        m.go(Restore);
        assert!(m.has_echo() || !m.review().is_empty(), "{:?}", m.texts());
        let states: Vec<_> = m.made().into_iter().map(|e| e.2).collect();
        assert!(states.iter().all(|s| *s != EditState::Undone), "{states:?}");
        m.go(RemoveEcho);
        assert_eq!(m.said(), said);
        assert!(m.review().is_empty());
    });
}

/// The two lines on the mic are one, over the pause the echo words are in.
#[test]
fn echo_words_between_two_joined_lines_do_not_cost_the_join() {
    both(|mut m| {
        let change = m.join("golf");
        m.apply(change);
        assert_eq!(m.texts()[1], "Me: echo foxtrot golf papa quebec romeo");
        let said = m.said();
        m.go(Restore);
        let mic: Vec<String> = m
            .said()
            .into_iter()
            .filter(|l| l.starts_with("Me"))
            .collect();
        assert_eq!(
            mic,
            ["Me: echo foxtrot golf whiskey xray papa quebec romeo"],
            "{:?}",
            m.review()
        );
        m.go(RemoveEcho);
        assert_eq!(m.said(), said);
        assert!(m.review().is_empty());
    });
}

// ---- who the speakers are ----------------------------------------------------------------

#[test]
fn names_merges_and_unmerges_are_the_same_on_every_run() {
    both(|mut m| {
        let same_all_the_way = |m: &mut Meet| {
            let before = rows(m.db.store(), m.run);
            for step in PATH {
                m.go(step);
                assert_eq!(rows(m.db.store(), m.run), before, "{step:?}");
            }
            // Back to a run without echo words and marks.
            m.go(Remove);
        };
        let store = |m: &Meet, f: &dyn Fn(&dyn RunStore, &Desk) -> StoreResult<()>| {
            f(m.db.store(), m).unwrap();
        };
        store(&m, &|s, d| {
            s.rename_speaker(d.speaker("spk_0"), "Anna", Some(d.line("lima")))
        });
        store(&m, &|s, d| {
            s.set_speaker_color(d.speaker("spk_0"), "#123456")
        });
        store(&m, &|s, d| s.rename_speaker(d.speaker("me"), "Olga", None));
        store(&m, &|s, d| {
            s.merge_speakers(d.speaker("spk_1"), d.speaker("spk_0"))
        });
        m.reload();
        same_all_the_way(&mut m);
        // A line of the one who was merged, moved, and then they are two again.
        let change = m.give("india", dana());
        m.apply(change);
        same_all_the_way(&mut m);
        store(&m, &|s, d| s.unmerge_speaker(d.speaker("spk_1")));
        store(&m, &|s, d| s.rename_speaker(d.speaker("spk_0"), "", None));
        m.reload();
        same_all_the_way(&mut m);
        assert_eq!(m.texts()[2], "Dana: hotel india juliet kilo");
        assert_eq!(m.texts()[5], "Speaker 2: sierra tango uniform victor");
    });
}

/// What is done on one of the runs is on the ones shown after it, also on the
/// one it was made from.
#[test]
fn a_correction_on_a_restored_run_is_there_without_the_echo_words() {
    both(|mut m| {
        m.go(Restore);
        let store = m.db.store();
        store
            .rename_speaker(m.speaker("spk_0"), "Anna", None)
            .unwrap();
        store
            .merge_speakers(m.speaker("spk_1"), m.speaker("me"))
            .unwrap();
        m.reload();
        for change in [
            m.edit("lima", "lima OSCAR"),
            m.edit("xray", "whiskey X-ray"),
        ] {
            m.apply(change);
        }
        let said = |m: &Meet| -> Vec<String> {
            let lines = m.said().into_iter();
            lines.filter(|l| !l.contains("whiskey")).collect()
        };
        let before = said(&m);
        m.go(RemoveEcho);
        assert_eq!(said(&m), before);
        // What was typed over an echo word waits as long as that is gone.
        let states: Vec<_> = m.made().into_iter().map(|e| e.2).collect();
        assert_eq!(states, [EditState::Applied, EditState::Unplaced]);
        m.go(Restore);
        assert_eq!(said(&m), before);
        assert!(m.said().contains(&"Me: whiskey X-ray".to_owned()));
        assert!(m.review().is_empty());
    });
}

// ---- moves from before corrections had places ------------------------------------------------

/// A line that was given to a speaker of the other channel then is still one
/// of the channel it was recorded on, and is corrected like any other.
#[test]
fn an_old_move_to_the_other_channel_keeps_the_recorded_one() {
    both(|mut m| {
        let (line, me) = (m.line("india"), m.speaker("me"));
        m.db.transact(m.m, |b| old_move(b, line, me)).unwrap();
        m.reload();
        let line = |m: &Meet, word: &str| {
            let l = &m.screen.lines[m.n(word)].0;
            (l.speaker_name.clone(), l.channel)
        };
        let recorded = ("Me".to_owned(), Loopback);
        m.go(Add);
        assert_eq!(line(&m, "India."), recorded);
        let change = m.edit("India.", "hotel IndiGo juliet kilo");
        m.apply(change);
        let said = m.said();
        for step in [Remove, Restore, RemoveEcho, Add] {
            m.go(step);
            assert_eq!(m.said(), said, "{step:?}");
            assert_eq!(line(&m, "IndiGo"), recorded, "{step:?}");
            assert!(m.review().is_empty(), "{step:?}");
        }
        assert_eq!(line(&m, "Echo."), ("Me".to_owned(), Mic));
    });
}

// ---- at the same time ---------------------------------------------------------------------------

/// Does `step` through a store that runs `hand` once, before `write`.
fn with_hand(
    m: &Meet,
    step: Step,
    write: &'static str,
    hand: impl Fn() + Send + Sync,
) -> Result<RunId> {
    let calls = AtomicUsize::new(0);
    let store = Watched::new(m.db.store(), |now| {
        if now == write && calls.fetch_add(1, Ordering::SeqCst) == 0 {
            hand();
        }
        Ok(())
    });
    let run = take(&store, &m.model(), m.m, m.run, step);
    drop(store);
    assert!(calls.into_inner() > 0, "{step:?} without {write}");
    run
}

/// The words are read and the model is at work, or the new run is written and
/// about to be shown.
const MOMENTS: [(Step, &str); 7] = [
    (Add, "create_run"),
    (Add, "complete_run"),
    (Remove, "create_run"),
    (Remove, "complete_run"),
    (Restore, "create_run"),
    (Restore, "complete_run"),
    (RemoveEcho, "activate"),
];

#[test]
fn a_correction_made_meanwhile_is_neither_lost_nor_overwritten() {
    for (step, write) in MOMENTS {
        for (what, fix) in FIXES {
            both(|mut m| {
                match step {
                    Remove => m.go(Add),
                    RemoveEcho => m.go(Restore),
                    _ => {}
                }
                let (last, before) = fix.split_last().unwrap();
                for change in before {
                    let change = change(&m);
                    m.apply(change);
                }
                let change = last(&m);
                let run = with_hand(&m, step, write, || {
                    let done = m.db.store().correct(&m.at(), &change).unwrap();
                    assert!(matches!(done, Corrected::Applied(_)), "{what}: {done:?}");
                });
                m.shows(run.unwrap());
                assert!(m.review().is_empty(), "{what}, {step:?}, {write}");
                // As if it had been made before.
                let said = m.said();
                m.go(if [Add, Restore].contains(&step) {
                    Remove
                } else {
                    Add
                });
                assert_eq!(m.said(), said);
                assert_eq!(said, on_its_own(fix), "{what}, {step:?}, {write}");
            });
        }
    }
}

/// What these corrections make without anything else happening.
fn on_its_own(fix: Fix) -> Vec<String> {
    let said = Mutex::new(Vec::new());
    both(|mut m| {
        for change in fix {
            let change = change(&m);
            m.apply(change);
        }
        *said.lock().unwrap() = m.said();
    });
    said.into_inner().unwrap()
}

#[test]
fn an_undo_and_a_name_given_meanwhile_count() {
    for (step, write) in MOMENTS {
        both(|mut m| {
            match step {
                Remove => m.go(Add),
                RemoveEcho => m.go(Restore),
                _ => {}
            }
            let before = m.said();
            let change = m.edit("golf", "echo foxtrot 10:30");
            m.apply(change);
            let anna = m.speaker("spk_0");
            let run = with_hand(&m, step, write, || {
                let store = m.db.store();
                let done = store.correct(&m.at(), &Correction::Undo).unwrap();
                assert!(matches!(done, Corrected::Applied(_)), "{done:?}");
                store.rename_speaker(anna, "Anna", None).unwrap();
            });
            m.shows(run.unwrap());
            let want: Vec<String> = before
                .iter()
                .map(|l| l.replace("Speaker 1", "Anna"))
                .collect();
            assert_eq!(m.said(), want, "{step:?}, {write}");
        });
    }
}

/// Another run is shown when the rebuild is ready: it is made again from that
/// one, and the one that came too late is gone.
#[test]
fn a_rebuild_that_comes_too_late_is_made_again() {
    both(|mut m| {
        let change = m.edit("india", "hotel IndiGo, juliet kilo");
        m.apply(change);
        let (first, said) = (m.run, m.said());
        // Echo words are put back while punctuation is added.
        let restored = Mutex::new(None);
        let run = with_hand(&m, Add, "complete_run", || {
            let done = restore_echo_dropped(m.db.store(), &PunctSource::None, first);
            *restored.lock().unwrap() = Some(done.unwrap().run);
        });
        let restored = restored.into_inner().unwrap().unwrap();
        let run = run.unwrap();
        m.shows(run);
        assert!(m.has_echo());
        assert_eq!(m.said(), said);
        assert!(m.texts()[0].starts_with("Speaker 1: Alpha."));
        let runs = m.db.store().list_runs(m.m).unwrap();
        let runs: Vec<RunId> = runs.into_iter().map(|r| r.id).collect();
        assert_eq!(runs, [first, restored, run]);

        // The other way round: the marks are on the run that has the words.
        m.go(RemoveEcho);
        let runs = m.db.store().list_runs(m.m).unwrap().len();
        let run = with_hand(&m, Restore, "complete_run", || {
            let model = m.model();
            rebuild_run(m.db.store(), &model, m.m, RebuildWhy::Add, &|| false).unwrap();
        });
        m.shows(run.unwrap());
        assert!(m.has_echo());
        assert_eq!(m.said(), said);
        assert_eq!(m.db.store().list_runs(m.m).unwrap().len(), runs + 2);
    });
}

/// Echo words are taken out and put back while the model is at work on the run
/// that had them. That one is replaced, and the marks go to the new one.
#[test]
fn a_run_that_is_gone_meanwhile_is_a_late_result() {
    for is_written in [false, true] {
        both(|mut m| {
            // Without marks yet.
            let gone = restore_echo_dropped(m.db.store(), &PunctSource::None, m.run);
            let gone = gone.unwrap().run;
            m.shows(gone);
            let said = m.said();
            let replace = || {
                let store = m.db.store();
                let first = remove_restored_echo(store, gone).unwrap();
                restore_echo_dropped(store, &PunctSource::None, first).unwrap();
                assert!(store.get_run(gone).is_err());
            };
            let run = if is_written {
                with_hand(&m, Add, "create_run", replace)
            } else {
                let asked = AtomicUsize::new(0);
                let cancel = || {
                    if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                        replace();
                    }
                    false
                };
                let store = m.db.store();
                let done = rebuild_run(store, &m.model(), m.m, RebuildWhy::Add, &cancel);
                done.map(|done| done.run.unwrap_or_else(|| panic!("{done:?}")))
            };
            m.shows(run.unwrap());
            assert!(m.has_echo());
            assert_eq!(m.said(), said);
            assert!(m.texts()[0].starts_with("Speaker 1: Alpha."));
        });
    }
}

/// It is tried three times.
#[test]
fn a_rebuild_that_is_always_too_late_says_so() {
    for step in [Add, Restore] {
        both(|mut m| {
            // Two other runs that can be shown in turn, both with echo words
            // to put back and without marks.
            m.go(Add);
            m.go(Remove);
            let other = m.run;
            m.go(Add);
            m.go(Remove);
            let runs = m.db.store().list_runs(m.m).unwrap().len();
            let tries = AtomicUsize::new(0);
            let shown = Mutex::new([other, m.run]);
            let store = Watched::new(m.db.store(), |write| {
                if write == "complete_run" {
                    tries.fetch_add(1, Ordering::SeqCst);
                    let mut shown = shown.lock().unwrap();
                    shown.reverse();
                    m.db.store().activate(m.m, shown[1], Expect::Anything)?;
                }
                Ok(())
            });
            let done = take(&store, &m.model(), m.m, m.run, step).unwrap_err();
            drop(store);
            assert!(is_meeting_changed(&done), "{done}");
            assert_eq!(done.to_string(), meeting_changed().to_string());
            assert_eq!(tries.into_inner(), 3);
            assert_eq!(m.db.store().list_runs(m.m).unwrap().len(), runs);
            m.shows(other);
        });
    }
}

#[test]
fn a_meeting_that_is_busy_by_then_stays_as_it_is() {
    for (step, write) in MOMENTS {
        both(|mut m| {
            match step {
                Remove => m.go(Add),
                RemoveEcho => m.go(Restore),
                _ => {}
            }
            let before = m.db.whole(m.m);
            let status = |status| m.db.store().set_meeting_status(m.m, status).unwrap();
            let run = with_hand(&m, step, write, || status(MeetingStatus::Processing));
            let why = run.unwrap_err().to_string();
            assert!(why.contains("still being finalized"), "{step:?}: {why}");
            status(MeetingStatus::Done);
            assert_eq!(m.db.whole(m.m), before, "{step:?}, {write}");
        });
    }
}

/// The screen is out of date: nothing is put into a run that is not the one
/// the user saw.
#[test]
fn echo_words_go_back_only_into_the_run_they_are_asked_for() {
    both(|mut m| {
        let seen = m.run;
        m.go(Add);
        let before = m.db.whole(m.m);
        let why = restore_echo_dropped(m.db.store(), &PunctSource::None, seen).unwrap_err();
        assert!(why.to_string().contains("shows now"), "{why}");
        assert_eq!(m.db.whole(m.m), before);
    });
}

/// Restoring once more replaces the earlier restored run, but not if that is
/// the last one with somebody the user named.
#[test]
fn an_earlier_restored_run_stays_as_long_as_a_name_needs_it() {
    both(|mut m| {
        let first = m.run;
        let mut t = transcript(&SAID);
        t.speakers.push(NewSpeaker {
            channel: Loopback,
            engine_label: "spk_9".into(),
            display_name: None,
            color: None,
            needs_review: false,
        });
        t.segments[2].speaker = t.speakers.len() - 1;
        let store = m.db.store();
        let earlier = add_run(store, m.m, &t);
        let info = serde_json::json!({"echo": {"restored": true, "restored_from": first.0}});
        store.set_run_engine_info(earlier, info).unwrap();
        store.set_current_run(m.m, earlier).unwrap();
        let rows = store.run_speakers(earlier).unwrap();
        let zoe = rows.iter().find(|s| s.engine_label == "spk_9").unwrap().id;
        store.rename_speaker(zoe, "Zoe", None).unwrap();
        store.set_current_run(m.m, first).unwrap();
        m.reopen();
        assert!(m.db.store().needed_as_evidence(earlier).unwrap(), "setup");

        m.go(Restore);
        let again = m.run;
        assert!(m.db.store().get_run(earlier).is_ok());
        // Nobody asks for her any more.
        let list = m.db.store().review(m.m).unwrap();
        m.db.store()
            .dismiss_person(m.m, list.names[0].person)
            .unwrap();
        m.go(RemoveEcho);
        m.go(Restore);
        for gone in [earlier, again] {
            assert!(m.db.store().get_run(gone).is_err(), "{gone}");
        }
    });
}

// ---- failures ----------------------------------------------------------------------------------------

/// The disk is full at one write, or from one write on until the app is
/// started again. Either way the meeting is as it was, and the same step
/// works then.
#[test]
fn a_write_that_fails_leaves_the_meeting_as_it_was() {
    for step in [Add, Remove, Restore, RemoveEcho] {
        for for_good in [false, true] {
            both(|mut m| {
                let change = m.edit("india", "hotel IndiGo, juliet kilo");
                m.apply(change);
                // Restore again: the run of the first time goes.
                m.go(Restore);
                if step != RemoveEcho {
                    m.go(RemoveEcho);
                }
                if step == Remove {
                    m.go(Add);
                }
                let (said, before) = (m.said(), m.db.whole(m.m));
                let mut failed = 0;
                let run = loop {
                    let calls = AtomicUsize::new(0);
                    let store = Watched::new(m.db.store(), |_| {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n == failed || (for_good && n > failed) {
                            return Err(StoreError::Backend("the disk is full".into()));
                        }
                        Ok(())
                    });
                    let done = take(&store, &m.model(), m.m, m.run, step);
                    drop(store);
                    let why = match done {
                        Ok(run) => break run,
                        Err(why) => why.to_string(),
                    };
                    assert!(why.contains("the disk is full"), "{why}");
                    if for_good {
                        // The next start.
                        recover_interrupted_imports(m.db.store()).unwrap();
                    }
                    assert_eq!(m.db.whole(m.m), before, "{step:?}, write {failed}");
                    failed += 1;
                };
                let writes = if step == RemoveEcho { 1 } else { 4 };
                assert!(failed >= writes, "{step:?}: {failed}");
                m.shows(run);
                assert_eq!(m.said(), said);
            });
        }
    }
}

#[test]
fn a_model_that_fails_changes_no_text() {
    let failing = |panics: bool| {
        PunctSource::factory(move || {
            FixturePunctuator::new(move |_, _| {
                assert!(!panics, "the model blew up");
                Err(CoreError::Models("no".into()))
            })
        })
    };
    for panics in [false, true] {
        both(|mut m| {
            let change = m.edit("india", "hotel IndiGo, juliet kilo");
            m.apply(change);
            let (said, before) = (m.said(), m.db.whole(m.m));
            let store = m.db.store();
            let done = rebuild_run(store, &failing(panics), m.m, RebuildWhy::Add, &|| false);
            let done = done.unwrap();
            assert_eq!(
                (done.run, done.punctuation.reason),
                (None, PunctReason::Error)
            );
            assert_eq!(m.db.whole(m.m), before);
            // The echo words are what was asked for.
            let done = restore_echo_dropped(store, &failing(panics), m.run).unwrap();
            m.shows(done.run);
            assert!(m.has_echo());
            assert_eq!(m.said(), said);
        });
    }
}
