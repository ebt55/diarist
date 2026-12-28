//! Who is who between two runs (docs/plans/22, section 6).
//!
//! A run of the same transcription has the same speakers under the same
//! labels ([`by_label`]). On another transcription the labels mean nothing:
//! [`find_people`] lines the two runs up and looks who talks when. It reads
//! the bases, so a line the user moved counts for the person the model heard
//! there, and a speaker the user made, who has no words, takes no part.
//!
//! 1. The clocks can differ (the post-pass puts word starts 80 to 190 ms
//!    earlier than the live run, docs/research/12, "Word times"). Per channel
//!    the shift within 500 ms is taken at which the words overlap most.
//! 2. Overlap is measured on stretches of speech ([`regions`]), not on words:
//!    both engines write words as short spikes (median 80 ms, one encoder
//!    frame) and place each one a little differently, so of the word time
//!    only about half overlaps, also when both runs agree on every speaker.
//! 3. The pair with the most overlap comes first. It counts from 60 percent
//!    of the region time of the one who talked less, and only between two who
//!    talked for [`MIN_SPEECH_MS`]: a tiny new label inside a long speaker
//!    would otherwise take the name.
//! 4. A name given from a line follows that line, however little was said.
//!    Overlap decides only without one.
//! 5. Whoever has a name and is still not found goes to the speaker who has
//!    half of their talk, if that one has no name.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use super::model::{
    Base, BaseChannel, BaseLine, Change, MovePlace, Person, RowId, Rows, Run, SpeakerKey,
};
use crate::transcript::UNKNOWN_LABEL;
use crate::types::{Channel, RunId};

/// Speakers with less region time than this are not matched by overlap.
/// Region time is about 2.1 times word time on recorded speech (two replayed
/// meetings, 12 and 34 minutes, at the constants below), so this is about
/// 20 s of talk.
const MIN_SPEECH_MS: i64 = 10_000;
/// A match must cover this share of the region time of the one who talked
/// less.
const MATCH_SHARE: f64 = 0.6;
/// Consecutive words of one speaker at most this far apart are one region.
/// Chosen with [`REGION_PAD_MS`] from join gaps 150 / 300 / 500 and pads
/// 0 / 100 / 200 ms: the smallest pair that matched every speaker of the two
/// replayed meetings at 75 percent or more (78 to 84) and kept every wrong
/// pair under 40 percent (7 at most) on 200 seeded adversarial meetings,
/// whose halfway label swap stays at 58 percent at most.
const JOIN_GAP_MS: i64 = 150;
/// Each region is widened by this on both sides, at most by half the gap to
/// the next word of another speaker.
const REGION_PAD_MS: i64 = 100;
/// A name without a match needs this share of its speaker's region time. With
/// a match that covers less it is marked: the one who was named may have been
/// two voices, and this the other one. In 3000 random meetings
/// (`store::names_model_tests`) that halves the wrong names without a mark, and
/// marks 3 in 1000 right ones.
const FALLBACK_SHARE: f64 = 0.5;
/// The largest shift between the clocks that is looked for, and the step.
const MAX_SHIFT_MS: i64 = 500;
const SHIFT_STEP_MS: i64 = 10;

/// For every speaker of `new` the one of `old` with the same channel and
/// label.
pub fn by_label(old: &[SpeakerKey], new: &[SpeakerKey]) -> Vec<Option<usize>> {
    let numbers: HashMap<&SpeakerKey, usize> = old.iter().zip(0..).collect();
    new.iter().map(|k| numbers.get(k).copied()).collect()
}

/// A speaker of the old run.
#[derive(Debug, Clone, Copy, Default)]
pub struct Known {
    /// Looked for on the new run. The words of the others only stand between
    /// those of the wanted ones.
    pub wanted: bool,
    /// Somebody on the new run is them already. Only somebody else's voice who
    /// was merged with them is looked for.
    pub is_here: bool,
    pub named: bool,
    /// By the user.
    pub coloured: bool,
    /// Whether somebody else's name may go there by itself: the user neither
    /// gave this one a name or a colour nor took one away.
    pub nameless: bool,
    /// When they talked as the user named them, on the clock of the old run.
    pub anchor: Option<(i64, i64)>,
    /// Never one that is merged itself.
    pub merged_into: Option<usize>,
}

/// How surely somebody was found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum How {
    /// By less than half of what they said.
    #[default]
    Little,
    /// By at least half of it, but that was not much, or something else speaks
    /// against it.
    Half,
    Sure,
}

/// What [`find_people`] found. Old and new speakers are numbers in
/// `Base::speakers`; an old one can also be a further one of `known`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// (old, new), the surest first. A new speaker can be there twice: the
    /// second one is a name for the nameless person who was found there first.
    pub people: Vec<(usize, usize)>,
    /// (old, new) of the others who were merged with somebody that was found,
    /// or that is there already.
    pub beside: Vec<(usize, usize)>,
    /// By new speaker.
    pub how: Vec<How>,
    /// When the named one talks on the new run, by new speaker.
    pub anchors: BTreeMap<usize, (i64, i64)>,
    /// New speakers the user should look at.
    pub review: Vec<bool>,
    /// Pairs by overlap alone, before names given from a line are looked at.
    pub overlap: Vec<(usize, usize)>,
    /// The new clock minus the old one.
    pub shift_ms: BTreeMap<Channel, i64>,
}

/// Looks for the speakers of `old` on `new`, a run of another transcription.
///
/// `known` are the speakers of `old` in the order of its base, and after them
/// those the base does not have but others were merged into. The words
/// `left_out` say nothing about who talks. `open` says which speakers of
/// `new` can still be somebody.
pub fn find_people(
    old: &Base,
    known: &[Known],
    left_out: &[(Channel, Range<usize>)],
    new: &Base,
    open: &[bool],
) -> Found {
    let mut found = Found {
        review: vec![false; new.speakers.len()],
        how: vec![How::default(); new.speakers.len()],
        ..Found::default()
    };

    // Who talks how long, and how long at the same time as whom.
    let is_known = |b: &Base, s: usize| b.speakers[s].label != UNKNOWN_LABEL;
    let mut old_talk = vec![0; known.len()];
    let mut new_talk = vec![0; new.speakers.len()];
    let mut overlaps: Vec<(i64, usize, usize)> = Vec::new();
    let mut heard: BTreeMap<Channel, (Vec<Spoken>, Vec<Spoken>)> = BTreeMap::new();
    for c in &new.channels {
        let words = spoken(c, |_, s| is_known(new, s));
        let regions = regions(&words);
        for r in &regions {
            new_talk[r.who] += r.end - r.start;
        }
        heard.insert(c.channel, (words, regions));
    }
    for c in &old.channels {
        let left_out = left_out.iter().filter(|(l, _)| *l == c.channel);
        let left_out: Vec<&Range<usize>> = left_out.map(|(_, words)| words).collect();
        let mut words = spoken(c, |i, s| {
            let counts = known[s].wanted && is_known(old, s);
            counts && !left_out.iter().any(|words| words.contains(&i))
        });
        let new = heard.get(&c.channel);
        if let Some((new, _)) = new {
            let shift = alignment_shift(&words, new);
            for w in &mut words {
                w.start += shift;
                w.end += shift;
            }
            found.shift_ms.insert(c.channel, shift);
        }
        let old = regions(&words);
        for r in &old {
            old_talk[r.who] += r.end - r.start;
        }
        if let Some((_, new)) = new {
            let both = overlap_matrix(&old, new).into_iter();
            overlaps.extend(both.map(|((a, x), ms)| (ms, a, x)));
        }
    }
    overlaps.sort_unstable_by_key(|&(ms, a, x)| (Reverse(ms), a, x));

    // By overlap, each one once.
    let mut won: Vec<Option<usize>> = vec![None; known.len()];
    let mut taken: Vec<bool> = open.iter().map(|open| !open).collect();
    for &(ms, a, x) in &overlaps {
        let less = old_talk[a].min(new_talk[x]);
        let enough = less >= MIN_SPEECH_MS && ms as f64 >= MATCH_SHARE * less as f64;
        if enough && won[a].is_none() && !taken[x] {
            (won[a], taken[x]) = (Some(x), true);
            found.overlap.push((a, x));
        }
    }

    let mut there: Vec<Option<usize>> = vec![None; new.speakers.len()];
    let mut placed: Vec<bool> = known.iter().map(|k| k.is_here).collect();

    // Names given from a line. Of two at one speaker the one counts who has
    // more of the talk.
    let mut follows_line = vec![false; known.len()];
    let mut from_line = Vec::new();
    for (a, k) in known.iter().enumerate().take(old.speakers.len()) {
        let is_named = k.wanted && !k.is_here && k.named && k.merged_into.is_none();
        let Some((from, to)) = k.anchor.filter(|_| is_named) else {
            continue;
        };
        let channel = old.speakers[a].channel;
        let shift = found.shift_ms.get(&channel).copied().unwrap_or(0);
        let at = (from + shift, to + shift);
        // Where nobody talks now it is as without a line.
        if let Some(x) = heard_between(new, channel, at.0, at.1) {
            let ms = overlaps.iter().find(|o| (o.1, o.2) == (a, x));
            from_line.push((Reverse(ms.map_or(0, |o| o.0)), a, x, at));
            follows_line[a] = true;
        }
    }
    from_line.sort_unstable();
    for (_, a, x, at) in from_line {
        if open[x] && there[x].is_none() {
            (there[x], placed[a]) = (Some(a), true);
            found.people.push((a, x));
            found.how[x] = How::Sure;
            found.anchors.insert(x, at);
        }
        if let Some(other) = won[a].filter(|other| *other != x) {
            // The line says one, the talk another.
            (found.review[x], found.review[other]) = (true, true);
        }
        if there[x] == Some(a) && found.review[x] {
            found.how[x] = How::Half;
        }
    }

    // Overlap. Merged speakers come after the ones they were merged into:
    // whoever is found alone is that one.
    let (merged, own): (Vec<_>, Vec<_>) = {
        let pairs = found.overlap.iter().copied();
        pairs.partition(|&(a, _)| known[a].merged_into.is_some())
    };
    let covers = |ms: i64, a: usize| ms as f64 >= FALLBACK_SHARE * old_talk[a] as f64;
    for (a, x) in own.into_iter().chain(merged) {
        if follows_line[a] || there[x].is_some() {
            continue;
        }
        let root = known[a].merged_into.unwrap_or(a);
        let ms = overlaps.iter().find(|o| (o.1, o.2) == (a, x));
        let is_sure = ms.is_some_and(|o| covers(o.0, a));
        if is_sure {
            found.how[x] = How::Sure;
        }
        there[x] = Some(root);
        if known[root].wanted && !placed[root] {
            placed[root] = true;
            found.people.push((root, x));
            found.review[x] |= known[root].named && !is_sure;
        } else {
            found.beside.push((a, x));
        }
    }

    // Whoever is nowhere yet goes where most of their talk is, who talked most
    // first. Merged ones come one after the other, when the first of them would,
    // and after the one they were merged into. Names can go to somebody nameless
    // who is there already, but not to one of several who are merged: only the
    // person they are shows a name.
    let mut rest: Vec<usize> = (0..old.speakers.len()).collect();
    rest.retain(|&a| won[a].is_none());
    let root_of = |a: usize| known[a].merged_into.unwrap_or(a);
    let mut most_of_all = vec![0; known.len()];
    for &a in &rest {
        let most = &mut most_of_all[root_of(a)];
        *most = old_talk[a].max(*most);
    }
    rest.sort_by_key(|&a| {
        let root = root_of(a);
        (
            Reverse(most_of_all[root]),
            root,
            a != root,
            Reverse(old_talk[a]),
        )
    });
    let most = |a: usize| {
        let &(ms, _, x) = overlaps.iter().find(|o| o.1 == a)?;
        Some(x).filter(|&x| covers(ms, a) && open[x])
    };
    let mut has_name: Vec<bool> = there
        .iter()
        .map(|a| a.is_some_and(|a| !known[a].nameless))
        .collect();
    for &(_, x) in &found.beside {
        has_name[x] = true;
    }
    for &a in &rest {
        let root = root_of(a);
        let is_named = known[root].wanted && known[root].named;
        if !is_named || placed[root] || follows_line[root] {
            continue;
        }
        if let Some(x) = most(a).filter(|&x| !has_name[x]) {
            (has_name[x], placed[root], found.review[x]) = (true, true, true);
            if there[x].is_none() {
                (there[x], found.how[x]) = (Some(root), How::Half);
            }
            found.people.push((root, x));
        }
    }
    // New speakers who are somebody without anything to look at.
    let mut plain = vec![false; new.speakers.len()];
    for &a in &rest {
        let root = root_of(a);
        let Some(x) = most(a).filter(|&x| there[x].is_none()) else {
            continue;
        };
        if known[root].wanted && !known[root].named && !placed[root] {
            placed[root] = true;
            found.people.push((root, x));
            plain[x] = !known[root].coloured;
        } else if known[a].wanted && placed[root] && !follows_line[a] {
            found.beside.push((a, x));
        } else {
            continue;
        }
        there[x] = Some(root);
        found.how[x] = How::Half;
    }

    // A speaker whose words are mostly not the person's can be somebody the old
    // run did not hear apart. Whoever is merged into the person speaks for them.
    let is_mostly = |x: usize, root: usize| {
        let of_root = |a: usize| known[a].merged_into.unwrap_or(a) == root;
        let theirs = overlaps.iter().filter(|&&(_, a, y)| y == x && of_root(a));
        2 * theirs.map(|o| o.0).sum::<i64>() >= new_talk[x]
    };
    for &(a, x) in &found.people {
        // A name for somebody nameless who is there says nothing about them.
        if known[a].named && there[x] == Some(a) && !is_mostly(x, a) {
            (found.review[x], found.how[x]) = (true, found.how[x].min(How::Half));
        }
    }
    for &(a, x) in &found.beside {
        if !is_mostly(x, known[a].merged_into.unwrap_or(a)) {
            found.how[x] = found.how[x].min(How::Half);
        }
    }

    for (x, review) in found.review.iter_mut().enumerate() {
        // Nobody of the old run talks like this one, as far as one can say.
        if found.overlap.iter().all(|o| o.1 != x) {
            *review |= !plain[x];
            found.how[x] = found.how[x].min(How::Half);
        }
    }
    // Of merged speakers one found for sure is the person before any other.
    for (root, x) in &mut found.people {
        let how = &found.how;
        let is_sure = |(a, y): &&mut (usize, usize)| {
            known[*a].merged_into == Some(*root) && how[*y] == How::Sure
        };
        if how[*x] != How::Sure {
            if let Some((_, y)) = found.beside.iter_mut().find(is_sure) {
                std::mem::swap(x, y);
            }
        }
    }
    found
}

/// Who has most of the words between two times; the first one if several do.
/// Words nobody could be given to do not count.
pub fn heard_between(base: &Base, channel: Channel, from_ms: i64, to_ms: i64) -> Option<usize> {
    let c = base.channels.iter().find(|c| c.channel == channel)?;
    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    let is_known = |l: &&BaseLine| base.speakers[l.speaker].label != UNKNOWN_LABEL;
    for l in c.lines.iter().filter(is_known) {
        let words = c.words[l.words.clone()].iter();
        let inside = words.filter(|w| {
            let middle = w.start_ms + w.end_ms.max(w.start_ms);
            2 * from_ms <= middle && middle <= 2 * to_ms
        });
        match inside.count() {
            0 => {}
            n => *counts.entry(l.speaker).or_default() += n,
        }
    }
    let most = counts.into_iter().max_by_key(|&(s, n)| (n, Reverse(s)));
    most.map(|(s, _)| s)
}

/// Merged speakers are one for the user, and may come back as two. So whoever
/// was heard or shown where a correction was made stands for all who were
/// merged with them. `merged`: one, and the one they were merged into. Gives
/// the rows that know more persons now, and those persons.
pub fn count_merged(rows: &mut Rows, merged: &[(Person, Person)]) -> Vec<(RowId, Vec<Person>)> {
    let mut groups: BTreeMap<Person, BTreeSet<Person>> = BTreeMap::new();
    for &(one, other) in merged {
        groups.entry(other).or_default().extend([one, other]);
    }
    let mut changed = Vec::new();
    for r in rows.values_mut().filter(|r| r.closed.is_none()) {
        let mut there = match &r.change {
            Change::Move(m) => BTreeSet::from([m.from, m.to]),
            _ => BTreeSet::new(),
        };
        let Some(who) = r.change.known_mut() else {
            continue;
        };
        there.extend(who.iter().copied());
        let groups = groups.values().filter(|g| !g.is_disjoint(&there));
        let more = groups.flatten().copied().collect::<BTreeSet<_>>();
        let more: Vec<Person> = more.difference(&there).copied().collect();
        if !more.is_empty() {
            who.extend(&more);
            who.sort_unstable();
            changed.push((r.id, more));
        }
    }
    changed
}

impl Change {
    /// The persons who are no surprise where the row was made; `None`: it does
    /// not matter who talks there.
    pub fn known_mut(&mut self) -> Option<&mut Vec<Person>> {
        match self {
            Change::Text(t) => Some(&mut t.who),
            Change::Move(m) => Some(&mut m.who),
            Change::Split(_) | Change::Join(_) => None,
        }
    }
}

// ---- moves from before corrections had places ------------------------------

/// What [`find_old_move`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldMove {
    Found {
        place: MovePlace,
        /// Who has the words.
        to: usize,
        /// Whom the model heard there, as far as its words say it, most
        /// words first.
        heard: Vec<usize>,
    },
    /// Later moves took every one of its words.
    Replaced,
    /// It has no words there. A place without any, for a row that waits.
    Lost(MovePlace),
}

impl OldMove {
    /// Without a run that could have its words. `new`: the one it waits on.
    pub fn nowhere(new: RunId) -> Self {
        OldMove::Lost(MovePlace::without_words(new))
    }
}

/// Looks for the words of a move that has only its times on `run`, whose base
/// it is part of: all words between them are its target's, but for those a
/// `later` one took. Speakers are numbers in `Base::speakers`.
pub fn find_old_move(
    run: &Run,
    channel: Channel,
    times: (i64, i64),
    later: &[(i64, i64)],
    is_target: impl Fn(usize) -> bool,
) -> OldMove {
    let c = run.channel(channel);
    let inside = |i: &usize, (from, to): (i64, i64)| {
        let middle = c.words[*i].start_ms + c.words[*i].end_ms;
        2 * from <= middle && middle < 2 * to
    };
    let words: Vec<usize> = (0..c.words.len()).filter(|i| inside(i, times)).collect();
    let lost = OldMove::Lost(MovePlace::without_words(run.id));
    let (Some(&lo), Some(&last)) = (words.first(), words.last()) else {
        return lost;
    };
    let own = words
        .iter()
        .filter(|i| !later.iter().any(|times| inside(i, *times)));
    let mut has: Vec<usize> = own.map(|&i| c.lines[c.line_of(i)].speaker).collect();
    has.dedup();
    let to = match has[..] {
        [] => return OldMove::Replaced,
        [to] if is_target(to) => to,
        _ => return lost,
    };
    let mut labels: BTreeMap<&str, usize> = BTreeMap::new();
    for label in words
        .iter()
        .filter_map(|&i| c.words[i].raw_label.as_deref())
    {
        *labels.entry(label).or_default() += 1;
    }
    let mut labels: Vec<_> = labels.into_iter().collect();
    labels.sort_by_key(|&(_, n)| Reverse(n));
    let speaker = |label: &str| {
        let mut all = run.base.speakers.iter();
        all.position(|k| k.channel == channel && k.label == label)
    };
    OldMove::Found {
        place: MovePlace {
            lo,
            hi: last + 1,
            out: (lo..last).filter(|i| !words.contains(i)).collect(),
            around: Some(c.around(lo, last + 1)),
            ..MovePlace::without_words(run.id)
        },
        to,
        heard: labels.iter().filter_map(|(l, _)| speaker(l)).collect(),
    }
}

// ---- who talks when --------------------------------------------------------

/// A word, or a stretch of speech.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spoken {
    start: i64,
    end: i64,
    /// [`NOBODY`]: it only stands between the others.
    who: usize,
}

const NOBODY: usize = usize::MAX;

/// The words of a channel by start time. `counts` is asked with the number of
/// a word and its speaker.
fn spoken(c: &BaseChannel, counts: impl Fn(usize, usize) -> bool) -> Vec<Spoken> {
    let mut out = Vec::with_capacity(c.words.len());
    for l in &c.lines {
        for i in l.words.clone() {
            let w = &c.words[i];
            out.push(Spoken {
                start: w.start_ms,
                end: w.end_ms.max(w.start_ms),
                who: if counts(i, l.speaker) {
                    l.speaker
                } else {
                    NOBODY
                },
            });
        }
    }
    out.sort_by_key(|w| w.start);
    out
}

/// The stretches of speech of a channel, from its words by start time.
/// Consecutive words of one speaker at most [`JOIN_GAP_MS`] apart are one;
/// the next word of another speaker ends it, so it never swallows an
/// interjection. Each is widened by [`REGION_PAD_MS`] on both sides, but never
/// by more than half the gap to the nearest word of another speaker and never
/// below 0; those of one speaker that then touch are one. By start time.
fn regions(words: &[Spoken]) -> Vec<Spoken> {
    let n = words.len();
    // The nearest word of another speaker before and after each word.
    let mut before: Vec<Option<usize>> = vec![None; n];
    for i in 1..n {
        before[i] = if words[i - 1].who != words[i].who {
            Some(i - 1)
        } else {
            before[i - 1]
        };
    }
    let mut after: Vec<Option<usize>> = vec![None; n];
    for i in (0..n.saturating_sub(1)).rev() {
        after[i] = if words[i + 1].who != words[i].who {
            Some(i + 1)
        } else {
            after[i + 1]
        };
    }
    let mut of: BTreeMap<usize, Vec<Spoken>> = BTreeMap::new();
    let mut i = 0;
    while i < n {
        let who = words[i].who;
        let (start, mut end, mut j) = (words[i].start, words[i].end, i);
        while j + 1 < n && words[j + 1].who == who && words[j + 1].start - end <= JOIN_GAP_MS {
            j += 1;
            end = end.max(words[j].end);
        }
        let half = |gap: i64| (gap.max(0) / 2).min(REGION_PAD_MS);
        let left = before[i].map_or(REGION_PAD_MS, |k| half(start - words[k].end));
        let right = after[j].map_or(REGION_PAD_MS, |k| half(words[k].start - end));
        let (start, end) = ((start - left).max(0), end + right);
        let own = of.entry(who).or_default();
        match own.last_mut() {
            Some(last) if start <= last.end => last.end = last.end.max(end),
            _ => own.push(Spoken { start, end, who }),
        }
        i = j + 1;
    }
    of.remove(&NOBODY);
    let mut out: Vec<Spoken> = of.into_values().flatten().collect();
    // `overlap_matrix` goes by start time.
    out.sort_by_key(|r| (r.start, r.end, r.who));
    out
}

/// How long each of `old` talks while each of `new` does. Both by start time.
fn overlap_matrix(old: &[Spoken], new: &[Spoken]) -> HashMap<(usize, usize), i64> {
    let mut out: HashMap<(usize, usize), i64> = HashMap::new();
    let mut first = 0;
    for a in old {
        // One is passed only when it ends before this one starts, so those of
        // one run may overlap.
        while first < new.len() && new[first].end <= a.start {
            first += 1;
        }
        for b in new[first..].iter().take_while(|b| b.start < a.end) {
            let ms = a.end.min(b.end) - a.start.max(b.start);
            if ms > 0 {
                *out.entry((a.who, b.who)).or_default() += ms;
            }
        }
    }
    out
}

/// How long the words of `old`, `shift` later, overlap those of `new`,
/// whoever says them.
fn total_overlap(old: &[Spoken], new: &[Spoken], shift: i64) -> i64 {
    let mut sum = 0;
    let mut first = 0;
    for a in old {
        let (start, end) = (a.start + shift, a.end + shift);
        while first < new.len() && new[first].end <= start {
            first += 1;
        }
        for b in new[first..].iter().take_while(|b| b.start < end) {
            sum += (end.min(b.end) - start.max(b.start)).max(0);
        }
    }
    sum
}

/// The shift with the most overlap, the smallest one if several have it (0
/// where the words line up already), of these the earlier one.
fn alignment_shift(old: &[Spoken], new: &[Spoken]) -> i64 {
    let mut best = (total_overlap(old, new, 0), 0);
    for step in 1..=MAX_SHIFT_MS / SHIFT_STEP_MS {
        for shift in [-step * SHIFT_STEP_MS, step * SHIFT_STEP_MS] {
            let ms = total_overlap(old, new, shift);
            if ms > best.0 {
                best = (ms, shift);
            }
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::super::model::{BaseLine, BaseWord, ClosedBy, Move, Place, Row, Text};
    use super::*;
    use Channel::Loopback;

    fn w(start: i64, end: i64, who: usize) -> Spoken {
        Spoken { start, end, who }
    }

    fn spans(words: &[Spoken]) -> Vec<(i64, i64, usize)> {
        let regions = regions(words).into_iter();
        regions.map(|r| (r.start, r.end, r.who)).collect()
    }

    #[test]
    fn another_speaker_ends_a_region_and_caps_the_padding() {
        let words = [
            w(0, 80, 1),
            w(150, 230, 1), // 70 ms on: same region
            w(300, 380, 2), // an interjection 70 ms after
            w(400, 480, 1), // 20 ms after it: a new region of 1
        ];
        // Padding: 100 ms where nobody else is near, half the gap otherwise
        // (35 ms either side of the 70 ms gaps, 10 ms of the 20 ms one).
        assert_eq!(spans(&words), [(0, 265, 1), (265, 390, 2), (390, 580, 1)]);
        // Nobody in particular ends a region just the same.
        let words = words.map(|r| w(r.start, r.end, if r.who == 2 { NOBODY } else { 1 }));
        assert_eq!(spans(&words), [(0, 265, 1), (390, 580, 1)]);
    }

    #[test]
    fn padded_regions_of_one_speaker_merge() {
        // 160 ms apart: two regions (over 150 ms), touching once padded.
        assert_eq!(
            spans(&[w(1_000, 1_080, 7), w(1_240, 1_320, 7)]),
            [(900, 1_420, 7)]
        );
    }

    #[test]
    fn overlapping_speakers_get_no_padding_between_them() {
        assert_eq!(
            spans(&[w(0, 500, 1), w(400, 600, 2)]),
            [(0, 500, 1), (400, 700, 2)]
        );
        assert!(regions(&[]).is_empty());
    }

    // ---- two runs

    /// Lines on the loopback, `(speaker, first second, last second)`, with one
    /// word of 800 ms in each second, all of them `later` ms later.
    fn base(speakers: &[&str], lines: &[(usize, i64, i64)], later: i64) -> Base {
        let mut words = Vec::new();
        let mut of = Vec::new();
        for (seq, &(speaker, from, to)) in lines.iter().enumerate() {
            let first = words.len();
            words.extend((from..to).map(|s| BaseWord {
                start_ms: s * 1_000 + later,
                end_ms: s * 1_000 + 800 + later,
                ..BaseWord::default()
            }));
            of.push(BaseLine {
                words: first..words.len(),
                speaker,
                start_ms: from * 1_000 + later,
                end_ms: to * 1_000 - 200 + later,
                seq,
            });
        }
        Base {
            speakers: speakers.iter().map(|l| key(Loopback, l)).collect(),
            channels: vec![BaseChannel {
                channel: Loopback,
                words,
                lines: of,
            }],
        }
    }

    fn key(channel: Channel, label: &str) -> SpeakerKey {
        SpeakerKey {
            channel,
            label: label.into(),
        }
    }

    /// Somebody the user did nothing to.
    const HEARD: Known = Known {
        wanted: true,
        is_here: false,
        named: false,
        coloured: false,
        nameless: true,
        anchor: None,
        merged_into: None,
    };
    const NAMED: Known = Known {
        named: true,
        nameless: false,
        ..HEARD
    };

    fn from_line(seconds: (i64, i64)) -> Known {
        Known {
            anchor: Some((seconds.0 * 1_000, seconds.1 * 1_000 - 200)),
            ..NAMED
        }
    }

    fn into(other: usize) -> Known {
        Known {
            merged_into: Some(other),
            ..HEARD
        }
    }

    fn find(old: &Base, known: &[Known], new: &Base) -> Found {
        find_people(old, known, &[], new, &vec![true; new.speakers.len()])
    }

    #[test]
    fn labels_are_compared_with_their_channel() {
        let old = [
            key(Loopback, "a"),
            key(Channel::Mic, "a"),
            key(Loopback, "b"),
        ];
        let new = [
            key(Channel::Mic, "a"),
            key(Channel::Mic, "b"),
            key(Loopback, "b"),
        ];
        assert_eq!(by_label(&old, &new), [Some(1), None, Some(2)]);
    }

    #[test]
    fn people_are_found_by_when_they_talk() {
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40), (0, 40, 45)], 0);
        let new = base(&["a", "b"], &[(1, 0, 20), (0, 20, 40), (1, 40, 45)], -160);
        let found = find(&old, &[HEARD, HEARD], &new);
        assert_eq!(found.people, [(0, 1), (1, 0)]);
        assert_eq!(found.overlap, found.people);
        assert_eq!(found.shift_ms, BTreeMap::from([(Loopback, -160)]));
        assert_eq!(found.review, [false, false]);
    }

    /// A new label with less than half of somebody's talk is somebody else.
    /// Nine seconds, or less than 60 percent, are too little to be sure: a name
    /// or a colour that goes there is for the user to look at.
    #[test]
    fn who_talks_too_little_or_elsewhere_is_not_found_for_sure() {
        let old = base(&["a", "b"], &[(0, 0, 9), (1, 9, 29)], 0);
        let new = base(&["a", "b"], &[(0, 0, 9), (1, 20, 40)], 0);
        let coloured = Known {
            coloured: true,
            nameless: false,
            ..HEARD
        };
        for (known, review) in [(HEARD, false), (coloured, true), (NAMED, true)] {
            let found = find(&old, &[known, HEARD], &new);
            assert_eq!((found.people, found.overlap), (vec![(0, 0)], vec![]));
            assert_eq!(found.review, [review, true]);
        }
        let new = base(&["a", "b"], &[(0, 0, 3), (1, 18, 38)], 0);
        let found = find(&old, &[HEARD, HEARD], &new);
        assert_eq!((found.people, found.overlap), (vec![(1, 1)], vec![]));
        assert_eq!(found.review, [true, false]);
    }

    /// What was one speaker was two voices, and the new one is only one of them.
    /// Nobody can say which one the name was for, but for the line it was given
    /// from.
    #[test]
    fn a_name_at_less_than_half_of_the_talk_is_looked_at() {
        let old = base(&["a"], &[(0, 0, 40)], 0);
        for (seconds, known, review) in [
            (18, NAMED, true),
            (22, NAMED, false),
            (18, HEARD, false),
            (18, from_line((10, 14)), false),
        ] {
            let new = base(&["x"], &[(0, 0, seconds)], 0);
            let found = find(&old, &[known], &new);
            assert_eq!((found.people, found.overlap), (vec![(0, 0)], vec![(0, 0)]));
            assert_eq!(found.review, [review], "{seconds} {known:?}");
        }
    }

    /// Most of what the new one says is somebody else: one the old run heard as
    /// somebody the name is not for, or did not hear.
    #[test]
    fn a_name_for_less_than_half_of_the_new_talk_is_looked_at() {
        let old = base(&["a"], &[(0, 0, 20)], 0);
        for (seconds, known, review) in [
            (45, NAMED, true),
            (35, NAMED, false),
            (45, HEARD, false),
            (45, from_line((10, 14)), true),
        ] {
            let new = base(&["x"], &[(0, 0, seconds)], 0);
            let found = find(&old, &[known], &new);
            assert_eq!((found.people, found.overlap), (vec![(0, 0)], vec![(0, 0)]));
            assert_eq!(found.review, [review], "{seconds} {known:?}");
        }
        // Whoever is merged into them speaks for them.
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40)], 0);
        let new = base(&["x"], &[(0, 0, 60)], 0);
        assert_eq!(find(&old, &[NAMED, into(0)], &new).review, [false]);
        assert_eq!(find(&old, &[NAMED, HEARD], &new).review, [true]);
        // And is merged again only if the new one is mostly them.
        for (seconds, how) in [(55, How::Sure), (65, How::Half)] {
            let new = base(&["x", "y"], &[(0, 0, 20), (1, 20, seconds)], 0);
            let found = find(&old, &[NAMED, into(0)], &new);
            assert_eq!((found.people, found.beside), (vec![(0, 0)], vec![(1, 1)]));
            assert_eq!(found.how, [How::Sure, how], "{seconds}");
        }
    }

    #[test]
    fn a_name_given_from_a_line_follows_the_line() {
        // B is named from 30 to 40 s. Most of B is Y now, that line is Z.
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40)], 0);
        let new = base(&["x", "y", "z"], &[(0, 0, 20), (1, 20, 31), (2, 31, 43)], 0);
        let found = find(&old, &[HEARD, from_line((30, 40))], &new);
        assert_eq!(found.people, [(1, 2), (0, 0)]);
        assert_eq!(found.anchors, BTreeMap::from([(2, (30_000, 39_800))]));
        // The line says one, the talk another: both to look at.
        assert_eq!(found.overlap, [(0, 0), (1, 1)]);
        assert_eq!(found.review, [false, true, true]);
        // One word there is enough, however little was said.
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 21)], 0);
        let new = base(&["x", "y"], &[(1, 0, 20), (0, 20, 21)], 0);
        let found = find(&old, &[HEARD, from_line((20, 21))], &new);
        assert_eq!(found.people, [(1, 0), (0, 1)]);
        // Nobody talks there now: by overlap, as without a line.
        let old = base(&["a"], &[(0, 0, 20)], 0);
        let new = base(&["x"], &[(0, 2, 20)], 0);
        assert_eq!(find(&old, &[from_line((0, 1))], &new).people, [(0, 0)]);
    }

    /// The line is where somebody else talks most of the time.
    #[test]
    fn a_name_from_a_line_at_somebody_elses_speaker_is_looked_at() {
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 24)], 0);
        let new = base(&["x"], &[(0, 0, 24)], 0);
        for other in [HEARD, NAMED] {
            let found = find(&old, &[other, from_line((20, 24))], &new);
            assert_eq!((found.people, found.review), (vec![(1, 0)], vec![true]));
        }
        // Unless the user said that they are one.
        let found = find(&old, &[into(1), from_line((20, 24))], &new);
        assert_eq!((found.people, found.review), (vec![(1, 0)], vec![false]));
    }

    #[test]
    fn of_two_names_at_one_speaker_the_one_with_more_talk_counts() {
        let old = base(&["a", "b"], &[(0, 0, 5), (1, 5, 30)], 0);
        let new = base(&["x"], &[(0, 0, 30)], 0);
        let known = [from_line((0, 5)), from_line((10, 12))];
        assert_eq!(find(&old, &known, &new).people, [(1, 0)]);
    }

    #[test]
    fn a_name_without_a_match_goes_to_who_has_half_of_the_talk() {
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 24)], 0);
        // Two of the four seconds.
        let new = base(&["x", "y"], &[(0, 0, 20), (1, 22, 24)], 0);
        let found = find(&old, &[HEARD, NAMED], &new);
        assert_eq!(found.people, [(0, 0), (1, 1)]);
        assert_eq!(found.review, [false, true]);
        // Without a name it is the same one, too.
        let found = find(&old, &[HEARD, HEARD], &new);
        assert_eq!(found.people, [(0, 0), (1, 1)]);
        assert_eq!(found.review, [false, false]);
        // One of them.
        let new = base(&["x", "y"], &[(0, 0, 20), (1, 23, 24)], 0);
        assert_eq!(find(&old, &[HEARD, NAMED], &new).people, [(0, 0)]);

        // All of it is talk of somebody who is found already. The name goes
        // there only if there is none.
        let new = base(&["x"], &[(0, 0, 24)], 0);
        let found = find(&old, &[HEARD, NAMED], &new);
        assert_eq!(
            (found.people, found.review),
            (vec![(0, 0), (1, 0)], vec![true])
        );
        assert_eq!(
            find(&old, &[HEARD, HEARD], &new).people,
            [(0, 0)],
            "no name"
        );
        let coloured = Known {
            nameless: false,
            ..HEARD
        };
        for first in [NAMED, coloured] {
            assert_eq!(find(&old, &[first, NAMED], &new).people, [(0, 0)]);
        }
        // Of two such names the one with more talk.
        let old = base(&["a", "b", "c"], &[(0, 0, 20), (1, 20, 22), (2, 22, 26)], 0);
        let new = base(&["x"], &[(0, 0, 26)], 0);
        let found = find(&old, &[HEARD, NAMED, NAMED], &new);
        assert_eq!(found.people, [(0, 0), (2, 0)]);
    }

    #[test]
    fn merged_speakers_are_found_as_the_other_one_or_beside_it() {
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40)], 0);
        let known = [NAMED, into(0)];
        let found = find(&old, &known, &old);
        assert_eq!((found.people, found.beside), (vec![(0, 0)], vec![(1, 1)]));
        // Also when the merged one talked more.
        let more = base(&["a", "b"], &[(0, 0, 20), (1, 20, 90)], 0);
        let found = find(&more, &known, &more);
        assert_eq!((found.people, found.beside), (vec![(0, 0)], vec![(1, 1)]));
        // Only the merged one is there: that is who they were merged into.
        let new = base(&["x"], &[(0, 20, 40)], 0);
        let found = find(&old, &known, &new);
        assert_eq!((found.people, found.beside), (vec![(0, 0)], vec![]));
        // Both merged into somebody the user made, who is the one with more
        // talk now.
        let known = [into(2), into(2), NAMED];
        let found = find(&more, &known, &more);
        assert_eq!((found.people, found.beside), (vec![(2, 1)], vec![(0, 0)]));
    }

    /// Only what is sure is merged again, and of two that one is the person.
    #[test]
    fn it_says_how_surely_merged_speakers_were_found() {
        use How::{Half, Little, Sure};
        let old = base(&["a", "b"], &[(0, 0, 40), (1, 40, 80)], 0);
        let known = [NAMED, into(0)];
        // (seconds of A, seconds of B, the person, beside, how)
        for (a, b, people, beside, how) in [
            (40, 40, (0, 0), (1, 1), [Sure, Sure]),
            (40, 18, (0, 0), (1, 1), [Sure, Little]),
            (40, 21, (0, 0), (1, 1), [Sure, Sure]),
            (18, 40, (0, 1), (1, 0), [Little, Sure]),
            (18, 18, (0, 0), (1, 1), [Little, Little]),
        ] {
            let new = base(&["x", "y"], &[(0, 0, a), (1, 40, 40 + b)], 0);
            let found = find(&old, &known, &new);
            let is = (found.people, found.beside, found.how);
            assert_eq!(is, (vec![people], vec![beside], how.to_vec()), "{a} {b}");
        }
        // Too short to be sure, both ways.
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 24)], 0);
        let found = find(&old, &known, &old);
        assert_eq!((found.beside, found.how), (vec![(1, 1)], vec![Sure, Half]));
        let found = find(&old, &[into(1), NAMED], &old);
        assert_eq!((found.people, found.beside), (vec![(1, 0)], vec![(1, 1)]));
        assert_eq!(found.how, [Sure, Half]);
        // The other one is there already. This one is beside them, and is not
        // looked for in a small part of what they said.
        let here = Known {
            is_here: true,
            ..NAMED
        };
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 60)], 0);
        for (from, how) in [(20, Sure), (48, Little)] {
            let new = base(&["x", "y"], &[(0, 0, from), (1, from, 60)], 0);
            let found = find_people(&old, &[here, into(0)], &[], &new, &[false, true]);
            assert_eq!((found.people, found.beside), (vec![], vec![(1, 1)]));
            assert_eq!(found.how, [Little, how]);
        }
    }

    /// The line of a name says where the one is whom others were merged into, and
    /// how surely.
    #[test]
    fn a_name_from_a_line_and_merged_speakers() {
        use How::{Half, Little, Sure};
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40)], 0);
        let found = find(&old, &[from_line((0, 10)), into(0)], &old);
        assert_eq!((found.people, found.beside), (vec![(0, 0)], vec![(1, 1)]));
        assert_eq!(found.how, [Sure, Sure]);
        // They say too little to be sure.
        let old = base(&["a", "b"], &[(0, 0, 4), (1, 4, 40)], 0);
        let found = find(&old, &[from_line((0, 4)), into(0)], &old);
        assert_eq!((found.people, found.beside), (vec![(0, 1)], vec![(1, 0)]));
        assert_eq!(found.how, [Half, Sure]);
        // Most of what they say is somewhere else, and there it is C, too.
        let old = base(&["a", "b", "c"], &[(0, 0, 40), (2, 40, 55), (1, 60, 80)], 0);
        let new = base(&["y", "z", "w"], &[(0, 0, 22), (1, 22, 55), (2, 60, 80)], 0);
        let found = find(&old, &[from_line((25, 30)), into(0), HEARD], &new);
        assert_eq!((found.people, found.beside), (vec![(0, 2)], vec![(1, 1)]));
        assert_eq!(found.how, [Little, Half, Sure]);
        // They are there already.
        let old = base(&["a", "b"], &[(0, 0, 20), (0, 25, 30), (1, 30, 50)], 0);
        let new = base(&["x", "y"], &[(0, 0, 20), (1, 20, 50)], 0);
        let here = Known {
            is_here: true,
            ..from_line((25, 30))
        };
        let found = find_people(&old, &[here, into(0)], &[], &new, &[false, true]);
        assert_eq!((found.people, found.beside), (vec![], vec![(1, 1)]));
        // Nobody was merged: the rest of what they said is not one of several.
        let old = base(&["a", "b"], &[(0, 0, 9), (1, 10, 30)], 0);
        let new = base(&["z", "y", "b"], &[(0, 0, 3), (1, 3, 9), (2, 10, 30)], 0);
        let found = find(&old, &[from_line((0, 3)), HEARD], &new);
        assert_eq!((found.people, found.beside), (vec![(0, 0), (1, 2)], vec![]));
    }

    /// B and A are one without a name. C's few words are B's now.
    #[test]
    fn a_name_does_not_go_to_one_of_several_who_are_merged() {
        let old = base(&["a", "b", "c"], &[(0, 0, 20), (1, 20, 40), (2, 40, 44)], 0);
        let new = base(&["a", "b"], &[(0, 0, 20), (1, 20, 44)], 0);
        let found = find(&old, &[HEARD, into(0), NAMED], &new);
        assert_eq!((found.people, found.beside), (vec![(0, 0)], vec![(1, 1)]));
        assert_eq!(found.review, [false, false]);
        assert_eq!(find(&old, &[HEARD, HEARD, NAMED], &new).people[2], (2, 1));
    }

    #[test]
    fn a_short_speaker_brings_the_name_of_who_they_were_merged_into() {
        // Of A, whose name it is, nothing is left.
        let old = base(&["a", "b"], &[(0, 0, 5), (1, 20, 24)], 0);
        let new = base(&["x"], &[(0, 20, 24)], 0);
        assert_eq!(find(&old, &[NAMED, into(0)], &new).people, [(0, 0)]);
        // A is there, too: they are two again, as with more talk.
        let new = base(&["x", "y"], &[(0, 0, 5), (1, 20, 24)], 0);
        for name in [NAMED, HEARD] {
            let found = find(&old, &[name, into(0)], &new);
            assert_eq!((found.people, found.beside), (vec![(0, 0)], vec![(1, 1)]));
        }
    }

    #[test]
    fn only_the_wanted_are_looked_for_and_only_among_the_open() {
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40)], 0);
        let other = Known {
            wanted: false,
            ..NAMED
        };
        let found = find(&old, &[other, NAMED], &old);
        assert_eq!(
            (&found.people, &found.review),
            (&vec![(1, 1)], &vec![true, false])
        );
        for known in [NAMED, from_line((20, 22))] {
            let found = find_people(&old, &[other, known], &[], &old, &[true, false]);
            assert_eq!((found.people, found.overlap), (vec![], vec![]));
        }
        // Talk nobody could tell apart is nobody's.
        let old = base(&["a", UNKNOWN_LABEL], &[(0, 0, 20), (1, 20, 40)], 0);
        assert_eq!(find(&old, &[HEARD, HEARD], &old).people, [(0, 0)]);
    }

    /// Lines the base has under the speaker they were moved to are not their
    /// talk.
    #[test]
    fn words_left_out_say_nothing() {
        let old = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40), (1, 40, 80)], 0);
        let new = base(&["a", "b"], &[(0, 0, 20), (1, 20, 40), (0, 40, 80)], 0);
        let known = [HEARD, HEARD];
        assert_eq!(find(&old, &known, &new).people[0], (1, 0));
        let left_out = [(Loopback, 40..80)];
        let mut found = find_people(&old, &known, &left_out, &new, &[true, true]);
        found.people.sort_unstable();
        assert_eq!(found.people, [(0, 0), (1, 1)]);
    }

    #[test]
    fn whoever_was_merged_counts_as_the_other_one() {
        let text = |id, who: &[i64]| {
            let change = Change::Text(Text {
                who: who.iter().copied().map(Person).collect(),
                ..Text::default()
            });
            row(id, change)
        };
        let moved = |id, from, to, who: i64| {
            let change = Change::Move(Move {
                typed: Vec::new(),
                from: Person(from),
                to: Person(to),
                who: vec![Person(who)],
            });
            row(id, change)
        };
        let mut closed = text(6, &[1]);
        closed.closed = Some(ClosedBy::Undo);
        let rows = [
            text(1, &[1]),
            text(2, &[2, 9]),
            text(3, &[9]),
            moved(4, 9, 3, 9),
            text(5, &[1, 2, 3]),
            closed,
        ];
        let mut rows: Rows = rows.into_iter().map(|r| (r.id, r)).collect();
        // 1 and 3 were merged into 2.
        let merged = [(1, 2), (3, 2), (7, 8)].map(|(a, b)| (Person(a), Person(b)));
        let more = count_merged(&mut rows, &merged).into_iter();
        assert_eq!(more.map(|(id, _)| id).collect::<Vec<_>>(), [1, 2, 4]);
        let who = |id: &RowId| -> Vec<i64> {
            let who = match &rows[id].change {
                Change::Text(t) => &t.who,
                Change::Move(m) => &m.who,
                _ => unreachable!(),
            };
            who.iter().map(|p| p.0).collect()
        };
        let all: Vec<Vec<i64>> = rows.keys().map(who).collect();
        let nine = vec![9];
        let want = [
            vec![1, 2, 3],
            vec![1, 2, 3, 9],
            nine,
            vec![1, 2, 9],
            vec![1, 2, 3],
            vec![1],
        ];
        assert_eq!(all, want);
        assert!(count_merged(&mut rows, &merged).is_empty());
    }

    fn row(id: RowId, change: Change) -> Row {
        Row {
            id,
            action: id,
            seq: 0,
            rev: 1,
            channel: Loopback,
            closed: None,
            kept_over: Vec::new(),
            change,
            made: Place::Move(MovePlace::without_words(RunId(1))),
        }
    }

    #[test]
    fn an_old_move_is_found_by_its_words() {
        // 2 to 4 s and 6 to 8 s were given to B; the model heard A.
        let mut b = base(
            &["a", "b"],
            &[(0, 0, 2), (1, 2, 4), (0, 4, 6), (1, 6, 8)],
            0,
        );
        for (i, w) in b.channels[0].words.iter_mut().enumerate() {
            w.raw_label = Some(if i == 2 { "b" } else { "a" }.into());
        }
        let people = [Person(1), Person(2)];
        let run = Run::new(RunId(7), &b, &people).unwrap();
        let find =
            |times, later: &[(i64, i64)]| find_old_move(&run, Loopback, times, later, |s| s == 1);
        let OldMove::Found { place, to, heard } = find((2_000, 3_800), &[]) else {
            panic!("not found");
        };
        assert_eq!((place.lo, place.hi, &place.out, to), (2, 4, &vec![], 1));
        assert_eq!(
            (place.run, place.around.unwrap().words.len()),
            (RunId(7), 2)
        );
        assert_eq!(heard, [0, 1]);
        // Somebody else has a word of it, or it has none.
        let lost = OldMove::Lost(MovePlace::without_words(RunId(7)));
        for times in [(2_000, 4_800), (9_000, 9_800), (0, 1_800)] {
            assert_eq!(find(times, &[]), lost);
        }
        // Of the words a later move took it says nothing.
        let all = (2_000, 7_800);
        assert_eq!(find(all, &[(0, 9_000)]), OldMove::Replaced);
        assert!(matches!(
            find(all, &[(4_000, 5_800)]),
            OldMove::Found { .. }
        ));
        let elsewhere = find_old_move(&run, Channel::Mic, all, &[], |_| true);
        assert_eq!(elsewhere, lost);
    }

    #[test]
    fn heard_between_two_times() {
        let b = base(&["a", "b"], &[(0, 0, 2), (1, 2, 4), (0, 4, 6)], 0);
        let heard = |from, to| heard_between(&b, Loopback, from, to);
        assert_eq!(heard(0, 1_800), Some(0));
        assert_eq!(heard(1_000, 3_800), Some(1));
        assert_eq!(heard(1_000, 2_800), Some(0), "one each");
        assert_eq!(heard(2_401, 2_500), None);
        assert_eq!(heard_between(&b, Channel::Mic, 0, 9_000), None);
        // Words nobody could be given to are nobody's.
        let b = base(&["a", UNKNOWN_LABEL], &[(0, 0, 2), (1, 2, 9)], 0);
        assert_eq!(heard_between(&b, Loopback, 0, 9_000), Some(0));
        assert_eq!(heard_between(&b, Loopback, 3_000, 9_000), None);
    }
}
