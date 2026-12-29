//! Who the speakers of a run are (docs/plans/22, section 6): which persons of
//! the run shown until now the new one has ([`Cast`]), and the names that have
//! no speaker there: listed, given to one, dismissed.
//!
//! Who is who is decided in `corrections::people`. Here the persons are
//! looked up, and every speaker of a run is written as its person is by now.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Range;

use super::commands::{
    is_row_of, key_of, looked_at, made_by_user, merged_or_not, not_them, stored_base, write_people,
    Heard, Lines, People,
};
use super::corrections::{CorrectionBackend, GivenName, Identity, RunRow, SpeakerRow};
use super::sqlite::now_ms;
use super::{StoreError, StoreResult};
use crate::corrections::people::{find_people, Found, How, Known};
use crate::corrections::{Base, BaseChannel, Person, SpeakerKey};
use crate::types::{Channel, MeetingId, RunId, SpeakerId};
use crate::views::UnresolvedName;

// ---- the speakers of the new run ---------------------------------------------

/// The speakers of a run that is about to be shown. They are the
/// [`People::speakers`]; a new one has the id 0 until it is written.
#[derive(Default)]
pub(super) struct Cast {
    /// How many of them are stored.
    stored: usize,
    /// Whom each one is merged into, by number.
    merged: Vec<Option<usize>>,
    /// (speaker of the run shown until now, number here).
    matched: Vec<(SpeakerId, usize)>,
    pub shift_ms: BTreeMap<Channel, i64>,
}

/// The speakers of a run, and what the models heard there.
#[derive(Clone, Copy)]
pub(super) struct Seen<'a> {
    pub rows: &'a [SpeakerRow],
    pub heard: &'a Heard,
    /// Who is found by it can be sure. Not on an older run than the one shown,
    /// nor by lines that are not what the models heard.
    pub is_sure: bool,
}

impl Cast {
    pub fn new(people: &People) -> Self {
        let rows = &people.speakers;
        let number = |id| rows.iter().position(|s| s.speaker.id == id);
        let merged = |s: &SpeakerRow| s.speaker.merged_into.and_then(number);
        Self {
            stored: rows.len(),
            merged: rows.iter().map(merged).collect(),
            ..Self::default()
        }
    }

    /// On a run of the same transcription as the one shown, `shown`: every
    /// speaker is who has their label there, with all the user did to them.
    /// One the run shown does not have ("me", when echo words come back) is
    /// looked for on the `earlier` runs of the transcription, latest first.
    pub fn same(
        &mut self,
        people: &mut People,
        run: RunId,
        shown: &[SpeakerRow],
        earlier: &[Vec<SpeakerRow>],
    ) {
        let runs: Vec<&[SpeakerRow]> = std::iter::once(shown)
            .chain(earlier.iter().map(Vec::as_slice))
            .collect();
        // A speaker that has a person was shown before and keeps them.
        let like = |row: &SpeakerRow, s: &SpeakerRow| match row.person {
            Some(_) => s.person == row.person,
            None => is_row_of(s, &key_of(row)),
        };
        let mut sources: Vec<Option<(usize, SpeakerRow)>> = Vec::new();
        for row in &people.speakers {
            let looked_at = if row.person.is_some() { 1 } else { runs.len() };
            let mut found = runs[..looked_at].iter().enumerate();
            sources.push(found.find_map(|(n, rows)| {
                let s = rows.iter().find(|s| like(row, s))?;
                Some((n, s.clone()))
            }));
        }
        let mut here: HashSet<i64> = people.speakers.iter().filter_map(|s| s.person).collect();
        // A row that was only made for moves comes after the one that was heard.
        let mut order: Vec<usize> = (0..sources.len()).collect();
        order.sort_by_key(|&x| made_by_user(&people.speakers[x].speaker));
        for x in order {
            let Some((n, from)) = &sources[x] else {
                continue;
            };
            if people.speakers[x].person.is_none() {
                let person = people.person_for(from);
                people.speakers[x].person = Some(if here.insert(person) {
                    person
                } else {
                    people.twin(person)
                });
            }
            copy_marks(from, &mut people.speakers[x]);
            if *n == 0 {
                self.matched.push((from.speaker.id, x));
            }
        }
        // Speakers the user made stay on offer, also without a line.
        for s in shown.iter().filter(|s| made_by_user(&s.speaker)) {
            let person = people.person_for(s);
            if here.insert(person) {
                self.add(people, run, s);
                sources.push(Some((0, s.clone())));
            }
        }
        // Merges are those of the run shown.
        for (x, source) in sources.iter().enumerate() {
            let Some((n, from)) = source else {
                continue;
            };
            let root = from.speaker.merged_into;
            let root = root.and_then(|id| runs[*n].iter().find(|s| s.speaker.id == id));
            self.merged[x] = root.map(|root| {
                let is_root = |s: &SpeakerRow| match root.person {
                    Some(_) => s.person == root.person,
                    None => is_row_of(s, &key_of(root)),
                };
                let there = people.speakers.iter().position(is_root);
                there.unwrap_or_else(|| self.add(people, run, root))
            });
        }
        self.flatten();
    }

    /// Adds a speaker of another run to this one.
    fn add(&mut self, people: &mut People, run: RunId, s: &SpeakerRow) -> usize {
        let person = people.person_for(s);
        let mut row = people.new_row(Person(person), run, s.speaker.meeting_id, s.speaker.channel);
        let is_taken = |r: &SpeakerRow| is_row_of(r, &key_of(s));
        if made_by_user(&s.speaker) && !people.speakers.iter().any(is_taken) {
            row.speaker.engine_label.clone_from(&s.speaker.engine_label);
        }
        copy_marks(s, &mut row);
        people.speakers.push(row);
        self.merged.push(None);
        people.speakers.len() - 1
    }

    /// Chains of merges stay one level deep.
    fn flatten(&mut self) {
        for x in 0..self.merged.len() {
            let mut root = self.merged[x];
            for _ in 0..self.merged.len() {
                match root.and_then(|r| self.merged[r]) {
                    Some(next) => root = Some(next),
                    None => break,
                }
            }
            self.merged[x] = root.filter(|r| *r != x);
        }
    }

    /// On another transcription than the one shown, `old`: people are found by
    /// when they talk. `left_out` are words that say nothing about it, and
    /// `unsure` the times whose name anchors are forgotten, both because lines
    /// were moved there before anybody recorded who the model had heard.
    pub fn other(
        &mut self,
        people: &mut People,
        old: Seen,
        left_out: Vec<(Channel, Range<usize>)>,
        unsure: &[(Channel, i64, i64)],
        new: &Base,
    ) {
        let on_new: BTreeSet<Person> = here(people);
        let is_here = |person| on_new.contains(&person);
        let mut look = Look::new(people, old, is_here, |person| !is_here(person));
        look.left_out.extend(left_out);
        for (k, s) in look.known.iter_mut().zip(&mut look.who) {
            let is_unsure = |(from, to): (i64, i64)| {
                let mut moved = unsure.iter().filter(|m| m.0 == s.speaker.channel);
                moved.any(|m| m.1 < to && from < m.2)
            };
            if k.anchor.is_some_and(is_unsure) {
                k.anchor = None;
                let s = &mut *s;
                (s.speaker.name_anchor_start_ms, s.speaker.name_anchor_end_ms) = (None, None);
                people.linked.push(s.clone());
            }
        }
        let at = rows_of(people, new);
        let found = look.find(old, new, &self.open(people, &at));
        for (&x, review) in at.iter().zip(&found.review) {
            // On a run that was shown before they have been looked at.
            let s = &mut people.speakers[x];
            s.speaker.needs_review |= s.person.is_none() && *review;
        }
        self.settle(people, &look, &found, &at);
        let pairs = found.overlap.iter();
        self.matched = pairs
            .map(|&(a, x)| (look.who[a].speaker.id, at[x]))
            .collect();
        self.shift_ms = found.shift_ms;
    }

    /// Looks for `missing` once more, on the last run that has their words, and
    /// for the voices of all who were merged into them there. `left_out`: see
    /// [`Cast::other`].
    pub fn again(
        &mut self,
        people: &mut People,
        old: Seen,
        missing: &BTreeSet<Person>,
        left_out: Vec<(Channel, Range<usize>)>,
        new: &Base,
    ) {
        let on_new = here(people);
        let is_here = |person| on_new.contains(&person);
        let mut look = Look::new(people, old, is_here, |person| missing.contains(&person));
        look.left_out.extend(left_out);
        // Whoever was merged into one of them speaks for them.
        for n in 0..look.known.len() {
            if let Some(root) = look.known[n].merged_into {
                look.known[n].wanted |= look.known[root].wanted;
            }
        }
        let at = rows_of(people, new);
        let mut found = look.find(old, new, &self.open(people, &at));
        // Most of what they said is somebody else's now: they are one.
        found.beside.retain(|&(_, x)| found.how[x] >= How::Half);
        self.settle(people, &look, &found, &at);
    }

    /// Which of the speakers `at` can still be somebody. No name of somebody
    /// else is touched. One the user merged into another speaker shows none.
    fn open(&self, people: &People, at: &[usize]) -> Vec<bool> {
        let person = |x: usize| people.speakers[x].person;
        let is_free = |x: usize| person(x).is_none_or(|p| is_nameless(people, p));
        let is_open = |x: &usize| self.merged[*x].is_none() && is_free(*x);
        at.iter().map(is_open).collect()
    }

    /// Gives the speakers the persons that were found. `at` are the numbers of
    /// the new speakers as `found` counts them.
    ///
    /// A name the user should look at is a guess: the speaker has a person of
    /// their own, who is the named one until the user says otherwise.
    fn settle(&mut self, people: &mut People, look: &Look, found: &Found, at: &[usize]) {
        let who = &look.who;
        for &(a, x) in &found.people {
            let person = people.person_for(&who[a]);
            let is_named = people.look(person).0.is_some();
            // Whoever is there already says nothing about being the same one.
            let is_guess = is_named && (found.review[x] || people.speakers[at[x]].person.is_some());
            if people.speakers[at[x]].person.is_none() {
                let global_id = who[a].speaker.global_id;
                people.speakers[at[x]].speaker.global_id = global_id;
            }
            if is_guess {
                self.guess(people, person, at[x]);
            } else {
                people.speakers[at[x]].person.get_or_insert(person);
            }
            // Nobody has looked since.
            let s = &mut people.speakers[at[x]].speaker;
            s.needs_review |= is_named && who[a].speaker.needs_review;
        }
        for (&x, &(from, to)) in &found.anchors {
            let s = &mut people.speakers[at[x]].speaker;
            (s.name_anchor_start_ms, s.name_anchor_end_ms) = (Some(from), Some(to));
        }
        // Whoever the others were merged into takes the place of one of them,
        // if one is that person now. Each one who is here keeps their own.
        let is_merged = |&&(a, _): &&(usize, usize)| look.known[a].merged_into.is_some();
        let (merged, roots): (Vec<_>, Vec<_>) = found.beside.iter().partition(is_merged);
        for &(a, x) in merged.into_iter().chain(roots) {
            self.beside(people, look, a, at[x], found.how[x] == How::Sure);
        }
        self.flatten();
    }

    /// The speaker `x` may be `person`.
    fn guess(&self, people: &mut People, person: i64, x: usize) {
        let row = people.speakers[x].clone();
        let own = people.person_for(&row);
        people.speakers[x].person = Some(own);
        people.speakers[x].speaker.needs_review = true;
        people.join(people.now(person), people.now(own), true);
    }

    /// One of those the user merged talks at `x`, and somebody else is the
    /// person they are together. If both were found for sure they are merged
    /// again. If not, somebody else's words could disappear under the name: then
    /// `x` stays a speaker, and has the name and the colour the merged ones show
    /// together as a guess.
    fn beside(&mut self, people: &mut People, look: &Look, voice: usize, x: usize, is_sure: bool) {
        let root = look.known[voice].merged_into.unwrap_or(voice);
        let own = people.person_for(&look.who[root]);
        let person = people.now(own);
        let is_them = |s: &SpeakerRow| s.person.map(|p| people.now(p)) == Some(person);
        let Some(there) = people.speakers.iter().position(is_them) else {
            return;
        };
        // The person can have the place of this one: then this is one of the
        // others.
        let merged = (0..look.who.len()).filter(|b| look.known[*b].merged_into == Some(root));
        let mut all = std::iter::once(voice).chain(merged);
        let is_free = |b: &usize| {
            let own = people.person_of(&look.who[*b]).map(|p| people.now(p));
            own.is_some_and(|p| p != person && people.row(p).is_none())
        };
        let Some(one) = all.find(is_free) else {
            return;
        };
        let one = people.person_for(&look.who[one]);
        let who_is_there = people.speakers[x].person;
        if is_sure && who_is_there.is_none() {
            people.speakers[x].person = Some(one);
            self.merged[x] = Some(there);
            return;
        }
        // A name of their own is not shown, unless the two had none.
        let (shown, has) = (people.said_of(own), people.said_of(one));
        let (name, color) = match shown {
            (GivenName::None, color) => (has.0, has.1.or(color)),
            (name, color) => (name, color.or(has.1)),
        };
        // As a guess it leaves their own name alone: that is what they have when
        // the user takes the two apart.
        if matches!(name, GivenName::Set(_)) {
            self.guess(people, one, x);
        } else if who_is_there.is_none() {
            people.speakers[x].person = Some(one);
            people.speakers[x].speaker.needs_review = true;
        } else {
            return;
        }
        let now = people.now(one).0;
        if let Some(p) = people.all.get_mut(&now) {
            (p.name, p.color) = (name, color);
            people.changed.insert(now);
        }
    }

    /// Writes the speakers: the names and colours of their persons, empty ones
    /// too, and what the switch decided.
    pub fn write(&self, b: &mut dyn CorrectionBackend, people: &mut People) -> StoreResult<()> {
        for x in 0..people.speakers.len() {
            let person = people.speakers[x].person;
            let look = person.map_or((None, None), |p| people.look(p));
            let s = &mut people.speakers[x].speaker;
            (s.display_name, s.color) = look;
            if x >= self.stored {
                s.merged_into = None;
                let id = b.insert_speaker(&people.speakers[x])?;
                people.speakers[x].speaker.id = id;
            }
        }
        for x in 0..people.speakers.len() {
            let root = self.merged[x].map(|r| people.speakers[r].speaker.id);
            people.speakers[x].speaker.merged_into = root;
            let is_new = x >= self.stored && root.is_none();
            if !is_new {
                b.write_speaker(&people.speakers[x])?;
            }
        }
        Ok(())
    }

    /// Who was who, once the speakers are written.
    pub fn matched(&self, people: &People) -> Vec<(SpeakerId, SpeakerId)> {
        let pairs = self.matched.iter();
        pairs
            .map(|&(old, x)| (old, people.speakers[x].speaker.id))
            .collect()
    }

    /// The speakers the run did not have.
    pub fn created(&self, people: &People) -> Vec<SpeakerId> {
        let new = people.speakers.iter().skip(self.stored);
        new.map(|s| s.speaker.id).collect()
    }
}

/// What the user did to a speaker beyond the name and the colour.
fn copy_marks(from: &SpeakerRow, to: &mut SpeakerRow) {
    let (from, to) = (&from.speaker, &mut to.speaker);
    to.global_id = from.global_id;
    to.needs_review = from.needs_review;
    to.name_anchor_start_ms = from.name_anchor_start_ms;
    to.name_anchor_end_ms = from.name_anchor_end_ms;
}

/// The number of the row of every speaker of `base`.
fn rows_of(people: &People, base: &Base) -> Vec<usize> {
    let rows = &people.speakers;
    let row = |k| rows.iter().position(|s| is_row_of(s, k));
    // `People::of_base` has refused a base with a speaker that has none.
    base.speakers.iter().filter_map(row).collect()
}

/// Who the models heard on the run of `people`, and whom one of those was
/// merged into.
fn here(people: &People) -> BTreeSet<Person> {
    let heard = people.speakers.iter().map(|s| &s.speaker);
    let heard = heard.filter(|s| !made_by_user(s));
    let ids = heard.flat_map(|s| [Some(s.id), s.merged_into]).flatten();
    ids.filter_map(|id| people.of(id)).collect()
}

/// Whether somebody else's name may go there by itself.
fn is_nameless(people: &People, person: i64) -> bool {
    let p = people.all.get(&people.now(person).0);
    p.is_none_or(|p| p.name == GivenName::None && p.color.is_none() && !p.by_user)
}

/// The speakers of a run as [`find_people`] wants them.
struct Look {
    known: Vec<Known>,
    who: Vec<SpeakerRow>,
    left_out: Vec<(Channel, Range<usize>)>,
}

impl Look {
    fn new(
        people: &People,
        old: Seen,
        is_here: impl Fn(Person) -> bool,
        wanted: impl Fn(Person) -> bool,
    ) -> Self {
        let base = &old.heard.base;
        let row = |k| old.rows.iter().find(|s| is_row_of(s, k)).cloned();
        let mut who: Vec<SpeakerRow> = base.speakers.iter().filter_map(row).collect();
        // Speakers the user made, but the base does not have, count as those
        // others were merged into.
        for s in old.rows.iter().filter(|s| s.speaker.merged_into.is_some()) {
            let is_root = |r: &&SpeakerRow| Some(r.speaker.id) == s.speaker.merged_into;
            if !who.iter().any(|r| is_root(&r)) {
                who.extend(old.rows.iter().find(is_root).cloned());
            }
        }
        let number = |id| who.iter().position(|r| r.speaker.id == id);
        let mut known: Vec<Known> = Vec::new();
        for s in &who {
            // Only on the kept live transcript of a meeting from before there
            // were persons: nobody is missing there who has none.
            let Some(person) = people.person_of(s) else {
                known.push(Known::default());
                continue;
            };
            let now = people.now(person);
            let is = people.all.get(&now.0);
            let times = (s.speaker.name_anchor_start_ms, s.speaker.name_anchor_end_ms);
            known.push(Known {
                wanted: wanted(now),
                is_here: is_here(now),
                named: is.is_some_and(|p| matches!(p.name, GivenName::Set(_))),
                coloured: is.is_some_and(|p| p.color.is_some()),
                nameless: is_nameless(people, person),
                anchor: match times {
                    (Some(from), Some(to)) if !made_by_user(&s.speaker) => Some((from, to)),
                    _ => None,
                },
                merged_into: s.speaker.merged_into.and_then(number),
            });
        }
        // Two speakers the user said are one person have one name to find a
        // place for: that of the one the other one is.
        let mut named: BTreeSet<Person> = BTreeSet::new();
        for is_main in [true, false] {
            for (k, s) in known.iter_mut().zip(&who) {
                let Some(person) = people.person_of(s) else {
                    continue;
                };
                let now = people.now(person);
                if (now.0 == person) == is_main && k.named {
                    k.named = named.insert(now);
                }
            }
        }
        // Speakers the user made have no talk of their own: what the base has
        // under them is lines that were moved.
        let is_moved = |speaker: usize| made_by_user(&who[speaker].speaker);
        let lines = |c: &BaseChannel| {
            let moved = c.lines.iter().filter(|l| is_moved(l.speaker));
            let words = moved.map(|l| (c.channel, l.words.clone()));
            words.collect::<Vec<_>>()
        };
        Self {
            left_out: base.channels.iter().flat_map(lines).collect(),
            known,
            who,
        }
    }

    fn find(&self, old: Seen, new: &Base, open: &[bool]) -> Found {
        let base = &old.heard.base;
        let mut found = find_people(base, &self.known, &self.left_out, new, open);
        for &(_, x) in found.people.iter().filter(|_| !old.is_sure) {
            found.review[x] = true;
        }
        for how in found.how.iter_mut().filter(|_| !old.is_sure) {
            *how = (*how).min(How::Half);
        }
        found
    }
}

// ---- names without a speaker ---------------------------------------------------

/// What a run says of when somebody talks there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Talk {
    /// Their longest line.
    Line(i64, i64),
    /// Nothing: they were named while recording and have no words in the end.
    Silent,
    /// The run cannot be read.
    Unknown,
}

/// A speaker of a run, and when they talk.
type HeardAs = (SpeakerRow, Talk);

/// The speakers under whom the models heard these persons on `runs`, the
/// latest run first; no more after the first with words, if `last` is all that
/// is asked for.
fn heard_on(
    b: &mut dyn CorrectionBackend,
    people: &People,
    runs: &[RunRow],
    persons: &BTreeSet<Person>,
    last: bool,
) -> StoreResult<BTreeMap<Person, Vec<HeardAs>>> {
    let mut out: BTreeMap<Person, Vec<HeardAs>> = BTreeMap::new();
    let has_words = |on: &Vec<HeardAs>| on.iter().any(|(_, t)| matches!(t, Talk::Line(..)));
    // Whoever was merged into another one goes by that name.
    let mut gone: BTreeSet<Person> = BTreeSet::new();
    for run in runs.iter().rev() {
        let all = b.speakers(run.id)?;
        let is_now = |s: &SpeakerRow| people.person_of(s).map(|p| people.now(p));
        let mut rows: Vec<(Person, &SpeakerRow)> = Vec::new();
        for s in all.iter().filter(|s| !made_by_user(&s.speaker)) {
            let mut person = is_now(s);
            if let Some(root) = s.speaker.merged_into {
                gone.extend(person.filter(|p| !out.contains_key(p)));
                person = all.iter().find(|r| r.speaker.id == root).and_then(is_now);
            }
            let person = person.filter(|p| persons.contains(p) && !gone.contains(p));
            let person = person.filter(|p| !(last && out.get(p).is_some_and(has_words)));
            rows.extend(person.map(|p| (p, s)));
        }
        // Reading a run takes long.
        if rows.is_empty() {
            continue;
        }
        let lines = match talk_on(b, run.id) {
            Err(StoreError::Unreadable(_)) => None,
            lines => Some(lines?),
        };
        for (person, s) in rows {
            let talk = lines.as_ref().map_or(Talk::Unknown, |lines| {
                let own = lines.iter().filter(|(k, ..)| is_row_of(s, k));
                // The first of several.
                let longest = own.min_by_key(|(_, from, to)| (from - to, *from));
                longest.map_or(Talk::Silent, |&(_, from, to)| Talk::Line(from, to))
            });
            out.entry(person).or_default().push((s.clone(), talk));
        }
    }
    Ok(out)
}

/// Who the models heard on a run, line by line.
fn talk_on(b: &mut dyn CorrectionBackend, run: RunId) -> StoreResult<Vec<(SpeakerKey, i64, i64)>> {
    if let Some(base) = stored_base(b, run)? {
        let lines = base.channels.iter().flat_map(|c| &c.lines);
        let lines = lines.filter(|l| !l.words.is_empty());
        let of = |s: usize| base.speakers[s].clone();
        return Ok(lines
            .map(|l| (of(l.speaker), l.start_ms, l.end_ms))
            .collect());
    }
    let speakers = b.speakers(run)?;
    let key = |id| speakers.iter().find(|s| s.speaker.id == id).map(key_of);
    let lines = b.lines(run)?.into_iter();
    let lines = lines.filter_map(|l| Some((key(l.speaker)?, l.start_ms, l.end_ms)));
    Ok(lines.collect())
}

/// Somebody with a name whom nobody is on a run.
struct Unresolved {
    person: Person,
    name: String,
    /// See [`heard_on`]; never empty.
    on: Vec<HeardAs>,
}

/// The named persons the models heard on `runs` and who are not one of
/// `people.speakers`.
fn unresolved(
    b: &mut dyn CorrectionBackend,
    people: &People,
    runs: &[RunRow],
    last: bool,
) -> StoreResult<Vec<Unresolved>> {
    let here = here(people);
    let missing = people.all.values().filter(|p| is_missing(p, &here));
    let missing: BTreeSet<Person> = missing.map(|p| Person(p.id)).collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let on = heard_on(b, people, runs, &missing, last)?;
    let named = |(person, on): (Person, Vec<HeardAs>)| {
        let (name, _) = people.look(person.0);
        Some(Unresolved {
            person,
            name: name?,
            on,
        })
    };
    Ok(on.into_iter().filter_map(named).collect())
}

/// Whether a person has a name the user still waits for; `here` are those on
/// the run.
fn is_missing(p: &Identity, here: &BTreeSet<Person>) -> bool {
    matches!(p.name, GivenName::Set(_))
        && p.same_as.is_none()
        && p.dismissed_at.is_none()
        && !here.contains(&Person(p.id))
}

/// The names nobody has on the run shown, whose speakers are those of
/// `people`.
pub(super) fn unresolved_names(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &People,
) -> StoreResult<Vec<UnresolvedName>> {
    let runs = b.runs(meeting)?;
    let mut all = unresolved(b, people, &runs, true)?;
    // A name was given to somebody the user made, whom no model hears. That is
    // the answer for this run.
    let is_given = |p: &Unresolved| {
        let is_made = people.all.get(&p.person.0).is_some_and(|p| p.by_user);
        let mut others = people.all.values();
        is_made
            && people.row(p.person).is_some()
            && others.any(|o| o.same_as == Some(p.person.0) && !o.is_guess)
    };
    all.retain(|p| !is_given(p));
    let name = |p: Unresolved| {
        let talk = p.on.iter().find_map(|(s, talk)| match talk {
            Talk::Line(from, to) => Some((s, *from, *to)),
            Talk::Silent | Talk::Unknown => None,
        });
        UnresolvedName {
            person: people.number_of(p.person),
            name: p.name,
            channel: talk.map_or(&p.on[0].0, |t| t.0).speaker.channel,
            start_ms: talk.map(|t| t.1),
            end_ms: talk.map(|t| t.2),
        }
    };
    Ok(all.into_iter().map(name).collect())
}

/// Whom of the names that are not on the new run yet to look for on which
/// earlier run: the last one that has words of theirs, unless that was `tried`.
pub(super) fn to_look_for(
    b: &mut dyn CorrectionBackend,
    people: &People,
    earlier: &[RunRow],
    tried: Option<RunId>,
) -> StoreResult<BTreeMap<RunId, BTreeSet<Person>>> {
    let mut out: BTreeMap<RunId, BTreeSet<Person>> = BTreeMap::new();
    for p in unresolved(b, people, earlier, true)? {
        let mut on = p.on.iter();
        let on = on.find(|(_, talk)| matches!(talk, Talk::Line(..)));
        let run = on.map(|(s, _)| s.speaker.run_id);
        if let Some(run) = run.filter(|run| Some(*run) != tried) {
            out.entry(run).or_default().insert(p.person);
        }
    }
    Ok(out)
}

/// The voices of merged speakers over several runs, the latest first: a new
/// transcription can hear one of them again after another one did not, or
/// after nobody has said whether a guess was right.
#[derive(Default)]
pub(super) struct Voices {
    /// The last run with somebody says who they are.
    known: BTreeSet<Person>,
}

impl Voices {
    /// Whoever talks on a run with these `rows`.
    pub fn seen(&mut self, people: &People, rows: &[SpeakerRow], heard: &Base) {
        let lines = heard.channels.iter().flat_map(|c| &c.lines);
        let talk: BTreeSet<usize> = lines.map(|l| l.speaker).collect();
        for k in talk.into_iter().map(|s| &heard.speakers[s]) {
            let row = rows.iter().find(|s| is_row_of(s, k));
            let person = row.and_then(|s| people.person_of(s));
            self.known.extend(person.map(|p| people.now(p)));
        }
    }

    /// Those on an earlier run with these `rows` who were not heard on a later
    /// one: whom they were merged into. Without a name there is nothing to give.
    pub fn lost(&self, people: &People, rows: &[SpeakerRow]) -> BTreeSet<Person> {
        let has_name = |s: &SpeakerRow| {
            let own = people.person_of(s);
            own.is_some_and(|p| matches!(people.said_of(p).0, GivenName::Set(_)))
        };
        let person = |s: &SpeakerRow| people.person_of(s).map(|p| people.now(p));
        let mut out = BTreeSet::new();
        for s in rows.iter().filter(|s| !made_by_user(&s.speaker)) {
            let into = s.speaker.merged_into;
            let Some(root) = rows.iter().find(|r| Some(r.speaker.id) == into) else {
                continue;
            };
            let is_lost = person(s).is_some_and(|p| !self.known.contains(&p));
            if is_lost && (has_name(s) || has_name(root)) {
                out.extend(person(root));
            }
        }
        out
    }
}

/// See [`super::RunStore::needed_as_evidence`].
pub(super) fn needed_as_evidence(b: &mut dyn CorrectionBackend, run: RunId) -> StoreResult<bool> {
    let row = b.run(run)?;
    let shown = b.head(row.meeting)?.run;
    if shown == Some(run) || row.pending {
        return Ok(true);
    }
    let mut people = People::load(b, row.meeting, shown)?;
    let guessed = people.all.values().filter(|p| p.is_guess);
    let guessed: BTreeSet<Person> = guessed.map(|p| Person(p.id)).collect();
    // The user can still say that a guess is wrong.
    people.decide(|_| true, false);
    let runs = b.runs(row.meeting)?;
    if has_last_voice(b, &people, &runs, &guessed, run)? {
        return Ok(true);
    }
    let names = unresolved(b, &people, &runs, false)?;
    let is_needed = |p: &Unresolved| {
        let on = |here: bool| {
            let on = p.on.iter();
            on.filter(move |(s, _)| (s.speaker.run_id == run) == here)
        };
        let is_line = |(_, talk): &HeardAs| matches!(talk, Talk::Line(..));
        on(true).any(|(_, talk)| match talk {
            Talk::Line(..) => !on(false).any(is_line),
            Talk::Silent => on(false).next().is_none(),
            // It may say more than any other.
            Talk::Unknown => true,
        })
    };
    Ok(names.iter().any(is_needed))
}

/// Whether `run` is the last one where one of `persons` talks as somebody the
/// user merged into another one. Only there one can hear who they are.
fn has_last_voice(
    b: &mut dyn CorrectionBackend,
    people: &People,
    runs: &[RunRow],
    persons: &BTreeSet<Person>,
    run: RunId,
) -> StoreResult<bool> {
    for person in persons {
        for r in runs.iter().rev() {
            let is_voice = |s: &SpeakerRow| {
                let own = people.person_of(s).map(|p| people.now(p));
                s.speaker.merged_into.is_some() && own == Some(*person)
            };
            let rows = b.speakers(r.id)?;
            let Some(voice) = rows.iter().find(|s| is_voice(s)) else {
                continue;
            };
            let lines = match talk_on(b, r.id) {
                Err(StoreError::Unreadable(_)) => continue,
                lines => lines?,
            };
            if lines.iter().any(|(k, ..)| is_row_of(voice, k)) {
                if r.id == run {
                    return Ok(true);
                }
                break;
            }
        }
    }
    Ok(false)
}

/// Somebody of the meeting who has a name and no speaker on the run shown.
fn missing(people: &People, meeting: MeetingId, person: i64) -> StoreResult<()> {
    let p = people.all.get(&person).filter(|p| p.meeting == meeting);
    let p = p.ok_or_else(|| StoreError::not_found("person", person))?;
    if !is_missing(p, &here(people)) {
        return Err(StoreError::Invalid(format!(
            "person {person} is not without a speaker"
        )));
    }
    Ok(())
}

pub(super) fn dismiss(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    person: i64,
) -> StoreResult<()> {
    let head = b.head(meeting)?;
    let mut people = People::load(b, meeting, head.run)?;
    let person = people.numbered(b, person)?;
    missing(&people, meeting, person)?;
    // Nobody is to be asked about them again, whom they are taken for either.
    people.decide(|p| p == Person(person), true);
    if let Some(p) = people.all.get_mut(&person) {
        p.dismissed_at = Some(now_ms());
        people.changed.insert(person);
    }
    // All of them: these can be the first persons of the meeting.
    people.write(b)?;
    b.set_rev(meeting, head.rev + 1)
}

/// The person is who the speaker `to` is from now on, on every run. Whom a
/// guess took that speaker for, they are not, also if the name is the same.
pub(super) fn give(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    person: i64,
    to: SpeakerId,
) -> StoreResult<()> {
    let head = b.head(meeting)?;
    let run = b.speaker(to)?.speaker.run_id;
    if head.run != Some(run) {
        return Err(StoreError::Invalid(format!(
            "speaker {to} is not on the run shown"
        )));
    }
    let mut people = People::load(b, meeting, head.run)?;
    let person = people.numbered(b, person)?;
    missing(&people, meeting, person)?;
    let target = |people: &People| {
        let target = people.of(to).map(|p| people.shown_as(p));
        target.ok_or_else(|| StoreError::not_found("speaker", to))
    };
    let was = target(&people)?;
    not_them(b, meeting, head.run, &mut people, was, None)?;
    let lines = Lines::read(b, meeting, head.run, &people)?;
    // The user has seen the name.
    let given = Person(person);
    people.decide(|p| p == given, true);
    let target = target(&people)?;
    people.join(given, target, false);
    write_people(b, &mut people, None)?;
    if let Some(lines) = lines {
        lines.write(b, meeting, &mut people)?;
    }
    looked_at(b, meeting, &mut people, target)?;
    merged_or_not(b, meeting, &mut people, target)?;
    b.set_rev(meeting, head.rev + 1)
}
