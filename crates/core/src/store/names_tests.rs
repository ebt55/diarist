//! What becomes of names over several transcriptions (`store::names`), each case
//! on both stores: guesses and their marks, names without a speaker, meetings
//! from before there were persons, and transcripts that cannot be read.

use super::commands_tests::{both as both_desks, old_move, Db, Desk};
use super::corrections::{CorrectionBackend, GivenName, Identity};
use super::switch_tests::{
    add, both, new_meeting, somebody, talk, Meet, Talk, ONE, ONLY_ONE, SWAPPED, THREE, TWO,
};
use super::{switch, Activation, Completion, Expect, NewSpeaker, Operation, StoreError};
use crate::corrections::Reason;
use crate::transcript::UNKNOWN_LABEL;
use crate::types::{Channel, EditState, RunId, RunKind, RunStatus, SpeakerId};
use crate::views::{Correction, MoveTarget};

use Channel::{Loopback, Mic};
use Operation::{EchoRestore, ProcessAgain, Punctuate, Record};

/// The second one says little.
const APART: [Talk; 5] = [
    (Loopback, "spk_0", 0, 14),
    (Loopback, "spk_1", 14, 17),
    (Loopback, "spk_2", 17, 30),
    (Loopback, "spk_0", 30, 33),
    (Loopback, "spk_2", 33, 36),
];
/// The first two are one speaker.
const JOINED: [Talk; 4] = [
    (Loopback, "spk_0", 0, 17),
    (Loopback, "spk_1", 17, 30),
    (Loopback, "spk_0", 30, 33),
    (Loopback, "spk_1", 33, 36),
];

impl Meet {
    fn is_marked(&self, second: i64) -> bool {
        self.row_at(Loopback, second).needs_review
    }

    fn is_needed(&self, run: RunId) -> bool {
        self.store().needed_as_evidence(run).unwrap()
    }

    fn names(&self) -> Vec<String> {
        let rows = self.rows().into_iter();
        rows.filter_map(|s| s.display_name).collect()
    }

    /// The speaker at `one` second into the one at the `other`.
    fn merge(&mut self, one: i64, other: i64) {
        let (one, other) = (self.at_second(one), self.at_second(other));
        self.store().merge_speakers(one, other).unwrap();
        self.reload();
    }

    /// The only one who is merged into somebody.
    fn unmerge(&mut self) {
        let merged = self.rows().into_iter().filter(|s| s.merged_into.is_some());
        let merged: Vec<SpeakerId> = merged.map(|s| s.id).collect();
        assert_eq!(merged.len(), 1);
        self.store().unmerge_speaker(merged[0]).unwrap();
        self.reload();
    }

    /// Writes a mark or an anchor as an older version left it.
    fn write_row(&self, id: SpeakerId, change: impl Fn(&mut crate::types::Speaker)) {
        let write = |b: &mut dyn CorrectionBackend| {
            let mut row = b.speaker(id)?;
            change(&mut row.speaker);
            b.write_speaker(&row)
        };
        self.db.transact(self.m, write).unwrap();
    }
}

// ---- a guess ---------------------------------------------------------------------------

/// "Ann" says little and is taken for the one who talks before her. One line
/// of somebody else was moved to her.
fn guessed(d: Desk) -> (Meet, RunId) {
    let mut m = Meet::new(d.db, &APART);
    m.name(15, "Ann");
    let ann = m.at_second(15);
    m.store().set_speaker_color(ann, "#123456").unwrap();
    m.reload();
    m.move_line(34, MoveTarget::Speaker(ann));
    let first = m.run;
    m.transcribe(&JOINED);
    (m, first)
}

/// The name is at the speaker it was guessed for, and says so.
fn assert_is_a_guess(m: &Meet, first: RunId) {
    assert_eq!([m.who(0), m.who(34)], ["Ann", "Ann"]);
    assert_eq!(m.at_second(0), m.at_second(34));
    assert_eq!(m.row_at(Loopback, 0).color.as_deref(), Some("#123456"));
    assert!(m.is_marked(0));
    assert_eq!(m.unresolved_names(), Vec::<String>::new());
    assert!(m.is_needed(first), "nothing else says who Ann is");
}

#[test]
fn a_wrong_guess_is_taken_back() {
    for typed in ["Xavier", ""] {
        both_desks(|d| {
            let (mut m, first) = guessed(d);
            assert_is_a_guess(&m, first);
            // Not by hearing the same again.
            m.transcribe(&JOINED);
            assert_is_a_guess(&m, first);

            m.name(0, typed);
            let xavier = if typed.is_empty() { "Speaker 1" } else { typed };
            assert_eq!([m.who(0), m.who(34)], [xavier, "Ann"]);
            let (long, moved) = (m.row_at(Loopback, 0), m.row_at(Loopback, 34));
            assert_eq!((long.needs_review, long.color), (false, None));
            assert!(moved.engine_label.starts_with("user_"));
            assert_eq!(moved.color.as_deref(), Some("#123456"));
            assert_eq!(m.unresolved_names(), ["Ann"]);
            assert!(m.is_needed(first));
            m.no_two_rows_of_one_person();

            // Where the two are apart.
            m.show(first);
            assert_eq!([m.who(0), m.who(15), m.who(34)], [xavier, "Ann", "Ann"]);
            assert_eq!(m.at_second(15), m.at_second(34));
            assert_eq!([m.is_marked(0), m.is_marked(15)], [false, false]);
            assert_eq!(m.unresolved_names(), Vec::<String>::new());

            // It is not guessed again.
            m.transcribe(&JOINED);
            assert_eq!([m.who(0), m.who(34)], [xavier, "Ann"]);
            assert!(!m.is_marked(0));
            assert_eq!(m.unresolved_names(), ["Ann"]);
            assert!(m.is_needed(first));
        });
    }
}

#[test]
fn a_guess_the_user_agrees_with_is_none_any_more() {
    for typed in [Some("Ann"), Some(" aNN "), None] {
        both_desks(|d| {
            let (mut m, first) = guessed(d);
            match typed {
                Some(name) => m.name(0, name),
                None => {
                    m.store().mark_reviewed(m.at_second(0)).unwrap();
                    m.reload();
                }
            }
            let ann = typed.map_or("Ann", str::trim);
            for again in [false, true] {
                if again {
                    m.transcribe(&JOINED);
                }
                assert_eq!([m.who(0), m.who(34)], [ann, ann]);
                assert!(!m.is_marked(0));
                assert_eq!(m.unresolved_names(), Vec::<String>::new());
                assert!(!m.is_needed(first));
            }
            // A name like any other.
            m.name(0, "Xavier");
            assert_eq!([m.who(0), m.who(34)], ["Xavier", "Xavier"]);
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
        });
    }
}

/// Only capitals and blanks do not make another name.
#[test]
fn which_names_are_the_same() {
    let same = |a: &str, b: &str| super::commands::is_same_name(a, b);
    assert!(same("ann  LEE ", "Ann Lee") && same("\u{c9}va", "\u{e9}va"));
    assert!(!same("Ann", "Ann Lee") && !same("Ann Lee", "AnnLee") && !same("Ann", "Anne"));
}

/// Two can have one name. Who is meant is said by the person.
#[test]
fn a_name_given_to_a_guess_of_the_same_name_is_another_ones() {
    let four = [&APART[..], &[(Loopback, "spk_3", 40, 43)]].concat();
    both_desks(|d| {
        let mut m = Meet::new(d.db, &four);
        m.name(15, "Alex");
        m.name(41, "Alex");
        let first = m.run;
        m.transcribe(&JOINED);
        assert_eq!((m.who(0).as_str(), m.unresolved().len()), ("Alex", 1));
        let (other, long) = (m.unresolved()[0].person, m.at_second(0));
        m.store().give_person(m.m, other, long).unwrap();
        m.reload();
        assert_eq!(m.who(0), "Alex");
        assert!(!m.is_marked(0));
        // The one who was guessed is listed now.
        let lost = m.unresolved();
        assert_eq!(lost.len(), 1);
        assert_eq!(
            (lost[0].name.as_str(), lost[0].start_ms),
            ("Alex", Some(14_000))
        );
        assert_ne!(lost[0].person, other);
        m.show(first);
        assert_eq!([m.who(0), m.who(15), m.who(41)], ["Alex", "Alex", "Alex"]);
    });
}

/// She is heard on her own again, as she was at first. A guess in between does
/// not keep her name from her.
#[test]
fn a_guess_is_not_carried_to_the_next_transcription() {
    both_desks(|d| {
        let (mut m, first) = with_a_guess(d, |m| {
            let edit = m.edit(&m.w(15), "typed by me");
            m.apply(edit);
        });
        let second = m.run;
        m.transcribe(&APART);
        assert_eq!([m.who(0), m.who_said("typed")], ["Speaker 1", "Ann"]);
        let ann = &m.screen.lines[m.n("typed")].0;
        assert_eq!([m.is_marked(0), ann.needs_review], [false, true]);
        assert_eq!(m.unresolved_names(), ["Zoe"]);
        assert!(m.is_needed(first));
        // Neither is it left where it was made.
        let rows = m.store().run_speakers(second).unwrap();
        assert!(!rows.iter().any(|s| s.needs_review));
    });
}

/// The dialog was open when another transcript came, on which "Ann" is only a
/// guess. What the user says of her there says nothing about that.
#[test]
fn a_late_name_goes_along_a_guess() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let ann = m.at_second(15);
        m.store().set_speaker_color(ann, "#123456").unwrap();
        m.reload();
        let first = m.run;
        m.transcribe(&JOINED);
        m.store().rename_speaker(ann, "Anne", None).unwrap();
        m.store().set_speaker_color(ann, "#654321").unwrap();
        m.reload();
        assert_eq!((m.who(0).as_str(), m.is_marked(0)), ("Anne", true));
        assert_eq!(m.row_at(Loopback, 0).color.as_deref(), Some("#654321"));
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        // The same name, too, is said of her and not of the guess.
        m.store().rename_speaker(ann, "Anne", None).unwrap();
        m.reload();
        assert!(m.is_marked(0) && m.is_needed(first));
        // It is still one that can be wrong.
        m.name(0, "Xavier");
        assert_eq!(m.row_at(Loopback, 0).color, None);
        assert_eq!(m.unresolved_names(), ["Anne"]);
    });
    // Nobody has a name then.
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let (ann, first) = (m.at_second(15), m.run);
        m.transcribe(&JOINED);
        m.store().rename_speaker(ann, "", None).unwrap();
        m.reload();
        assert_eq!(m.who(0), "Speaker 1");
        assert!(!m.is_marked(0) && !m.is_needed(first));
        m.name(0, "Xavier");
        m.show(first);
        assert_eq!([m.who(0), m.who(15)], ["Xavier", "Speaker 2"]);
    });
}

/// Nor does it say that somebody has looked at the guess. A mark she had where
/// she was named is gone.
#[test]
fn a_late_name_takes_her_own_mark_away() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let (ann, first) = (m.at_second(15), m.run);
        m.write_row(ann, |s| s.needs_review = true);
        m.reload();
        m.transcribe(&JOINED);
        m.store().rename_speaker(ann, "Anne", None).unwrap();
        m.reload();
        assert!(m.is_marked(0));
        m.show(first);
        assert_eq!([m.is_marked(0), m.is_marked(15)], [false, false]);
    });
}

/// The same with a merge. Ann is Bob: nobody has to look for her.
#[test]
fn a_late_merge_goes_along_a_guess() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        m.name(20, "Bob");
        let (ann, bob) = (m.at_second(15), m.at_second(20));
        m.transcribe(&JOINED);
        assert_eq!([m.who(0), m.who(20)], ["Ann", "Bob"]);
        m.store().merge_speakers(ann, bob).unwrap();
        m.reload();
        assert_eq!([m.who(0), m.who(20)], ["Bob", "Bob"]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// The user gives a line to the speaker they see, whose name is a guess. It
/// goes where that one goes.
#[test]
fn a_line_moved_to_a_guess_is_the_speakers() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        m.transcribe(&JOINED);
        let long = m.at_second(0);
        m.move_line(34, MoveTarget::Speaker(long));
        assert_eq!(m.who(34), "Ann");
        m.name(0, "Xavier");
        assert_eq!([m.who(0), m.who(34)], ["Xavier", "Xavier"]);
        assert_eq!(m.unresolved_names(), ["Ann"]);
    });
}

/// Dismissed while somebody was taken for her on the run before.
#[test]
fn a_dismissed_name_is_no_guess_any_more() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let first = m.run;
        m.transcribe(&JOINED);
        m.transcribe(&[(Loopback, "spk_0", 17, 30), (Loopback, "spk_0", 33, 36)]);
        let ann = m.unresolved()[0].person;
        m.store().dismiss_person(m.m, ann).unwrap();
        m.reload();
        assert!(!m.is_needed(first));
        // Nobody asks again, and nobody has the name.
        m.transcribe(&JOINED);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        assert_eq!(m.who(0), "Speaker 1");
        assert!(!m.is_needed(first));
    });
}

/// The speaker a name was guessed for is not on a copy of the transcript. What
/// the user says of the name there is said of the one who was named.
#[test]
fn a_guess_can_be_listed_and_answered() {
    for is_given in [false, true] {
        both_desks(|d| {
            let (mut m, _) = guessed(d);
            m.rebuild(&[JOINED[1], JOINED[3]]);
            assert_eq!(m.unresolved_names(), ["Ann"]);
            let (ann, bob) = (m.unresolved()[0].person, m.at_second(20));
            if is_given {
                m.store().give_person(m.m, ann, bob).unwrap();
            } else {
                m.store().dismiss_person(m.m, ann).unwrap();
            }
            m.reload();
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            m.transcribe(&JOINED);
            let bob = if is_given { "Ann" } else { "Speaker 2" };
            assert_eq!([m.who(0).as_str(), m.who(20).as_str()], ["Speaker 1", bob]);
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
        });
    }
}

/// A guess is made for one run. What the user says meanwhile counts more than
/// making it again.
#[test]
fn a_settled_name_wins_over_a_new_guess() {
    let sides = |d: Desk| {
        let (m, first) = guessed(d);
        let second = m.run;
        (m, first, second)
    };
    // They said nothing.
    both_desks(|d| {
        let (mut m, first, second) = sides(d);
        m.show(first);
        m.show(second);
        assert_is_a_guess(&m, first);
    });
    // They looked at it where it was made.
    both_desks(|d| {
        let (mut m, first, second) = sides(d);
        m.store().mark_reviewed(m.at_second(0)).unwrap();
        m.reload();
        m.show(first);
        m.show(second);
        assert_eq!(m.who(0), "Ann");
        assert!(!m.is_marked(0));
        assert!(!m.is_needed(first));
    });
    // Or on a run that was made after it.
    for by_name in [true, false] {
        both_desks(|d| {
            let (mut m, _, second) = sides(d);
            m.transcribe(&JOINED);
            match by_name {
                true => m.name(0, "Ann"),
                false => m.store().mark_reviewed(m.at_second(0)).unwrap(),
            }
            m.reload();
            m.show(second);
            assert_eq!(m.who(0), "Ann");
            assert!(!m.is_marked(0));
        });
    }
    // On the first run she is somebody else than the long one, whom they name.
    both_desks(|d| {
        let (mut m, first, second) = sides(d);
        m.show(first);
        assert_eq!([m.who(0), m.who(15)], ["Speaker 1", "Ann"]);
        assert_eq!([m.is_marked(0), m.is_marked(15)], [false, false]);
        m.name(0, "Xavier");
        m.show(second);
        assert_eq!([m.who(0), m.who(34)], ["Xavier", "Ann"]);
        assert!(!m.is_marked(0));
        assert_eq!(m.unresolved_names(), ["Ann"]);
    });
    // Or they name her there. Whom the second run hears as one is still a
    // guess, and has the new name.
    both_desks(|d| {
        let (mut m, first, second) = sides(d);
        m.show(first);
        m.name(15, "Anna");
        m.show(second);
        assert_eq!([m.who(0), m.who(34)], ["Anna", "Anna"]);
        assert!(m.is_marked(0));
        m.show(first);
        assert_eq!([m.who(0), m.who(15)], ["Speaker 1", "Anna"]);
        assert_eq!([m.is_marked(0), m.is_marked(15)], [false, false]);
    });
    // Or do not want to be asked about her.
    both_desks(|d| {
        let (mut m, first, second) = sides(d);
        m.show(first);
        m.transcribe(&[APART[0], APART[2]]);
        let ann = m.unresolved()[0].person;
        m.store().dismiss_person(m.m, ann).unwrap();
        m.reload();
        m.show(second);
        assert_eq!([m.who(0), m.who(34)], ["Speaker 1", "Ann"]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// How the user says that "Ann" at the first speaker is wrong.
#[derive(Debug, Clone, Copy)]
enum Wrong {
    Named(&'static str),
    Given,
    Merged,
}

const WRONG: [Wrong; 5] = [
    Wrong::Named("Anne"),
    Wrong::Named("Xavier"),
    Wrong::Named(""),
    Wrong::Given,
    Wrong::Merged,
];

/// "Ann" is a guess at the first speaker, and "Zoe" has none. `made` is what
/// the user corrected where both were heard.
fn with_a_guess(d: Desk, made: impl Fn(&mut Meet)) -> (Meet, RunId) {
    let heard = [&APART[..], &[(Loopback, "spk_3", 40, 43)]].concat();
    let mut m = Meet::new(d.db, &heard);
    m.name(15, "Ann");
    m.name(41, "Zoe");
    made(&mut m);
    let first = m.run;
    m.transcribe(&JOINED);
    assert_eq!((m.who(0).as_str(), m.is_marked(0)), ("Ann", true));
    assert_eq!(m.unresolved_names(), ["Zoe"]);
    (m, first)
}

impl Meet {
    /// Gives who the first speaker is then.
    fn say_wrong(&mut self, how: Wrong) -> String {
        let long = self.at_second(0);
        let store = self.store();
        let name = match how {
            Wrong::Named(name) => {
                store.rename_speaker(long, name, None).unwrap();
                if name.is_empty() {
                    "Speaker 1"
                } else {
                    name
                }
            }
            Wrong::Given => {
                let zoe = self.unresolved()[0].person;
                store.give_person(self.m, zoe, long).unwrap();
                "Zoe"
            }
            Wrong::Merged => {
                let other = self.at_second(20);
                store.merge_speakers(long, other).unwrap();
                "Speaker 2"
            }
        };
        self.reload();
        name.into()
    }

    /// Who has this word.
    fn who_said(&self, word: &str) -> String {
        self.screen.lines[self.n(word)].0.speaker_name.clone()
    }
}

/// The name was wrong. What the user typed in the lines of that speaker, and
/// what they moved away from there, is not.
#[test]
fn a_wrong_guess_takes_no_correction_away() {
    for how in WRONG {
        both_desks(|d| {
            let (mut m, first) = with_a_guess(d, |m| {
                let edit = m.edit(&m.w(15), "typed by me");
                m.apply(edit);
                let third = m.at_second(20);
                m.move_line(41, MoveTarget::Speaker(third));
                m.apply(Correction::Undo);
            });
            assert_eq!(m.who_said("typed"), "Ann");
            let name = m.say_wrong(how);
            assert_eq!(m.who_said("typed"), name, "{how:?}");
            assert_eq!([m.who(0), m.who(31)], [&*name, &name], "{how:?}");
            let lost = match how {
                Wrong::Given => vec!["Ann"],
                _ => vec!["Ann", "Zoe"],
            };
            let mut names = m.unresolved_names();
            names.sort();
            assert_eq!(names, lost, "{how:?}");
            assert!(m.review().is_empty() && !m.is_marked(0));
            // Not on a copy either, nor where the two are heard apart.
            m.rebuild(&JOINED);
            assert_eq!(m.who_said("typed"), name, "{how:?}");
            m.show(first);
            assert_eq!(m.who_said("typed"), "Ann", "{how:?}");
            assert!(m.review().is_empty());
        });
    }
}

#[test]
fn a_wrong_guess_leaves_a_line_moved_away_where_it_is() {
    for how in WRONG {
        both_desks(|d| {
            let (mut m, _) = with_a_guess(d, |m| {
                let third = m.at_second(20);
                m.move_line(15, MoveTarget::Speaker(third));
            });
            assert_eq!(m.who(15), m.who(20));
            m.say_wrong(how);
            assert_eq!(m.who(15), m.who(20), "{how:?}");
            // A copy asks again who is heard there.
            m.rebuild(&JOINED);
            assert_eq!(m.who(15), m.who(20), "{how:?}: {:?}", m.states());
            assert_eq!(m.states(), [(EditState::Applied, None)]);
        });
    }
}

/// Typed in a line that was moved to Ann then: the speaker who is heard there
/// now was expected only as long as he was Ann.
#[test]
fn a_wrong_guess_leaves_a_text_in_a_line_that_was_moved() {
    for text in ["typed w70", "w67 w68 w69 w70 w71"] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &APART);
            m.name(15, "Ann");
            let edit = m.edit(&m.w(34), text);
            m.apply(edit);
            m.move_line(35, MoveTarget::Speaker(m.at_second(15)));
            // The move has nothing to do with this one.
            let edit = m.edit(&m.w(20), "typed there");
            m.apply(edit);
            let another = |m: &Meet| {
                let all = m.edits().into_iter().map(|e| e.payload);
                all.filter(|p| p.contains("there")).collect::<Vec<_>>()
            };
            let before = another(&m);
            assert_eq!(before.len(), 1);
            let mut other = JOINED;
            other[3].1 = "spk_0";
            m.transcribe(&other);
            assert_eq!([m.who(0), m.who(35)], ["Ann", "Ann"]);
            let stays = |m: &Meet, when: &str| {
                let is_applied = |s: &(EditState, _)| *s == (EditState::Applied, None);
                assert!(
                    m.states().iter().all(is_applied),
                    "{when}: {:?}",
                    m.states()
                );
                assert_eq!(m.who(35), "Ann");
            };
            stays(&m, "a guess");
            m.name(0, "Xavier");
            stays(&m, "taken back");
            assert_eq!(another(&m), before);
            m.transcribe(&other);
            assert_eq!(m.who(0), "Xavier");
            stays(&m, "the next one");
        });
    }
}

/// The user gave the speaker a colour, so that nobody is taken for them on the
/// next transcription. Until then the text was in their lines.
#[test]
fn a_guess_that_is_not_made_again_leaves_the_text_in_the_line() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let edit = m.edit(&m.w(15), "typed w31 w32 w33");
        m.apply(edit);
        m.transcribe(&JOINED);
        assert_eq!(
            (m.who(0).as_str(), m.who_said("typed")),
            ("Ann", "Ann".into())
        );
        let id = m.at_second(0);
        m.store().set_speaker_color(id, "#123456").unwrap();
        m.reload();
        m.transcribe(&JOINED);
        assert_eq!(m.unresolved_names(), ["Ann"]);
        assert_eq!(m.states(), [(EditState::Applied, None)]);
        assert_eq!(m.who_said("typed"), "Speaker 1");
    });
}

/// It never was in the lines of that speaker. When its words are heard again,
/// they are somebody else's.
#[test]
fn a_wrong_guess_says_nothing_about_a_correction_that_waits() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let edit = m.edit(&m.w(16), "w28 w29 w30 w31 typed");
        m.apply(edit);
        let mut less = JOINED;
        less[0].3 = 16;
        m.transcribe(&less);
        assert_eq!((m.who(0).as_str(), m.is_marked(0)), ("Ann", true));
        assert_eq!(m.states()[0].0, EditState::Unplaced);
        m.name(0, "Xavier");
        m.transcribe(&JOINED);
        assert_eq!(m.who(16), "Xavier");
        let speaker = Some("speaker".to_owned());
        assert_eq!(m.states(), [(EditState::Unplaced, speaker)]);
    });
}

/// What the user decides about a correction while a guess stands does not make
/// the guess true.
#[test]
fn a_decision_about_a_correction_does_not_keep_the_guess() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let ann = m.at_second(15);
        m.move_line(34, MoveTarget::Speaker(ann));
        m.move_line(31, MoveTarget::Speaker(ann));
        // One line is gone, and the other one has other words.
        let mut said = talk(&JOINED[..3]);
        let last = said.words.len() - 1;
        for (n, word) in ["some", "thing", "else"].into_iter().enumerate() {
            said.words[last - 3 + n].text = word.into();
        }
        said.segments[2].text = "w60 w61 some thing else w65".into();
        let run = add(m.store(), m.m, &said, (ProcessAgain, None));
        m.show(run);
        assert_eq!([m.who(0), m.who(30)], ["Ann", "Ann"]);
        let states: Vec<EditState> = m.states().into_iter().map(|s| s.0).collect();
        assert_eq!(states, [EditState::Unplaced, EditState::Check]);
        let edit = m.edits()[1].id;
        m.apply(Correction::KeepMine { edit });
        let place = m.place(&m.w(18), &m.w(20));
        m.apply(place);
        assert_eq!(m.who(20), "Ann");
        assert!(m.review().is_empty());
        m.name(0, "Xavier");
        assert_eq!([m.who(0), m.who(20), m.who(30)], ["Xavier", "Ann", "Ann"]);
    });
}

/// The user's own colour is not the guess's.
#[test]
fn a_colour_chosen_for_a_guess_stays_with_the_speaker() {
    both_desks(|d| {
        let (mut m, _) = guessed(d);
        let long = m.at_second(0);
        m.store().set_speaker_color(long, "#abcdef").unwrap();
        m.reload();
        m.name(0, "Xavier");
        let color = |second| m.row_at(Loopback, second).color;
        assert_eq!(color(0).as_deref(), Some("#abcdef"));
        assert_eq!(color(34).as_deref(), Some("#123456"));
    });
}

/// Nobody was known where the name went. It is a guess all the same.
#[test]
fn a_guess_at_somebody_new_is_taken_back_too() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let first = m.run;
        m.transcribe(&APART);
        assert_eq!(m.who(15), "Ann");
        assert!(m.is_marked(15), "she says too little to be sure");
        m.name(15, "Carl");
        assert_eq!(m.unresolved_names(), ["Ann"]);
        assert!(m.is_needed(first));
        // Carl is somebody else, whom only the second run has.
        m.show(first);
        assert_eq!(m.who(15), "Ann");
        assert_eq!(m.unresolved_names(), ["Carl"]);
    });
}

/// A guess about a guess: one name, taken back as a whole.
#[test]
fn a_guess_goes_on_from_a_guess() {
    let without: [Talk; 2] = [(Loopback, "spk_0", 17, 30), (Loopback, "spk_0", 33, 36)];
    both_desks(|d| {
        let (mut m, first) = guessed(d);
        let second = m.run;
        m.transcribe(&without);
        assert_eq!(m.unresolved_names(), ["Ann"]);
        assert_eq!(m.who(34), "Ann");
        m.transcribe(&JOINED);
        assert_eq!(m.who(0), "Ann");
        assert!(m.is_marked(0));
        m.name(0, "Xavier");
        assert_eq!([m.who(0), m.who(34)], ["Xavier", "Ann"]);
        assert_eq!(m.unresolved_names(), ["Ann"]);
        let last = m.run;
        m.store().delete_run(second).unwrap();
        // The first transcript has a speaker of its own there, without a name.
        m.show(first);
        assert_eq!([m.who(0), m.who(15)], ["Xavier", "Ann"]);
        assert_eq!([m.is_marked(0), m.is_marked(15)], [true, false]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        assert!(m.is_needed(last));
    });
}

/// A guess whose speaker is gone, too, is given to somebody: that settles it.
#[test]
fn a_guess_that_is_given_is_final() {
    both_desks(|d| {
        let (mut m, first) = guessed(d);
        m.transcribe(&APART[2..3]);
        let ann = m.unresolved()[0].person;
        let to = m.at_second(20);
        m.store().give_person(m.m, ann, to).unwrap();
        m.reload();
        assert!(!m.is_needed(first));
        m.name(20, "Xavier");
        assert_eq!(m.names(), ["Xavier"]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// "Dana" is named from a line of a speaker who was two voices, and is guessed
/// to be somebody else. The user says who that is. Her line leads to her again,
/// and that one stays away from it.
#[test]
fn a_line_stays_with_the_one_who_was_named_there() {
    let heard = [
        (Loopback, "spk_0", 0, 14),
        (Loopback, "spk_1", 14, 17),
        (Loopback, "spk_2", 17, 20),
        (Loopback, "spk_1", 20, 33),
        (Loopback, "spk_3", 40, 43),
    ];
    let joined = [
        (Loopback, "spk_0", 0, 17),
        (Loopback, "spk_2", 17, 20),
        (Loopback, "spk_1", 20, 33),
    ];
    let mut apart = heard;
    apart[3].1 = "spk_4";
    let line = |s: &crate::types::Speaker| s.name_anchor_start_ms;
    for is_given in [false, true] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &heard);
            m.name(41, "Zoe");
            m.name_from_line(15, "Dana");
            let first = m.run;
            m.transcribe(&joined);
            assert_eq!(m.who(0), "Dana");
            assert!(m.is_marked(0));
            assert_eq!(line(&m.row_at(Loopback, 0)), Some(14_000));
            let there = if is_given { "Zoe" } else { "Xavier" };
            if is_given {
                let lost = m.unresolved();
                let zoe = lost.iter().find(|n| n.name == "Zoe").unwrap().person;
                m.store().give_person(m.m, zoe, m.at_second(0)).unwrap();
                m.reload();
            } else {
                m.name(0, there);
            }
            assert_eq!(line(&m.row_at(Loopback, 0)), None);
            let rows = m.store().run_speakers(first).unwrap();
            let dana = rows.iter().find(|s| s.engine_label == "spk_1").unwrap();
            assert_eq!(line(dana), Some(14_000));

            // By her talk she would be the one from 20 to 33.
            m.transcribe(&apart);
            assert_eq!([m.who(0), m.who(15)], [there, "Dana"]);
            assert_ne!(m.who(25), "Dana");
            assert!(m.is_marked(15));
        });
    }
}

/// A name that was taken away leaves no line behind, on any run. A better
/// spelling keeps it.
#[test]
fn a_cleared_name_forgets_its_line_everywhere() {
    both(|mut m| {
        m.name_from_line(12, "Bob");
        let first = m.run;
        m.transcribe(&SWAPPED);
        let lines = |m: &Meet| -> Vec<bool> {
            let rows = [first, m.run].map(|run| m.store().run_speakers(run).unwrap());
            let rows = rows.iter().flatten();
            let named = rows.filter(|s| s.display_name.is_some());
            named.map(|s| s.name_anchor_start_ms.is_some()).collect()
        };
        assert_eq!(lines(&m), [true, true]);
        m.name(12, "Bobby");
        assert_eq!(lines(&m), [true, true]);
        m.name(12, "");
        m.name(12, "Eve");
        assert_eq!(lines(&m), [false, false]);
        m.show(first);
        assert_eq!(m.who(12), "Eve");
        assert_eq!(m.row_at(Loopback, 12).name_anchor_start_ms, None);
    });
}

/// Two were one before one of them was guessed to be a third.
#[test]
fn a_guess_leaves_who_was_joined_before() {
    let first_heard = [&APART[..], &[(Loopback, "spk_3", 40, 43)]].concat();
    both_desks(|d| {
        let mut m = Meet::new(d.db, &first_heard);
        m.name(41, "Zoe");
        let first = m.run;
        m.transcribe(&APART);
        let zoe = m.unresolved()[0].person;
        m.store().give_person(m.m, zoe, m.at_second(15)).unwrap();
        m.reload();
        m.transcribe(&JOINED);
        assert_eq!(m.who(0), "Zoe");
        assert!(m.is_marked(0));
        m.name(0, "Xavier");
        assert_eq!(m.unresolved_names(), ["Zoe"]);
        m.show(first);
        assert_eq!([m.who(0), m.who(15), m.who(41)], ["Xavier", "Zoe", "Zoe"]);
    });
}

/// Another transcription waits while the user types: it is shown as if they
/// had typed before it was made.
#[test]
fn a_guess_is_taken_back_while_a_run_waits() {
    both_desks(|d| {
        let (mut m, _) = guessed(d);
        let waiting = m.running(&JOINED, (ProcessAgain, None));
        let done = m.store().complete_run(m.m, waiting, Expect::Nothing);
        assert!(matches!(done, Ok(Completion::Pending(_))));
        m.name(0, "Xavier");
        m.show(waiting);
        assert_eq!([m.who(0), m.who(34)], ["Xavier", "Ann"]);
        assert_eq!(m.unresolved_names(), ["Ann"]);
    });
}

/// Corrections that were written anew while the guess stood still know whom
/// they meant.
#[test]
fn a_rewritten_correction_does_not_keep_the_guess() {
    let with = |label, lines: &[Talk]| [lines, &[(Loopback, label, 40, 43)]].concat();
    both_desks(|d| {
        let mut m = Meet::new(d.db, &with("spk_3", &APART));
        m.name(15, "Ann");
        let (first, ann) = (m.run, m.at_second(15));
        m.move_line(34, MoveTarget::Speaker(ann));
        m.transcribe(&with("spk_2", &JOINED));
        // From now on what was moved to the one belongs to both.
        let (long, fourth) = (m.at_second(0), m.at_second(41));
        m.store().merge_speakers(fourth, long).unwrap();
        m.reload();
        m.transcribe(&with("spk_2", &JOINED));
        m.name(0, "Xavier");
        assert_eq!(m.who(34), "Ann");
        m.show(first);
        assert_eq!([m.who(15), m.who(34)], ["Ann", "Ann"]);
    });
}

/// "Give to a speaker" is one more way to say who that is.
#[test]
fn a_name_given_to_a_guess_takes_its_place() {
    let four = [&APART[..], &[(Loopback, "spk_3", 40, 43)]].concat();
    both_desks(|d| {
        let mut m = Meet::new(d.db, &four);
        m.name(15, "Ann");
        m.name(41, "Bob");
        m.transcribe(&JOINED);
        assert_eq!(m.who(0), "Ann");
        assert_eq!(m.unresolved_names(), ["Bob"]);
        let (bob, long) = (m.unresolved()[0].person, m.at_second(0));
        m.store().give_person(m.m, bob, long).unwrap();
        m.reload();
        assert_eq!(m.who(0), "Bob");
        assert!(!m.is_marked(0));
        assert_eq!(m.unresolved_names(), ["Ann"]);
    });
}

/// A name from a line goes to who talks there, also if that is mostly somebody
/// else. Then it is one to look at.
#[test]
fn a_name_from_a_line_at_a_bigger_speaker_is_marked() {
    for (first, is_line) in [("", false), ("Bob", false), ("Bob", true)] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &APART);
            match (first, is_line) {
                ("", _) => {}
                (name, true) => m.name_from_line(0, name),
                (name, false) => m.name(0, name),
            }
            m.name_from_line(15, "Ann");
            m.transcribe(&JOINED);
            if is_line {
                // Of two lines the one counts whose speaker talks more.
                assert_eq!(m.who(0), "Bob");
                assert_eq!(m.unresolved_names(), ["Ann"]);
                return;
            }
            assert_eq!(m.who(0), "Ann");
            assert!(m.is_marked(0), "{first}");
            let lost = [first].into_iter().filter(|n| !n.is_empty());
            assert_eq!(m.unresolved_names(), lost.collect::<Vec<_>>());
        });
    }
}

/// Marks from before guesses were remembered go along, too.
#[test]
fn a_mark_stays_until_the_user_looked() {
    both(|mut m| {
        m.name(0, "Anna");
        let (anna, two) = (m.at_second(0), m.at_second(12));
        for id in [anna, two] {
            m.write_row(id, |s| s.needs_review = true);
        }
        m.reload();
        m.transcribe(&SWAPPED);
        // Somebody without a name is only new once.
        assert_eq!([m.is_marked(0), m.is_marked(12)], [true, false]);
        m.rebuild(&SWAPPED);
        assert!(m.is_marked(0));
        m.store().mark_reviewed(m.at_second(0)).unwrap();
        m.reload();
        for run in m.store().list_runs(m.m).unwrap() {
            let rows = m.store().run_speakers(run.id).unwrap().into_iter();
            let mut anna = rows.filter(|s| s.display_name.is_some());
            assert!(!anna.any(|s| s.needs_review));
        }
        m.transcribe(&TWO);
        assert!(!m.is_marked(0));
    });
}

/// Whoever types a name has looked, on the run they typed it on and on the one
/// shown by then.
#[test]
fn a_typed_name_takes_the_mark_away() {
    for typed in ["Anna", "Annie", ""] {
        both(|mut m| {
            m.name(0, "Anna");
            let before = m.at_second(0);
            m.transcribe(&SWAPPED);
            for id in [before, m.at_second(0)] {
                m.write_row(id, |s| s.needs_review = true);
            }
            m.reload();
            m.store().rename_speaker(before, typed, None).unwrap();
            m.reload();
            let name = m.row_at(Loopback, 0).display_name;
            assert_eq!(name.unwrap_or_default(), typed);
            assert!(!m.is_marked(0));
            let marked =
                |b: &mut dyn CorrectionBackend| Ok(b.speaker(before)?.speaker.needs_review);
            assert!(!m.db.transact(m.m, marked).unwrap());
        });
    }
}

#[test]
fn a_given_name_takes_the_mark_away() {
    both(|mut m| {
        m.name(12, "Bob");
        m.transcribe(&ONLY_ONE);
        let to = m.at_second(0);
        m.write_row(to, |s| s.needs_review = true);
        m.reload();
        let bob = m.unresolved()[0].person;
        m.store().give_person(m.m, bob, to).unwrap();
        m.reload();
        assert_eq!(m.who(0), "Bob");
        assert!(!m.is_marked(0));
    });
}

/// Two who the user said are one are looked for once, not each of them.
#[test]
fn one_name_of_two_speakers_is_looked_for_once() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let first = m.run;
        m.transcribe(&[APART[0], (Loopback, "spk_1", 20, 30)]);
        let ann = m.unresolved()[0].person;
        m.store().give_person(m.m, ann, m.at_second(0)).unwrap();
        m.reload();
        m.show(first);
        assert_eq!([m.who(0), m.who(15)], ["Ann", "Ann"]);
        // Her few words are the third one's.
        m.transcribe(&[APART[0], (Loopback, "spk_1", 14, 30)]);
        assert_eq!([m.who(0), m.who(20)], ["Ann", "Speaker 2"]);
        assert_eq!(m.names(), ["Ann"]);
    });
}

// ---- merged ------------------------------------------------------------------------------

/// "Bob" is merged into somebody without a name.
#[test]
fn a_merge_without_a_name_takes_none_away() {
    both(|mut m| {
        m.name(12, "Bob");
        let (one, bob) = (m.at_second(0), m.at_second(12));
        m.store().merge_speakers(bob, one).unwrap();
        m.reload();
        let first = m.run;
        assert_eq!(m.who(12), "Speaker 1");
        m.transcribe(&SWAPPED);
        let second = m.run;
        assert_eq!([m.who(0), m.who(12)], ["Speaker 2", "Speaker 2"]);
        m.show(first);
        m.store().unmerge_speaker(bob).unwrap();
        m.reload();
        assert_eq!([m.who(0), m.who(12)], ["Speaker 1", "Bob"]);
        m.show(second);
        assert_eq!([m.who(0), m.who(12)], ["Speaker 2", "Bob"]);
    });
}

/// Whoever was merged into "Bob" is not the one a guess took them for.
/// "Check who this is": it is the other one. Whoever the name was for is still
/// looked for.
#[test]
fn the_guessed_name_of_a_merged_speaker_is_listed() {
    both_desks(|d| {
        let (mut m, first) = guessed(d);
        m.name(20, "Bob");
        let second = m.run;
        let (long, bob) = (m.at_second(0), m.at_second(20));
        m.store().merge_speakers(long, bob).unwrap();
        m.reload();
        assert_eq!(m.unresolved_names(), ["Ann"]);
        // Where one speaker is heard for both.
        m.transcribe(&[(Loopback, "spk_0", 0, 36)]);
        assert_eq!(m.unresolved_names(), ["Ann"]);
        assert!(m.is_needed(first));
        // The merged one shows no name, so none is put there.
        m.show(second);
        assert_eq!([m.who(0), m.who(20)], ["Bob", "Bob"]);
        assert_eq!(m.unresolved_names(), ["Ann"]);
        assert_eq!(m.names(), ["Bob", "Ann"], "her line is there");
    });
}

/// Two speakers were one all the time, and the name was right.
#[test]
fn a_merge_with_the_same_name_settles_a_guess() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let first = m.run;
        m.transcribe(&JOINED);
        m.name(20, " ann");
        let (long, other) = (m.at_second(0), m.at_second(20));
        m.store().merge_speakers(long, other).unwrap();
        m.reload();
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        assert!(!m.is_needed(first));
        assert!(!m.rows().iter().any(|s| s.needs_review));
    });
}

#[test]
fn a_merge_takes_a_guess_back() {
    both_desks(|d| {
        let (mut m, first) = guessed(d);
        m.name(20, "Bob");
        let (long, bob) = (m.at_second(0), m.at_second(20));
        m.store().merge_speakers(long, bob).unwrap();
        m.reload();
        m.transcribe(&JOINED);
        assert_eq!([m.who(0), m.who(20), m.who(34)], ["Bob", "Bob", "Ann"]);
        assert_eq!([m.is_marked(0), m.is_marked(20)], [false, false]);
        assert_eq!(m.unresolved_names(), ["Ann"]);
        assert!(m.is_needed(first));
    });
}

/// The run shown hears neither of the two. The name comes back from an older
/// one, to both.
#[test]
fn a_merged_name_from_an_older_run_goes_to_both() {
    let first_heard = [
        (Loopback, "spk_0", 0, 14),
        (Loopback, "spk_1", 14, 28),
        (Loopback, "spk_2", 28, 42),
    ];
    both_desks(|d| {
        let mut m = Meet::new(d.db, &first_heard);
        m.name(15, "Bob");
        let (bob, other) = (m.at_second(15), m.at_second(30));
        m.store().merge_speakers(other, bob).unwrap();
        m.reload();
        m.transcribe(&first_heard[..1]);
        assert_eq!(m.unresolved_names(), ["Bob"]);
        m.transcribe(&first_heard);
        assert_eq!([m.who(15), m.who(30)], ["Bob", "Bob"]);
        assert_eq!([m.is_marked(15), m.is_marked(30)], [true, true]);
        // Once both are right, they are one again.
        for second in [30, 15] {
            m.store().mark_reviewed(m.at_second(second)).unwrap();
            m.reload();
        }
        assert_eq!(m.at_second(15), m.at_second(30));
        // The other one never had a name.
        assert_eq!(m.names(), ["Bob"]);
    });
}

/// The user has not looked at a name yet and merges somebody into its speaker.
/// It is a guess as before then, for the two of them.
#[test]
fn a_merge_into_a_guess_leaves_it_one() {
    both_desks(|d| {
        let (mut m, _) = guessed(d);
        let (long, other) = (m.at_second(0), m.at_second(20));
        m.store().merge_speakers(other, long).unwrap();
        m.reload();
        m.transcribe(&JOINED);
        assert_eq!([m.who(0), m.who(20)], ["Ann", "Ann"]);
        assert!(m.is_marked(0));
        assert_eq!(m.at_second(0), m.at_second(20));
        m.name(20, "Bob");
        assert_eq!([m.who(0), m.who(20)], ["Bob", "Bob"]);
        assert_eq!(m.unresolved_names(), ["Ann"]);
    });
}

/// Nor is anybody merged with Ann herself, where she is heard.
#[test]
fn a_merge_into_a_guess_says_nothing_about_the_one_with_the_name() {
    both_desks(|d| {
        let first_heard = [
            (Loopback, "spk_0", 0, 3),
            (Loopback, "spk_1", 3, 17),
            (Loopback, "spk_2", 17, 30),
        ];
        let mut m = Meet::new(d.db, &first_heard);
        m.name(1, "Ann");
        let first = m.run;
        m.transcribe(&JOINED);
        assert_eq!((m.who(5).as_str(), m.is_marked(5)), ("Ann", true));
        let (long, other) = (m.at_second(5), m.at_second(20));
        m.store().merge_speakers(other, long).unwrap();
        m.reload();
        m.show(first);
        assert_eq!(m.at_second(5), m.at_second(20));
        assert_ne!(m.at_second(1), m.at_second(5));
    });
}

/// A second voice, which says little, is merged into "Ann".
fn short_voice(d: Desk) -> Meet {
    let mut m = Meet::new(d.db, &APART);
    m.name(0, "Ann");
    let (ann, short) = (m.at_second(0), m.at_second(15));
    m.store().set_speaker_color(ann, "#123456").unwrap();
    m.reload();
    let edit = m.edit(&m.w(16), "w28 w29 w30 w31 typed");
    m.apply(edit);
    m.store().merge_speakers(short, ann).unwrap();
    m.reload();
    m
}

/// The other voice has her name, and somebody has to look.
fn assert_asks(m: &Meet) {
    assert_eq!([m.who(0), m.who(15)], ["Ann", "Ann"]);
    assert_ne!(m.at_second(0), m.at_second(15));
    assert_eq!([m.is_marked(0), m.is_marked(15)], [false, true]);
    assert_eq!(m.row_at(Loopback, 15).color.as_deref(), Some("#123456"));
    assert_eq!(m.states()[0], (EditState::Applied, None));
    assert_eq!(m.unresolved_names(), Vec::<String>::new());
}

/// How the user says that the short voice is the one who talks first.
const RIGHT: [fn(&mut Meet); 3] = [
    |m| m.store().mark_reviewed(m.at_second(15)).unwrap(),
    |m| m.name(15, " ann"),
    |m| m.merge(15, 0),
];

/// It can be somebody else, whose words would be hers unseen.
#[test]
fn a_voice_that_is_not_sure_is_not_merged_unseen() {
    for answer in RIGHT {
        both_desks(|d| {
            let mut m = short_voice(d);
            let first = m.run;
            m.transcribe(&APART);
            assert_asks(&m);
            assert!(m.is_needed(first), "nothing else has the voice");
            // Nobody looks: that is no answer.
            m.transcribe(&APART);
            assert_asks(&m);
            answer(&mut m);
            m.reload();
            assert_eq!(m.at_second(0), m.at_second(15));
            assert_eq!([m.who(0), m.who(15)], ["Ann", "Ann"]);
            assert!(!m.rows().iter().any(|s| s.needs_review));
            assert!(!m.is_needed(first));
            m.show(first);
            assert_eq!(m.at_second(0), m.at_second(15));
        });
    }
    // It is not.
    for (typed, name) in [("Xavier", "Xavier"), ("", "Speaker 2")] {
        both_desks(|d| {
            let mut m = short_voice(d);
            let first = m.run;
            m.transcribe(&APART);
            m.name(15, typed);
            for _ in 0..2 {
                assert_eq!([m.who(0), m.who(15)], ["Ann", name]);
                assert_eq!(m.row_at(Loopback, 15).color, None);
                assert_eq!(m.states()[0], (EditState::Applied, None));
                assert_eq!(m.unresolved_names(), Vec::<String>::new());
                assert!(!m.is_needed(first));
                m.transcribe(&APART);
            }
        });
    }
}

/// The line in which the user said who it is is not forgotten when the two are
/// one again.
#[test]
fn a_name_confirmed_in_a_line_keeps_the_line() {
    both_desks(|d| {
        let mut m = short_voice(d);
        m.transcribe(&APART);
        assert_asks(&m);
        m.name_from_line(15, "ann");
        assert_eq!(m.at_second(0), m.at_second(15));
        let rows = m.rows().into_iter();
        let anchor = rows.filter(|s| s.merged_into.is_some());
        let anchor: Vec<_> = anchor.map(|s| s.name_anchor_start_ms).collect();
        assert!(matches!(anchor[..], [Some(_)]), "{anchor:?}");
    });
}

/// Somebody else is that on every run, whichever way the user says so. Nobody
/// asks again whether it is her, and the two are not one either where they
/// were merged.
#[test]
fn an_answer_that_it_is_somebody_else_ends_the_merge() {
    type Answer = fn(&mut Meet);
    let answers: [(Answer, &str); 5] = [
        (|m| m.name(15, "Xavier"), "Xavier"),
        (|m| m.name(15, ""), "Speaker 2"),
        (
            |m| {
                m.name(20, "Bob");
                m.merge(15, 20);
            },
            "Bob",
        ),
        (|m| m.merge(15, 20), "Speaker 3"),
        (
            |m| {
                let (zoe, short) = (m.unresolved()[0].person, m.at_second(15));
                m.store().give_person(m.m, zoe, short).unwrap();
                m.reload();
            },
            "Zoe",
        ),
    ];
    let with_zoe = [&APART[..], &[(Loopback, "spk_3", 40, 43)]].concat();
    for (answer, name) in answers {
        for own in ["", "Annie"] {
            both_desks(|d| {
                let mut m = Meet::new(d.db, if name == "Zoe" { &with_zoe } else { &APART });
                m.name(0, "Ann");
                if name == "Zoe" {
                    m.name(41, name);
                }
                m.name(15, own);
                m.merge(15, 0);
                let first = m.run;
                m.transcribe(&APART);
                assert_eq!((m.who(15).as_str(), m.is_marked(15)), ("Ann", true));
                answer(&mut m);
                assert!(!m.is_marked(15), "{name}");
                for n in 0..5 {
                    match n {
                        0 => {}
                        3 => drop(m.show(first)),
                        _ => drop(m.transcribe(&APART)),
                    }
                    assert_eq!(m.who(0), "Ann");
                    // Merged speakers without a name come apart again.
                    let comes_apart = name == "Speaker 3" && [1, 2, 4].contains(&n);
                    match comes_apart {
                        true => assert_ne!(m.who(15), "Ann"),
                        false => assert_eq!(m.who(15), name, "{n}"),
                    }
                    assert_eq!(m.unresolved_names(), Vec::<String>::new(), "{name}");
                }
            });
        }
    }
}

/// The short voice is heard in the lines of somebody else, who has no name and
/// is "Ann?" for that. The answer is about that one: what the user said of the
/// voice itself is as it was.
#[test]
fn an_answer_about_somebody_else_leaves_the_merged_voice_alone() {
    let heard = [&APART[..], &[(Loopback, "spk_3", 36, 50)]].concat();
    let inside = [
        heard[0],
        (Loopback, "spk_2", 14, 30),
        heard[3],
        heard[4],
        heard[5],
    ];
    type Answer = fn(&mut Meet);
    let answers: [(Answer, &str); 3] = [
        (|m| m.name(20, "Carl"), "Carl"),
        (|m| m.name(20, ""), "Speaker 3"),
        (
            |m| {
                m.merge(20, 40);
                let long = m.speaker("spk_2");
                m.store().unmerge_speaker(long).unwrap();
                m.reload();
            },
            "Speaker 3",
        ),
    ];
    for (answer, name) in answers {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &heard);
            for (second, name) in [(0, "Ann"), (15, "Bob"), (40, "Dave")] {
                m.name(second, name);
            }
            let short = m.at_second(15);
            m.move_line(34, MoveTarget::Speaker(short));
            m.merge(15, 0);
            for _ in 0..2 {
                m.transcribe(&inside);
            }
            assert_eq!([m.who(20), m.who(34)], ["Ann", "Ann"]);
            assert!(m.is_marked(20));
            answer(&mut m);
            assert_eq!([m.who(0), m.who(20), m.who(34)], ["Ann", name, "Ann"]);
            assert!(!m.is_marked(20));
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            // Heard on its own again the voice is still merged.
            m.transcribe(&heard);
            assert_eq!([m.who(15), m.who(20), m.who(34)], ["Ann", name, "Ann"]);
            assert!(m.is_marked(15));
        });
    }
}

/// The one they are merged into instead is not heard on the first run, and gets
/// no speaker there: that is only for somebody the user made.
#[test]
fn a_merge_ends_also_where_the_next_one_is_not_heard() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART[..2]);
        m.name(0, "Ann");
        m.merge(15, 0);
        let first = m.run;
        m.transcribe(&APART);
        m.name(20, "Bob");
        m.merge(15, 20);
        m.show(first);
        assert_eq!([m.who(0), m.who(15)], ["Ann", "Speaker 2"]);
        assert_eq!(m.rows().len(), 2);
    });
}

/// What the voice was called before the merge is what it is called without it,
/// also if the user has said meanwhile that it is her. Only a colour they chose
/// for it since then stays.
#[test]
fn an_unmerge_after_an_answer_gives_the_names_back() {
    for (answer, own) in RIGHT.into_iter().zip(["Bob", "", "Bob"]) {
        for chosen in [None, Some("#abcdef")] {
            both_desks(|d| {
                let mut m = short_voice(d);
                m.unmerge();
                m.name(15, own);
                m.store()
                    .set_speaker_color(m.at_second(15), "#654321")
                    .unwrap();
                m.reload();
                m.merge(15, 0);
                // The second time it is a guess from a guess.
                for _ in 0..2 {
                    m.transcribe(&APART);
                    assert_asks(&m);
                }
                if let Some(color) = chosen {
                    m.store().set_speaker_color(m.at_second(15), color).unwrap();
                }
                answer(&mut m);
                m.reload();
                assert_eq!(m.at_second(0), m.at_second(15));
                // And one from an answer.
                m.transcribe(&APART);
                assert_asks(&m);
                answer(&mut m);
                m.reload();
                m.unmerge();
                assert!(!m.is_marked(15));
                let own = if own.is_empty() { "Speaker 2" } else { own };
                for _ in 0..2 {
                    assert_eq!([m.who(0).as_str(), m.who(15).as_str()], ["Ann", own]);
                    let colors = [0, 15].map(|s| m.row_at(Loopback, s).color.unwrap());
                    assert_eq!(colors, ["#123456", chosen.unwrap_or("#654321")]);
                    m.transcribe(&APART);
                }
            });
        }
    }
}

/// The name that was confirmed or typed is their own if it is not hidden by the
/// merge it came from.
#[test]
fn an_unmerge_leaves_a_name_the_user_has_said() {
    both_desks(|d| {
        // "Ann" is not certain yet, so the two are not one.
        let heard = [
            (Loopback, "spk_0", 0, 3),
            (Loopback, "spk_1", 3, 6),
            APART[2],
        ];
        let mut m = Meet::new(d.db, &heard);
        m.name(1, "Ann");
        m.name(4, "Bea");
        m.name(20, "Cleo");
        m.merge(4, 1);
        m.transcribe(&heard);
        m.store().mark_reviewed(m.at_second(4)).unwrap();
        m.reload();
        assert_ne!(m.at_second(1), m.at_second(4));
        m.merge(4, 20);
        m.unmerge();
        assert_eq!(m.who(4), "Ann");
    });
    both_desks(|d| {
        // A guess that has nothing to do with a merge.
        let (mut m, _) = guessed(d);
        m.store().mark_reviewed(m.at_second(0)).unwrap();
        m.reload();
        m.name(0, "Bob");
        m.name(20, "Bob");
        m.merge(0, 20);
        m.unmerge();
        assert_eq!([m.who(0), m.who(20)], ["Bob", "Bob"]);
    });
    both_desks(|d| {
        // A voice that was heard in somebody else's lines: its name is not his.
        let mut m = Meet::new(d.db, &APART);
        m.name(0, "Ann");
        m.name(15, "Bob");
        m.merge(15, 0);
        let long = (Loopback, "spk_2", 14, 30);
        for _ in 0..2 {
            m.transcribe(&[APART[0], long, APART[3], APART[4]]);
        }
        assert_eq!((m.who(20).as_str(), m.is_marked(20)), ("Ann", true));
        m.store().mark_reviewed(m.at_second(20)).unwrap();
        m.reload();
        assert_eq!(m.at_second(0), m.at_second(20));
        m.unmerge();
        assert_eq!([m.who(0), m.who(20)], ["Ann", "Ann"]);
    });
}

/// The merged ones say too little to be found for sure, one of them more than
/// the one they were merged into. Each of them is still themselves when the
/// user has looked and takes them apart.
#[test]
fn short_merged_voices_keep_their_own_names() {
    let heard = [
        (Loopback, "spk_0", 0, 5),
        (Loopback, "spk_1", 5, 8),
        (Loopback, "spk_2", 8, 28),
    ];
    // With the long one first, or without them.
    for with_cleo in [false, true] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &heard);
            for (second, name) in [(1, "Bea"), (6, "Ann"), (10, "Cleo")] {
                m.name(second, name);
            }
            if with_cleo {
                m.merge(1, 10);
                m.merge(10, 6);
            } else {
                m.merge(1, 6);
            }
            m.transcribe(&heard);
            assert_eq!([m.who(1), m.who(6)], ["Ann", "Ann"]);
            assert_eq!([m.is_marked(1), m.is_marked(6)], [true, true]);
            for second in [1, 6] {
                m.store().mark_reviewed(m.at_second(second)).unwrap();
            }
            m.reload();
            assert_eq!(m.at_second(1), m.at_second(6));
            m.store().unmerge_speaker(m.speaker("spk_0")).unwrap();
            m.reload();
            let cleo = if with_cleo { "Ann" } else { "Cleo" };
            assert_eq!([m.who(1), m.who(6), m.who(10)], ["Bea", "Ann", cleo]);
        });
    }
}

/// Somebody who says still less than a merged voice is heard as one with it.
/// Whose words they mostly are is what the user is asked about.
#[test]
fn a_merged_voice_goes_before_somebody_who_says_less() {
    let heard = [
        (Loopback, "spk_0", 0, 14),
        (Loopback, "spk_1", 14, 18),
        (Loopback, "spk_3", 18, 20),
        (Loopback, "spk_2", 20, 36),
    ];
    let one = (Loopback, "spk_1", 14, 20);
    // Ann is heard, too, and the other one has no name; or she is not, and it
    // has.
    for (name, missing) in [("", vec![]), ("Cleo", vec!["Cleo"])] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &heard);
            m.name(0, "Ann");
            m.name(19, name);
            m.merge(15, 0);
            match name {
                "" => m.transcribe(&[heard[0], one, heard[3]]),
                _ => m.transcribe(&[one, heard[3]]),
            };
            assert_eq!((m.who(15).as_str(), m.is_marked(15)), ("Ann", true));
            assert_eq!(m.unresolved_names(), missing);
        });
    }
}

/// The two were heard as one when the user typed something. Heard as two again
/// it stays where it is, also if the second one turns out to be somebody else.
#[test]
fn a_text_typed_where_merged_voices_were_one_stays() {
    let two = [
        (Loopback, "spk_0", 0, 20),
        (Loopback, "spk_1", 20, 24),
        (Loopback, "spk_2", 24, 48),
    ];
    let one = [(Loopback, "spk_0", 0, 24), (Loopback, "spk_1", 24, 48)];
    // Nobody looks, it is her, it is not; or both are heard for sure.
    for answer in 0..4 {
        both_desks(|d| {
            let two = match answer {
                3 => TWO_VOICES,
                _ => [two[0], two[1], two[2], (Loopback, "spk_2", 50, 60)],
            };
            let one = match answer {
                3 => [(Loopback, "spk_0", 0, 40), (Loopback, "spk_1", 40, 60)],
                _ => one,
            };
            let mut m = Meet::new(d.db, &two);
            m.name(0, "Ann");
            m.merge(22, 0);
            m.transcribe(&one);
            let said = (0..2 * one[0].3).map(|n| match n {
                45 => "typed".to_owned(),
                n => format!("w{n}"),
            });
            let said: Vec<String> = said.collect();
            let edit = m.edit(&m.w(1), &said.join(" "));
            m.apply(edit);
            m.transcribe(&two);
            assert_eq!(m.who(22), "Ann");
            assert_eq!(m.is_marked(22), answer < 3);
            match answer {
                1 => m.store().mark_reviewed(m.at_second(22)).unwrap(),
                2 => m.name(22, "Xavier"),
                _ => {}
            }
            m.reload();
            for _ in 0..2 {
                assert_eq!(m.states(), [(EditState::Applied, None)], "{answer}");
                assert!(m.texts().concat().contains("typed"));
                m.transcribe(&two);
            }
        });
    }
}

/// The name the user has just agreed to is on screen, also if the one it was
/// guessed from goes by another one by now.
#[test]
fn a_confirmed_name_is_the_one_on_screen() {
    for (on_the_first, other) in [(true, "Bob"), (false, "Bob"), (false, "")] {
        for answer in &RIGHT[..2] {
            both_desks(|d| {
                let heard = if on_the_first {
                    &APART[..]
                } else {
                    &APART[..2]
                };
                let mut m = Meet::new(d.db, heard);
                m.name(0, "Ann");
                m.merge(15, 0);
                m.transcribe(&APART);
                m.name(20, other);
                m.merge(0, 20);
                assert_eq!((m.who(15).as_str(), m.is_marked(15)), ("Ann", true));
                answer(&mut m);
                m.reload();
                let other = if other.is_empty() { "Speaker 3" } else { other };
                assert_eq!(m.who(15).to_lowercase(), "ann", "{on_the_first}");
                assert_eq!([m.who(0).as_str(), m.who(20).as_str()], [other; 2]);
                assert!(!m.is_marked(15));
            });
        }
    }
}

/// A voice that came back without a name has got one of its own, or the user has
/// looked and left it as it is. Either way it is somebody else from then on, on
/// every run, and nothing puts the name of the merge there.
#[test]
fn a_voice_with_a_name_of_its_own_is_not_merged_any_more() {
    type Answer = (fn(&mut Meet), &'static str, bool);
    let nothing: fn(&mut Meet) = |_| ();
    let answers: [Answer; 4] = [
        (|m| m.name(15, "Zoe"), "Zoe", true),
        (
            |m| m.store().mark_reviewed(m.at_second(15)).unwrap(),
            "Speaker 2",
            true,
        ),
        // With the same name they are one.
        (|m| m.name(15, "ann"), "Ann", false),
        // Nobody has looked, and by now there is a name.
        (nothing, "Ann", false),
    ];
    for (answer, name, is_apart) in answers {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &APART);
            let (long, short) = (m.at_second(0), m.at_second(15));
            m.store().merge_speakers(short, long).unwrap();
            m.reload();
            let first = m.run;
            m.transcribe(&APART);
            assert!(m.is_marked(15));
            m.name(0, "Ann");
            answer(&mut m);
            m.reload();
            m.show(first);
            assert_eq!(m.at_second(0) != m.at_second(15), is_apart, "{name}");
            // One who is not heard at first. All of them are looked for.
            m.transcribe(&[APART[0]]);
            m.transcribe(&APART);
            assert_eq!([m.who(0).as_str(), m.who(15).as_str()], ["Ann", name]);
            assert!(m.is_marked(15) || name == "Speaker 2");
            assert_eq!(m.unresolved_names(), Vec::<String>::new(), "{name}");
        });
    }
}

/// The run that has the voice is kept as long as the mark is there. Whatever
/// the user says about it, there is no need for that run any more.
#[test]
fn a_run_is_kept_for_a_merged_voice_until_somebody_answers() {
    type Answer = fn(&mut Meet, RunId);
    fn unmerge(m: &Meet, run: RunId) {
        let rows = m.store().run_speakers(run).unwrap().into_iter();
        let merged = rows.filter(|s| s.merged_into.is_some()).map(|s| s.id);
        merged.for_each(|id| m.store().unmerge_speaker(id).unwrap());
    }
    let answers: [(Answer, [&str; 2]); 8] = [
        (
            |m, _| m.store().mark_reviewed(m.at_second(15)).unwrap(),
            ["Ann"; 2],
        ),
        (|m, _| m.name(15, "ann"), ["Ann"; 2]),
        (|m, _| m.name(15, "Xavier"), ["Ann", "Xavier"]),
        (|m, _| m.name(15, ""), ["Ann", "Speaker 2"]),
        (
            |m, _| {
                m.name(20, "Bob");
                let (short, bob) = (m.at_second(15), m.at_second(20));
                m.store().merge_speakers(short, bob).unwrap();
            },
            ["Ann", "Bob"],
        ),
        // Taken apart where they were merged: on that run, or by a command that
        // was late.
        (
            |m, first| {
                let second = m.run;
                m.show(first);
                unmerge(m, first);
                m.reload();
                assert_eq!([m.who(0), m.who(15)], ["Ann", "Speaker 2"]);
                m.show(second);
            },
            ["Ann", "Speaker 2"],
        ),
        (unmerge_late, ["Ann", "Speaker 2"]),
        // The name of the two is taken away: there is none to look at on the
        // next transcription.
        (
            |m, _| {
                m.name(0, "");
                m.transcribe(&APART);
            },
            ["Speaker 1", "Speaker 2"],
        ),
    ];
    fn unmerge_late(m: &mut Meet, first: RunId) {
        unmerge(m, first);
    }
    for (n, (answer, names)) in answers.into_iter().enumerate() {
        both_desks(|d| {
            let mut m = short_voice(d);
            let first = m.run;
            assert!(m.is_needed(first), "it is shown");
            m.transcribe(&APART);
            assert_asks(&m);
            assert!(m.is_needed(first), "nothing else has the voice");
            answer(&mut m, first);
            m.reload();
            assert_eq!([m.who(0), m.who(15)], names, "{n}");
            assert!(!m.is_needed(first), "{n}");
            assert_eq!(m.unresolved_names(), Vec::<String>::new(), "{n}");
            // Nor after the next one.
            if n > 1 {
                m.transcribe(&APART);
                assert!(!m.is_needed(first), "{n}");
            }
        });
    }
}

/// What the user called the merged one before the merge is gone, unless the two
/// showed nothing at all. The same goes for the colour.
#[test]
fn an_unsure_voice_has_the_name_and_the_colour_of_the_merge() {
    for (name, color, then) in [
        (&["Anna"][..], Some("#123456"), ("Anna", "#123456")),
        (&["Anna"], None, ("Anna", "#654321")),
        (&["Anna", ""], None, ("Speaker 2", "#654321")),
        (&[], None, ("Annie", "#654321")),
    ] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &APART);
            m.name(15, "Annie");
            let (one, annie) = (m.at_second(0), m.at_second(15));
            m.store().set_speaker_color(annie, "#654321").unwrap();
            name.iter().for_each(|name| m.name(0, name));
            if let Some(color) = color {
                m.store().set_speaker_color(one, color).unwrap();
            }
            m.store().merge_speakers(annie, one).unwrap();
            m.reload();
            let first = m.run;
            m.transcribe(&APART);
            let row = m.row_at(Loopback, 15);
            assert_eq!((m.who(15).as_str(), row.color.as_deref().unwrap()), then);
            assert!(row.needs_review && !m.is_marked(0));
            let own = name.last().filter(|name| !name.is_empty());
            assert_eq!(m.who(0), own.map_or("Speaker 1", |name| name));
            // It is somebody else: nothing of the merge stays there, nor where
            // they were merged.
            m.name(15, "Xavier");
            for is_first in [false, true] {
                if is_first {
                    m.show(first);
                }
                let color = m.row_at(Loopback, 15).color;
                assert_eq!(
                    (m.who(15).as_str(), color.as_deref()),
                    ("Xavier", Some("#654321"))
                );
            }
        });
    }
}

/// The one they were merged into says little, and the other one is heard for
/// sure.
#[test]
fn the_voice_that_is_sure_is_the_person() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        let (ann, long) = (m.at_second(15), m.at_second(0));
        m.store().merge_speakers(long, ann).unwrap();
        m.reload();
        m.transcribe(&APART);
        assert_eq!([m.who(0), m.who(15)], ["Ann", "Ann"]);
        assert_eq!([m.is_marked(0), m.is_marked(15)], [false, true]);
        m.store().mark_reviewed(m.at_second(15)).unwrap();
        m.reload();
        assert_eq!(m.at_second(0), m.at_second(15));
    });
}

/// Without a name there is none to look at. The two are two speakers again, and
/// that is marked.
#[test]
fn merged_speakers_without_a_name_come_apart_if_that_is_not_sure() {
    let long = [APART[0], (Loopback, "spk_1", 14, 47)];
    let less = [APART[0], (Loopback, "spk_1", 14, 28)];
    // He says little, or much less than before.
    for (before, then) in [(&APART[..], &APART[..]), (&long, &less)] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, before);
            let (long, short) = (m.at_second(0), m.at_second(15));
            m.store().merge_speakers(short, long).unwrap();
            m.reload();
            m.transcribe(then);
            assert_eq!([m.who(0), m.who(15)], ["Speaker 1", "Speaker 2"]);
            assert_eq!([m.is_marked(0), m.is_marked(15)], [false, true]);
            // Looked at, and that is it.
            m.store().mark_reviewed(m.at_second(15)).unwrap();
            m.name(0, "Ann");
            m.transcribe(then);
            assert_eq!([m.who(0), m.who(15)], ["Ann", "Speaker 2"]);
            assert!(!m.is_marked(15));
        });
    }
}

/// Somebody who comes back after a run without them is somebody new, as long as
/// they have no name. The user merges that one. Nobody has said that it is the
/// one of the first run.
#[test]
fn a_voice_is_not_merged_over_somebody() {
    both(|mut m| {
        let first = m.run;
        m.transcribe(&ONLY_ONE);
        m.transcribe(&SWAPPED);
        m.name(0, "Ann");
        let (ann, other) = (m.at_second(0), m.at_second(12));
        m.store().merge_speakers(other, ann).unwrap();
        m.reload();
        m.show(first);
        assert_eq!([m.who(0), m.who(12)], ["Ann", "Ann"]);
        assert_ne!(m.at_second(0), m.at_second(12));
        assert_eq!([m.is_marked(0), m.is_marked(12)], [false, true]);
        m.store().mark_reviewed(m.at_second(12)).unwrap();
        m.reload();
        assert_eq!(m.at_second(0), m.at_second(12));
    });
}

/// Both came back with less than half of what they said. One answer is not
/// enough.
#[test]
fn two_voices_are_merged_when_both_are_sure() {
    both_desks(|d| {
        let said = [(Loopback, "spk_0", 0, 40), (Loopback, "spk_1", 40, 80)];
        let mut m = Meet::new(d.db, &said);
        m.name(0, "Ann");
        let (ann, other) = (m.at_second(0), m.at_second(45));
        m.store().merge_speakers(other, ann).unwrap();
        m.reload();
        m.transcribe(&[(Loopback, "spk_0", 0, 18), (Loopback, "spk_1", 40, 58)]);
        for second in [45, 0] {
            assert_eq!([m.who(0), m.who(45)], ["Ann", "Ann"]);
            assert_ne!(m.at_second(0), m.at_second(45));
            assert!(m.is_marked(0) && m.is_marked(second));
            m.store().mark_reviewed(m.at_second(second)).unwrap();
            m.reload();
        }
        assert_eq!(m.at_second(0), m.at_second(45));
        assert!(!m.is_marked(0));
    });
}

/// The latest of what the user said about somebody counts, and what they say of
/// one speaker does not merge another one that is merged already.
#[test]
fn whom_somebody_was_merged_into_last_counts() {
    let two = [(Loopback, "spk_0", 0, 14), (Loopback, "spk_1", 14, 30)];
    let cleo = (Loopback, "spk_2", 40, 60);
    both_desks(|d| {
        let mut m = Meet::new(d.db, &two);
        m.name(0, "Ann");
        m.name(15, "Ann");
        let (ann, other) = (m.at_second(0), m.at_second(15));
        m.store().merge_speakers(other, ann).unwrap();
        m.reload();
        // The first run has no Cleo.
        m.transcribe(&[two[0], two[1], cleo]);
        m.name(45, "Cleo");
        let merged = m.rows().into_iter().find(|s| s.merged_into.is_some());
        let cleo_here = m.at_second(45);
        m.store()
            .merge_speakers(merged.unwrap().id, cleo_here)
            .unwrap();
        m.reload();
        assert_eq!(m.at_second(15), cleo_here);
        m.name(0, "Ann");
        assert_eq!(m.at_second(15), cleo_here);

        m.transcribe(&[two[0], (Loopback, "spk_1", 14, 23), cleo]);
        assert_eq!([m.who(0), m.who(15), m.who(45)], ["Ann", "Cleo", "Cleo"]);
        assert!(m.is_marked(15));
        m.store().mark_reviewed(m.at_second(15)).unwrap();
        m.reload();
        assert_eq!(m.at_second(15), m.at_second(45));
    });
}

/// A name of their own that nobody sees, or a look at them, is no word against
/// the merge.
#[test]
fn a_merged_speaker_with_another_name_stays_merged() {
    both(|mut m| {
        m.name(0, "Ann");
        let (ann, other) = (m.at_second(0), m.at_second(12));
        m.store().merge_speakers(other, ann).unwrap();
        m.reload();
        let first = m.run;
        m.transcribe(&SWAPPED);
        let merged = m.rows().into_iter().find(|s| s.merged_into.is_some());
        let merged = merged.unwrap().id;
        m.store().mark_reviewed(merged).unwrap();
        m.store().rename_speaker(merged, "Bob", None).unwrap();
        m.reload();
        for run in [m.run, first] {
            if run != m.run {
                m.show(run);
            }
            assert_eq!(m.at_second(0), m.at_second(12));
        }
        m.store().unmerge_speaker(other).unwrap();
        m.reload();
        assert_eq!([m.who(0), m.who(12)], ["Ann", "Bob"]);
    });
}

/// On the other run nobody has said yet who one of the two is.
#[test]
fn a_merge_waits_where_somebody_is_to_be_looked_at() {
    for second in [0, 12] {
        both(|mut m| {
            let (first, marked) = (m.run, m.at_second(second));
            m.transcribe(&SWAPPED);
            m.write_row(marked, |s| s.needs_review = true);
            m.merge(12, 0);
            m.show(first);
            assert_ne!(m.at_second(0), m.at_second(12));
            assert!(m.is_marked(second));
        });
    }
}

/// Both were called Ann before they were merged. Taken apart by a command that
/// was late, the second one is still taken for her.
#[test]
fn a_late_unmerge_keeps_a_guess_with_a_name_of_its_own() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(0, "Ann");
        m.name(15, "Ann");
        let (ann, short) = (m.at_second(0), m.at_second(15));
        m.store().merge_speakers(short, ann).unwrap();
        m.reload();
        m.transcribe(&APART);
        for _ in 0..2 {
            assert_eq!([m.who(0), m.who(15)], ["Ann", "Ann"]);
            assert!(m.is_marked(15));
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            m.store().unmerge_speaker(short).unwrap();
            m.reload();
        }
    });
}

/// Who is merged into somebody on the last run they were heard on is not
/// missing, whatever they were called before.
#[test]
fn a_merged_speaker_is_not_listed_with_an_older_name() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &TWO[1..2]);
        m.name(12, "Bob");
        // Ann is not on the first run.
        m.transcribe(&TWO);
        m.name(0, "Ann");
        let (ann, bob) = (m.at_second(0), m.at_second(12));
        m.store().merge_speakers(bob, ann).unwrap();
        m.reload();
        m.transcribe(&ONLY_ONE);
        assert_eq!(m.who(0), "Ann");
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// "Bob" was merged into somebody without a name. Ann, who says little, is
/// taken for that one now. Hers is not the name of the two.
#[test]
fn a_guess_about_merged_speakers_is_no_name_of_the_merge() {
    // Bob is heard for sure, or with less than half of what he said.
    for (sure, until) in [(true, 47), (false, 28)] {
        both_desks(|d| {
            let mut first_heard = APART;
            first_heard[2].3 = 47;
            let mut m = Meet::new(d.db, &first_heard[..3]);
            m.name(15, "Ann");
            m.name(20, "Bob");
            let (one, bob) = (m.at_second(0), m.at_second(20));
            m.store().merge_speakers(bob, one).unwrap();
            m.reload();
            let heard = [JOINED[0], (Loopback, "spk_1", 17, until)];
            m.transcribe(&heard);
            assert_eq!(m.who(0), "Ann");
            assert!(m.is_marked(0));
            assert_eq!(m.at_second(0) == m.at_second(20), sure);
            if !sure {
                assert_eq!((m.who(20).as_str(), m.is_marked(20)), ("Bob", true));
            }
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            // The same if he is heard again only later. So long after, a small
            // part of what he said is not enough.
            m.transcribe(&JOINED[..1]);
            m.transcribe(&heard);
            let bob = if sure { "Bob" } else { "Speaker 2" };
            assert_eq!([m.who(0), m.who(20)], ["Ann", bob]);
            assert_eq!([m.is_marked(0), m.is_marked(20)], [true, true]);
        });
    }
}

const TWO_VOICES: [Talk; 4] = [
    (Loopback, "spk_0", 0, 14),
    (Loopback, "spk_1", 14, 18),
    (Loopback, "spk_1", 18, 40),
    (Loopback, "spk_2", 40, 60),
];

/// Heard as one speaker the two are that one, and there is nothing to look at,
/// however often. Heard as two after that, one of them is to look at.
#[test]
fn merged_voices_heard_as_one_ask_nothing() {
    let one_voice = [(Loopback, "spk_1", 0, 40), (Loopback, "spk_0", 40, 60)];
    // The third one also has a part of what the second one said.
    let a_part = [(Loopback, "spk_1", 0, 28), (Loopback, "spk_0", 28, 60)];
    both_desks(|d| {
        let mut m = Meet::new(d.db, &TWO_VOICES);
        m.name(0, "Ann");
        let (ann, other) = (m.at_second(0), m.at_second(20));
        m.store().merge_speakers(other, ann).unwrap();
        m.reload();
        let edit = m.edit(&m.w(15), "typed by me");
        m.apply(edit);
        let first = m.run;
        for heard in [&one_voice[..], &one_voice, &a_part, &one_voice] {
            m.transcribe(heard);
            assert_eq!(
                [m.who(0), m.who(20), m.who(50)],
                ["Ann", "Ann", "Speaker 1"]
            );
            assert!(!m.rows().iter().any(|s| s.needs_review));
            assert_eq!(m.states(), [(EditState::Applied, None)]);
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            assert!(!m.is_needed(first));
        }
        m.transcribe(&TWO_VOICES);
        assert_eq!(
            [m.who(0), m.who(20), m.who(50)],
            ["Ann", "Ann", "Speaker 3"]
        );
        // By then she is the one who said more.
        assert_eq!([m.is_marked(0), m.is_marked(20)], [true, false]);
        assert!(!m.is_marked(50));
        m.store().mark_reviewed(m.at_second(0)).unwrap();
        m.reload();
        assert_eq!(m.at_second(0), m.at_second(20));
        m.transcribe(&TWO_VOICES);
        assert_eq!(m.at_second(0), m.at_second(20));
    });
}

/// Nobody hears a speaker the user made, and one who was merged can be gone.
/// The lines that were moved to them are still those of the one they were
/// merged into, whichever of the rows is made first.
#[test]
fn a_line_moved_to_a_merged_speaker_stays_with_the_other_one() {
    both(|mut m| {
        m.name(0, "Anna");
        // The second voice also gets a line, before anybody is merged.
        let second = m.at_second(12);
        m.move_line(28, MoveTarget::Speaker(second));
        m.move_line(31, somebody("Dora"));
        m.move_line(33, somebody("Eve"));
        let [anna, dora, eve] = [0, 31, 33].map(|second| m.at_second(second));
        for (one, other) in [(second, anna), (dora, anna), (eve, dora)] {
            m.store().merge_speakers(one, other).unwrap();
        }
        m.reload();
        let anna_only = |m: &Meet| {
            assert_eq!(
                [0, 28, 31, 33].map(|s| m.who(s)),
                ["Anna"; 4].map(String::from)
            );
            assert_eq!(m.states().len(), 3);
        };
        anna_only(&m);
        for heard in [&ONLY_ONE[..], &SWAPPED, &ONLY_ONE] {
            m.transcribe(heard);
            anna_only(&m);
        }
        // Taken apart they are themselves again.
        let rows = m.rows().into_iter();
        let dora = rows.filter(|s| s.display_name.as_deref() == Some("Dora"));
        for id in dora.map(|s| s.id) {
            m.store().unmerge_speaker(id).unwrap();
        }
        m.reload();
        assert_eq!([m.who(0), m.who(31), m.who(33)], ["Anna", "Dora", "Anna"]);
        m.transcribe(&SWAPPED);
        assert_eq!([m.who(0), m.who(31), m.who(33)], ["Anna", "Dora", "Anna"]);
    });
}

/// The user's word about two speakers is true of every run that has them. A run
/// that is shown again has the merges it had and those made since.
#[test]
fn a_merge_is_made_and_taken_back_on_every_run() {
    both(|mut m| {
        let first = m.run;
        m.transcribe(&SWAPPED);
        let second = m.run;
        let is_one = |m: &Meet| m.at_second(0) == m.at_second(12);
        for (here, there) in [(second, first), (first, second)] {
            let (one, other) = (m.at_second(0), m.at_second(12));
            m.store().merge_speakers(other, one).unwrap();
            m.reload();
            assert!(is_one(&m));
            m.show(there);
            assert!(is_one(&m));
            m.show(here);
            assert!(is_one(&m));
            m.show(there);
            let merged = m.rows().into_iter().find(|s| s.merged_into.is_some());
            m.store().unmerge_speaker(merged.unwrap().id).unwrap();
            m.reload();
            assert!(!is_one(&m));
            m.show(here);
            assert!(!is_one(&m));
            m.transcribe(&SWAPPED);
            assert!(!is_one(&m));
            m.show(there);
        }
    });
}

/// The last run with a merged voice cannot be read, the run after it has no
/// words at all, and one who was merged never said a word: that helps to find
/// nobody, and is no reason to refuse a switch.
#[test]
fn a_merged_voice_is_looked_for_where_it_can_be_read() {
    for is_damaged in [false, true] {
        for db in Db::each() {
            let m = new_meeting(db.store());
            let mut said = talk(&TWO_VOICES);
            said.speakers.push(NewSpeaker {
                channel: Loopback,
                engine_label: "spk_3".into(),
                display_name: None,
                color: None,
                needs_review: false,
            });
            let run = add(db.store(), m, &said, (Record, None));
            db.store().set_current_run(m, run).unwrap();
            let mut m = Meet {
                d: Desk::open(db, m, run),
            };
            m.name(0, "Ann");
            let (ann, other) = (m.at_second(0), m.at_second(20));
            for one in [other, m.speaker("spk_3")] {
                m.store().merge_speakers(one, ann).unwrap();
            }
            m.reload();
            m.transcribe(&TWO_VOICES);
            let second = m.run;
            if is_damaged {
                m.db.write_base(second, "{}");
            }
            for nothing in [&[(Mic, "me", 0, 3)][..], &[]] {
                m.transcribe(nothing);
                assert_eq!(m.unresolved_names(), ["Ann"]);
            }
            m.transcribe(&[(Loopback, "spk_0", 0, 40), TWO_VOICES[3]]);
            m.transcribe(&TWO_VOICES);
            assert_eq!([m.who(0), m.who(20)], ["Ann", "Ann"]);
        }
    }
}

/// The second voice was last heard on a run where it said most of its words
/// late. Those are somebody else's now, so it is not there any more: an older
/// run, where it said only the first ones, is not asked.
#[test]
fn a_merged_voice_is_looked_for_where_it_was_heard_last() {
    let short: [Talk; 4] = [
        (Loopback, "spk_0", 0, 14),
        (Loopback, "spk_1", 14, 30),
        (Loopback, "spk_2", 64, 100),
        (Loopback, "spk_2", 104, 107),
    ];
    let more = [(Loopback, "spk_1", 40, 64)];
    let long = [&short[..2], &more, &short[2..]].concat();
    let without = [short[0], short[2], short[3]];
    let new = [
        (Loopback, "spk_0", 0, 14),
        (Loopback, "spk_1", 14, 23),
        (Loopback, "spk_2", 23, 100),
        short[3],
    ];
    for between in [&[][..], &without] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &short);
            // One no model hears on any run is no reason to ask it either.
            m.move_line(105, somebody("Dora"));
            let (ann, dora) = (m.at_second(0), m.at_second(105));
            m.store().merge_speakers(dora, ann).unwrap();
            m.reload();
            m.transcribe(&long);
            m.name(0, "Ann");
            m.name(70, "Cleo");
            let (ann, other) = (m.at_second(0), m.at_second(15));
            m.store().merge_speakers(other, ann).unwrap();
            m.reload();
            if !between.is_empty() {
                m.transcribe(between);
            }
            m.transcribe(&new);
            assert_eq!([m.who(0), m.who(70), m.who(105)], ["Ann", "Cleo", "Ann"]);
            assert_eq!(m.row_at(Loopback, 15).display_name, None);
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
        });
    }
}

/// Without a name there is nothing to look for: the one who comes back is
/// somebody new, and an answer about them says nothing about the merge.
#[test]
fn merged_speakers_without_a_name_are_not_looked_for() {
    both(|mut m| {
        let (one, other) = (m.at_second(0), m.at_second(12));
        m.store().merge_speakers(other, one).unwrap();
        m.reload();
        let first = m.run;
        m.transcribe(&ONLY_ONE);
        m.transcribe(&SWAPPED);
        assert!(m.is_marked(12));
        m.store().mark_reviewed(m.at_second(12)).unwrap();
        m.reload();
        m.show(first);
        assert_eq!(m.at_second(0), m.at_second(12));
    });
}

/// The listed name is given to a merged voice that came back without one.
#[test]
fn a_name_given_to_a_merged_voice_ends_the_merge() {
    both_desks(|d| {
        let heard = [&APART[..], &[(Loopback, "spk_3", 40, 43)]].concat();
        let mut m = Meet::new(d.db, &heard);
        m.name(41, "Zoe");
        let (long, short) = (m.at_second(0), m.at_second(15));
        m.store().merge_speakers(short, long).unwrap();
        m.reload();
        let first = m.run;
        m.transcribe(&APART);
        assert_eq!(m.unresolved_names(), ["Zoe"]);
        let (zoe, short) = (m.unresolved()[0].person, m.at_second(15));
        m.store().give_person(m.m, zoe, short).unwrap();
        m.reload();
        m.show(first);
        assert_eq!(
            [m.who(0), m.who(15), m.who(41)],
            ["Speaker 1", "Zoe", "Zoe"]
        );
    });
}

/// Of several runs with the voice, the last one where it says something is
/// enough.
#[test]
fn one_run_is_kept_for_a_merged_voice() {
    // It is not sure to be the voice: it says less than half of what that one
    // said, or was found on an older run than the one shown.
    for (is_silent, until) in [(false, 26), (true, 30)] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &TWO_VOICES);
            m.name(0, "Ann");
            let (ann, other) = (m.at_second(0), m.at_second(20));
            m.store().merge_speakers(other, ann).unwrap();
            m.reload();
            let first = m.run;
            if is_silent {
                // The same transcript, and the voice has no line there.
                let mut said = talk(&[TWO_VOICES[0], TWO_VOICES[3]]);
                said.speakers.push(NewSpeaker {
                    channel: Loopback,
                    engine_label: "spk_1".into(),
                    display_name: None,
                    color: None,
                    needs_review: false,
                });
                let copy = add(m.store(), m.m, &said, (Punctuate, Some(first)));
                m.show(copy);
            } else {
                m.transcribe(&TWO_VOICES);
            }
            let second = m.run;
            m.transcribe(&[
                (Loopback, "spk_0", 0, 14),
                (Loopback, "spk_1", 14, until),
                (Loopback, "spk_2", until, 60),
            ]);
            assert_eq!([m.who(0), m.who(15)], ["Ann", "Ann"]);
            assert!(m.is_marked(15));
            assert_eq!(
                [m.is_needed(first), m.is_needed(second)],
                [is_silent, !is_silent]
            );
        });
    }
}

// ---- speakers the user made ----------------------------------------------------------------

/// The user made "Dora", and says that the one a model hears is her. From then
/// on she is somebody a model heard.
#[test]
fn somebody_the_user_made_can_be_heard() {
    both(|mut m| {
        m.move_line(31, somebody("Dora"));
        let (dora, two) = (m.at_second(31), m.at_second(12));
        m.store().merge_speakers(two, dora).unwrap();
        m.reload();
        let first = m.run;
        m.transcribe(&SWAPPED);
        let heard = m.run;
        assert_eq!([m.who(0), m.who(12)], ["Speaker 2", "Dora"]);
        m.transcribe(&ONLY_ONE);
        assert_eq!(m.unresolved_names(), ["Dora"]);
        // Until then that was the one merged into her.
        m.store().delete_run(first).unwrap();
        assert!(m.is_needed(heard));
        m.transcribe(&SWAPPED);
        assert_eq!(m.who(12), "Dora");
        assert!(m.is_marked(12));
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// The same if the very next transcription does not hear her.
#[test]
fn somebody_merged_into_a_made_speaker_is_that_one() {
    both(|mut m| {
        m.move_line(31, somebody("Dora"));
        let (dora, two) = (m.at_second(31), m.at_second(12));
        m.store().merge_speakers(two, dora).unwrap();
        m.reload();
        let first = m.run;
        m.transcribe(&[TWO[0], TWO[3]]);
        let lost = m.unresolved();
        assert_eq!(lost.len(), 1);
        assert_eq!((lost[0].name.as_str(), lost[0].channel), ("Dora", Loopback));
        assert!(m.is_needed(first));
        m.transcribe(&SWAPPED);
        assert_eq!([m.who(0), m.who(12)], ["Speaker 2", "Dora"]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// Three who talk long enough to be found for sure.
const LONG: [Talk; 6] = [
    (Loopback, "spk_0", 0, 12),
    (Loopback, "spk_1", 12, 24),
    (Loopback, "spk_2", 24, 36),
    (Loopback, "spk_0", 36, 40),
    (Loopback, "spk_1", 40, 44),
    (Loopback, "spk_2", 44, 48),
];

/// Whom the user merged somebody into has no line any more, or is not heard on
/// the next transcription: the line is still theirs.
#[test]
fn a_line_stays_with_somebody_who_has_none() {
    for is_made in [true, false] {
        both_desks(|d| {
            let mut m = Meet::new(d.db, &LONG);
            m.move_line(25, somebody("Dora"));
            if is_made {
                m.move_line(37, somebody("Eve"));
            } else {
                m.name(37, "Eve");
            }
            m.merge(25, 37);
            if is_made {
                m.move_line(37, MoveTarget::Speaker(m.at_second(0)));
            }
            assert_eq!(m.who(25), "Eve");
            for _ in 0..2 {
                m.transcribe(&LONG[1..3]);
                assert_eq!(m.who(25), "Eve");
                let missing: &[&str] = if is_made { &[] } else { &["Eve"] };
                assert_eq!(m.unresolved_names(), missing);
            }
            m.transcribe(&LONG);
            assert_eq!(m.who(25), "Eve");
        });
    }
}

/// Somebody the user made has no speaker on the other runs. What they are
/// merged with is written there all the same.
#[test]
fn a_merge_with_somebody_the_user_made_is_on_every_run() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &LONG);
        let first = m.run;
        m.transcribe(&LONG);
        let second = m.run;
        m.move_line(0, somebody("Dora"));
        m.name(25, "Ann");
        m.merge(25, 13);
        m.merge(13, 0);
        for run in [first, second, first] {
            m.show(run);
            assert_eq!([m.who(13), m.who(25)], ["Dora", "Dora"]);
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            m.no_two_rows_of_one_person();
        }
        m.transcribe(&LONG);
        assert_eq!([m.who(13), m.who(25)], ["Dora", "Dora"]);
        // The run they were merged on is not needed for that.
        assert!(!m.is_needed(second));
        m.store().delete_run(second).unwrap();
        m.reload();
        m.transcribe(&LONG);
        assert_eq!([m.who(13), m.who(25)], ["Dora", "Dora"]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// Of two the user made, the second one was not there yet on the run before,
/// where somebody was merged into the first one.
#[test]
fn somebody_merged_twice_is_not_listed() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &LONG);
        m.move_line(25, somebody("Dora"));
        let first = m.run;
        m.rebuild(&LONG);
        m.move_line(37, somebody("Eve"));
        m.merge(13, 25);
        m.merge(25, 37);
        assert_eq!([m.who(13), m.who(25), m.who(37)], ["Eve"; 3]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        assert!(!m.is_needed(first));
        m.transcribe(&LONG);
        assert_eq!([m.who(13), m.who(25), m.who(37)], ["Eve"; 3]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
    });
}

/// Going back to an earlier transcription, somebody can be merged there and was
/// not on the one that is left. That is no surprise for a text either.
#[test]
fn a_text_stays_on_a_run_where_the_speaker_was_merged() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &LONG);
        let first = m.run;
        m.move_line(0, somebody("Dora"));
        m.merge(13, 0);
        m.transcribe(&LONG);
        let said: Vec<String> = (24..47).map(|n| format!("w{n}")).collect();
        let edit = m.edit(&m.w(13), &format!("{} typed", said.join(" ")));
        m.apply(edit);
        for run in [Some(first), None] {
            match run {
                Some(run) => drop(m.show(run)),
                None => drop(m.transcribe(&LONG)),
            }
            assert_eq!(m.who(13), "Dora");
            assert!(m.states().iter().all(|s| s.0 == EditState::Applied));
        }
    });
}

/// A lost name is given to a speaker no model heard. That is an answer for the
/// transcript shown. The next one can hear him.
#[test]
fn a_name_given_to_a_made_speaker_is_looked_for() {
    both(|mut m| {
        m.name(12, "Bob");
        let first = m.run;
        m.transcribe(&ONLY_ONE);
        m.move_line(31, somebody("Dora"));
        let dora = m.at_second(31);
        let bob = m.unresolved()[0].person;
        m.store().give_person(m.m, bob, dora).unwrap();
        m.reload();
        assert_eq!(m.who(31), "Bob");
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        assert!(m.is_needed(first));

        m.transcribe(&SWAPPED);
        assert_eq!([m.who(12), m.who(31)], ["Bob", "Bob"]);
        assert!(m.is_marked(12));
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        // A wrong guess leaves him with the line he was given.
        m.name(12, "Robert");
        assert_eq!([m.who(12), m.who(31)], ["Robert", "Bob"]);
        assert!(m.is_needed(first));
        m.show(first);
        assert_eq!(m.who(12), "Bob");
    });
}

/// A name does not go to a speaker the user made by itself, also if that one
/// has none.
#[test]
fn a_name_does_not_go_to_somebody_the_user_made() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &APART);
        m.name(15, "Ann");
        m.move_line(34, MoveTarget::New { name: None });
        let (long, made) = (m.at_second(0), m.at_second(34));
        m.store().merge_speakers(long, made).unwrap();
        m.reload();
        m.transcribe(&JOINED);
        assert_eq!(m.names(), Vec::<String>::new());
        assert_eq!(m.unresolved_names(), ["Ann"]);
    });
}

// ---- names with less to go by ----------------------------------------------------------------

/// While recording a speaker is named who has no words in the end.
#[test]
fn a_name_without_words_is_listed() {
    for anchor in [false, true] {
        for db in Db::each() {
            let m = new_meeting(db.store());
            let mut said = talk(&TWO);
            said.speakers.push(NewSpeaker {
                channel: Loopback,
                engine_label: "spk_2".into(),
                display_name: None,
                color: None,
                needs_review: false,
            });
            let run = add(db.store(), m, &said, (Record, None));
            db.store().set_current_run(m, run).unwrap();
            let mut m = Meet {
                d: Desk::open(db, m, run),
            };
            let silent = m.speaker("spk_2");
            match anchor {
                true => m.store().rename_speaker_at(silent, "Anna", 3_000, 5_000),
                false => m.store().rename_speaker(silent, "Anna", None),
            }
            .unwrap();
            m.reload();
            let report = m.transcribe(&SWAPPED);
            if anchor {
                // Whoever talks then.
                assert_eq!(m.who(3), "Anna");
                assert!(m.is_marked(3));
                continue;
            }
            assert_eq!(report.unresolved, 1);
            let lost = m.unresolved();
            assert_eq!((lost[0].name.as_str(), lost[0].channel), ("Anna", Loopback));
            assert_eq!((lost[0].start_ms, lost[0].end_ms), (None, None));
            assert!(m.is_needed(run));
            let to = m.at_second(0);
            m.store().give_person(m.m, lost[0].person, to).unwrap();
            m.reload();
            assert_eq!(m.who(0), "Anna");
            assert!(!m.is_needed(run));
            // Now another run says more of her.
            m.transcribe(&TWO[1..2]);
            assert_eq!(m.unresolved_names(), ["Anna"]);
            assert!(!m.is_needed(run));
        }
    }
}

/// The words nobody could be given to are not somebody.
#[test]
fn a_name_does_not_go_to_nobody() {
    let said: [Talk; 3] = [
        (Loopback, "spk_0", 0, 12),
        (Loopback, "spk_1", 12, 30),
        (Loopback, "spk_0", 30, 34),
    ];
    let mut heard = said;
    heard[2].1 = UNKNOWN_LABEL;
    both_desks(|d| {
        let mut m = Meet::new(d.db, &said);
        m.name_from_line(31, "Anna");
        m.transcribe(&heard);
        assert_eq!([m.who(0), m.names().join(" ")], ["Anna", "Anna"]);
        assert!(!m.is_marked(0));
    });
}

// ---- from before there were persons ---------------------------------------------------------

/// "Bob" found no speaker after the recording, so the live transcript was kept
/// for his name.
fn kept_live_run(db: Db) -> (Meet, RunId) {
    old_meeting(db, &["Anna", "Bob", "Cleo"], &["Anna", "Cleo"])
}

/// A live run and the post-pass shown, with the names of their speakers.
fn old_meeting(db: Db, live_names: &[&str], names: &[&str]) -> (Meet, RunId) {
    let m = new_meeting(db.store());
    let named = |lines: &[Talk], names: &[&str]| {
        let mut said = talk(lines);
        for (s, name) in said.speakers.iter_mut().zip(names) {
            s.display_name = Some((*name).into());
        }
        said
    };
    let live = db
        .store()
        .create_run(m, RunKind::Live, serde_json::json!({}))
        .unwrap()
        .id;
    let said = named(&THREE_LONG, live_names);
    db.store().insert_transcript(live, &said).unwrap();
    let info = serde_json::json!({ "unplaced_names": 1 });
    let shown = db
        .store()
        .create_run(m, RunKind::PostPass, info)
        .unwrap()
        .id;
    let said = named(&TWO_LONG, names);
    db.store().insert_transcript(shown, &said).unwrap();
    db.store().set_current_run(m, shown).unwrap();
    let m = Meet {
        d: Desk::open(db, m, shown),
    };
    (m, live)
}
const THREE_LONG: [Talk; 3] = [
    (Loopback, "spk_0", 0, 16),
    (Loopback, "spk_1", 16, 28),
    (Loopback, "spk_2", 28, 42),
];
const TWO_LONG: [Talk; 2] = [(Loopback, "spk_0", 0, 28), (Loopback, "spk_1", 28, 42)];

#[test]
fn a_name_only_the_live_transcript_has_is_not_forgotten() {
    // Whatever makes the first persons of the meeting.
    for first in ["", "name", "color", "reviewed"] {
        for db in Db::each() {
            let (mut m, live) = kept_live_run(db);
            let cleo = m.at_second(30);
            match first {
                "name" => m.store().rename_speaker(cleo, "Clea", None).unwrap(),
                "color" => m.store().set_speaker_color(cleo, "#010203").unwrap(),
                "reviewed" => m.store().mark_reviewed(cleo).unwrap(),
                _ => {}
            }
            m.reload();
            assert_eq!(m.unresolved_names(), ["Bob"], "{first}");
            assert!(m.is_needed(live));
            m.transcribe(&THREE_LONG);
            let cleo = if first == "name" { "Clea" } else { "Cleo" };
            assert_eq!([m.who(0), m.who(20), m.who(30)], ["Anna", "Bob", cleo]);
            assert_eq!([m.is_marked(20), m.is_marked(30)], [true, false]);
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            m.store().mark_reviewed(m.at_second(20)).unwrap();
            assert!(!m.is_needed(live));
        }
    }
}

/// The first name makes a person of everybody. Those without a name are nowhere
/// to be seen, whatever the count of an older version says.
#[test]
fn the_first_persons_change_nothing_on_screen() {
    for db in Db::each() {
        let (mut m, live) = old_meeting(db, &["Anna"], &["Anna"]);
        let speakers = |m: &Meet| {
            let all = m.store().all_speakers(m.m).unwrap().into_iter();
            all.map(|s| (s.id, s.needs_review, s.segment_count))
                .collect::<Vec<_>>()
        };
        let before = speakers(&m);
        assert!(m.people().is_empty() && before.len() == 2);
        m.name(0, "Annie");
        let nameless = |p: &Identity| p.name == GivenName::None;
        assert_eq!(m.people().iter().filter(|p| nameless(p)).count(), 1);
        assert_eq!(speakers(&m), before);
        assert!(m.review().is_empty() && m.unresolved().is_empty());
        assert!(!m.is_needed(live));
    }
}

/// Nor do those of the live transcript, if everybody shown has a name.
#[test]
fn nobody_is_made_for_a_live_speaker_without_a_name() {
    for db in Db::each() {
        let (mut m, _) = old_meeting(db, &["Anna"], &["Anna", "Cleo"]);
        m.name(0, "Annie");
        assert_eq!(m.people().len(), 2);
    }
}

#[test]
fn a_name_of_the_live_transcript_is_given() {
    for db in Db::each() {
        let (mut m, live) = kept_live_run(db);
        let bob = m.unresolved()[0].person;
        let anna = m.at_second(0);
        m.store().give_person(m.m, bob, anna).unwrap();
        m.reload();
        assert_eq!([m.who(0), m.who(30)], ["Bob", "Cleo"]);
        assert_eq!(m.unresolved_names(), Vec::<String>::new());
        assert!(!m.is_needed(live));
    }
}

/// Whatever is done with one of them, the other one stays.
#[test]
fn of_two_names_of_the_live_transcript_one_is_dismissed() {
    for db in Db::each() {
        let (mut m, live) = old_meeting(db, &["Anna", "Bob", "Cleo"], &["Anna"]);
        assert_eq!(m.unresolved_names(), ["Bob", "Cleo"]);
        let bob = m.unresolved()[0].person;
        m.store().dismiss_person(m.m, bob).unwrap();
        m.reload();
        assert_eq!(m.unresolved_names(), ["Cleo"]);
        assert!(m.is_needed(live));
    }
}

/// Reading Review stores nobody, and a person made in another meeting takes the
/// next number. Whoever is clicked is the one who was listed.
#[test]
fn a_listed_name_keeps_its_number() {
    for is_given in [true, false] {
        for db in Db::each() {
            let (mut m, _) = old_meeting(db, &["Anna", "Bob", "Cleo"], &["Anna"]);
            let before = m.db.whole(m.m);
            let lost = m.unresolved();
            assert_eq!([&*lost[0].name, &*lost[1].name], ["Bob", "Cleo"]);
            assert_eq!(m.db.whole(m.m), before);
            let other = new_meeting(m.store());
            let line = talk(&[(Loopback, "spk_0", 0, 12)]);
            let run = add(m.store(), other, &line, (ProcessAgain, None));
            m.store().set_current_run(other, run).unwrap();
            let theirs = m.store().run_speakers(run).unwrap()[0].id;
            m.store().rename_speaker(theirs, "Dana", None).unwrap();
            let there = m.at_second(30);
            if is_given {
                m.store().give_person(m.m, lost[1].person, there).unwrap();
            } else {
                m.store().dismiss_person(m.m, lost[1].person).unwrap();
            }
            m.reload();
            let who = if is_given { "Cleo" } else { "Speaker 2" };
            assert_eq!(m.who(30), who);
            assert_eq!(m.unresolved_names(), ["Bob"]);
            // They are stored now, and the old number is still theirs.
            let bob = lost[0].person;
            assert_ne!(m.unresolved()[0].person, bob);
            let nobody = m.store().dismiss_person(other, bob);
            assert!(matches!(nobody, Err(StoreError::NotFound { .. })));
            m.store().dismiss_person(m.m, bob).unwrap();
            assert_eq!(m.unresolved_names(), Vec::<String>::new());
            for number in [-4_242, i64::MIN] {
                let nobody = m.store().dismiss_person(m.m, number);
                assert!(matches!(nobody, Err(StoreError::NotFound { .. })));
            }
        }
    }
}

// ---- a transcript that cannot be read --------------------------------------------------------

/// The run shown cannot be corrected any more. The way out is to process again.
#[test]
fn a_run_shown_that_cannot_be_read_is_replaced() {
    both(|mut m| {
        m.name(12, "Bob");
        let edit = m.edit(&m.w(3), "typed");
        m.apply(edit);
        let bob = m.at_second(12);
        m.move_line(28, MoveTarget::Speaker(bob));
        let (first, line) = (m.run, m.line(&m.w(13)));
        m.db.damage_base(first);

        let says_what_to_do = |e: StoreError| {
            assert!(e.to_string().contains("Process again"), "{e}");
        };
        let change = m.edit(&m.w(20), "more");
        says_what_to_do(m.store().correct(&m.at(), &change).unwrap_err());
        says_what_to_do(m.store().review(m.m).unwrap_err());
        says_what_to_do(m.store().heard(first).unwrap_err());
        // A name is given as from the legend.
        m.store().rename_speaker(bob, "Robert", Some(line)).unwrap();
        let row = m.store().run_speakers(first).unwrap();
        let row = row.into_iter().find(|s| s.id == bob).unwrap();
        assert_eq!(row.display_name.as_deref(), Some("Robert"));
        assert_eq!(row.name_anchor_start_ms, None);

        let new = m.running(&SWAPPED, (ProcessAgain, None));
        let done = m.store().complete_run(m.m, new, Expect::Anything).unwrap();
        let Completion::Shown(report) = done else {
            panic!("{done:?}");
        };
        assert_eq!((report.applied, report.waiting), (2, 0));
        m.d.run = new;
        m.reopen();
        assert_eq!([m.who(12), m.who(28)], ["Robert", "Robert"]);
        assert!(m.is_marked(12), "found by what was left of it");
        assert!(m.texts().iter().any(|t| t.ends_with(" typed")));
        assert!(m.review().is_empty());
    });
}

/// The lines stay as they are then, and the name is taken back all the same.
#[test]
fn a_guess_on_a_run_that_cannot_be_read_is_taken_back() {
    both_desks(|d| {
        let (m, first) = guessed(d);
        let long = m.at_second(0);
        m.db.damage_base(m.run);
        m.store().rename_speaker(long, "Xavier", None).unwrap();
        let rows = m.store().run_speakers(m.run).unwrap();
        let row = rows.iter().find(|s| s.id == long).unwrap();
        assert_eq!(row.display_name.as_deref(), Some("Xavier"));
        assert!(!row.needs_review);
        assert!(m.is_needed(first), "nobody is Ann now");
    });
}

/// A copy of a run that cannot be read has the same speakers under the same
/// labels.
#[test]
fn a_rebuild_of_a_run_that_cannot_be_read_is_shown() {
    both(|mut m| {
        m.name(12, "Bob");
        let edit = m.edit(&m.w(3), "typed");
        m.apply(edit);
        let copy = m.running(&TWO, (Punctuate, Some(m.run)));
        m.db.damage_base(m.run);
        let done = m.store().complete_run(m.m, copy, Expect::Run(m.run));
        assert!(matches!(done, Ok(Completion::Shown(_))), "{done:?}");
        m.d.run = copy;
        m.reopen();
        assert_eq!([m.who(28), m.who(12)], ["Speaker 1", "Bob"]);
        assert_eq!([m.is_marked(28), m.is_marked(12)], [false, false]);
        assert_eq!(m.states(), [(EditState::Applied, None)]);
    });
}

/// Nobody looks at the other one. It does not stop anything, and it is kept.
#[test]
fn an_older_run_that_cannot_be_read_holds_nothing_up() {
    both_desks(|d| {
        let mut m = Meet::new(d.db, &THREE);
        m.name(15, "Bob");
        let edit = m.edit(&m.w(3), "typed");
        m.apply(edit);
        let first = m.run;
        m.transcribe(&ONE);
        assert_eq!(m.unresolved()[0].start_ms, Some(14_000));
        m.db.damage_base(first);
        let lost = m.unresolved();
        assert_eq!(lost.len(), 1);
        assert_eq!((lost[0].start_ms, lost[0].end_ms), (None, None));
        assert!(m.is_needed(first));
        assert!(!m.is_needed_after(|m| m.transcribe(&ONE)));
        assert_eq!(m.unresolved_names(), ["Bob"]);
        assert!(m.is_needed(first));
        // Nothing is missing: nothing is needed.
        let bob = m.unresolved()[0].person;
        m.store().dismiss_person(m.m, bob).unwrap();
        assert!(!m.is_needed(first));
    });
}

impl Meet {
    /// Whether the run that was shown is needed once another one is.
    fn is_needed_after<T>(&mut self, next: impl FnOnce(&mut Self) -> T) -> bool {
        let run = self.run;
        next(self);
        self.is_needed(run)
    }
}

// ---- moves from before corrections had places --------------------------------------------------

/// Anna was named from a line that had been moved to her before. Her own words
/// are gone, and the line is not where she talks, now or later.
#[test]
fn an_old_anchor_on_an_old_move_is_forgotten() {
    let both_talk: [Talk; 3] = [
        (Loopback, "spk_0", 0, 3),
        (Loopback, "spk_1", 12, 30),
        (Loopback, "spk_1", 31, 35),
    ];
    both_desks(|d| {
        let mut m = Meet::new(d.db, &both_talk);
        let (anna, line) = (m.at_second(0), m.line(&m.w(31)));
        m.db.transact(m.m, |b| old_move(b, line, anna)).unwrap();
        m.reload();
        let store = m.store();
        store
            .rename_speaker_at(anna, "Anna", 31_000, 34_950)
            .unwrap();
        m.reload();
        for _ in 0..2 {
            m.transcribe(&both_talk[1..]);
            assert_eq!([m.who(12), m.who(31)], ["Speaker 2", "Anna"]);
            assert_eq!(m.unresolved_names(), ["Anna"]);
        }
        m.transcribe(&both_talk);
        assert_eq!([m.who(0), m.who(12)], ["Anna", "Speaker 2"]);
    });
}

/// Echo words were restored and a line moved there. The transcript without
/// them never had the move.
#[test]
fn an_old_move_is_looked_for_on_an_older_run() {
    both(|mut m| {
        m.name(12, "Bob");
        let first = m.run;
        // One that both have.
        let bob = m.at_second(12);
        let line = m.line(&m.w(34));
        m.db.transact(m.m, |b| old_move(b, line, bob)).unwrap();
        m.reload();
        let mut lines = TWO.to_vec();
        lines[5].1 = "spk_1";
        lines.push((Mic, "echo", 40, 43));
        let mut said = talk(&lines);
        for (w, heard) in said.words.iter_mut().zip(talk(&TWO).words) {
            w.raw_label = heard.raw_label;
        }
        let restored = add(m.store(), m.m, &said, (EchoRestore, Some(first)));
        m.show(restored);
        let legacy = (EditState::Unplaced, Some("legacy".to_owned()));
        assert_eq!(m.states(), std::slice::from_ref(&legacy));
        assert!(m.review().is_empty(), "its line has it");
        // And one with a word that only this one has.
        let bob = m.at_second(12);
        for second in [28, 41] {
            let channel = if second == 41 { Mic } else { Loopback };
            let line = m.line(&super::switch_tests::word_at(channel, 2 * second));
            m.db.transact(m.m, |b| old_move(b, line, bob)).unwrap();
        }
        m.reload();
        assert_eq!([m.who(28), m.who(34)], ["Bob", "Bob"]);
        assert!(m.review().is_empty());

        let report = m.show(first);
        assert_eq!([m.who(28), m.who(34)], ["Bob", "Bob"]);
        assert_eq!((report.applied, report.waiting), (1, 1));
        let applied = (EditState::Applied, None);
        let lost = (EditState::Unplaced, Some("words".to_owned()));
        assert_eq!(m.states(), [legacy, applied, lost]);
        assert_eq!(m.review().len(), 1);
        // Its times are on the clock of the run it was found on.
        let runs: Vec<_> = m.edits().into_iter().map(|e| e.source_run).collect();
        assert_eq!(runs, [None, Some(restored), Some(restored)]);
        // There it changes nothing.
        m.show(restored);
        assert_eq!([m.who(28), m.who(34)], ["Bob", "Bob"]);
    });
}

/// The user takes the echo words out again. A move that was lost before
/// corrections had places is no news then.
#[test]
fn echo_steps_do_not_list_a_lost_old_move() {
    both(|mut m| {
        m.name(12, "Bob");
        let first = m.run;
        let (line, bob) = (m.line(&m.w(28)), m.at_second(12));
        let id = m.db.transact(m.m, |b| old_move(b, line, bob)).unwrap();
        let meeting = m.m;
        let nowhere = |b: &mut dyn CorrectionBackend| {
            let all = b.edits(meeting)?;
            let mut e = all.into_iter().find(|e| e.id == id).unwrap();
            (e.start_ms, e.end_ms) = (60_000, 63_000);
            b.put_edit(&e)
        };
        m.db.transact(m.m, nowhere).unwrap();
        m.reload();
        let mut lines = TWO.to_vec();
        lines.push((Mic, "echo", 40, 43));
        let restored = m.add(&lines, (EchoRestore, Some(first)));
        m.show(restored);
        assert!(m.review().is_empty());
        m.show(first);
        assert!(m.review().is_empty(), "{:?}", m.states());
        // Another transcription lists it once.
        m.transcribe(&TWO);
        assert_eq!(m.review().len(), 1);
    });
}

/// The transcript the moves were made on is gone, with all that could say what
/// they were about.
#[test]
fn without_a_run_shown_an_old_move_is_listed() {
    both(|mut m| {
        m.name(12, "Bob");
        let bob = m.at_second(12);
        let line = m.line(&m.w(28));
        m.db.transact(m.m, |b| old_move(b, line, bob)).unwrap();
        m.reload();
        let new = m.add(&SWAPPED, (ProcessAgain, None));
        m.store().delete_run(m.run).unwrap();
        let done = m.store().activate(m.m, new, Expect::Nothing).unwrap();
        let Activation::Shown(report) = done else {
            panic!("{done:?}");
        };
        assert_eq!((report.applied, report.waiting), (0, 1));
        m.d.run = new;
        m.reopen();
        let items = m.review();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].to.as_deref(), Some("Bob"));
        assert_eq!(items[0].reason, Some(Reason::Words));
        assert_eq!(items[0].start_ms, 27_000);
        let place = m.place(&m.w(27), &m.w(29));
        m.apply(place);
        assert_eq!(m.who(28), "Bob");
        // He is who he was.
        assert_eq!(m.people().iter().filter(|p| p.by_user).count(), 0);
    });
    // It does not say which of the two it was.
    both(|mut m| {
        m.name(0, "Bob");
        m.name(12, "Bob");
        let bob = m.at_second(12);
        let line = m.line(&m.w(28));
        m.db.transact(m.m, |b| old_move(b, line, bob)).unwrap();
        m.reload();
        let new = m.add(&SWAPPED, (ProcessAgain, None));
        m.store().delete_run(m.run).unwrap();
        m.store().activate(m.m, new, Expect::Nothing).unwrap();
        assert_eq!(m.people().iter().filter(|p| p.by_user).count(), 1);
    });
}

/// A command from a screen that has not seen the switch yet: the speaker it
/// names and the one shown now are one person.
#[test]
fn a_command_about_the_run_that_was_left_changes_both() {
    both(|mut m| {
        let (left, bob) = (m.run, m.at_second(12));
        m.transcribe(&SWAPPED);
        m.store().rename_speaker(bob, "Bob", None).unwrap();
        m.store().set_speaker_color(bob, "#123456").unwrap();
        m.reload();
        let old = m.store().run_speakers(left).unwrap().into_iter();
        let old = old.filter(|s| s.id == bob);
        for s in old.chain([m.row_at(Loopback, 12)]) {
            let look = (s.display_name.as_deref(), s.color.as_deref());
            assert_eq!(look, (Some("Bob"), Some("#123456")), "{}", s.run_id);
        }
    });
}

// ---- which run ------------------------------------------------------------------------------------

/// A copy of a copy is of the same transcription, also when the one between
/// them is gone.
#[test]
fn a_run_between_two_can_be_deleted() {
    let from = |punctuated: Option<RunId>, restored: Option<RunId>| {
        serde_json::json!({
            "punctuation": { "rebuilt_from": punctuated.map(|r| r.0) },
            "echo": { "restored_from": restored.map(|r| r.0) },
        })
    };
    for restored_first in [false, true] {
        both(|m| {
            let copy = |by, of, info| {
                let run = m.add(&TWO, (by, Some(of)));
                m.store().set_run_engine_info(run, info).unwrap();
                run
            };
            let first = m.run;
            // The second copy has what its source says of itself.
            let (between, last) = if restored_first {
                let a = copy(EchoRestore, first, from(None, Some(first)));
                (a, copy(Punctuate, a, from(Some(a), Some(first))))
            } else {
                let a = copy(Punctuate, first, from(Some(first), None));
                (a, copy(EchoRestore, a, from(Some(first), Some(a))))
            };
            m.store().delete_run(between).unwrap();
            let of = |b: &mut dyn CorrectionBackend| Ok(switch::transcription(&b.runs(m.m)?, last));
            assert_eq!(m.db.transact(m.m, of).unwrap(), first);
        });
    }
}

#[test]
fn an_older_transcription_leaves_the_one_that_waits() {
    both(|mut m| {
        let first = m.run;
        m.transcribe(&SWAPPED);
        let waiting = m.running(&TWO, (ProcessAgain, None));
        let done = m.store().complete_run(m.m, waiting, Expect::Nothing);
        assert!(matches!(done, Ok(Completion::Pending(_))));
        m.show(first);
        assert_eq!(m.store().pending_run(m.m).unwrap(), Some(waiting));
        assert_eq!(m.status(waiting), RunStatus::Done);
    });
}

/// The people of a run that is gone are looked for on the last one that is
/// left, as if it were shown.
#[test]
fn people_are_found_after_the_run_shown_was_deleted() {
    both(|mut m| {
        m.name(12, "Bob");
        m.transcribe(&TWO);
        let new = m.add(&SWAPPED, (ProcessAgain, None));
        m.store().delete_run(m.run).unwrap();
        let done = m.store().activate(m.m, new, Expect::Nothing).unwrap();
        let Activation::Shown(report) = done else {
            panic!("{done:?}");
        };
        assert_eq!(report.matched.len(), 2);
        assert_eq!(report.needs_review, []);
        m.d.run = new;
        m.reopen();
        assert_eq!(m.who(12), "Bob");
    });
}

/// "me" is not on the run shown. What the user did last counts.
#[test]
fn a_speaker_comes_back_as_they_were_last() {
    let with_echo: Vec<Talk> = TWO.into_iter().chain([(Mic, "echo", 40, 43)]).collect();
    both(|mut m| {
        let first = m.run;
        let restore = |m: &mut Meet| {
            let run = m.add(&with_echo, (EchoRestore, Some(first)));
            m.show(run);
        };
        restore(&mut m);
        m.show(first);
        restore(&mut m);
        let word = super::switch_tests::word_at(Mic, 82);
        let (echo, line) = (m.row_at(Mic, 41).id, m.line(&word));
        m.store()
            .rename_speaker(echo, "Me too", Some(line))
            .unwrap();
        m.reload();
        m.show(first);
        restore(&mut m);
        let echo = m.row_at(Mic, 41);
        assert_eq!(echo.display_name.as_deref(), Some("Me too"));
        assert_eq!(echo.name_anchor_start_ms, Some(40_000));
    });
}

/// What is stored of a correction on a run is there when the run is shown
/// again, also of one that was undone.
#[test]
fn places_are_kept_for_the_next_time() {
    both(|mut m| {
        for (second, text) in [(3, "typed"), (13, "and undone")] {
            let edit = m.edit(&m.w(second), text);
            m.apply(edit);
        }
        m.apply(Correction::Undo);
        let first = m.run;
        let stored = m.store().edit_runs(first).unwrap();
        assert!(stored.iter().all(|r| r.place.is_some()));
        m.transcribe(&SWAPPED);
        m.show(first);
        assert_eq!(m.store().edit_runs(first).unwrap(), stored);
    });
}

/// Nothing is said to wait that Review does not list.
#[test]
fn what_cannot_be_read_is_not_said_to_wait() {
    both(|mut m| {
        for second in [3, 13] {
            let edit = m.edit(&m.w(second), "typed");
            m.apply(edit);
        }
        // A split and its move are one thing to decide.
        let split = m.split(&m.w(31), Some(somebody("Dana")));
        m.apply(split);
        let damage = |b: &mut dyn CorrectionBackend| {
            let mut e = b.edits(m.m)?.remove(0);
            e.payload = "{\"v\":1}".into();
            b.put_edit(&e)
        };
        m.db.transact(m.m, damage).unwrap();
        let new = m.add(&[TWO[0]], (ProcessAgain, None));
        let Activation::Shown(report) = m.store().activate(m.m, new, Expect::Anything).unwrap()
        else {
            panic!("not shown");
        };
        let items = m.store().review(m.m).unwrap().items;
        assert_eq!((report.waiting, items.len()), (2, 2));
        // The same when it is shown already.
        let again = m.store().activate(m.m, new, Expect::Anything).unwrap();
        let Activation::Shown(again) = again else {
            panic!("not shown");
        };
        assert_eq!((again.waiting, again.check), (2, 0));
    });
}
