//! What a command or a decision does, as data: the rows to write and to
//! close, and their places. Nothing is changed here; a store writes the
//! [`Effects`] and builds the view again.

use std::collections::BTreeSet;
use std::ops::Range;

use super::compare::{stretches, tokens, NewWord, Stretch, Token};
use super::model::{
    chain, in_order, passages, Change, ChannelRun, ClosedBy, Cut, CutPlace, Move, MovePlace, Name,
    Person, Place, Places, Reading, Reason, Row, RowId, Rows, Run, Side, State, Text, TextPlace,
    TypedWord,
};
use super::view::{build, mine, ChannelView, View, ViewLine, ViewWord};
use crate::types::{EditKind, EditState};

/// What a change by hand writes. Closing a row keeps it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Effects {
    /// The meeting's counter afterwards (`meetings.correction_rev`).
    pub rev: i64,
    /// Rows to add, or to write again as they are here. New ones have the ids
    /// from [`Screen::next_id`] on.
    pub rows: Vec<Row>,
    /// Rows that do not count any more, ascending.
    pub closed: Vec<(RowId, ClosedBy)>,
    /// Places on the run shown, new or changed.
    pub places: Vec<(RowId, Place)>,
}

impl Effects {
    /// Writes them to `rows` and to `places`, those of the run shown.
    pub fn apply(&self, rows: &mut Rows, places: &mut Places) {
        rows.extend(self.rows.iter().map(|r| (r.id, r.clone())));
        for (id, why) in &self.closed {
            if let Some(r) = rows.get_mut(id) {
                r.closed = Some(*why);
            }
        }
        places.extend(self.places.iter().cloned());
    }
}

/// Why a command did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("this changes nothing")]
    NoChange,
    #[error("the line would be blank")]
    Blank,
    #[error("the line belongs to this person already")]
    SamePerson,
    #[error("a line is split between two of its words")]
    Edge,
    #[error("no line follows on this channel")]
    NoNextLine,
    /// Only a row to check can be kept or given up for the model's words, only
    /// one that waits placed or discarded.
    #[error("the correction does not wait for this")]
    NotWaiting,
    #[error("the correction was made on another channel")]
    OtherChannel,
    #[error("no such line, word or correction")]
    NotThere,
}

/// A run as the user sees it when giving a command. Lines are numbered as in
/// [`View::shown`]; words are counted within a line, hidden ones left out.
#[derive(Debug, Clone, Copy)]
pub struct Screen<'a> {
    pub run: Run<'a>,
    pub rows: &'a Rows,
    /// The places on this run.
    pub places: &'a Places,
    /// What [`build`](super::build) gives for the three above.
    pub view: &'a View<'a>,
    /// `meetings.correction_rev`.
    pub rev: i64,
    /// The first free `edits.id`.
    pub next_id: RowId,
}

/// One line on screen.
#[derive(Clone, Copy)]
struct Line<'a> {
    channel: &'a ChannelView<'a>,
    run: ChannelRun<'a>,
    person: Person,
    /// Its words in [`ChannelView::words`], hidden ones too.
    all: (usize, usize),
}

impl<'a> Line<'a> {
    /// Where its words on screen are in [`ChannelView::words`].
    fn shown(&self) -> Vec<usize> {
        (self.all.0..self.all.1)
            .filter(|&p| !self.channel.words[p].hidden)
            .collect()
    }
}

/// A split that waits inside typed words, for Place here.
struct CutInside {
    /// Before which word of the newest wording; their number: behind the last.
    at: usize,
    action: RowId,
    /// The names of the word behind it, then and now.
    words: Vec<Name>,
    /// Who the line behind it went to.
    to: Option<Person>,
    /// The persons that move knew.
    known: Vec<Person>,
    /// The rows of moves that wait and are made again with it.
    moves: Vec<RowId>,
}

/// What several stretches of one save become: one text row.
struct Draft<'s> {
    stretches: Vec<&'s Stretch>,
    /// The words that go, and hidden ones that stand there.
    span: BTreeSet<usize>,
    /// The passages it grows over.
    touches: BTreeSet<RowId>,
    lead: Name,
    side: Option<Side>,
}

impl<'a> Screen<'a> {
    fn line(&self, line: usize) -> Result<Line<'a>, Refused> {
        let at = *self.view.shown.get(line).ok_or(Refused::NotThere)?;
        let channel = &self.view.channels[at.channel];
        let l = &channel.lines[at.line];
        Ok(Line {
            channel,
            run: self.run.channel(channel.channel),
            person: l.person,
            all: (l.words.start, l.words.end),
        })
    }

    /// The words of a line and what stands before each.
    pub fn text(&self, line: usize) -> Result<Vec<Token>, Refused> {
        let l = self.line(line)?;
        let token = |p: usize| Token {
            text: l.channel.words[p].text.to_owned(),
            sep: l.channel.words[p].sep.map(str::to_owned),
        };
        Ok(l.shown().into_iter().map(token).collect())
    }

    /// The next line on the same recorded channel: the one [`Screen::join`]
    /// takes.
    pub fn next_on_channel(&self, line: usize) -> Option<usize> {
        let channel = self.view.shown.get(line)?.channel;
        let after = self.view.shown[line + 1..].iter();
        let n = after.take_while(|l| l.channel != channel).count();
        Some(line + 1 + n).filter(|n| *n < self.view.shown.len())
    }

    /// When it was said, start and end, for a row of [`Effects`]
    /// (`edits.start_ms`, `end_ms`): the words it covers, or between two words
    /// the earlier edge of the gap, twice. A move of typed words only has the
    /// time these words have on this screen. Later, [`Place::time`] says it on
    /// the run shown.
    ///
    /// Words that come with the same decision are not on this screen yet. Where
    /// [`Screen::place_here`] makes a split inside them again, its rows must be
    /// asked on the screen after it.
    pub fn time(&self, row: &Row) -> Option<(i64, i64)> {
        row.made.time().or_else(|| {
            let Change::Move(m) = &row.change else {
                return None;
            };
            let channels = self.view.channels.iter();
            let words = channels
                .filter(|c| c.channel == row.channel)
                .flat_map(|c| &c.words)
                .filter(|w| m.typed.contains(&w.name));
            let start = words.clone().map(|w| w.start_ms).min()?;
            Some((start, words.map(|w| w.end_ms).max()?))
        })
    }

    fn next_rev(&self) -> Effects {
        Effects {
            rev: self.rev + 1,
            ..Effects::default()
        }
    }

    /// Rows of one command, on the channel of `l`.
    fn action(&self, l: &Line, rows: Vec<(Change, Place)>) -> Effects {
        let mut out = self.next_rev();
        for ((change, made), seq) in rows.into_iter().zip(0..) {
            let id = self.next_id + RowId::from(seq);
            out.places.push((id, made.clone()));
            out.rows.push(Row {
                id,
                action: self.next_id,
                seq,
                rev: out.rev,
                channel: l.channel.channel,
                closed: None,
                kept_over: Vec::new(),
                change,
                made,
            });
        }
        out
    }

    // ---- the commands

    /// The line now reads `text`.
    pub fn edit(&self, line: usize, text: &str) -> Result<Effects, Refused> {
        self.edit_words(line, &tokens(text, &self.text(line)?))
    }

    /// The line now has these words.
    pub fn edit_words(&self, line: usize, words: &[Token]) -> Result<Effects, Refused> {
        if words.is_empty() {
            return Err(Refused::Blank);
        }
        let l = self.line(line)?;
        let changed = stretches(&self.text(line)?, words);
        let rows = self.grow(&l, &changed);
        if rows.is_empty() {
            return Err(Refused::NoChange);
        }
        let rows = rows.into_iter();
        let rows = rows.map(|(text, made)| (Change::Text(text), Place::Text(made)));
        Ok(self.action(&l, rows.collect()))
    }

    /// The line belongs to `to`.
    pub fn give(&self, line: usize, to: Person) -> Result<Effects, Refused> {
        let l = self.line(line)?;
        if l.person == to {
            return Err(Refused::SamePerson);
        }
        Ok(self.give_to(&l, to, &[]))
    }

    /// `known`: persons who are no surprise there, though the model does not
    /// hear them now.
    fn give_to(&self, l: &Line, to: Person, known: &[Person]) -> Effects {
        let moved = self.move_words(l, l.all.0..l.all.1, l.person, to, known);
        self.action(l, vec![move_row(moved)])
    }

    /// Cuts the line before its word `word`; the second half goes to `to`, if
    /// that is somebody.
    pub fn split(&self, line: usize, word: usize, to: Option<Person>) -> Result<Effects, Refused> {
        let l = self.line(line)?;
        if word == 0 || word >= l.shown().len() {
            return Err(Refused::Edge);
        }
        if to == Some(l.person) {
            return Err(Refused::SamePerson);
        }
        self.split_to(&l, word, to, &[])
    }

    /// At the start of a line there is a cut already, and only the move is
    /// made.
    fn split_to(
        &self,
        l: &Line,
        word: usize,
        to: Option<Person>,
        known: &[Person],
    ) -> Result<Effects, Refused> {
        if word == 0 {
            return Ok(self.give_to(l, to.ok_or(Refused::Edge)?, known));
        }
        let p = *l.shown().get(word).ok_or(Refused::Edge)?;
        let (cut, made) = self.boundary(l, p - 1, p);
        let mut rows = vec![(Change::Split(cut), Place::Cut(made))];
        let moved = to.map(|to| self.move_words(l, p..l.all.1, l.person, to, known));
        rows.extend(moved.map(move_row));
        Ok(self.action(l, rows))
    }

    /// Puts the line and the next one on its channel together, for the person
    /// of the first. Lines without a word on screen between them join too.
    pub fn join(&self, line: usize) -> Result<Effects, Refused> {
        let a = self.line(line)?;
        let b = self.next_line(line)?;
        let (cut, made) = self.boundary(&a, a.all.1 - 1, b.all.0);
        let rest = a.all.1..b.all.1;
        let mut lines = a.channel.lines.iter();
        let others = lines.any(|l| {
            let there = l.words.start >= rest.start && l.words.end <= rest.end;
            there && !l.words.is_empty() && l.person != a.person
        });
        let mut rows = Vec::new();
        if others {
            rows.push(move_row(self.move_words(&a, rest, b.person, a.person, &[])));
        }
        rows.push((Change::Join(cut), Place::Cut(made)));
        Ok(self.action(&a, rows))
    }

    fn next_line(&self, line: usize) -> Result<Line<'a>, Refused> {
        self.line(self.next_on_channel(line).ok_or(Refused::NoNextLine)?)
    }

    // ---- what the commands store

    /// The stretches of a line as text rows. A stretch grows over every
    /// passage it touches, and stretches that touch the same one become one
    /// row.
    fn grow(&self, l: &Line, stretches: &[Stretch]) -> Vec<(Text, TextPlace)> {
        let (words, shown) = (&l.channel.words, l.shown());
        let mut drafts: Vec<Draft> = Vec::new();
        for s in stretches {
            let left = s.from.checked_sub(1).map(|n| shown[n]);
            let right = shown.get(s.to).copied();
            let span: BTreeSet<usize> =
                (left.map_or(l.all.0, |p| p + 1)..right.unwrap_or(l.all.1)).collect();
            let near = span.iter().copied().chain(left).chain(right);
            let mut touches: BTreeSet<RowId> = near.filter_map(|p| words[p].owner).collect();
            let (lead, side) = match left {
                _ if s.from < s.to => (words[shown[s.from]].name, None),
                Some(p) => (words[p].name, Some(Side::Left)),
                None => (words[shown[0]].name, Some(Side::Right)),
            };
            if touches.is_empty() && !span.iter().any(|&p| words[p].name.base().is_some()) {
                touches = self.typed_in_gap(l, lead, side);
            }
            let draft = Draft {
                stretches: vec![s],
                span,
                touches,
                lead,
                side,
            };
            match drafts.last_mut() {
                Some(d) if !d.touches.is_disjoint(&draft.touches) => {
                    d.stretches.extend(draft.stretches);
                    d.span.extend(draft.span);
                    d.touches.extend(draft.touches);
                }
                _ => drafts.push(draft),
            }
        }
        drafts
            .into_iter()
            .map(|d| self.draft(l, &shown, d))
            .collect()
    }

    /// The passage typed into the gap beside `lead`, on this side of it: words
    /// typed there now join it, also across the end of a line.
    fn typed_in_gap(&self, l: &Line, lead: Name, side: Option<Side>) -> BTreeSet<RowId> {
        let Some(gap) = lead
            .base()
            .map(|i| i + usize::from(side == Some(Side::Left)))
        else {
            return BTreeSet::new();
        };
        let tops: BTreeSet<RowId> = passages(self.rows).into_values().collect();
        let is_there = |id: &RowId| {
            let of_channel = self.rows[id].channel == l.channel.channel;
            let counts = self.view.states.get(id).is_some_and(|s| !s.is_unplaced());
            let place = self.places.get(id).and_then(Place::text);
            of_channel && counts && place.is_some_and(|p| (p.lo, p.hi, p.side) == (gap, gap, side))
        };
        tops.into_iter().filter(is_there).collect()
    }

    fn draft(&self, l: &Line, shown: &[usize], mut d: Draft) -> (Text, TextPlace) {
        let words = &l.channel.words;
        // All of the passages it touches, also where they reach beyond it.
        let touched = |p: &usize| words[*p].owner.is_some_and(|o| d.touches.contains(&o));
        d.span.extend((0..words.len()).filter(touched));
        let place = |id: &RowId| self.places.get(id).and_then(Place::text);
        let mut base: BTreeSet<usize> = d
            .span
            .iter()
            .filter_map(|&p| words[p].name.base())
            .collect();
        for p in d.touches.iter().filter_map(place).filter(|p| !p.is_gap()) {
            base.extend([p.lo, p.hi - 1]);
        }
        let older = d.touches.iter().find_map(place);
        let (lo, hi, side) = match (base.first(), base.last(), older) {
            (Some(&lo), Some(&last), _) => (lo, last + 1, None),
            (_, _, Some(p)) => (p.lo, p.lo, p.side),
            _ => {
                let gap = d.lead.base().unwrap_or(0) + usize::from(d.side == Some(Side::Left));
                (gap, gap, d.side)
            }
        };

        // The words in reading order: those that stay, and the new ones where
        // the old ones stood.
        let gone: BTreeSet<usize> = d
            .stretches
            .iter()
            .flat_map(|s| &shown[s.from..s.to])
            .copied()
            .collect();
        let mut parts: Vec<(usize, Vec<TypedWord>)> = Vec::new();
        for &p in d.span.iter().filter(|p| !gone.contains(p)) {
            let w = &words[p];
            if !w.hidden {
                parts.push((2 * p + 1, vec![typed(w.text, w.sep, Some(w.name))]));
            }
        }
        for s in &d.stretches {
            let at = match s.from.checked_sub(1) {
                _ if s.from < s.to => 2 * shown[s.from] + 1,
                Some(n) => 2 * shown[n] + 2,
                None => 2 * shown[0],
            };
            let mut new: Vec<TypedWord> = s.new.iter().map(|w| new_word(words, shown, w)).collect();
            if let Some(first) = new.first_mut().filter(|_| s.from == 0) {
                // The first word of a line takes over what stood before it.
                first.sep = words[shown[0]].sep.map(str::to_owned);
            }
            parts.push((at, new));
        }
        parts.sort_by_key(|(at, _)| *at);
        let row: Vec<TypedWord> = parts.into_iter().flat_map(|(_, w)| w).collect();

        // Who the model hears there, and who is shown.
        let mut who: BTreeSet<Person> = BTreeSet::from([l.person]);
        if lo < hi {
            who.extend((lo..hi).map(|i| l.run.heard(i)));
        } else {
            who.insert(
                l.run
                    .heard(if side == Some(Side::Left) { lo - 1 } else { lo }),
            );
        }
        let spoken = |line: &&ViewLine| d.span.range(line.words.clone()).next().is_some();
        who.extend(
            l.channel
                .lines
                .iter()
                .filter(spoken)
                .map(|line| line.person),
        );

        // Other corrections that wait: the user cannot see them. In the order
        // of their ids, as the rows are.
        let of_channel = self
            .rows
            .values()
            .filter(|r| r.channel == l.channel.channel);
        let texts = of_channel.filter(|r| r.text().is_some() && self.waits(r));
        let unseen = texts.map(|r| r.id).collect();

        let kept = row.iter().zip(0..);
        let kept = kept.filter_map(|(w, k)| Some((k, w.keeps?.base()?)));
        let made = TextPlace {
            run: self.run.id,
            lo,
            hi,
            side,
            lead: d.lead,
            kept: kept.collect(),
            around: l.run.around(lo, hi),
            last: None,
        };
        let text = Text {
            replaces: d.touches.into_iter().collect(),
            words: row,
            who: who.into_iter().collect(),
            unseen,
        };
        (text, made)
    }

    /// Whether the row is not on screen.
    fn waits(&self, r: &Row) -> bool {
        self.view.states.get(&r.id).is_some_and(|s| s.is_unplaced())
    }

    /// A move of the words `range` of the channel: every base word from the
    /// first to the last, and the typed ones. `known`: persons who are no
    /// surprise there, though the model does not hear them now.
    fn move_words(
        &self,
        l: &Line,
        range: Range<usize>,
        from: Person,
        to: Person,
        known: &[Person],
    ) -> (Move, MovePlace) {
        let names = || l.channel.words[range.clone()].iter().map(|w| w.name);
        let mut base = names().filter_map(Name::base);
        let mut made = MovePlace::without_words(self.run.id);
        let mut who: BTreeSet<Person> = known.iter().copied().collect();
        if let Some(lo) = base.next() {
            let hi = base.next_back().unwrap_or(lo) + 1;
            (made.lo, made.hi) = (lo, hi);
            made.around = Some(l.run.around(lo, hi));
            who.extend((lo..hi).map(|i| l.run.heard(i)));
        }
        let change = Move {
            typed: names().filter(|n| n.row().is_some()).collect(),
            from,
            to,
            who: who.into_iter().collect(),
        };
        (change, made)
    }

    /// The boundary between words `p` and `q` of the channel (`p < q`).
    fn boundary(&self, l: &Line, p: usize, q: usize) -> (Cut, CutPlace) {
        let words = &l.channel.words;
        let base = |w: &ViewWord| w.name.base();
        let left = words[..=p].iter().rev().find_map(base);
        let right = words[q..].iter().find_map(base);
        let end = l.run.words.len();
        let owner = words[q].name.row().and(words[q].owner);
        let place = owner
            .and_then(|o| self.places.get(&o))
            .and_then(Place::text);
        let keeps_to = match place {
            Some(at) if at.is_gap() => at.side.unwrap_or(Side::Right),
            Some(at) if !right.is_some_and(|r| at.covers(r)) => Side::Left,
            _ => Side::Right,
        };
        // Whether the line of `w` has a base word on that side of the boundary.
        let line_of = |w: usize| {
            let lines = &l.channel.lines;
            &lines[lines.partition_point(|l| l.words.end <= w)].words
        };
        let on_left = words[line_of(p).start..=p]
            .iter()
            .any(|w| base(w).is_some());
        let on_right = words[q..line_of(q).end].iter().any(|w| base(w).is_some());
        let cut = Cut {
            inside: words[p].owner.is_some() && words[p].owner == words[q].owner,
            keeps_to,
            in_line: (on_left, on_right),
        };
        let lo = left.map_or(0, |i| i + 1);
        let place = CutPlace {
            run: self.run.id,
            before: words[p].name,
            word: words[q].name,
            left: Some(lo as i64 - 1),
            right: Some(right.unwrap_or(end) as i64),
            around: l.run.around(lo, right.unwrap_or(end).max(lo)),
        };
        (cut, place)
    }

    // ---- taking back

    /// Closes the rows of `action`. Which one it is, and whether there is
    /// one, the caller knows: the last since the meeting was opened.
    pub fn undo(&self, action: RowId) -> Result<Effects, Refused> {
        let rows = self.rows.values().filter(|r| r.action == action);
        self.close(rows.map(|r| r.id).collect(), ClosedBy::Undo)
    }

    /// Puts the model's words back into the line: closes every passage in it.
    pub fn restore(&self, line: usize) -> Result<Effects, Refused> {
        let at = self.view.shown.get(line);
        let tops = at.into_iter().flat_map(|&at| self.view.passages_in(at));
        let rows = self.with_moves(self.with_passages(tops.collect()));
        self.close(rows, ClosedBy::Restore)
    }

    /// Every row of these passages, and of the older passages they cover, or
    /// their words would come back. The splits and joins that wait inside
    /// their words go too, with their actions, or they would act on the
    /// model's words now, long after they were made. Those on screen stay.
    fn with_passages(&self, tops: BTreeSet<RowId>) -> BTreeSet<RowId> {
        let (mut todo, mut out) = (Vec::from_iter(tops), BTreeSet::new());
        while let Some(top) = todo.pop() {
            let own = chain(self.rows, top);
            let inside = self.rows.values().filter(|r| self.waits_inside(r, &own));
            let actions: BTreeSet<RowId> = inside.map(|r| r.action).collect();
            let rows = self.rows.values().filter(|r| actions.contains(&r.action));
            out.extend(rows.map(|r| r.id));
            out.extend(own);
            let covered = self.view.covered_by.iter();
            let covered = covered.filter(|(old, by)| **by == top && !out.contains(old));
            todo.extend(covered.map(|(old, _)| *old));
        }
        out
    }

    /// A split or join that waits inside the words of a passage.
    fn waits_inside(&self, r: &Row, passage: &[RowId]) -> bool {
        let of_it = |n: Name| n.row().is_some_and(|r| passage.binary_search(&r).is_ok());
        r.cut().is_some_and(|c| c.inside)
            && self.waits(r)
            && r.made
                .cut()
                .is_some_and(|p| of_it(p.before) || of_it(p.word))
    }

    /// These rows, and the moves of typed words only that have none left once
    /// they are closed. Nothing can bring the words back, so such a move would
    /// wait for good. All that was done with it in one command goes with it.
    fn with_moves(&self, mut rows: BTreeSet<RowId>) -> BTreeSet<RowId> {
        let active = |id: &RowId| self.rows.get(id).is_some_and(|r| r.closed.is_none());
        rows.retain(active);
        let goes = |r: &&Row| {
            let (Change::Move(m), Place::Move(made)) = (&r.change, &r.made) else {
                return false;
            };
            let mut typed = m.typed.iter().filter_map(|n| n.row());
            made.lo == made.hi
                && typed.clone().any(|id| rows.contains(&id))
                && typed.all(|id| rows.contains(&id) || !active(&id))
        };
        let moves = self.rows.values().filter(goes);
        let actions: BTreeSet<RowId> = moves.map(|r| r.action).collect();
        let with = self.rows.values().filter(|r| actions.contains(&r.action));
        rows.extend(with.map(|r| r.id));
        rows
    }

    fn close(&self, rows: BTreeSet<RowId>, why: ClosedBy) -> Result<Effects, Refused> {
        let mut out = self.next_rev();
        let active = |id: &RowId| self.rows.get(id).is_some_and(|r| r.closed.is_none());
        out.closed = rows
            .into_iter()
            .filter(active)
            .map(|id| (id, why))
            .collect();
        if out.closed.is_empty() {
            return Err(Refused::NoChange);
        }
        Ok(out)
    }

    // ---- Review

    /// The rows Review lists, one for each passage or action: those to check
    /// and those that wait, but a covered one only if its wording differs.
    /// And, on a channel without any line on screen, deletions: no line can
    /// restore them.
    pub fn review(&self) -> Vec<RowId> {
        let tops = passages(self.rows);
        let mut actions = BTreeSet::new();
        let mut out = Vec::new();
        for r in in_order(self.rows.values()) {
            let Some(&State { state, reason }) = self.view.states.get(&r.id) else {
                continue;
            };
            let is_text = r.text().is_some();
            if is_text && tops.get(&r.id) != Some(&r.id) {
                continue;
            }
            if reason == Some(Reason::Covered) {
                let newer = self
                    .view
                    .covered_by
                    .get(&r.id)
                    .and_then(|n| self.rows.get(n));
                if newer.is_some_and(|n| mine(n) == mine(r)) {
                    continue;
                }
            }
            let waits = matches!(state, EditState::Check | EditState::Unplaced);
            if (waits || (is_text && self.is_out_of_reach(r)))
                && (is_text || actions.insert(r.action))
            {
                out.push(r.id);
            }
        }
        out
    }

    /// It hides words on a channel that shows no line.
    fn is_out_of_reach(&self, r: &Row) -> bool {
        let mut channels = self.view.channels.iter();
        channels.any(|c| {
            c.channel == r.channel
                && c.words.iter().all(|w| w.hidden)
                && c.words.iter().any(|w| w.owner == Some(r.id))
        })
    }

    /// The newest row of the passage of a text row, or the row itself.
    fn top(&self, row: RowId) -> Result<&'a Row, Refused> {
        let top = passages(self.rows).get(&row).copied().unwrap_or(row);
        let r = self.rows.get(&top).ok_or(Refused::NotThere)?;
        match r.closed {
            None => Ok(r),
            Some(_) => Err(Refused::NotWaiting),
        }
    }

    /// The same, if it is in this state.
    fn top_in(&self, state: EditState, row: RowId) -> Result<&'a Row, Refused> {
        let r = self.top(row)?;
        let now = self.view.states.get(&r.id).map(|s| s.state);
        (now == Some(state)).then_some(r).ok_or(Refused::NotWaiting)
    }

    /// Keep mine, for a row to check: what the model says there is no surprise
    /// from now on, on any run.
    pub fn keep_mine(&self, row: RowId) -> Result<Effects, Refused> {
        let r = self.top_in(EditState::Check, row)?;
        let run = self.run.channel(r.channel);
        let said = match self.places.get(&r.id) {
            Some(Place::Text(p)) => run.reading(p.lo..p.hi),
            Some(Place::Move(p)) => run.reading(p.lo..p.hi),
            _ => return Err(Refused::NotWaiting),
        };
        let mut out = self.next_rev();
        let mut r = r.clone();
        r.kept_over.push(said);
        out.rows.push(r);
        Ok(out)
    }

    /// Use the model's, for a row to check, and for a deletion that no line can
    /// restore: that one is applied, but Review is the only way to it.
    pub fn use_model(&self, row: RowId) -> Result<Effects, Refused> {
        let r = self.top(row)?;
        if !self.is_out_of_reach(r) {
            self.top_in(EditState::Check, row)?;
        }
        self.drop_row(r, ClosedBy::UseModel)
    }

    /// Discard, for a row that waits.
    pub fn discard(&self, row: RowId) -> Result<Effects, Refused> {
        self.drop_row(self.top_in(EditState::Unplaced, row)?, ClosedBy::Discard)
    }

    /// Closes the whole passage or action.
    fn drop_row(&self, r: &Row, why: ClosedBy) -> Result<Effects, Refused> {
        let rows = if r.text().is_some() {
            self.with_moves(self.with_passages(BTreeSet::from([r.id])))
        } else {
            let rows = self.rows.values().filter(|x| x.action == r.action);
            rows.map(|x| x.id).collect()
        };
        self.close(rows, why)
    }

    // ---- Place here

    /// For a row that waits: the user shows where it belongs. The same is done
    /// there as by hand, as the newest correction, and the old one is closed.
    /// A text goes over `words` of the line, or between two of them if the
    /// range is empty. A split stands before the first of `words`, a move
    /// takes the line, a join the line and the next one, whatever words are
    /// selected. The new correction knows what the old one knew: its readings
    /// and its persons.
    pub fn place_here(
        &self,
        row: RowId,
        line: usize,
        words: Range<usize>,
    ) -> Result<Effects, Refused> {
        let r = self.top_in(EditState::Unplaced, row)?;
        let l = self.line(line)?;
        if r.channel != l.channel.channel {
            return Err(Refused::OtherChannel);
        }
        if let Change::Text(text) = &r.change {
            return self.place_text(r, text, &l, words);
        }
        let action = in_order(self.rows.values().filter(|x| x.action == r.action));
        let has = |kind: EditKind| action.iter().any(|x| x.kind() == kind);
        let moved = action.iter().find_map(|x| match &x.change {
            Change::Move(m) => Some(m),
            _ => None,
        });
        let to = moved.map(|m| m.to);
        let known = moved.map(persons_of).unwrap_or_default();
        let mut out = if has(EditKind::Join) {
            self.join(line)?
        } else if has(EditKind::Split) {
            self.split_to(&l, words.start, to, &known)?
        } else {
            self.give_to(&l, to.ok_or(Refused::NotThere)?, &known)
        };
        out.closed = action.iter().map(|x| (x.id, ClosedBy::Placed)).collect();
        out.closed.sort_unstable_by_key(|(id, _)| *id);
        Ok(out)
    }

    fn place_text(
        &self,
        r: &Row,
        text: &Text,
        l: &Line,
        words: Range<usize>,
    ) -> Result<Effects, Refused> {
        let cuts = self.cuts_inside(r);
        let mut old = self.with_passages(BTreeSet::from([r.id]));
        old.extend(cuts.iter().flat_map(|c| &c.moves));
        old.retain(|i| self.rows.get(i).is_some_and(|r| r.closed.is_none()));

        let (mut new, made) = self.type_again(text, l, words)?;
        new.unseen.retain(|i| !old.contains(i));
        let mut readings: Vec<Reading> = Vec::new();
        let mut who: BTreeSet<Person> = new.who.into_iter().collect();
        for step in chain(self.rows, r.id).iter().map(|i| &self.rows[i]) {
            let knew = [step.replaced()].into_iter();
            for said in knew.chain(step.kept_over.iter().cloned()) {
                if !said.is_empty() && !readings.contains(&said) {
                    readings.push(said);
                }
            }
            who.extend(step.text().into_iter().flat_map(|t| &t.who));
        }
        new.who = who.into_iter().collect();
        let typed = new.words.iter().zip(0..).filter(|(w, _)| w.keeps.is_none());
        let typed: Vec<u32> = typed.map(|(_, k)| k).collect();
        let mut out = self.action(l, vec![(Change::Text(new), Place::Text(made))]);
        out.rows[0].kept_over = readings;
        out.closed = old.into_iter().map(|id| (id, ClosedBy::Placed)).collect();

        // Each cut on the screen the one before it left, as an action of its
        // own.
        let (mut rows, mut places) = (self.rows.clone(), self.places.clone());
        for cut in &cuts {
            out.apply(&mut rows, &mut places);
            let view = build(&self.run, &rows, &places);
            let next = Screen {
                run: self.run,
                rows: &rows,
                places: &places,
                view: &view,
                rev: out.rev,
                next_id: self.next_id + out.rows.len() as RowId,
            };
            if let Some(more) = next.cut_again(self.next_id, &typed, cut) {
                out.rev = more.rev;
                out.rows.extend(more.rows);
                out.places.extend(more.places);
            }
        }
        Ok(out)
    }

    /// The newest wording as one stretch, also where it says what stands
    /// there.
    fn type_again(
        &self,
        text: &Text,
        l: &Line,
        words: Range<usize>,
    ) -> Result<(Text, TextPlace), Refused> {
        let shown = l.shown().len();
        if words.start > words.end || words.end > shown {
            return Err(Refused::NotThere);
        }
        if text.words.is_empty() && words.is_empty() {
            return Err(Refused::NoChange);
        }
        if text.words.is_empty() && words.len() == shown {
            return Err(Refused::Blank);
        }
        let typed = text.words.iter().map(|w| NewWord {
            text: w.text.clone(),
            sep: w.sep.clone(),
            keeps: None,
        });
        let stretch = Stretch {
            from: words.start,
            to: words.end,
            new: typed.collect(),
        };
        self.grow(l, &[stretch]).pop().ok_or(Refused::NotThere)
    }

    /// The splits that wait inside the words of a passage, in their order. A
    /// join there takes one back. A move is the split's if it took the line
    /// that begins there, in the same command or later.
    fn cuts_inside(&self, top: &Row) -> Vec<CutInside> {
        let (passage, now) = (chain(self.rows, top.id), names(top));
        let mut out: Vec<CutInside> = Vec::new();
        if now.is_empty() {
            return out;
        }
        for r in in_order(self.rows.values()) {
            match (&r.change, &r.made) {
                (Change::Move(m), _) => {
                    let took = |c: &&mut CutInside| {
                        c.action == r.action || c.words.iter().any(|n| m.typed.contains(n))
                    };
                    for c in out.iter_mut().filter(took) {
                        (c.to, c.known) = (Some(m.to), persons_of(m));
                        if self.waits(r) {
                            let action = self.rows.values().filter(|x| x.action == r.action);
                            c.moves.extend(action.map(|x| x.id));
                        }
                    }
                }
                (_, Place::Cut(p)) if self.waits_inside(r, &passage) => {
                    let Some(at) = self.stood_before(r, p, &now, &passage) else {
                        continue;
                    };
                    out.retain(|c| c.at != at);
                    if r.kind() == EditKind::Split {
                        out.push(CutInside {
                            at,
                            action: r.action,
                            words: now.get(at).copied().into_iter().chain([p.word]).collect(),
                            to: None,
                            known: Vec::new(),
                            moves: Vec::new(),
                        });
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Before which word of the newest wording, `now`, a boundary inside the
    /// passage stood: the first one behind it. A word typed later stands where
    /// its lead stood.
    fn stood_before(
        &self,
        cut: &Row,
        p: &CutPlace,
        now: &[Name],
        passage: &[RowId],
    ) -> Option<usize> {
        let steps = in_order(passage.iter().filter_map(|i| self.rows.get(i)));
        let mut steps = steps.into_iter().rev().filter(|r| r.order() < cut.order());
        // The wording it was made in.
        let was = steps.find_map(|r| {
            let words = names(r);
            (words.contains(&p.word) || words.contains(&p.before)).then_some(words)
        })?;
        let number = |n: Name| was.iter().position(|w| *w == n);
        let at = number(p.word).or_else(|| number(p.before).map(|n| n + 1))?;
        let is_behind = |n: &Name| {
            let mut n = *n;
            loop {
                if let Some(k) = number(n) {
                    return k >= at;
                }
                let row = n.row().and_then(|r| self.rows.get(&r));
                let lead = row.and_then(|r| r.made.text()).map(|p| p.lead);
                // Always a word of an older row.
                match lead.filter(|lead| lead.row() < n.row()) {
                    Some(lead) => n = lead,
                    None => return false,
                }
            }
        };
        Some(now.iter().position(is_behind).unwrap_or(now.len()))
    }

    /// Makes a split again in text row `row`, whose words `typed` are those of
    /// the passage it stood in.
    fn cut_again(&self, row: RowId, typed: &[u32], cut: &CutInside) -> Option<Effects> {
        let behind = cut.at >= typed.len();
        let k = *typed.get(cut.at).or(typed.last())?;
        let name = Name::Typed { row, k };
        let mut lines = self.view.shown.iter().enumerate();
        let (line, word) = lines.find_map(|(line, at)| {
            let mut words = self.view.shown_words(*at);
            Some((line, words.position(|w| w.name == name)?))
        })?;
        let l = self.line(line).ok()?;
        // Nothing to do at the end of a line, or at its start without a move.
        self.split_to(&l, word + usize::from(behind), cut.to, &cut.known)
            .ok()
    }
}

/// The names of the words of a text row; one that keeps a typed word has the
/// name of that.
fn names(r: &Row) -> Vec<Name> {
    let words = r.text().map_or(&[][..], |t| &t.words).iter().zip(0..);
    let name = |(w, k): (&TypedWord, u32)| match w.keeps {
        Some(typed @ Name::Typed { .. }) => typed,
        _ => Name::Typed { row: r.id, k },
    };
    words.map(name).collect()
}

/// The persons who are no surprise where the line was moved.
fn persons_of(m: &Move) -> Vec<Person> {
    m.who.iter().copied().chain([m.from]).collect()
}

fn move_row((change, made): (Move, MovePlace)) -> (Change, Place) {
    (Change::Move(change), Place::Move(made))
}

fn typed(text: &str, sep: Option<&str>, keeps: Option<Name>) -> TypedWord {
    TypedWord {
        text: text.to_owned(),
        sep: sep.map(str::to_owned),
        keeps,
    }
}

fn new_word(words: &[ViewWord], shown: &[usize], w: &NewWord) -> TypedWord {
    typed(
        &w.text,
        w.sep.as_deref(),
        w.keeps.map(|n| words[shown[n]].name),
    )
}
