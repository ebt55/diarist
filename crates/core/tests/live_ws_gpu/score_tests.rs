//! The scoring on transcripts a made-up engine returns: a healthy one, and
//! each failure the live test is there for.

use diarist_core::engine::{EngineEvent, EngineWord, ErrorCode, JobStats};
use diarist_core::types::JobId;

use crate::fixture::{Fixture, Phrase, Side, RATE};
use crate::score::*;

const SECONDS: usize = 40;

/// `text` said evenly from `t0` to `t1`.
fn phrase(side: Side, speaker: &str, t0: f64, t1: f64, text: &str) -> Phrase {
    let words = text.split(' ').count();
    let step = (t1 - t0) / words as f64;
    Phrase {
        side,
        speaker: speaker.into(),
        scored: true,
        t0,
        t1,
        text: text.into(),
        at: (0..words).map(|i| t0 + (i as f64 + 0.5) * step).collect(),
    }
}

/// Two people on System and one on Mic: apart, alone and at once.
pub fn small_fixture() -> Fixture {
    use Side::{Mic, System};
    let phrases = vec![
        phrase(
            System,
            "ann",
            1.0,
            6.0,
            "So the budget committee wants another quarterly report before summer",
        ),
        phrase(
            System,
            "bob",
            6.5,
            11.0,
            "And engineering needs twenty five percent more money for the prototype",
        ),
        phrase(
            System,
            "ann",
            20.0,
            25.0,
            "We should schedule the customer interviews with marketing this Thursday",
        ),
        phrase(
            System,
            "bob",
            33.0,
            39.2,
            "Then I will send everyone the revised agreement by email tomorrow",
        ),
        phrase(
            Mic,
            "me",
            9.0,
            13.0,
            "Note one. The copper lantern rested beside the marble garden.",
        ),
        phrase(
            Mic,
            "me",
            13.5,
            18.0,
            "Note two. The striped pyramid floated across the narrow chimney.",
        ),
        phrase(
            Mic,
            "me",
            27.0,
            31.0,
            "Note three. The rusty barrel wandered through the frozen tunnel.",
        ),
        phrase(
            Mic,
            "me",
            35.0,
            39.5,
            "Final note. The orange balloon drifted beyond the wooden cathedral.",
        ),
    ];
    let pcm = |side: Side| {
        let mut v = vec![0i16; SECONDS * RATE];
        for p in phrases.iter().filter(|p| p.side == side) {
            for (i, s) in v[(p.t0 * RATE as f64) as usize..(p.t1 * RATE as f64) as usize]
                .iter_mut()
                .enumerate()
            {
                *s = if i / 40 % 2 == 0 { 3_000 } else { -3_000 };
            }
        }
        v
    };
    let (system, mic) = (pcm(System), pcm(Mic));
    Fixture::new(SECONDS, phrases, system, mic)
}

fn utterance(utt: u32, words: Vec<EngineWord>) -> EngineEvent {
    EngineEvent::Utterance {
        job_id: JobId("t".into()),
        channel: Side::System.channel(),
        utt,
        rev: 0,
        words,
    }
}

fn word(text: &str, t0: f64, t1: f64, spk: Option<&str>) -> EngineWord {
    EngineWord {
        t0_us: (t0 * 1e6) as u64,
        t1_us: (t1 * 1e6) as u64,
        text: text.into(),
        conf: None,
        spk: spk.map(Into::into),
    }
}

fn finished() -> EngineEvent {
    EngineEvent::TextFinalUntil {
        job_id: JobId("t".into()),
        channel: Side::System.channel(),
        t_us: 0,
    }
}

/// An engine that hears `side` and shows each word `delay` after it was
/// said, in revisions of three more words, one utterance per phrase. `say`
/// changes or drops (`None`) a word by phrase and position.
fn hear(
    fx: &Fixture,
    side: Side,
    delay: f64,
    say: impl Fn(&Phrase, usize, &str) -> Option<String>,
) -> Heard {
    let mut events = Vec::new();
    for (utt, p) in fx.of(side).enumerate() {
        let spk = match p.speaker.as_str() {
            "ann" => Some("spk_0"),
            "bob" => Some("spk_1"),
            _ if side == Side::System => Some("spk_2"),
            _ => None,
        };
        let said: Vec<&str> = p.text.split(' ').collect();
        let step = (p.t1 - p.t0) / said.len() as f64;
        let words: Vec<EngineWord> = said
            .iter()
            .enumerate()
            .filter_map(|(i, w)| {
                let t0 = p.t0 + i as f64 * step;
                Some(word(&say(p, i, w)?, t0, t0 + step * 0.9, spk))
            })
            .collect();
        let Some(end) = words.last().map(|w| w.t1_us as f64 / 1e6 + delay) else {
            continue;
        };
        for n in 1..words.len() {
            let mut partial = words[..n].to_vec();
            partial.iter_mut().for_each(|w| w.spk = None);
            events.push((
                partial[n - 1].t1_us as f64 / 1e6 + delay,
                utterance(utt as u32, partial),
            ));
        }
        events.push((end, utterance(utt as u32, words)));
        events.push((end, finished()));
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let close_at = SECONDS as f64;
    events.push((close_at + delay + 0.1, done()));
    Heard {
        events,
        close_at,
        close: Some(Ok(0.1)),
        ..Heard::default()
    }
}

fn done() -> EngineEvent {
    EngineEvent::Done {
        job_id: JobId("t".into()),
        stats: JobStats::default(),
    }
}

fn all(_: &Phrase, _: usize, w: &str) -> Option<String> {
    Some(w.into())
}

/// What the check `name` measured.
#[track_caller]
fn value(r: &Report, name: &str) -> Option<f64> {
    let check = r.checks.iter().find(|c| c.name == name);
    check.unwrap_or_else(|| panic!("no check {name:?}")).value
}

/// The report fails, and one of the reasons says `why`.
#[track_caller]
fn fails(r: &Report, why: &str) {
    assert!(!r.pass);
    assert!(
        r.failures.iter().any(|f| f.contains(why)),
        "no failure says {why:?}: {:#?}",
        r.failures
    );
}

/// The only failure is the one that says `why`.
#[track_caller]
fn fails_only(r: &Report, why: &str) {
    fails(r, why);
    assert_eq!(r.failures.len(), 1, "{:#?}", r.failures);
}

#[test]
fn the_small_fixture_is_sound() {
    assert_eq!(small_fixture().problems(), Vec::<String>::new());
}

#[test]
fn a_healthy_run_passes_on_both_channels() {
    let fx = small_fixture();
    for side in Side::BOTH {
        let r = score(&fx, side, &hear(&fx, side, 0.6, all));
        assert_eq!(r.failures, Vec::<String>::new());
        assert_eq!(value(&r, "word recall"), Some(1.0));
        assert_eq!(value(&r, "last 4 words"), Some(4.0));
        assert_eq!(r.words, r.words_said);
        assert_eq!(value(&r, "first-word latency, median"), Some(0.6));
        let longest = value(&r, "seconds until a said word shows, longest");
        assert!((0.6..1.0).contains(&longest.unwrap()), "{longest:?}");
        let off = r.said_per_5s.iter().zip(&r.heard_per_5s);
        assert!(off.clone().all(|(a, b)| a.abs_diff(*b) <= 1), "{off:?}");
        assert_eq!(r.said_per_5s.iter().sum::<u32>() as usize, r.words_said);
        assert_eq!(value(&r, "words where nobody speaks"), Some(0.0));
        // Every value is there beside its limit, and the last phrase as heard.
        let text = r.to_string();
        for c in &r.checks {
            let shown = format!("{} {} ({})", c.name, c.value.unwrap(), c.limit);
            assert!(c.ok && text.contains(&shown), "{shown}");
        }
        assert!(text.contains("  last 3"), "{text}");
    }
    let r = score(&fx, Side::System, &hear(&fx, Side::System, 0.6, all));
    assert_eq!(value(&r, "words with their speaker's tag"), Some(1.0));
    assert_eq!(r.speakers["ann"], "spk_0");
    assert_eq!(r.speakers["bob"], "spk_1");
}

#[test]
fn ordinary_recognition_errors_pass() {
    let fx = small_fixture();
    // One word in nine wrong, one lost, numbers as digits.
    let r = score(
        &fx,
        Side::System,
        &hear(&fx, Side::System, 0.6, |p, i, w| match (p.t0 as u32, i) {
            (1, 3) => Some("comity".into()),
            (6, 3) => Some("25%".into()),
            (6, 4 | 5) => None,
            (20, 6) => None,
            _ => Some(w.to_uppercase()),
        }),
    );
    assert_eq!(r.failures, Vec::<String>::new());
    assert!(value(&r, "word recall") < Some(1.0));
}

#[test]
fn swapped_channels_fail_on_both() {
    let fx = small_fixture();
    for side in Side::BOTH {
        let r = score(&fx, side, &hear(&fx, side.other(), 0.6, all));
        fails(&r, "words of the other channel, where it says them");
        fails(&r, "best recall of the other channel's phrases 1,");
        fails(&r, "words where nobody speaks");
        fails(&r, "lowest phrase recall 0,");
        fails(&r, "phrases under 0.6 recall 4,");
        fails(&r, "last 4 words 0,");
        let elsewhere = value(&r, "words of the other channel, elsewhere");
        assert_eq!(elsewhere, Some(0.0));
    }
    let mic = score(&fx, Side::Mic, &hear(&fx, Side::System, 0.6, all));
    fails(&mic, "speaker tags on the microphone");
}

#[test]
fn an_empty_channel_fails_and_its_partner_does_not() {
    let fx = small_fixture();
    let r = score(
        &fx,
        Side::System,
        &hear(&fx, Side::System, 0.6, |_, _, _| None),
    );
    fails(&r, "no text at all");
    fails(
        &r,
        "lowest phrase recall 0, limit at least 0.3: 4 of 4 phrases without a word",
    );
    fails(&r, "first-word latency, median nothing to measure,");
    fails(&r, "seconds until a said word shows, median nothing to");
    fails(
        &r,
        "seconds of speech without a word 20.7, limit at most 12: 0.0 to 40.0 s",
    );
    // It did end cleanly, which is what makes the failure silent.
    assert_eq!(value(&r, "seconds to close"), Some(0.1));
    assert!(!r.failures.iter().any(|f| f == "no Done event"));
    assert!(score(&fx, Side::Mic, &hear(&fx, Side::Mic, 0.6, all)).pass);
}

/// Vulkan 0.2.0 with batching on (measured 24 Dec 2026): 5 of about 140
/// words, in 2 utterances, 0.3 s after they were said, and a normal `Done`.
#[test]
fn a_few_words_on_time_are_not_a_pass() {
    let fx = small_fixture();
    let r = score(
        &fx,
        Side::System,
        &hear(&fx, Side::System, 0.3, |p, i, w| {
            ((p.t0 == 1.0 && i < 3) || (p.t0 == 20.0 && i < 2)).then(|| w.into())
        }),
    );
    assert_eq!((r.words, r.utterances), (5, 2));
    assert_eq!(value(&r, "first-word latency, p90"), Some(0.3));
    fails(&r, "2 of 4 phrases without a word");
    fails(&r, "phrases under 0.6 recall 4, limit at most 1");
    fails(&r, "word recall 0.12, limit at least 0.85");
    fails(&r, "last 4 words 0,");
    assert_eq!(r.heard_per_5s, [3, 0, 0, 0, 2, 0, 0, 0]);
}

#[test]
fn a_channel_that_goes_quiet_midway_fails() {
    let fx = small_fixture();
    let r = score(
        &fx,
        Side::System,
        &hear(&fx, Side::System, 0.6, |p, _, w| {
            (p.t0 < 15.0).then(|| w.into())
        }),
    );
    fails(&r, "phrases under 0.6 recall 2, limit at most 1: of 4");
    fails(&r, "last 4 words 0,");
    let gap = value(&r, "seconds of speech without a word");
    assert_eq!(gap, Some(11.3));
}

#[test]
fn a_lost_ending_alone_fails() {
    let fx = small_fixture();
    // The last phrase keeps 7 to 9 of 10 words: enough for a phrase.
    for (kept, last) in [(7, 1), (8, 2), (9, 3)] {
        let r = score(
            &fx,
            Side::Mic,
            &hear(&fx, Side::Mic, 0.6, |p, i, w| {
                (p.t0 < 35.0 || i < kept).then(|| w.into())
            }),
        );
        fails_only(&r, &format!("last 4 words {last}, limit at least 4: said"));
    }
}

/// Enough of every phrase, but not of the channel.
#[test]
fn the_start_of_every_utterance_lost_fails() {
    let fx = small_fixture();
    let r = score(
        &fx,
        Side::Mic,
        &hear(&fx, Side::Mic, 0.6, |_, i, w| (i > 1).then(|| w.into())),
    );
    fails_only(&r, "word recall 0.8, limit at least 0.85");
}

/// The EN model gives half of one phrase in most healthy runs.
#[test]
fn one_half_heard_phrase_passes_but_not_two_and_not_a_lost_one() {
    let fx = small_fixture();
    let blur = |blurred: fn(&Phrase, usize) -> bool| {
        let heard = hear(&fx, Side::System, 0.6, |p, i, w| {
            Some(if blurred(p, i) { "blur" } else { w }.into())
        });
        score(&fx, Side::System, &heard)
    };
    let r = blur(|p, i| p.t0 == 1.0 && i % 2 == 1);
    assert_eq!(r.failures, Vec::<String>::new());
    assert_eq!((r.missed.len(), r.phrase_recall[0]), (1, 0.5));
    let r = blur(|p, i| (p.t0 == 1.0 || p.t0 == 20.0) && i % 2 == 1);
    fails(&r, "phrases under 0.6 recall 2, limit at most 1: of 4");
    let r = blur(|p, i| p.t0 == 1.0 && i > 1);
    fails(&r, "lowest phrase recall 0.2, limit at least 0.3");
}

/// The words of every revision, changed.
fn each_word(h: &mut Heard, mut change: impl FnMut(&mut EngineWord)) {
    for (_, e) in &mut h.events {
        if let EngineEvent::Utterance { words, .. } = e {
            words.iter_mut().for_each(&mut change);
        }
    }
}

#[test]
fn an_engine_that_finishes_nothing_until_stop_fails() {
    let fx = small_fixture();
    for side in Side::BOTH {
        // Text comes as ever, but in one utterance, final after the close.
        let mut h = hear(&fx, side, 0.6, all);
        let done = h.events.pop().unwrap();
        let (mut before, mut last) = (Vec::<EngineWord>::new(), Vec::new());
        h.events.retain_mut(|(_, e)| match e {
            EngineEvent::Utterance { utt, words, .. } => {
                *utt = 0;
                last = words.clone();
                *words = [&before[..], &last[..]].concat();
                true
            }
            _ => {
                before.append(&mut last);
                false
            }
        });
        h.events.push((done.0, finished()));
        h.events.push(done);
        let r = score(&fx, side, &h);
        fails_only(
            &r,
            "utterances per scored phrase 0.25, limit at least 0.5: 1 for 4",
        );
    }
}

#[test]
fn an_utterance_that_shows_one_word_until_its_final_fails() {
    let fx = small_fixture();
    let mut h = hear(&fx, Side::System, 0.6, all);
    // Only a final has speakers.
    h.events.retain(|(_, e)| {
        !matches!(e, EngineEvent::Utterance { words, .. }
            if words.len() > 1 && words[0].spk.is_none())
    });
    let r = score(&fx, Side::System, &h);
    fails(&r, "seconds until a said word shows, median");
    fails(&r, "seconds until a said word shows, longest");
    assert_eq!(r.failures.len(), 2, "{:#?}", r.failures);
}

/// A revision with enough words does not do for a word it does not have.
#[test]
fn a_word_first_shown_by_the_final_is_as_late_as_that() {
    let fx = small_fixture();
    let mut h = hear(&fx, Side::System, 0.6, all);
    each_word(&mut h, |w| {
        if w.spk.is_none() && w.text == "budget" {
            w.text = "gadget".into();
        }
    });
    let r = score(&fx, Side::System, &h);
    fails_only(
        &r,
        "seconds until a said word shows, longest 4.3, limit at most 3: budget at",
    );
}

#[test]
fn an_engine_with_wild_word_times_fails() {
    let fx = small_fixture();
    // Two words of each phrase 1.9 s late.
    let mut h = hear(&fx, Side::Mic, 0.6, all);
    for (_, e) in &mut h.events {
        if let EngineEvent::Utterance { words, .. } = e {
            for w in words.iter_mut().skip(3).take(2) {
                w.t0_us += 1_900_000;
                w.t1_us += 1_900_000;
            }
        }
    }
    let r = score(&fx, Side::Mic, &h);
    fails_only(
        &r,
        "words left out there, timed over 1.5 s off 8, limit at most 4: copper at",
    );
}

#[test]
fn more_words_than_were_said_fail() {
    let fx = small_fixture();
    let mut h = hear(&fx, Side::Mic, 0.6, all);
    h.events = h
        .events
        .into_iter()
        .flat_map(|(at, e)| match e {
            EngineEvent::Utterance { utt, words, .. } => {
                let copy = |n| (at, utterance(utt * 2 + n, words.clone()));
                vec![copy(0), copy(1)]
            }
            e => vec![(at, e)],
        })
        .collect();
    let r = score(&fx, Side::Mic, &h);
    fails_only(
        &r,
        "words heard per word said 2, limit at most 1.1: 80 words for 40",
    );

    let junk = hear(&fx, Side::Mic, 0.6, |_, i, w| {
        Some(if i % 4 == 0 {
            format!("{w} static")
        } else {
            w.into()
        })
    });
    let r = score(&fx, Side::Mic, &junk);
    fails_only(
        &r,
        "words heard per word said 1.3, limit at most 1.1: 52 words for 40",
    );
}

#[test]
fn words_stamped_late_do_not_hide_their_latency() {
    let fx = small_fixture();
    // 1.4 s late and stamped 0.8 s late: 0.6 s by the engine's own clock.
    let mut h = hear(&fx, Side::Mic, 1.4, all);
    each_word(&mut h, |w| {
        w.t0_us += 800_000;
        w.t1_us += 800_000;
    });
    let r = score(&fx, Side::Mic, &h);
    assert_eq!(value(&r, "first-word latency, median"), Some(0.6));
    fails_only(
        &r,
        "seconds until a said word shows, median 1.56, limit at most 1.35",
    );
}

/// System also says something no scored phrase covers.
fn with_unscored(t0: f64, t1: f64) -> Fixture {
    let mut fx = small_fixture();
    let text = "So that was about what we had last time around";
    let mut aside = phrase(Side::System, "dan", t0, t1, text);
    aside.scored = false;
    fx.phrases.insert(2, aside);
    fx
}

#[test]
fn a_hole_outside_the_scored_phrases_fails() {
    let fx = with_unscored(12.0, 18.0);
    let judge = |say: fn(&Phrase) -> bool| {
        let heard = hear(&fx, Side::System, 0.6, |p, _, w| say(p).then(|| w.into()));
        score(&fx, Side::System, &heard)
    };
    assert_eq!(judge(|_| true).failures, Vec::<String>::new());
    fails_only(
        &judge(|p| p.scored),
        "outside scored phrases 0, limit at least 0.5: 0 words for 10",
    );
}

#[test]
fn a_leaked_utterance_without_a_telling_word_fails() {
    let fx = with_unscored(14.0, 18.0);
    let mut h = hear(&fx, Side::Mic, 0.6, all);
    assert!(score(&fx, Side::Mic, &h).pass);
    let mut leak = hear(&fx, Side::System, 0.6, |p, _, w| {
        (!p.scored).then(|| w.into())
    });
    leak.events.pop();
    each_word(&mut leak, |w| w.spk = None);
    for (_, e) in &mut leak.events {
        if let EngineEvent::Utterance { utt, .. } = e {
            *utt += 50;
        }
    }
    h.events.extend(leak.events);
    h.events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let r = score(&fx, Side::Mic, &h);
    let telling = value(&r, "words of the other channel, where it says them");
    assert_eq!(telling, Some(0.0));
    fails(
        &r,
        "best recall of the other channel's phrases 1, limit under 0.6: \"So that was",
    );
}

#[test]
fn made_up_words_in_silence_fail() {
    let fx = small_fixture();
    let judge = |n: usize| {
        let mut h = hear(&fx, Side::Mic, 0.6, all);
        let you = |i: usize| word("you", 21.0 + i as f64, 21.2 + i as f64, None);
        let at = h.events.iter().position(|(at, _)| *at > 25.0).unwrap();
        h.events
            .insert(at, (25.0, utterance(90, (0..n).map(you).collect())));
        h.events.insert(at + 1, (25.0, finished()));
        // Shown as they were said.
        h.events.insert(at, (21.8, utterance(90, vec![you(0)])));
        score(&fx, Side::Mic, &h)
    };
    assert_eq!(judge(2).failures, Vec::<String>::new());
    fails_only(
        &judge(3),
        "words where nobody speaks 3, limit at most 2: you at 21.1 s",
    );
}

#[test]
fn late_text_fails_on_latency() {
    let fx = small_fixture();
    let r = score(&fx, Side::Mic, &hear(&fx, Side::Mic, 1.3, all));
    fails(&r, "first-word latency, median 1.3, limit at most 1");
    fails(&r, "seconds until a said word shows, median 1.4");
    let r = score(&fx, Side::Mic, &hear(&fx, Side::Mic, 6.0, all));
    fails(&r, "first-word latency, p90 6, limit at most 1.5");
    fails(&r, "seconds until a said word shows, longest 6.1");
}

#[test]
fn one_word_of_the_other_channel_counts_where_it_is_said() {
    let fx = small_fixture();
    // "lantern" is said on Mic at 10 s.
    let leak = |at: f64| {
        hear(&fx, Side::System, 0.6, move |p, i, w| {
            Some(if p.t0 == at && i == 9 { "lantern" } else { w }.into())
        })
    };
    let r = score(&fx, Side::System, &leak(6.5));
    fails_only(
        &r,
        "words of the other channel, where it says them 1, limit at most 0: lantern at",
    );
    // Elsewhere one is a recognition error: reported, not failed. Two in
    // a minute are not.
    let r = score(&fx, Side::System, &leak(20.0));
    assert!(r.pass, "{:?}", r.failures);
    let elsewhere = value(&r, "words of the other channel, elsewhere");
    assert_eq!(elsewhere, Some(1.0));
    let two = hear(&fx, Side::System, 0.6, |p, i, w| match (p.t0 as u32, i) {
        (20, 9) => Some("lantern".into()),
        (33, 3) => Some("pyramid".into()),
        _ => Some(w.into()),
    });
    let r = score(&fx, Side::System, &two);
    fails_only(
        &r,
        "words of the other channel, elsewhere 2, limit at most 1: lantern at",
    );
}

#[test]
fn foreign_text_that_is_taken_back_still_counts() {
    let fx = small_fixture();
    let mut h = hear(&fx, Side::System, 0.6, all);
    let i = h.events.iter().position(|(at, _)| *at > 14.0).unwrap();
    h.events.insert(
        i,
        (14.0, utterance(90, vec![word("pyramid", 14.0, 14.4, None)])),
    );
    h.events.insert(i + 1, (14.5, utterance(90, vec![])));
    h.events.insert(i + 2, (14.5, finished()));
    let r = score(&fx, Side::System, &h);
    fails_only(&r, "pyramid at 14.2 s");
    assert_eq!((r.utterances, r.withdrawn), (4, 1));
}

#[test]
fn speaker_tags_must_tell_the_speakers_apart() {
    let fx = small_fixture();
    let tagged = |tag: fn(&str) -> Option<&'static str>| {
        let mut h = hear(&fx, Side::System, 0.6, all);
        each_word(&mut h, |w| {
            w.spk = w.spk.as_deref().and_then(tag).map(Into::into);
        });
        score(&fx, Side::System, &h)
    };
    // Other names are fine: the labels go by first appearance.
    assert!(tagged(|s| Some(if s == "spk_0" { "spk_3" } else { "spk_7" })).pass);
    fails(
        &tagged(|_| Some("spk_0")),
        "speakers without a tag of their own 1, limit at most 0: [\"ann\"]",
    );
    fails(&tagged(|_| None), "words with their speaker's tag 0, limit");
}

/// The speaker of one short phrase has few words: the share does not show it.
#[test]
fn a_speaker_merged_into_another_fails() {
    let mut fx = small_fixture();
    let text = "Does anyone here have other questions";
    let short = phrase(Side::System, "cleo", 27.0, 30.0, text);
    fx.phrases.insert(3, short);
    let mut h = hear(&fx, Side::System, 0.6, all);
    let r = score(&fx, Side::System, &h);
    assert_eq!(r.failures, Vec::<String>::new());
    assert_eq!(r.speakers["cleo"], "spk_2");
    each_word(&mut h, |w| {
        if w.spk.as_deref() == Some("spk_2") {
            w.spk = Some("spk_0".into());
        }
    });
    let r = score(&fx, Side::System, &h);
    fails_only(
        &r,
        "speakers without a tag of their own 1, limit at most 0: [\"cleo\"]",
    );
}

#[test]
fn the_session_must_end_well() {
    let fx = small_fixture();
    let healthy = || hear(&fx, Side::Mic, 0.6, all);
    let judge = |h: Heard| score(&fx, Side::Mic, &h);

    let mut h = healthy();
    h.events.pop();
    fails_only(&judge(h), "no Done event");

    // The adapter reports Done even when it gave up waiting at 10 s.
    let mut h = healthy();
    h.close = Some(Ok(10.1));
    fails_only(&judge(h), "seconds to close 10.1, limit at most 5");

    let mut h = healthy();
    h.close = Some(Err("no answer in 30s".into()));
    fails_only(&judge(h), "closing failed");

    // Before it was told to.
    let mut h = healthy();
    h.close_at = 41.0;
    fails_only(&judge(h), "the session ended by itself at 40.7 s");

    let mut h = healthy();
    h.push_lag = 1.4;
    fails_only(
        &judge(h),
        "seconds a frame was accepted late 1.4, limit at most 1",
    );

    // The last final never came: its words are only a partial's.
    let mut h = healthy();
    let last = h
        .events
        .iter()
        .rposition(|(_, e)| matches!(e, EngineEvent::TextFinalUntil { .. }));
    h.events.remove(last.unwrap());
    fails_only(&judge(h), "1 utterance(s) with text never got a final");

    let mut h = healthy();
    h.events.retain(|(at, _)| *at < 20.0);
    h.events.push((
        20.0,
        EngineEvent::Error {
            job_id: JobId("t".into()),
            code: ErrorCode::Crash,
            message: "websocket: reset".into(),
        },
    ));
    h.push_error = Some((20.1, "live session connection closed".into()));
    let r = judge(h);
    fails(&r, "error at 20.0 s (Crash)");
    fails(&r, "the audio at 20.1 s was not accepted");
    // What came before is still reported.
    assert_eq!(r.phrase_recall, [1.0, 1.0, 0.0, 0.0]);

    let r = judge(Heard {
        open_error: Some("refused".into()),
        ..Heard::default()
    });
    fails(&r, "the session did not open");
    fails(&r, "no text at all");
}

#[test]
fn words_are_compared_as_spoken() {
    let t = |s: &str| tokens(s).join(" ");
    assert_eq!(t("Um, it's a KICK-OFF, uh..."), "its a kick off");
    assert_eq!(
        t("25% of 1,250"),
        "twenty five percent of one two hundred fifty"
    );
    assert_eq!(
        t("142 0 90 3000"),
        "one hundred forty two zero ninety three thousand"
    );
    assert_eq!(t("the T_V_ sets"), "the tv sets");
}

#[test]
fn distinctive_words_cannot_be_misheard_ones() {
    let mut fx = small_fixture();
    fx.phrases[0].text = "The copperplate budget twenty lamp tern".into();
    let mic = distinctive(&fx, Side::Mic);
    // "copper" starts a System word; numbers, short and common words never
    // count.
    for w in ["copper", "note", "three", "through"] {
        assert!(!mic.contains(w), "{w}");
    }
    assert!(mic.contains("lantern") && mic.contains("pyramid"));
    fx.phrases[0].text = "The lanterns".into();
    assert!(!distinctive(&fx, Side::Mic).contains("lantern"));
}

#[test]
fn an_unsound_fixture_is_refused() {
    let says = |change: fn(&mut Vec<Phrase>, &mut Vec<i16>, &mut Vec<i16>), why: &str| {
        let fx = small_fixture();
        let (mut p, mut s, mut m) = (
            fx.phrases.clone(),
            fx.pcm(Side::System).to_vec(),
            fx.pcm(Side::Mic).to_vec(),
        );
        change(&mut p, &mut s, &mut m);
        let found = Fixture::new(SECONDS, p, s, m).problems();
        assert!(found.iter().any(|f| f.contains(why)), "{why}: {found:?}");
    };
    says(|_, s, _| s[20 * RATE] = i16::MIN, "system.wav clips");
    says(|p, _, _| p[0].at[0] = 0.0, "has word times");
    says(|p, _, _| p[0].at.truncate(9), "has word times");
    says(|_, s, _| s.truncate(39 * RATE), "system.wav is 39.00 s");
    says(|_, _, m| m[9 * RATE..13 * RATE].fill(0), "is at -100 dBFS");
    says(
        |p, _, _| p.retain(|p| p.t1 != 39.5),
        "mic: no scored phrase ends in the last 1.5 s",
    );
    says(|p, _, _| p[5].text = p[4].text.clone(), "is said twice");
    says(
        |p, _, _| p.iter_mut().for_each(|p| p.speaker = "x".into()),
        "one speaker",
    );
    says(
        |p, _, _| {
            let mic = p[6].text.clone();
            p.iter_mut()
                .for_each(|q| q.text = format!("{mic} {:.0}", q.t0));
        },
        "have a word the other channel cannot be mistaken for",
    );
    says(|p, _, _| p.swap(0, 1), "overlap or are out of order");
    // System sound under all of Mic's speech, and the reverse of an overlap.
    says(
        |_, s, _| s.iter_mut().filter(|v| **v == 0).for_each(|v| *v = 1),
        "system: silent through 0.0 s",
    );
    says(
        |p, _, _| p.retain(|p| p.side == Side::System || !(8.0..34.0).contains(&p.t0)),
        "mic: 1 scored phrases, under 3",
    );
}
