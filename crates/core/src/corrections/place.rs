//! Finding every correction on another run (docs/plans/22, section 4).
//!
//! Gives places only, one row at a time: the place of a row depends on no
//! view, no state and no other row's place, so an undo after a switch gives
//! what a run without the row would have had.
//!
//! On a run of the same transcription the covered words decide: they pair by
//! time and text. On a new one the passage is searched by its words and the
//! words around it, never by time alone, and a place counts only if it is
//! the only one that fits.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use super::compare::{common, same_reading};
use super::model::{
    chain, in_order, key, Around, AroundWord, Change, ChannelRun, CutPlace, Move, MovePlace, Name,
    NoPlace, Person, Place, Places, Reading, Reason, Row, Rows, Run, Side, TextPlace, CONTEXT,
};
use super::view::{known_readings, mine, replaced_words};
use crate::types::Channel;

/// How far around the expected time a passage is looked for.
const WINDOW_MS: i64 = 5_000;
/// How far from it a sure place may be.
const LIMIT_MS: i64 = 500;
/// Sequences of three words needed to measure the shift of a channel.
const MIN_SHIFT: usize = 8;
/// Words that must match beyond the direct neighbours when the model says
/// something new there.
const MORE_WORDS: usize = 2;
/// The words around a place may lie among this many of the new run.
const AHEAD: usize = 8;
/// New words that may stand between a neighbour and the passage's own words,
/// or at a split or join.
const BESIDE: usize = 2;
/// How close the missing word beside a split or join stood to the next one.
const NEXT_MS: i64 = 1_000;
/// A repeated phrase has up to this many words.
const PHRASE: usize = 4;

/// The run shown until now, where the search starts.
#[derive(Debug, Clone, Copy)]
pub enum Shown<'a> {
    /// None: the places the rows were made at are used.
    Nothing,
    /// A run of the same transcription as the new one: a rebuild, echo words
    /// restored or removed, a promoted live run.
    Same(Run<'a>),
    /// A run of another transcription.
    Other(Run<'a>),
}

/// The places of all rows that count on the run `new`.
///
/// `here` are their places on the run shown until now. `known` are the places
/// `new` has already, from when it was shown before: those found are kept.
pub fn place_all(rows: &Rows, here: &Places, shown: Shown, new: &Run, known: &Places) -> Places {
    let mut out = Places::new();
    let mut channels: Vec<Channel> = rows.values().map(|r| r.channel).collect();
    channels.sort_unstable();
    channels.dedup();
    for channel in channels {
        let own = rows.values().filter(|r| r.channel == channel);
        let search = Search::new(rows, shown, new, channel);
        for r in in_order(own) {
            let place = match known.get(&r.id) {
                Some(p) if !matches!(p, Place::None(_)) => p.clone(),
                _ => search.carry(r, here.get(&r.id)),
            };
            out.insert(r.id, place);
        }
    }
    out
}

/// A channel with the key and the start of every word.
struct Keyed<'a> {
    run: ChannelRun<'a>,
    keys: Vec<Cow<'a, str>>,
    starts: Vec<i64>,
}

impl<'a> Keyed<'a> {
    fn new(run: ChannelRun<'a>) -> Self {
        Self {
            run,
            keys: run.words.iter().map(|w| key(w.asr_text())).collect(),
            starts: run.words.iter().map(|w| w.start_ms).collect(),
        }
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    fn start(&self, i: usize) -> i64 {
        self.starts[i]
    }

    /// From the first word that starts within `from..=to` to the last one.
    /// Nothing promises that the starts ascend, so every word is looked at.
    fn window(&self, from: i64, to: i64) -> Range<usize> {
        let near = |t: &i64| (from..=to).contains(t);
        match self.starts.iter().position(near) {
            Some(first) => first..self.starts.iter().rposition(near).map_or(first, |i| i + 1),
            None => 0..0,
        }
    }
}

/// How words of the run shown are found on the new one.
enum Way {
    Pairs(Pairs),
    /// By search; the new clock minus the old one.
    Shift(i64),
}

struct Search<'a> {
    rows: &'a Rows,
    /// Words on the run shown.
    old_len: usize,
    new: Keyed<'a>,
    way: Way,
}

impl<'a> Search<'a> {
    fn new(rows: &'a Rows, shown: Shown<'a>, new: &Run<'a>, channel: Channel) -> Self {
        let new = Keyed::new(new.channel(channel));
        let (old_len, way) = match shown {
            Shown::Nothing => (0, Way::Shift(0)),
            Shown::Same(run) => {
                let old = Keyed::new(run.channel(channel));
                (old.len(), Way::Pairs(Pairs::new(&old, &new)))
            }
            Shown::Other(run) => {
                let old = Keyed::new(run.channel(channel));
                (old.len(), Way::Shift(channel_shift(&old, &new)))
            }
        };
        Self {
            rows,
            old_len,
            new,
            way,
        }
    }

    /// The place of one row, from its place on the run shown until now.
    fn carry(&self, r: &Row, here: Option<&Place>) -> Place {
        let shift = match self.way {
            Way::Pairs(_) => 0,
            Way::Shift(ms) => ms,
        };
        // Where it was lost, from the last place that was sure.
        let (from, lost) = match here {
            Some(Place::None(p)) => (p.last.as_deref().unwrap_or(&r.made), true),
            Some(p) => (p, false),
            None => (&r.made, true),
        };
        match (&r.change, from) {
            (Change::Text(_), Place::Text(p)) => self.carry_text(r, p, lost, shift),
            (Change::Move(m), Place::Move(p)) => self.carry_move(m, p, lost, shift),
            (Change::Split(_) | Change::Join(_), Place::Cut(p)) => {
                self.carry_cut(r, p, lost, shift)
            }
            _ => Place::None(NoPlace {
                reason: Reason::Place,
                last: None,
            }),
        }
    }

    // ---- text

    fn carry_text(&self, r: &Row, p: &TextPlace, lost: bool, shift: i64) -> Place {
        // Its words were not there: perhaps they are again.
        let last = p.last.clone().map(|a| a.moved(shift));
        let around = p.around.clone().moved(shift);
        let again = last.as_ref().and_then(|a| self.search_text(r, a, p).ok());
        let got = again.map_or_else(
            || match &self.way {
                Way::Pairs(pairs) if !lost => self.pair_text(r, p, pairs),
                _ => self.search_text(r, &around, p),
            },
            Ok,
        );
        match got {
            Ok(mut place) => {
                if place.is_gap() && replaced_words(self.rows, &chain(self.rows, r.id), r) {
                    // It replaced words and there are none: remember the last.
                    let has_words = !around.words.is_empty();
                    place.last = last.or(has_words.then_some(around));
                }
                Place::Text(place)
            }
            Err(reason) => Place::None(NoPlace {
                reason,
                last: Some(Box::new(Place::Text(TextPlace {
                    around,
                    last,
                    ..p.clone()
                }))),
            }),
        }
    }

    /// On a run of the same transcription.
    fn pair_text(&self, r: &Row, p: &TextPlace, pairs: &Pairs) -> Result<TextPlace, Reason> {
        let typed = r.text().is_some_and(|t| !t.words.is_empty());
        let mut side = p.side.unwrap_or(Side::Right);
        if !p.is_gap() {
            let found = pairs.covered(p.lo, p.hi);
            if let (Some(&lo), Some(&last)) = (found.first(), found.last()) {
                return Ok(self.text_place(p, lo, last + 1, None, |i| pairs.of(i)));
            }
            if typed {
                return Err(Reason::Words);
            }
            // A deletion that covers nothing any more.
            side = Side::Left;
        }
        // Beside the neighbour it was typed beside, else beside the other.
        let left = p.lo.checked_sub(1).and_then(|i| pairs.of(i));
        let right = if p.hi < self.old_len {
            pairs.of(p.hi)
        } else {
            None
        };
        let (side, lo) = match (side, left, right) {
            (Side::Left, Some(l), _) | (Side::Right, Some(l), None) => (Side::Left, l + 1),
            (_, _, Some(r)) => (Side::Right, r),
            // A deletion with nothing left around it: anywhere.
            (_, None, None) if !typed => (Side::Right, 0),
            (_, None, None) => return Err(Reason::Neighbours),
        };
        Ok(self.text_place(p, lo, lo, Some(side), |i| pairs.of(i)))
    }

    /// On a new transcription.
    fn search_text(&self, r: &Row, a: &Around, p: &TextPlace) -> Result<TextPlace, Reason> {
        let own = [a.reading(), mine(r)];
        let known = known_readings(self.rows, &chain(self.rows, r.id), r);
        let at = self.search(a, &own, &known, Sought::Passage)?;
        let side = match (p.side, at.lo) {
            _ if at.lo < at.hi => None,
            (Some(Side::Right), lo) if lo < self.new.len() => Some(Side::Right),
            (_, 0) if self.new.len() > 0 => Some(Side::Right),
            _ => Some(Side::Left),
        };
        let old: Vec<Cow<str>> = a.words.iter().map(|w| key(&w.own)).collect();
        let pairs: HashMap<usize, usize> = common(&old, &self.new.keys[at.lo..at.hi])
            .into_iter()
            .map(|(i, j)| (p.lo + i, at.lo + j))
            .collect();
        Ok(self.text_place(p, at.lo, at.hi, side, |i| {
            if i + 1 == p.lo {
                at.left
            } else if i == p.hi {
                at.right
            } else {
                pairs.get(&i).copied()
            }
        }))
    }

    /// The place `lo..hi` for a row that was at `p`; `to` says which word a
    /// base word is on the new run.
    fn text_place(
        &self,
        p: &TextPlace,
        lo: usize,
        hi: usize,
        side: Option<Side>,
        to: impl Fn(usize) -> Option<usize>,
    ) -> TextPlace {
        // Without a partner of its own, the lead is the first word covered, or
        // in a gap the neighbour it stands beside.
        let lead = match p.lead {
            Name::Base(i) => Name::Base(to(i).unwrap_or(match side {
                Some(Side::Left) => lo.saturating_sub(1),
                _ => lo,
            })),
            typed => typed,
        };
        // Words kept by name: only inside the place, and each only once.
        let mut kept: Vec<(u32, usize)> = Vec::new();
        for &(k, i) in &p.kept {
            let here = to(i).filter(|j| (lo..hi).contains(j));
            if let Some(j) = here.filter(|j| kept.iter().all(|(_, other)| other != j)) {
                kept.push((k, j));
            }
        }
        TextPlace {
            run: self.new.run.id,
            lo,
            hi,
            side,
            lead,
            kept,
            around: self.new.run.around(lo, hi),
            last: None,
        }
    }

    // ---- moves

    /// From end to end. Each end is looked for from the oldest passage, and
    /// from the one on the run shown only if it is not found there: words that
    /// were not heard on a run between do not make the move shorter for good.
    fn carry_move(&self, m: &Move, p: &MovePlace, lost: bool, shift: i64) -> Place {
        let last = p.last.clone().map(|a| a.moved(shift));
        let around = p.around.clone().map(|a| a.moved(shift));
        let (newer, missing) = match (&self.way, &around) {
            (Way::Pairs(pairs), _) if !lost => (pairs.ends(p.lo, p.hi), Reason::Words),
            (_, Some(a)) => (self.search_ends(a), Reason::Ends),
            (_, None) if last.is_some() => ([None, None], Reason::Ends),
            (_, None) => ([None, None], Reason::Words),
        };
        let oldest = last.as_ref().map_or(newer, |a| self.search_ends(a));
        let aligned = || last.iter().chain(&around).flat_map(|a| self.align(a));
        let got = match (oldest[0].or(newer[0]), oldest[1].or(newer[1])) {
            (Some(s), Some(e)) => self.move_place(m, s.lo, e.hi),
            // With one end found it reaches to the last word that aligns.
            (Some(s), None) => {
                let hi = aligned().filter(|j| *j >= s.lo).map(|j| j + 1).max();
                self.move_place(m, s.lo, hi.unwrap_or(s.hi).max(s.hi))
            }
            (None, Some(e)) => {
                let lo = aligned().filter(|j| *j < e.hi).min();
                self.move_place(m, lo.unwrap_or(e.lo).min(e.lo), e.hi)
            }
            (None, None) => self.typed_only(m, missing),
        };
        match got {
            Ok(mut place) => {
                let whole = oldest.iter().all(|e| e.is_some_and(|e| e.itself));
                if place.lo == place.hi || !whole {
                    place.last = last.or(around);
                }
                Place::Move(place)
            }
            Err(reason) => Place::None(NoPlace {
                reason,
                last: Some(Box::new(Place::Move(MovePlace {
                    around,
                    last,
                    ..p.clone()
                }))),
            }),
        }
    }

    /// The first and the last word of a passage, each looked for as a passage
    /// of that one word would be.
    fn search_ends(&self, a: &Around) -> [Option<End>; 2] {
        let Some(last) = a.words.len().checked_sub(1) else {
            return [None, None];
        };
        [0, last].map(|k| {
            let left = a.left.iter().chain(&a.words[..k]);
            let right = a.words[k + 1..].iter().chain(&a.right);
            let one = Around {
                left: left
                    .skip((a.left.len() + k).saturating_sub(CONTEXT))
                    .cloned()
                    .collect(),
                words: vec![a.words[k].clone()],
                right: right.take(CONTEXT).cloned().collect(),
            };
            let own = [vec![key(&a.words[k].own).into_owned()]];
            let at = self.search(&one, &own, &[], Sought::Passage).ok()?;
            Some(End {
                lo: at.lo,
                hi: at.hi,
                itself: self.new.keys[at.lo..at.hi] == own[0],
            })
        })
    }

    /// All words between the two ends, but those where the model hears
    /// somebody the move did not take them from.
    fn move_place(&self, m: &Move, lo: usize, hi: usize) -> Result<MovePlace, Reason> {
        if lo >= hi {
            return self.typed_only(m, Reason::Words);
        }
        let takes = |p: Person| p == m.from || p == m.to || m.who.contains(&p);
        let out: Vec<usize> = (lo..hi)
            .filter(|&i| !takes(self.new.run.heard(i)))
            .collect();
        if out.len() == hi - lo {
            return self.typed_only(m, Reason::Speaker);
        }
        Ok(MovePlace {
            run: self.new.run.id,
            lo,
            hi,
            out,
            around: Some(self.new.run.around(lo, hi)),
            last: None,
        })
    }

    /// None of its base words is here. If it moved typed words too, it still
    /// moves those.
    fn typed_only(&self, m: &Move, reason: Reason) -> Result<MovePlace, Reason> {
        if m.typed.is_empty() {
            Err(reason)
        } else {
            Ok(MovePlace::without_words(self.new.run.id))
        }
    }

    /// The words of the new run that are words of the place: equal ones in
    /// order, each within [`LIMIT_MS`] of its time.
    fn align(&self, a: &Around) -> Vec<usize> {
        let (Some(first), Some(last)) = (a.words.first(), a.words.last()) else {
            return Vec::new();
        };
        struct Timed<'t>(Cow<'t, str>, i64);
        impl PartialEq for Timed<'_> {
            fn eq(&self, other: &Self) -> bool {
                !self.0.is_empty() && self.0 == other.0 && (self.1 - other.1).abs() <= LIMIT_MS
            }
        }
        let near = self
            .new
            .window(first.start_ms - LIMIT_MS, last.start_ms + LIMIT_MS);
        let old: Vec<Timed> = a
            .words
            .iter()
            .map(|w| Timed(key(&w.own), w.start_ms))
            .collect();
        let new: Vec<Timed> = near
            .clone()
            .map(|j| Timed(Cow::Borrowed(self.new.keys[j].as_ref()), self.new.start(j)))
            .collect();
        longest(&old, &new)
            .into_iter()
            .map(|j| near.start + j)
            .collect()
    }

    // ---- splits and joins

    fn carry_cut(&self, r: &Row, p: &CutPlace, lost: bool, shift: i64) -> Place {
        let around = p.around.clone().moved(shift);
        let got = match &self.way {
            Way::Pairs(pairs) if !lost => match (p.left, p.right) {
                (Some(left), Some(right)) => self.pair_cut(r, p, left, right, pairs),
                _ => self.search_cut(r, &around, p),
            },
            _ => self.search_cut(r, &around, p),
        };
        got.map_or_else(
            |reason| {
                Place::None(NoPlace {
                    reason,
                    last: Some(Box::new(Place::Cut(CutPlace {
                        around,
                        ..p.clone()
                    }))),
                })
            },
            Place::Cut,
        )
    }

    /// A split stands before its word, or if that is gone after the word
    /// before it. A join needs both.
    fn pair_cut(
        &self,
        r: &Row,
        p: &CutPlace,
        left: i64,
        right: i64,
        pairs: &Pairs,
    ) -> Result<CutPlace, Reason> {
        let end = self.new.len() as i64;
        let to = |i: i64| match usize::try_from(i) {
            Err(_) => Some(-1),
            Ok(i) if i >= self.old_len => Some(end),
            Ok(i) => pairs.of(i).map(|j| j as i64),
        };
        let (mut left, mut right) = (to(left), to(right));
        if left.is_some() && left == right {
            // Inside a loop that is one word now.
            return Err(Reason::Words);
        }
        let split = matches!(r.change, Change::Split(_));
        if split && p.word.base().is_some() {
            match (left, right) {
                (None, Some(r)) => left = Some(r - 1),
                (Some(l), None) => right = Some(l + 1),
                _ => {}
            }
        }
        let base = |i: Option<i64>| {
            let i = usize::try_from(i?).ok().filter(|i| *i < self.new.len())?;
            Some(Name::Base(i))
        };
        let beside = |name: Name, i| {
            if name.base().is_some() {
                base(i)
            } else {
                Some(name)
            }
        };
        let word = beside(p.word, right).ok_or(Reason::Words)?;
        let before = match beside(p.before, left) {
            Some(before) => before,
            None if split => p.before,
            None => return Err(Reason::Words),
        };
        let around = match (left, right) {
            (Some(l), Some(r)) => {
                let lo = usize::try_from(l + 1).unwrap_or(0).min(self.new.len());
                let hi = usize::try_from(r).unwrap_or(0).clamp(lo, self.new.len());
                self.new.run.around(lo, hi)
            }
            _ => p.around.clone(),
        };
        Ok(CutPlace {
            run: self.new.run.id,
            before,
            word,
            left,
            right,
            around,
        })
    }

    /// Between the words on both sides. A boundary that rests on typed words
    /// keeps them by name, whether or not its base words are found.
    fn search_cut(&self, r: &Row, a: &Around, p: &CutPlace) -> Result<CutPlace, Reason> {
        let own = [a.reading(), Reading::new()];
        let run = self.new.run.id;
        let sought = match r.change {
            Change::Join(_) => Sought::Join,
            _ => Sought::Split,
        };
        match self.search(a, &own, &[], sought) {
            Ok(at) => {
                // New words between them are of neither side.
                let lo = at.left.map_or(0, |i| i + 1);
                let hi = at.right.unwrap_or(self.new.len());
                Ok(CutPlace {
                    run,
                    before: match (p.before.base(), at.left) {
                        (Some(_), Some(i)) => Name::Base(i),
                        _ => p.before,
                    },
                    word: p.word.base().map_or(p.word, |_| Name::Base(hi)),
                    left: Some(lo as i64 - 1),
                    right: Some(hi as i64),
                    around: self.new.run.around(lo, hi),
                })
            }
            Err(reason) => {
                let is_join = matches!(r.change, Change::Join(_));
                if p.word.base().is_some() || (is_join && p.before.base().is_some()) {
                    return Err(reason);
                }
                Ok(CutPlace {
                    run,
                    before: p.before,
                    word: p.word,
                    left: None,
                    right: None,
                    around: a.clone(),
                })
            }
        }
    }

    // ---- the search

    /// The sure place of a passage on a new transcription.
    ///
    /// `a` is what is known about the old one, on the clock expected here.
    /// `own` are the passage's own words: those it covers now, and mine.
    /// `known` are other readings that are no surprise there: what its rows
    /// replaced where they were made, and readings I kept mine over.
    /// A split or join is looked for between two words. New words stand
    /// between them, or are none of its own.
    fn search(
        &self,
        a: &Around,
        own: &[Reading],
        known: &[Reading],
        sought: Sought,
    ) -> Result<Found, Reason> {
        let is_cut = sought != Sought::Passage;
        let keys = |words: &[AroundWord]| -> Vec<String> {
            words.iter().map(|w| key(&w.own).into_owned()).collect()
        };
        let old = Old {
            left: keys(&a.left),
            words: keys(&a.words),
            right: keys(&a.right),
            // What stands between the words of a cut is nobody's.
            own: if is_cut { &[] } else { own },
        };
        let new = &self.new.keys;
        let around = a
            .left
            .last()
            .into_iter()
            .chain(&a.words)
            .chain(a.right.first());
        let mut times = around.map(|w| w.start_ms);
        let first = times.next().ok_or(Reason::Neighbours)?;
        let last = times.next_back().unwrap_or(first);
        let near = self.new.window(first - WINDOW_MS, last + WINDOW_MS);
        if near.is_empty() {
            return Err(Reason::Neighbours);
        }
        let is_known = |said: &[&str]| {
            let mut all = own.iter().chain(known);
            all.any(|k| same_reading(said, k))
        };

        // How much of the words around it matches, counted from each place
        // outwards, in order.
        let from_left: Vec<&String> = old.left.iter().rev().collect();
        let context_left = |p: usize| {
            let before: Vec<&Cow<str>> = new[p.saturating_sub(AHEAD)..p].iter().rev().collect();
            shared(&from_left, &before)
        };
        let context_right = |p: usize| shared(&old.right, &new[p..(p + AHEAD).min(new.len())]);
        let lefts: Vec<usize> = (near.start..=near.end).map(context_left).collect();
        let rights: Vec<usize> = (near.start..=near.end).map(context_right).collect();

        // A cut whose word is missing stands beside the next word out only if
        // both were said without a pause: else the word can have been all of
        // its line, and that line is gone.
        let close = |x: Option<&AroundWord>, y: Option<&AroundWord>| {
            x.zip(y)
                .is_some_and(|(x, y)| (x.start_ms - y.start_ms).abs() <= NEXT_MS)
        };
        let in_line = (
            close(a.left.last(), a.left.iter().nth_back(1)),
            close(a.right.first(), a.right.get(1)),
        );

        let mut places: Vec<Candidate> = Vec::new();
        for lo in near.start..=near.end {
            let mut said: Vec<&str> = Vec::new();
            for hi in lo..=near.end {
                if hi > lo && !new[hi - 1].is_empty() {
                    said.push(&new[hi - 1]);
                }
                let known_here = is_known(&said);
                if is_cut && lo < hi && !known_here {
                    continue;
                }
                // Its own words are there: they are the place, and new words
                // beside them are not part of it. New ones at a split or join
                // are counted on its right.
                let is_own = known_here && own.iter().any(|k| same_reading(&said, k));
                let far = if is_cut {
                    (0, if lo == hi { BESIDE } else { 0 })
                } else if is_own && !old.words.is_empty() && !said.is_empty() {
                    (BESIDE, BESIDE)
                } else {
                    (0, 0)
                };
                let (left, right) = (old.left_of(new, lo, far.0), old.right_of(new, hi, far.1));
                let both = left.is_some() && right.is_some() && old.has_neighbours();
                if !both {
                    // One neighbour may be missing if the passage's words
                    // match and the next word out does too; both may be the
                    // edge of the channel if the words match.
                    let matches = is_cut || (!old.words.is_empty() && lo < hi && known_here);
                    let enough = match (left, right) {
                        (Some(_), Some(_)) => true,
                        (None, Some(0)) => old.next_left(new, lo) && (!is_cut || in_line.0),
                        (Some(0), None) => old.next_right(new, hi) && (!is_cut || in_line.1),
                        _ => false,
                    };
                    if !matches || !enough {
                        continue;
                    }
                }
                let mut off = Vec::with_capacity(3);
                if let (Some(d), Some(w)) = (left, a.left.last()) {
                    off.push(self.new.start(lo - 1 - d) - w.start_ms);
                }
                if let (Some(d), Some(w)) = (right, a.right.first()) {
                    off.push(self.new.start(hi + d) - w.start_ms);
                }
                if let Some(w) = a
                    .words
                    .first()
                    .filter(|_| lo < hi && new[lo] == old.words[0])
                {
                    off.push(self.new.start(lo) - w.start_ms);
                }
                let context = lefts[lo - near.start] + rights[hi - near.start];
                let direct = usize::from(left.is_some() && !old.left.is_empty())
                    + usize::from(right.is_some() && !old.right.is_empty());
                let words = own.iter().chain(known).map(|k| shared(k, &said)).max();
                places.push(Candidate {
                    lo,
                    hi,
                    left,
                    right,
                    known: known_here,
                    score: context + words.unwrap_or(0),
                    off: off.iter().map(|ms| ms.abs()).sum(),
                    both,
                    enough: known_here || context >= MORE_WORDS + direct,
                    // Models do not agree when a line after a pause begins:
                    // one of the words beside a join is enough. At a split
                    // the words to move would begin behind it.
                    timely: if sought == Sought::Join {
                        off.iter().any(|ms| ms.abs() <= LIMIT_MS)
                    } else {
                        off.iter().all(|ms| ms.abs() <= LIMIT_MS)
                    },
                });
            }
        }
        if places.is_empty() {
            return Err(Reason::Neighbours);
        }
        let timely = places.iter().filter(|p| p.timely);
        let best = timely.max_by_key(|p| p.rank()).ok_or(Reason::Time)?;
        if !best.enough {
            return Err(Reason::Context);
        }
        // No other place may fit as well, give or take one word.
        let rival = |p: &&Candidate| p.both && !best.overlaps(p) && p.score + 1 >= best.score;
        if places.iter().any(|p| rival(&p)) {
            return Err(Reason::Second);
        }
        // Repeated words must be repeated equally often. Where the model says
        // a reading that is no surprise, the passage counts with its old words.
        let (lo, hi) = (best.lo, best.hi);
        let said: Vec<&str> = if best.known {
            strs(&old.words)
        } else {
            let said = new[lo..hi].iter().map(|k| k.as_ref());
            said.filter(|k| !k.is_empty()).collect()
        };
        let from = hi + best.right.filter(|_| is_cut).unwrap_or(0);
        let before = strs(&new[lo.saturating_sub(CONTEXT)..lo]);
        let after = strs(&new[from..(from + CONTEXT).min(new.len())]);
        let was = repeats(&strs(&old.left), &strs(&old.words), &strs(&old.right));
        if was != repeats(&before, &said, &after) {
            return Err(Reason::Repeats);
        }
        // A neighbour that was not found is taken to be the next word.
        let left = lo.checked_sub(1 + best.left.unwrap_or(0));
        let right = Some(hi + best.right.unwrap_or(0)).filter(|i| *i < new.len());
        Ok(Found {
            lo,
            hi,
            left,
            right,
        })
    }
}

/// What is looked for.
#[derive(Clone, Copy, PartialEq)]
enum Sought {
    /// Words, or the gap where some were.
    Passage,
    Split,
    Join,
}

/// A sure place, and the words beside it; `None`: the edge of the channel.
struct Found {
    lo: usize,
    hi: usize,
    left: Option<usize>,
    right: Option<usize>,
}

/// Where an end word of a moved passage is.
#[derive(Clone, Copy)]
struct End {
    lo: usize,
    hi: usize,
    /// It is that word, not what is heard in its place now.
    itself: bool,
}

/// The words of the old place as they are compared.
struct Old<'r> {
    left: Vec<String>,
    words: Vec<String>,
    right: Vec<String>,
    own: &'r [Reading],
}

impl Old<'_> {
    fn has_neighbours(&self) -> bool {
        !self.left.is_empty() || !self.right.is_empty()
    }

    /// How many words stand between place `p` and the left neighbour: none, or
    /// up to `far` new ones. The start of the channel is a neighbour too.
    fn left_of(&self, new: &[Cow<str>], p: usize, far: usize) -> Option<usize> {
        (0..=far.min(p)).find(|&d| {
            let there = match self.left.last() {
                Some(w) => d < p && is(new, p - 1 - d, w),
                None => p == d,
            };
            there && self.are_new(&new[p - d..p])
        })
    }

    fn right_of(&self, new: &[Cow<str>], p: usize, far: usize) -> Option<usize> {
        (0..=far.min(new.len() - p)).find(|&d| {
            let there = match self.right.first() {
                Some(w) => is(new, p + d, w),
                None => p + d == new.len(),
            };
            there && self.are_new(&new[p..p + d])
        })
    }

    /// New words are none of the passage's own and none of its neighbours.
    fn are_new(&self, words: &[Cow<str>]) -> bool {
        let beside = [self.left.last(), self.right.first()];
        words.iter().all(|w| {
            let mut old = self
                .own
                .iter()
                .flatten()
                .chain(beside.into_iter().flatten());
            old.all(|o| o != w)
        })
    }

    /// The direct neighbour is missing, or is another word: whether the next
    /// one out stands before place `p`.
    fn next_left(&self, new: &[Cow<str>], p: usize) -> bool {
        let next = self.left.len().checked_sub(2).map(|n| &self.left[n]);
        next.is_some_and(|w| (1..=2).any(|d| p >= d && is(new, p - d, w)))
    }

    fn next_right(&self, new: &[Cow<str>], p: usize) -> bool {
        let next = self.right.get(1);
        next.is_some_and(|w| is(new, p, w) || is(new, p + 1, w))
    }
}

fn strs<T: AsRef<str>>(words: &[T]) -> Vec<&str> {
    words.iter().map(AsRef::as_ref).collect()
}

/// Whether word `i` is `w`, and there is something to compare.
fn is(new: &[Cow<str>], i: usize, w: &str) -> bool {
    !w.is_empty() && new.get(i).is_some_and(|k| k == w)
}

/// How many words two lists share, in order.
fn shared<A: AsRef<str>, B: AsRef<str>>(a: &[A], b: &[B]) -> usize {
    let mut best = vec![0; b.len() + 1];
    for x in a {
        let mut diagonal = 0;
        for (j, y) in b.iter().enumerate() {
            let above = best[j + 1];
            best[j + 1] = if x.as_ref() == y.as_ref() {
                diagonal + 1
            } else {
                above.max(best[j])
            };
            diagonal = above;
        }
    }
    best[b.len()]
}

/// A place where the passage could be.
struct Candidate {
    lo: usize,
    hi: usize,
    /// New words between it and its neighbours; `None`: not found.
    left: Option<usize>,
    right: Option<usize>,
    known: bool,
    /// Words that match, around it and in it.
    score: usize,
    /// Milliseconds from the expected time, all together.
    off: i64,
    both: bool,
    /// Enough matches around it for what the model says there.
    enough: bool,
    timely: bool,
}

impl Candidate {
    /// The best place is the greatest: a reading that is no surprise, then the
    /// most matching words, then the fewest new ones beside it, then the
    /// nearest in time, then the first and shortest.
    fn rank(&self) -> impl Ord {
        use std::cmp::Reverse;
        let beside = self.left.unwrap_or(0) + self.right.unwrap_or(0);
        (
            self.known,
            self.score,
            Reverse(beside),
            Reverse(self.off),
            Reverse(self.lo),
            Reverse(self.hi),
        )
    }

    /// Places that overlap are the same place; a gap also with what touches it.
    fn overlaps(&self, other: &Candidate) -> bool {
        if self.lo < self.hi && other.lo < other.hi {
            other.lo < self.hi && self.lo < other.hi
        } else {
            other.lo <= self.hi && self.lo <= other.hi
        }
    }
}

/// How often a word or phrase that touches `words` or a direct neighbour is
/// repeated: for each length of the phrase, the longest repetition.
fn repeats(left: &[&str], words: &[&str], right: &[&str]) -> [usize; PHRASE] {
    let keys: Vec<&str> = [left, words, right].concat();
    let (from, to) = (left.len(), left.len() + words.len());
    let mut out = [0; PHRASE];
    for (n, best) in (1..).zip(&mut out) {
        let mut i = 0;
        while i + n < keys.len() {
            let mut j = i;
            while j + n < keys.len() && !keys[j].is_empty() && keys[j] == keys[j + n] {
                j += 1;
            }
            if j > i {
                // `keys[i..j + n]` repeats every `n` words.
                if j - i >= n && i <= to && j + n >= from {
                    *best = (*best).max((j - i + n) / n);
                }
                i = j;
            }
            i += 1;
        }
    }
    out
}

/// The words of `b` that are shared, as many as possible, the earlier of
/// equal ones.
fn longest<T: PartialEq>(a: &[T], b: &[T]) -> Vec<usize> {
    let (n, m) = (a.len(), b.len());
    let mut best = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            let pair = if a[i] == b[j] {
                best[i + 1][j + 1] + 1
            } else {
                0
            };
            best[i][j] = best[i + 1][j].max(best[i][j + 1]).max(pair);
        }
    }
    let (mut out, mut i, mut j) = (Vec::new(), 0, 0);
    while i < n && j < m {
        if a[i] == b[j] && best[i][j] == best[i + 1][j + 1] + 1 {
            out.push(j);
            (i, j) = (i + 1, j + 1);
        } else if best[i + 1][j] >= best[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// The new clock minus the old one: the median over the sequences of three
/// words that stand once within [`WINDOW_MS`] on the new run, 0 with too few
/// of them.
fn channel_shift(old: &Keyed, new: &Keyed) -> i64 {
    let mut at: HashMap<[&str; 3], Vec<i64>> = HashMap::new();
    for (j, w) in new.keys.windows(3).enumerate() {
        let three = [w[0].as_ref(), w[1].as_ref(), w[2].as_ref()];
        at.entry(three).or_default().push(new.start(j));
    }
    for starts in at.values_mut() {
        starts.sort_unstable();
    }
    let mut shifts = Vec::new();
    for (i, w) in old.keys.windows(3).enumerate() {
        let three = [w[0].as_ref(), w[1].as_ref(), w[2].as_ref()];
        let Some(starts) = at.get(&three).filter(|_| !three.contains(&"")) else {
            continue;
        };
        let start = old.start(i);
        let from = starts.partition_point(|t| *t < start - WINDOW_MS);
        let to = starts.partition_point(|t| *t <= start + WINDOW_MS);
        if to == from + 1 {
            shifts.push(starts[from] - start);
        }
    }
    shifts.sort_unstable();
    if shifts.len() < MIN_SHIFT {
        return 0;
    }
    shifts[(shifts.len() - 1) / 2]
}

/// Which word of the new run is which one of the old run, on runs of one
/// transcription: words pair in order by start time and the model's own text.
struct Pairs {
    /// The partner of each old word. A word that went with a collapsed loop
    /// has the one that was kept.
    to: Vec<Option<usize>>,
    /// How many old words have this new one.
    shared: Vec<u32>,
}

impl Pairs {
    fn new(old: &Keyed, new: &Keyed) -> Self {
        let mut at: HashMap<(i64, &str), VecDeque<usize>> = HashMap::new();
        for (j, k) in new.keys.iter().enumerate() {
            let word = (new.start(j), k.as_ref());
            at.entry(word).or_default().push_back(j);
        }
        let mut to = vec![None; old.len()];
        let mut from = 0;
        for (i, k) in old.keys.iter().enumerate() {
            let Some(there) = at.get_mut(&(old.start(i), k.as_ref())) else {
                continue;
            };
            while there.front().is_some_and(|j| *j < from) {
                there.pop_front();
            }
            if let Some(j) = there.pop_front() {
                to[i] = Some(j);
                from = j + 1;
            }
        }
        for i in 1..to.len() {
            if to[i].is_none() && !old.keys[i].is_empty() && old.keys[i] == old.keys[i - 1] {
                to[i] = to[i - 1];
            }
        }
        let mut shared = vec![0; new.len()];
        for j in to.iter().flatten() {
            shared[*j] += 1;
        }
        Self { to, shared }
    }

    fn of(&self, i: usize) -> Option<usize> {
        self.to.get(i).copied().flatten()
    }

    /// The ends of the words `lo..hi`: the first and the last that has a
    /// partner. A word that went with a loop is not there itself.
    fn ends(&self, lo: usize, hi: usize) -> [Option<End>; 2] {
        let found = self.covered(lo, hi);
        let is_kept = |i: usize| i == 0 || self.of(i) != self.of(i - 1);
        [(found.first(), lo), (found.last(), hi.saturating_sub(1))].map(|(j, i)| {
            j.map(|&j| End {
                lo: j,
                hi: j + 1,
                itself: self.of(i).is_some() && is_kept(i),
            })
        })
    }

    /// The partners of the words `lo..hi`, ascending. One that also stands for
    /// a word outside belongs to that.
    fn covered(&self, lo: usize, hi: usize) -> Vec<usize> {
        let mut inside: HashMap<usize, u32> = HashMap::new();
        for j in (lo..hi.min(self.to.len())).filter_map(|i| self.of(i)) {
            *inside.entry(j).or_default() += 1;
        }
        let own = inside.into_iter().filter(|(j, n)| self.shared[*j] == *n);
        let mut out: Vec<usize> = own.map(|(j, _)| j).collect();
        out.sort_unstable();
        out
    }
}
