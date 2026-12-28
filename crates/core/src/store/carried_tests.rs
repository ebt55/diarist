//! What is stored of a move, a split and a join when another transcription has
//! a few words more or less there. Each case on both stores.

use super::commands_tests::{both, Desk, Said, SAID};
use crate::corrections::Reason;
use crate::types::{Channel::Loopback, EditState};
use crate::views::{Correction, MoveTarget};

/// The meeting with other lines from four to seven seconds.
fn with(lines: &[(&'static str, i64, &'static str)]) -> Vec<Said> {
    let lines = lines
        .iter()
        .map(|&(label, at, text)| (Loopback, label, at, text));
    let mut said = SAID.to_vec();
    said.splice(3..4, lines);
    said
}

/// The state and the reason of the newest correction, as stored.
fn stored(d: &Desk) -> (EditState, Option<String>) {
    let row = d.db.store().edit_runs(d.run).unwrap().pop().unwrap();
    (row.state, row.reason)
}

const APPLIED: (EditState, Option<String>) = (EditState::Applied, None);

fn waits(why: Reason) -> (EditState, Option<String>) {
    (EditState::Unplaced, Some(why.as_str().into()))
}

#[test]
fn a_word_more_in_a_moved_line_is_no_question() {
    both(|mut d| {
        let to = MoveTarget::Speaker(d.speaker("spk_1"));
        d.apply(d.give("lima", to));
        d.hear(&with(&[("spk_0", 4_000, "lima mike so november oscar")]));
        assert_eq!(stored(&d), APPLIED);
        assert_eq!(d.texts()[3], "Speaker 2: lima mike so november oscar");
        assert!(d.review().is_empty());

        // New speech in the middle of it is one, until the user has said so.
        let new = with(&[("spk_0", 3_500, "lima mike so then we november oscar")]);
        d.hear(&new);
        let gained = Some(Reason::Gained.as_str().to_owned());
        assert_eq!(stored(&d), (EditState::Check, gained));
        assert_eq!(
            d.texts()[3],
            "Speaker 2: lima mike so then we november oscar"
        );
        let items = d.review();
        assert_eq!((items.len(), items[0].reason), (1, Some(Reason::Gained)));
        let edit = items[0].edit;
        d.apply(Correction::KeepMine { edit });
        assert_eq!(stored(&d), APPLIED);
        d.hear(&new);
        assert_eq!(stored(&d), APPLIED);
    });
}

#[test]
fn a_moved_line_finds_its_own_ends_again() {
    both(|mut d| {
        let to = MoveTarget::Speaker(d.speaker("spk_1"));
        d.apply(d.give("lima", to));
        // The oldest passage is remembered, not the one of the run before.
        for text in [
            "mike november oscar",
            "lima mike november oscar",
            "lima mike november",
            "mike november",
            "lima mike november oscar",
        ] {
            d.hear(&with(&[("spk_0", 4_000, text)]));
            assert_eq!(stored(&d), APPLIED, "{text}");
            assert_eq!(d.texts()[3], format!("Speaker 2: {text}"));
        }
    });
}

#[test]
fn a_join_keeps_with_a_word_more_or_less() {
    both(|mut d| {
        d.hear(&with(&[
            ("spk_0", 4_000, "lima mike"),
            ("spk_0", 5_000, "november oscar"),
        ]));
        d.apply(d.join("lima"));
        for (first, text) in [
            ("lima mike so", "lima mike so november oscar"),
            ("lima", "lima november oscar"),
            ("lima mike", "lima mike november oscar"),
        ] {
            d.hear(&with(&[
                ("spk_0", 4_000, first),
                ("spk_0", 5_000, "november oscar"),
            ]));
            assert_eq!(stored(&d), APPLIED, "{text}");
            assert_eq!(d.texts()[3], format!("Speaker 1: {text}"));
        }
        // One line already: there is nothing left to do.
        d.hear(&with(&[("spk_0", 4_000, "lima mike november oscar")]));
        assert_eq!(stored(&d), APPLIED);
        assert_eq!(d.texts()[3], "Speaker 1: lima mike november oscar");
        // Somebody else speaks between them.
        d.hear(&with(&[
            ("spk_0", 4_000, "lima mike"),
            ("spk_1", 4_600, "so"),
            ("spk_0", 5_000, "november oscar"),
        ]));
        assert_eq!(stored(&d), waits(Reason::Speakers));
        d.hear(&with(&[
            ("spk_0", 4_000, "lima mike so then we"),
            ("spk_0", 5_500, "november oscar"),
        ]));
        assert_eq!(stored(&d), waits(Reason::Neighbours));
    });
}

#[test]
fn a_split_keeps_with_a_word_more_or_less() {
    let cases = [
        (
            "lima mike so november oscar",
            ["lima mike so", "november oscar"],
        ),
        ("lima november oscar", ["lima", "november oscar"]),
        ("lima mike oscar", ["lima mike", "oscar"]),
    ];
    for (said, lines) in cases {
        both(|mut d| {
            d.apply(d.split("november", None));
            d.hear(&with(&[("spk_0", 4_000, said)]));
            assert_eq!(stored(&d), APPLIED, "{said}");
            assert_eq!(d.texts()[3..5], lines.map(|l| format!("Speaker 1: {l}")));
            d.hear(&with(&[("spk_0", 4_000, "whatever else they said")]));
            assert_eq!(stored(&d), waits(Reason::Neighbours));
        });
    }
}
