//! What one live session made of its channel of the [`Fixture`]: pure
//! functions over the events and their arrival times, so every failure they
//! are there for is a unit test without a GPU ([`super::score_tests`]).
//!
//! Everything is judged against what was *said*, not against what arrived:
//! an engine that drops 95 percent of the speech shows the rest on time.

use std::collections::{BTreeMap, BTreeSet};

use diarist_core::engine::{EngineEvent, EngineWord};
use serde::Serialize;

use crate::fixture::{Fixture, Phrase, Side};

// ---- the limits ---------------------------------------------------------------------
//
// Each beside the values it sits between:
//
// - live: the worst of the seven healthy 60 s runs of 24 Dec 2026, both
//   channels (Nemotron EN and 3.5, on CUDA and on Vulkan with batching off or
//   one session);
// - files: the worst of four file runs of the same AMI speech, their words
//   played through the scoring 0.5 to 0.6 s after they were said, in the 60 s
//   and the 30-minute fixture;
// - broken, after the semicolon: the best of the engines the limit is there
//   for: the two live runs with batching on Vulkan, and the file runs made to
//   fail in that way.
//
// They were chosen on these same runs, and nothing live has heard the
// 30-minute fixture yet. A healthy run outside a limit says the limit is
// wrong; the report prints every value for that. Where a comment names no
// healthy value, none has been measured.

/// Of a channel's scored phrases, the least recognised one's share of words,
/// in order and in place. Live 0.5, files 0.8; a lost phrase gets up to 0.25
/// from its neighbours' words.
const PHRASE_FLOOR: Limit = Limit::AtLeast(0.3);
/// Phrases under this may be [`short_phrases`] at most.
const PHRASE_RECALL: f64 = 0.6;
/// One in twenty, at least one and at most four. Live 1 of 7, files 0; a
/// channel that stops half way loses half.
fn short_phrases(phrases: usize) -> Limit {
    Limit::AtMost((phrases / 20).clamp(1, 4) as f64)
}
/// The same share over all scored words of the channel. Live 0.92, files
/// 0.94; 0.80 to 0.83 when the first or the last two words of every utterance
/// are lost.
const CHANNEL_RECALL: Limit = Limit::AtLeast(0.85);
/// Of the last four words said. Live 4 on both channels, with both models on
/// Vulkan and CUDA; 2 when the last two are lost.
const LAST_WORDS: Limit = Limit::AtLeast(4.0);
/// Words heard for each one said. Live 1.0; 1.9 when utterances are doubled,
/// 1.4 and more with junk words.
const WORDS_ADDED: Limit = Limit::AtMost(1.1);
/// Words heard that belong to no scored phrase, for each one said outside
/// them (System only): what the recall does not see lost. Live 0.96, files 0.77; up to 0.13 when they are all
/// lost.
const UNSCORED_WORDS: Limit = Limit::AtLeast(0.5);
/// Seconds of speech, scored or not, between two words of the final text.
/// Live 2.0, files 6.7 (the EN model drops 6 s of one passage every time);
/// 12.9 to 17.9 with batching on Vulkan, and 6.8 on one Mic channel, whose
/// recall fails.
const LONGEST_GAP: Limit = Limit::AtMost(12.0);
/// Utterances for each scored phrase. Live 1.4, files 1.1; 0.14 when nothing
/// is final until Stop.
const UTTERANCES: Limit = Limit::AtLeast(0.5);
/// First-word latency of an utterance, seconds from the end of the word by the
/// engine's word times: the owner's criteria (docs/plans/16 section 5). Live
/// 0.57 and 0.66; 1.3 when the text comes 0.8 s late.
const LATENCY_MEDIAN: Limit = Limit::AtMost(1.0);
const LATENCY_P90: Limit = Limit::AtMost(1.5);
/// Seconds from the middle of a recognised word, as said, until a revision
/// first shows it. The fixture's clock alone: no word time of the engine can
/// hide a delay, nor can a revision with as many words but not this one. The
/// longest is the rest of the utterance when that shows only with its final.
/// The median runs 0.1 to 0.33 above the first-word one (files replayed 0.5 s
/// late: 0.6 to 0.83), so what just meets [`LATENCY_MEDIAN`] meets this too;
/// 1.4 to 1.63 when text and word times both come 0.8 s late.
const SHOWN_MEDIAN: Limit = Limit::AtMost(1.35);
const SHOWN_LONGEST: Limit = Limit::AtMost(3.0);
/// Left out there: a word the engine times further than this from where it was
/// said, seconds, which is probably the same word said elsewhere. Those may
/// be one in ten, or an engine with wild times would escape.
const STRAY: f64 = 1.5;
fn strays(recognised: usize) -> Limit {
    Limit::AtMost((recognised / 10) as f64)
}
/// Words heard where nobody on this channel speaks: one in 300 said, or 2.
/// Live and files 0.
fn words_in_silence(said: usize) -> Limit {
    Limit::AtMost((said / 300).max(2) as f64)
}
/// Share of the words of any phrase of 5 words or more on the other channel
/// that is heard on this one. Files 0.2; 1 when an utterance leaks. Leaks of
/// under 5 words can stay unnoticed.
const OTHER_PHRASE: Limit = Limit::Under(0.6);
/// Distinctive words of the other channel heard where it says them, and
/// elsewhere, where a rare one is a recognition error. Live and files 0.
const FOREIGN_THERE: Limit = Limit::AtMost(0.0);
fn foreign_elsewhere(said: usize) -> Limit {
    Limit::AtMost((said / 200).max(1) as f64)
}
/// Share of the recognised words carrying their speaker's tag. Live and
/// files 1.0; 0.92 when the speaker of one short phrase has another's tag,
/// which only [`UNTAGGED`] sees, 0.54 to 0.59 when the main one has.
const SPEAKER_SHARE: Limit = Limit::AtLeast(0.85);
/// Speakers with a scored phrase and no tag of their own.
const UNTAGGED: Limit = Limit::AtMost(0.0);
/// Seconds `close` takes. Live 0.28. At 10 the adapter stops waiting for the
/// server's `committed` and reports `Done` all the same, so a slow close is
/// the only sign that the last words were never finalised.
const CLOSE: Limit = Limit::AtMost(5.0);
/// Seconds the latest frame was accepted after it was due. Live 0.01. Later
/// means the server stopped reading (or the PC stalled), and no latency of
/// the run can be trusted.
const PUSH_LAG: Limit = Limit::AtMost(1.0);

#[derive(Debug, Clone, Copy)]
enum Limit {
    AtLeast(f64),
    AtMost(f64),
    Under(f64),
}

impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Limit::AtLeast(x) => write!(f, "at least {x}"),
            Limit::AtMost(x) => write!(f, "at most {x}"),
            Limit::Under(x) => write!(f, "under {x}"),
        }
    }
}

/// A measured value beside its limit.
#[derive(Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    /// `None`: there was nothing to measure, which is a failure.
    pub value: Option<f64>,
    pub limit: String,
    pub ok: bool,
}

/// The checks of a session and what failed, in words.
#[derive(Default)]
struct Checks {
    all: Vec<Check>,
    failures: Vec<String>,
    raw: Vec<String>,
}

impl Checks {
    fn fail(&mut self, why: impl Into<String>) {
        self.failures.push(why.into());
    }

    /// A failure with what the server or the system said about it.
    fn fail_raw(&mut self, why: impl Into<String>, raw: &str) {
        let why = why.into();
        self.raw.push(format!("{why}: {raw}"));
        self.fail(why);
    }

    /// Holds `value` against `limit`; `detail` explains a failure.
    fn limit(
        &mut self,
        name: &'static str,
        value: impl Into<Option<f64>>,
        limit: Limit,
        detail: impl FnOnce() -> String,
    ) {
        let value = value.into().map(r2);
        let ok = value.is_some_and(|v| match limit {
            Limit::AtLeast(x) => v >= x,
            Limit::AtMost(x) => v <= x,
            Limit::Under(x) => v < x,
        });
        if !ok {
            let value = value.map_or("nothing to measure".into(), |v| v.to_string());
            let detail = detail();
            let colon = if detail.is_empty() { "" } else { ": " };
            self.fail(format!("{name} {value}, limit {limit}{colon}{detail}"));
        }
        self.all.push(Check {
            name,
            value,
            limit: limit.to_string(),
            ok,
        });
    }
}

/// What a session did, as seen from outside. Times are seconds since its
/// audio started.
#[derive(Debug, Default)]
pub struct Heard {
    /// Every event with its arrival time.
    pub events: Vec<(f64, EngineEvent)>,
    pub open_error: Option<String>,
    /// When a `push` failed, and why; nothing was sent after it.
    pub push_error: Option<(f64, String)>,
    /// The latest a frame was accepted after it was due.
    pub push_lag: f64,
    /// When the session was told to close.
    pub close_at: f64,
    /// How long `close` took, or why it failed.
    pub close: Option<Result<f64, String>>,
}

/// A phrase and the words heard around it.
#[derive(Debug, Serialize)]
pub struct Read {
    pub t0: f64,
    pub t1: f64,
    pub recall: f64,
    pub said: String,
    pub heard: String,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub channel: Side,
    pub pass: bool,
    pub failures: Vec<String>,
    /// What the server or the system said about them. Printed, but not in the
    /// JSON line, which others read: it can name folders of this PC.
    #[serde(skip)]
    pub raw: Vec<String>,
    /// Every measured value beside its limit.
    pub checks: Vec<Check>,
    /// Words of the final text, and words said (scored or not).
    pub words: usize,
    pub words_said: usize,
    /// Utterances with text, and those whose text was taken back.
    pub utterances: usize,
    pub withdrawn: usize,
    /// Per scored phrase, in order.
    pub phrase_recall: Vec<f64>,
    /// The phrases under [`PHRASE_RECALL`].
    pub missed: Vec<Read>,
    /// The last phrase, as heard whether or not it passes.
    pub last_phrase: Option<Read>,
    /// Fixture speaker to tag.
    pub speakers: BTreeMap<String, String>,
    /// Words said (scored or not) and heard, per 5 s.
    pub said_per_5s: Vec<u32>,
    pub heard_per_5s: Vec<u32>,
}

/// Per utterance, in order: when its first revision carrying a word
/// arrived, minus the end of the first word of its last revision (the
/// final, with the runtime's word times). The audio is streamed in real time
/// from 0, so stream time and wall time agree.
pub fn first_word_latencies(events: &[(f64, EngineEvent)]) -> Vec<f64> {
    let mut first: BTreeMap<u32, f64> = BTreeMap::new();
    let mut last: BTreeMap<u32, Option<f64>> = BTreeMap::new();
    for (at, e) in events {
        if let EngineEvent::Utterance { utt, words, .. } = e {
            if !words.is_empty() {
                first.entry(*utt).or_insert(*at);
            }
            last.insert(*utt, words.first().map(|w| w.t1_us as f64 / 1e6));
        }
    }
    first
        .iter()
        .filter_map(|(u, at)| last.get(u).copied().flatten().map(|t1| at - t1))
        .collect()
}

/// Nearest-rank percentile `p` (0 to 1) of `v`.
pub fn percentile(v: &[f64], p: f64) -> Option<f64> {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    (n > 0).then(|| v[((p * n as f64).ceil() as usize).clamp(1, n) - 1])
}

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

// ---- words --------------------------------------------------------------------------

const ONES: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

fn number(n: usize, out: &mut Vec<String>) {
    match n {
        0..20 => out.push(ONES[n].into()),
        20..100 => {
            out.push(TENS[n / 10].into());
            if !n.is_multiple_of(10) {
                out.push(ONES[n % 10].into());
            }
        }
        _ => {
            let (unit, name) = if n < 1_000 {
                (100, "hundred")
            } else {
                (1_000, "thousand")
            };
            number(n / unit, out);
            out.push(name.into());
            if !n.is_multiple_of(unit) {
                number(n % unit, out);
            }
        }
    }
}

/// The words of `text` as they are compared: lower case, no punctuation,
/// "kick-off" as two, "25%" as "twenty five percent", no fillers (engines
/// may drop them).
pub fn tokens(text: &str) -> Vec<String> {
    let text = text
        .to_lowercase()
        .replace(['\'', '\u{2019}', '_'], "")
        .replace('%', " percent ");
    let mut out = Vec::new();
    for w in text.split(|c: char| !c.is_alphanumeric()) {
        match w.parse::<usize>() {
            Ok(n) if n < 1_000_000 => number(n, &mut out),
            _ if [
                "", "um", "uh", "mm", "hmm", "mhm", "huh", "ah", "er", "erm", "oh",
            ]
            .contains(&w) => {}
            _ => out.push(w.to_owned()),
        }
    }
    out
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let cost = diagonal + usize::from(x != *y);
            diagonal = row[j + 1];
            row[j + 1] = cost.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// Words of 6 letters or more anybody says, and any engine mishears into.
const COMMON: &str = "actually almost already always another anything around because become \
before better couldnt doesnt everybody everyone everything having hundred inside looking making nothing \
people please pretty probably rather really should somebody someone something sometimes talking \
things thinking though thought through together whatever whether within without working wouldnt \
youll youre yourself";

/// The words said on `side` (6 letters or more, none common, no numbers)
/// that the other channel's speech cannot be mistaken for: no word there
/// starts one, is started by one, or is within two letters of one.
pub fn distinctive(fx: &Fixture, side: Side) -> BTreeSet<String> {
    let vocabulary = |s| -> BTreeSet<String> { fx.of(s).flat_map(|p| tokens(&p.text)).collect() };
    let other = vocabulary(side.other());
    vocabulary(side)
        .into_iter()
        .filter(|w| w.len() >= 6 && !ONES.contains(&&**w) && !TENS.contains(&&**w))
        .filter(|w| !COMMON.split(' ').any(|c| c == w))
        .filter(|w| {
            !other.iter().any(|o| {
                o.starts_with(&**w)
                    || (o.len() >= 4 && w.starts_with(&**o))
                    || edit_distance(w, o) <= 2
            })
        })
        .collect()
}

/// A recognised word.
#[derive(Debug, Clone)]
struct Token {
    text: String,
    utt: u32,
    /// 1 for the first of this text in its utterance, 2 for the second.
    nth: usize,
    t0: f64,
    t1: f64,
    spk: Option<String>,
}

impl Token {
    fn mid(&self) -> f64 {
        (self.t0 + self.t1) / 2.0
    }

    /// The same word in every revision of the utterance.
    fn key(&self) -> (u32, String, usize) {
        (self.utt, self.text.clone(), self.nth)
    }
}

fn token_list(utt: u32, words: &[EngineWord]) -> Vec<Token> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::new();
    for w in words {
        for text in tokens(&w.text) {
            let nth = seen.entry(text.clone()).or_default();
            *nth += 1;
            out.push(Token {
                nth: *nth,
                text,
                utt,
                t0: w.t0_us as f64 / 1e6,
                t1: w.t1_us as f64 / 1e6,
                spk: w.spk.clone(),
            });
        }
    }
    out
}

/// A word of a phrase and when it is said.
struct Said {
    text: String,
    /// Index of its phrase among those asked for.
    phrase: usize,
    at: f64,
}

/// `p` covers time `t`, give or take: the runtime stamps words up to 0.3 s
/// late at the mean, and spreads a partial's words evenly.
fn covers(p: &Phrase, t: f64) -> bool {
    p.t0 - 0.7 <= t && t <= p.t1 + 1.2
}

/// The words of `said` that were heard, in order and within their phrase:
/// `(index in said, index in heard)`. As many as possible, and of equal
/// choices the ones closest in time, so a phrase that was lost is not
/// credited with its neighbour's "the". Each heard word counts once.
fn align(phrases: &[&Phrase], said: &[Said], heard: &[Token]) -> Vec<(usize, usize)> {
    let width = heard.len() + 1;
    let matched = |i: usize, j: usize| -> Option<f32> {
        let (s, h) = (&said[i], &heard[j]);
        (s.text == h.text && covers(phrases[s.phrase], h.mid()))
            .then(|| 1.0 - 0.01 * (s.at - h.mid()).abs().min(10.0) as f32)
    };
    let mut best = vec![0f32; (said.len() + 1) * width];
    for i in (0..said.len()).rev() {
        for j in (0..heard.len()).rev() {
            let skip = best[(i + 1) * width + j].max(best[i * width + j + 1]);
            best[i * width + j] = match matched(i, j) {
                Some(w) => skip.max(best[(i + 1) * width + j + 1] + w),
                None => skip,
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < said.len() && j < heard.len() {
        let here = best[i * width + j];
        if here == best[(i + 1) * width + j] {
            i += 1;
        } else if here == best[i * width + j + 1] {
            j += 1;
        } else {
            out.push((i, j));
            (i, j) = (i + 1, j + 1);
        }
    }
    out
}

// ---- the report ---------------------------------------------------------------------

/// The words of `phrases` as they are compared, each with its time.
fn said_words(phrases: &[&Phrase]) -> Vec<Said> {
    let words = |(phrase, p): (usize, &&Phrase)| {
        let timed = p.text.split_whitespace().zip(p.at.clone());
        let words = timed.flat_map(move |(w, at)| {
            let said = move |text| Said { text, phrase, at };
            tokens(w).into_iter().map(said)
        });
        words.collect::<Vec<_>>()
    };
    phrases.iter().enumerate().flat_map(words).collect()
}

/// `p` beside what was heard around it.
fn read(p: &Phrase, recall: f64, text: &[Token]) -> Read {
    let near = text.iter().filter(|t| covers(p, t.mid()));
    Read {
        t0: p.t0,
        t1: p.t1,
        recall: r2(recall),
        said: p.text.clone(),
        heard: near.map(|t| &*t.text).collect::<Vec<_>>().join(" "),
    }
}

/// Words and where they are, for a failure to name: the first 8.
fn places<'a>(words: impl Iterator<Item = (&'a str, f64)>) -> String {
    let words = words.take(8).map(|(w, at)| format!("{w} at {at:.1} s"));
    words.collect::<Vec<_>>().join(", ")
}

/// Judges what `side`'s session made of its channel. Every check runs
/// whatever the others say; the failures come back together.
pub fn score(fx: &Fixture, side: Side, heard: &Heard) -> Report {
    let mut checks = Checks::default();
    session_checks(heard, &mut checks);

    // The last revision of each utterance, and every word any revision
    // showed: when first, and when the latest one says it was said.
    let mut finals: BTreeMap<u32, Vec<Token>> = BTreeMap::new();
    let mut shown: BTreeMap<(u32, String, usize), (f64, f64)> = BTreeMap::new();
    let mut open = BTreeSet::new();
    for (at, e) in &heard.events {
        match e {
            EngineEvent::Utterance { utt, words, .. } => {
                if !words.is_empty() {
                    open.insert(*utt);
                }
                let words = token_list(*utt, words);
                for w in &words {
                    shown.entry(w.key()).or_insert((*at, 0.0)).1 = w.mid();
                }
                finals.insert(*utt, words);
            }
            EngineEvent::TextFinalUntil { .. } => open.clear(),
            _ => {}
        }
    }
    let text: Vec<Token> = finals.values().flatten().cloned().collect();
    if text.is_empty() {
        checks.fail("no text at all");
    }
    if !open.is_empty() {
        let n = open.len();
        checks.fail(format!("{n} utterance(s) with text never got a final"));
    }

    // The scored phrases.
    let phrases: Vec<&Phrase> = fx.scored(side).collect();
    let said = said_words(&phrases);
    let pairs = align(&phrases, &said, &text);
    let (mut phrase_recall, mut missed, mut last_phrase) = (Vec::new(), Vec::new(), None);
    let mut tagged: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (k, p) in phrases.iter().enumerate() {
        let own = said.iter().filter(|s| s.phrase == k).count();
        let mut found = 0;
        for &(_, j) in pairs.iter().filter(|(i, _)| said[*i].phrase == k) {
            found += 1;
            let tag = text[j].spk.clone().unwrap_or_else(|| "none".into());
            *tagged.entry((p.speaker.clone(), tag)).or_default() += 1;
        }
        let recall = found as f64 / own.max(1) as f64;
        phrase_recall.push(r2(recall));
        if recall < PHRASE_RECALL {
            missed.push(read(p, recall, &text));
        }
        last_phrase = Some(read(p, recall, &text));
    }
    let n = phrases.len();
    let lowest = phrase_recall.iter().copied().reduce(f64::min);
    let zero = phrase_recall.iter().filter(|r| **r == 0.0).count();
    checks.limit("lowest phrase recall", lowest, PHRASE_FLOOR, || {
        format!("{zero} of {n} phrases without a word")
    });
    checks.limit(
        "phrases under 0.6 recall",
        missed.len() as f64,
        short_phrases(n),
        || format!("of {n}"),
    );
    let recall = pairs.len() as f64 / said.len().max(1) as f64;
    checks.limit("word recall", recall, CHANNEL_RECALL, String::new);
    let tail = said.len().saturating_sub(4);
    let last = pairs.iter().filter(|(i, _)| *i >= tail).count();
    checks.limit("last 4 words", last as f64, LAST_WORDS, || {
        last_phrase.as_ref().map_or(String::new(), |p| {
            format!("said {:?}, heard {:?}", p.said, p.heard)
        })
    });

    // All words, and speech without any.
    let everything = said_words(&fx.of(side).collect::<Vec<_>>());
    let words_said = everything.len();
    checks.limit(
        "words heard per word said",
        text.len() as f64 / words_said.max(1) as f64,
        WORDS_ADDED,
        || format!("{} words for {words_said}", text.len()),
    );
    let unscored = words_said - said.len();
    if unscored >= 10 {
        let heard = text.len() - pairs.len();
        checks.limit(
            "words heard per word said, outside scored phrases",
            heard as f64 / unscored as f64,
            UNSCORED_WORDS,
            || format!("{heard} words for {unscored}"),
        );
    }
    let voiced = fx.voiced(side, fx.of(side));
    let frame = |t: f64| ((t.max(0.0) * 10.0) as usize).min(voiced.len());
    let (mut gap, mut until) = ((0, 0.0, 0.0), 0.0f64);
    let end = fx.seconds as f64;
    for (t0, t1) in text.iter().map(|t| (t.t0, t.t1)).chain([(end, end)]) {
        let between = &voiced[frame(until).min(frame(t0))..frame(t0)];
        let speech = between.iter().filter(|v| **v).count();
        if speech > gap.0 {
            gap = (speech, until, t0);
        }
        until = until.max(t1);
    }
    checks.limit(
        "seconds of speech without a word",
        gap.0 as f64 / 10.0,
        LONGEST_GAP,
        || format!("{:.1} to {:.1} s", gap.1, gap.2),
    );

    // When it came.
    let utterances = finals.values().filter(|w| !w.is_empty()).count();
    checks.limit(
        "utterances per scored phrase",
        utterances as f64 / n.max(1) as f64,
        UTTERANCES,
        || format!("{utterances} for {n}"),
    );
    let first_words = first_word_latencies(&heard.events);
    for (name, p, limit) in [
        ("first-word latency, median", 0.5, LATENCY_MEDIAN),
        ("first-word latency, p90", 0.9, LATENCY_P90),
    ] {
        checks.limit(name, percentile(&first_words, p), limit, String::new);
    }
    let (near, far): (Vec<_>, Vec<_>) = pairs
        .iter()
        .map(|&(i, j)| (&said[i], &text[j]))
        .partition(|(s, t)| (t.mid() - s.at).abs() <= STRAY);
    let mut delays: Vec<(f64, &Said)> = near
        .into_iter()
        .map(|(s, t)| (shown[&t.key()].0 - s.at, s))
        .collect();
    delays.sort_by(|a, b| a.0.total_cmp(&b.0));
    let seconds: Vec<f64> = delays.iter().map(|d| d.0).collect();
    checks.limit(
        "seconds until a said word shows, median",
        percentile(&seconds, 0.5),
        SHOWN_MEDIAN,
        String::new,
    );
    checks.limit(
        "seconds until a said word shows, longest",
        seconds.last().copied(),
        SHOWN_LONGEST,
        || places(delays.iter().rev().map(|(_, s)| (&*s.text, s.at))),
    );
    checks.limit(
        "words left out there, timed over 1.5 s off",
        far.len() as f64,
        strays(pairs.len()),
        || places(far.iter().map(|(s, _)| (&*s.text, s.at))),
    );

    // The other channel's speech. Its distinctive words count in any
    // revision, also when they are taken back.
    let theirs = distinctive(fx, side.other());
    let there = |word: &str, at: f64| {
        let mut phrases = fx.of(side.other()).filter(|p| covers(p, at));
        phrases.any(|p| tokens(&p.text).iter().any(|w| w == word))
    };
    let (there, elsewhere): (Vec<_>, Vec<_>) = shown
        .iter()
        .map(|((_, word, _), (_, at))| (&**word, *at))
        .filter(|(word, _)| theirs.contains(*word))
        .partition(|(word, at)| there(word, *at));
    checks.limit(
        "words of the other channel, where it says them",
        there.len() as f64,
        FOREIGN_THERE,
        || places(there.iter().copied()),
    );
    checks.limit(
        "words of the other channel, elsewhere",
        elsewhere.len() as f64,
        foreign_elsewhere(words_said),
        || places(elsewhere.iter().copied()),
    );
    let other_phrase = closest_phrase(fx, side.other(), &text);
    checks.limit(
        "best recall of the other channel's phrases",
        other_phrase.as_ref().map_or(0.0, |p| p.recall),
        OTHER_PHRASE,
        || {
            other_phrase.as_ref().map_or(String::new(), |p| {
                format!("{:?} at {:.1} s, heard {:?}", p.said, p.t0, p.heard)
            })
        },
    );
    let silent: Vec<(&str, f64)> = text
        .iter()
        .map(|t| (&*t.text, t.mid()))
        .filter(|(_, at)| !fx.of(side).any(|p| covers(p, *at)))
        .collect();
    checks.limit(
        "words where nobody speaks",
        silent.len() as f64,
        words_in_silence(words_said),
        || places(silent.iter().copied()),
    );

    // Speakers.
    let speakers = match side {
        Side::System => match_speakers(&phrases, &tagged, &mut checks),
        Side::Mic => {
            let tags: BTreeSet<&String> = text.iter().filter_map(|t| t.spk.as_ref()).collect();
            if !tags.is_empty() {
                checks.fail(format!("speaker tags on the microphone: {tags:?}"));
            }
            BTreeMap::new()
        }
    };

    Report {
        channel: side,
        pass: checks.failures.is_empty(),
        failures: checks.failures,
        raw: checks.raw,
        checks: checks.all,
        words: text.len(),
        words_said,
        utterances,
        withdrawn: finals.len() - utterances,
        phrase_recall,
        missed,
        last_phrase,
        speakers,
        said_per_5s: per_5s(fx, everything.iter().map(|w| w.at)),
        heard_per_5s: per_5s(fx, text.iter().map(Token::mid)),
    }
}

/// Opening, sending, errors and the close.
fn session_checks(heard: &Heard, checks: &mut Checks) {
    if let Some(e) = &heard.open_error {
        checks.fail_raw("the session did not open", e);
        return;
    }
    if let Some((at, e)) = &heard.push_error {
        checks.fail_raw(format!("the audio at {at:.1} s was not accepted"), e);
    }
    checks.limit(
        "seconds a frame was accepted late",
        heard.push_lag,
        PUSH_LAG,
        String::new,
    );
    let mut done = false;
    for (at, e) in &heard.events {
        match e {
            EngineEvent::Error { code, message, .. } => {
                checks.fail_raw(format!("error at {at:.1} s ({code:?})"), message);
            }
            EngineEvent::Done { .. } => {
                done = true;
                if *at < heard.close_at {
                    checks.fail(format!("the session ended by itself at {at:.1} s"));
                }
            }
            _ => {}
        }
    }
    if !done {
        checks.fail("no Done event");
    }
    match &heard.close {
        Some(Ok(s)) => checks.limit("seconds to close", *s, CLOSE, || {
            "the server did not confirm the last audio".into()
        }),
        Some(Err(e)) => checks.fail_raw("closing failed", e),
        None => checks.fail("never closed"),
    }
}

/// The phrase of `side` (5 words or more, scored or not) of which the most
/// is in `text`. Whole utterances of the other channel need not have a
/// distinctive word in them.
fn closest_phrase(fx: &Fixture, side: Side, text: &[Token]) -> Option<Read> {
    let mut best: Option<Read> = None;
    for p in fx.of(side) {
        let said = said_words(&[p]);
        if said.len() < 5 {
            continue;
        }
        let near = text.iter().filter(|t| covers(p, t.mid()));
        let near: Vec<Token> = near.cloned().collect();
        let recall = align(&[p], &said, &near).len() as f64 / said.len() as f64;
        if recall > best.as_ref().map_or(0.0, |b| b.recall) {
            best = Some(read(p, recall, text));
        }
    }
    best
}

/// Gives each speaker of `phrases` the tag most of their words carry, each
/// tag once (largest count first).
fn match_speakers(
    phrases: &[&Phrase],
    tagged: &BTreeMap<(String, String), usize>,
    checks: &mut Checks,
) -> BTreeMap<String, String> {
    let mut by_count: Vec<_> = tagged.iter().collect();
    by_count.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
    let mut tag_of: BTreeMap<String, String> = BTreeMap::new();
    let mut agree = 0;
    for ((speaker, tag), n) in by_count {
        let taken = tag_of.contains_key(speaker) || tag_of.values().any(|t| t == tag);
        if tag != "none" && !taken {
            tag_of.insert(speaker.clone(), tag.clone());
            agree += n;
        }
    }
    let total: usize = tagged.values().sum();
    let share = (total > 0).then_some(agree as f64 / total as f64);
    checks.limit(
        "words with their speaker's tag",
        share,
        SPEAKER_SHARE,
        || format!("{tagged:?}"),
    );
    let speakers: BTreeSet<&String> = phrases.iter().map(|p| &p.speaker).collect();
    let untagged: Vec<_> = speakers
        .into_iter()
        .filter(|s| !tag_of.contains_key(*s))
        .collect();
    checks.limit(
        "speakers without a tag of their own",
        untagged.len() as f64,
        UNTAGGED,
        || format!("{untagged:?} in {tagged:?}"),
    );
    tag_of
}

/// How many of the times `at` are in each 5 s of the fixture.
fn per_5s(fx: &Fixture, at: impl Iterator<Item = f64>) -> Vec<u32> {
    let mut bins = vec![0; fx.seconds.div_ceil(5).max(1)];
    let last = bins.len() - 1;
    for t in at {
        bins[((t.max(0.0) / 5.0) as usize).min(last)] += 1;
    }
    bins
}

impl std::fmt::Display for Report {
    /// The readable form: every value beside its limit, words over time,
    /// what failed, and the phrases to look at.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "{}: {} | words {} of {} said | utterances {} | speakers {:?}",
            self.channel.name(),
            if self.pass { "pass" } else { "FAIL" },
            self.words,
            self.words_said,
            self.utterances,
            self.speakers,
        )?;
        for row in self.checks.chunks(4) {
            let row: Vec<String> = row
                .iter()
                .map(|c| {
                    let value = c.value.map_or("-".into(), |v| v.to_string());
                    let mark = if c.ok { "" } else { "FAIL " };
                    format!("{mark}{} {value} ({})", c.name, c.limit)
                })
                .collect();
            writeln!(f, "  {}", row.join(" | "))?;
        }
        writeln!(f, "  words per 5 s, said  {:?}", self.said_per_5s)?;
        writeln!(f, "  words per 5 s, heard {:?}", self.heard_per_5s)?;
        for x in &self.failures {
            writeln!(f, "  - {x}")?;
        }
        for x in &self.raw {
            writeln!(f, "  raw, not in the JSON: {x}")?;
        }
        let mut read = |what: &str, p: &Read| {
            let Read {
                t0,
                recall,
                said,
                heard,
                ..
            } = p;
            writeln!(
                f,
                "  {what} {t0:.1} s, recall {recall}: said {said:?}, heard {heard:?}"
            )
        };
        for p in self.missed.iter().take(12) {
            read("missed", p)?;
        }
        self.last_phrase.iter().try_for_each(|p| read("last", p))
    }
}
