//! Building the view: one pass over the rows, in the order they were made.
//!
//! The words of a channel are a linked list, and so are its lines, so a row
//! costs only the words it touches: the whole view takes time in proportion
//! to the words plus the rows, not to their product. Base words never leave
//! the list and never change their order.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use super::compare::{between, common, part_of, same_reading};
use super::model::{
    chain, in_order, passages, reading_of, Base, Change, ChannelRun, Cut, CutPlace, Move,
    MovePlace, Name, Person, Place, Places, Reading, Reason, Row, RowId, Rows, Run, Side, State,
    Text, TextPlace, TypedWord,
};
use crate::types::Channel;

// ---- what comes out ----------------------------------------------------

/// The transcript as the user sees it, and what became of every row.
#[derive(Debug, Clone, Default)]
pub struct View<'a> {
    /// One for each channel of the base, in its order.
    pub channels: Vec<ChannelView<'a>>,
    /// The lines on screen, in order: those with a word that is not hidden.
    pub shown: Vec<LineRef>,
    pub states: BTreeMap<RowId, State>,
    /// The newest row of a passage that is covered, and of the newer one
    /// that stands on its words.
    pub covered_by: BTreeMap<RowId, RowId>,
}

/// A line: `channels[channel].lines[line]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineRef {
    pub channel: usize,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct ChannelView<'a> {
    pub channel: Channel,
    /// Every word in reading order, hidden ones too. Base words always stand
    /// in base order.
    pub words: Vec<ViewWord<'a>>,
    /// In reading order, also those without a word on screen.
    pub lines: Vec<ViewLine>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewWord<'a> {
    pub name: Name,
    pub text: &'a str,
    /// What stands before it; `None`: one space.
    pub sep: Option<&'a str>,
    pub start_ms: i64,
    pub end_ms: i64,
    /// A word of the model that a text row replaced or deleted.
    pub hidden: bool,
    /// The text row it belongs to: one of its words, or a word it hides.
    pub owner: Option<RowId>,
    /// Typed, and not the same as a word it replaced.
    pub edited: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewLine {
    pub person: Person,
    pub start_ms: i64,
    pub end_ms: i64,
    /// The line of the base it is, or the first part of; `None`: new.
    pub base: Option<usize>,
    /// Its words in [`ChannelView::words`].
    pub words: Range<usize>,
    /// On screen, and "Restore original text" would do something here.
    pub corrected: bool,
}

impl<'a> View<'a> {
    pub fn line(&self, at: LineRef) -> &ViewLine {
        &self.channels[at.channel].lines[at.line]
    }

    /// The words of a line, hidden ones too.
    pub fn words(&self, at: LineRef) -> &[ViewWord<'a>] {
        &self.channels[at.channel].words[self.line(at).words.clone()]
    }

    /// The words of a line that are on screen.
    pub fn shown_words(&self, at: LineRef) -> impl Iterator<Item = &ViewWord<'a>> + '_ {
        self.words(at).iter().filter(|w| !w.hidden)
    }

    /// What a restore of this line closes, by the newest row of each passage,
    /// one for every word it reaches.
    pub(super) fn passages_in(&self, at: LineRef) -> impl Iterator<Item = RowId> + '_ {
        self.reach(at).iter().filter_map(|w| w.owner)
    }

    /// The words of the model that a restore of this line would put on screen
    /// or leave there, by number and in order. Every one of the channel is of
    /// one line on screen, also when a passage reaches over several.
    pub fn original(&self, at: LineRef) -> impl Iterator<Item = usize> + '_ {
        self.reach(at).iter().filter_map(|w| w.name.base())
    }

    /// The words of a line on screen, and of those without a word on screen
    /// before it (after the last line, also behind it).
    fn reach(&self, at: LineRef) -> &[ViewWord<'a>] {
        let c = &self.channels[at.channel];
        let on_screen = |n: &usize| c.words[c.lines[*n].words.clone()].iter().any(|w| !w.hidden);
        let before = (0..at.line).rev().find(on_screen);
        let from = before.map_or(0, |n| c.lines[n].words.end);
        let next = (at.line + 1..c.lines.len()).find(on_screen);
        let to = next.map_or(c.words.len(), |_| c.lines[at.line].words.end);
        &c.words[from..to]
    }
}

/// Puts the corrections on the base of `run`. `places` are the places on this
/// run; a row without one waits.
pub fn build<'a>(run: &Run<'a>, rows: &'a Rows, places: &'a Places) -> View<'a> {
    let mut view = View::default();
    for channel in &run.base.channels {
        let c = run.channel(channel.channel);
        let own: Vec<&Row> = rows
            .values()
            .filter(|r| r.channel == channel.channel)
            .collect();
        let mut pass = Pass::new(c, rows, places);
        pass.apply_all(&in_order(own));
        view.channels.push(pass.finish(channel.channel));
        view.states.append(&mut pass.states);
        view.covered_by.append(&mut pass.covered_by);
    }
    for r in rows.values() {
        // A row on a channel the run does not have found no place there.
        let missing = State::unplaced(match places.get(&r.id) {
            Some(Place::None(p)) => p.reason,
            _ => Reason::Place,
        });
        let state = if r.closed.is_some() {
            State::UNDONE
        } else {
            missing
        };
        view.states.entry(r.id).or_insert(state);
    }
    view.shown = screen_order(run.base, &view.channels);
    for n in 0..view.shown.len() {
        let at = view.shown[n];
        let corrected = view.passages_in(at).next().is_some();
        view.channels[at.channel].lines[at.line].corrected = corrected;
    }
    view
}

/// The lines on screen in the order they are read. Lines of the base keep
/// its order. A new line follows the one before it on its channel, and
/// stands among the lines of the other channel by start time.
fn screen_order(base: &Base, channels: &[ChannelView]) -> Vec<LineRef> {
    struct Next {
        at: LineRef,
        start_ms: i64,
        seq: Option<usize>,
    }
    // Per channel, last line first, so that the next one can be taken off.
    let mut waiting: Vec<Vec<Next>> = channels
        .iter()
        .enumerate()
        .map(|(channel, c)| {
            let on_screen = |l: &ViewLine| c.words[l.words.clone()].iter().any(|w| !w.hidden);
            let lines = c.lines.iter().enumerate().rev();
            lines
                .filter(|(_, l)| on_screen(l))
                .map(|(line, l)| Next {
                    at: LineRef { channel, line },
                    start_ms: l.start_ms,
                    seq: l.base.map(|n| base.channels[channel].lines[n].seq),
                })
                .collect()
        })
        .collect();
    let mut out = Vec::with_capacity(waiting.iter().map(Vec::len).sum());
    loop {
        let mut first: Option<(&Next, usize)> = None;
        for lines in &waiting {
            let Some(line) = lines.last() else { continue };
            // The next line of the base on this channel: nothing that comes
            // after it in the base may stand before it here.
            let seq = lines.iter().rev().find_map(|l| l.seq);
            let seq = seq.unwrap_or(usize::MAX);
            let before = first.is_none_or(|(other, other_seq)| {
                let both = line.seq.is_some() && other.seq.is_some();
                if both || (line.seq.is_some() && other_seq < seq) {
                    seq < other_seq
                } else if other.seq.is_some() && seq < other_seq {
                    true
                } else {
                    (line.start_ms, line.at.channel) < (other.start_ms, other.at.channel)
                }
            });
            if before {
                first = Some((line, seq));
            }
        }
        let Some(c) = first.map(|(line, _)| line.at.channel) else {
            return out;
        };
        out.extend(waiting[c].pop().map(|l| l.at));
    }
}

// ---- the state of a passage --------------------------------------------

/// What the model may say without a question: my words, what a row of the
/// passage replaced where it was made, and every reading I kept mine over.
pub(super) fn known_readings(rows: &Rows, passage: &[RowId], top: &Row) -> Vec<Reading> {
    let mut out = vec![mine(top)];
    for r in passage.iter().filter_map(|i| rows.get(i)) {
        out.push(r.replaced());
        out.extend(r.kept_over.iter().cloned());
    }
    out
}

/// A text row with at least one word: not a deletion.
fn has_words(row: &Row) -> bool {
    row.text().is_some_and(|t| !t.words.is_empty())
}

/// My words, as a reading.
pub(super) fn mine(row: &Row) -> Reading {
    let words = row.text().map_or(&[][..], |t| &t.words);
    reading_of(words.iter().map(|w| w.text.as_str()))
}

/// Whether the passage stands for words of the model, rather than being typed
/// between two of them. Of typed text only the newest row says so: it may have
/// been typed where an older deletion found nothing. A deletion has all that
/// was ever deleted.
pub(super) fn replaced_words(rows: &Rows, passage: &[RowId], top: &Row) -> bool {
    if has_words(top) {
        return !top.replaced().is_empty();
    }
    let mut rows = passage.iter().filter_map(|i| rows.get(i));
    rows.any(|r| !r.replaced().is_empty())
}

/// More new words than this together are new speech: no passage may hide so
/// many more than it replaced where it was made, and no move takes them along
/// without a question.
const NEW_WORDS: usize = 2;

/// Two passages on the same words, or in the same gap on the same side.
fn clash(a: &TextPlace, b: &TextPlace) -> bool {
    match (a.is_gap(), b.is_gap()) {
        (true, true) => a.lo == b.lo && a.side == b.side,
        (true, false) => b.lo < a.lo && a.lo < b.hi,
        (false, true) => a.lo < b.lo && b.lo < a.hi,
        (false, false) => a.lo < b.hi && b.lo < a.hi,
    }
}

/// A row of a passage, for the time it is on screen: until the next row of the
/// passage replaces it.
struct Step<'a> {
    top: &'a Row,
    place: &'a TextPlace,
    /// [`Row::order`] of the row, and of the one that replaces it.
    from: (i64, RowId, u32),
    until: Option<(i64, RowId, u32)>,
}

impl Step<'_> {
    /// Both are on screen at some time.
    fn meets(&self, other: &Step) -> bool {
        self.until.is_none_or(|t| other.from < t) && other.until.is_none_or(|t| self.from < t)
    }
}

/// Whether the words of a moved line are others by now: fewer than half of
/// them are there, or a stretch of new speech stands between them. Models
/// hear a word more or less in nearly every long line, and that says nothing
/// about who speaks.
fn lost_or_gained(before: &[String], now: &[String]) -> Option<Reason> {
    if same_reading(before, now) {
        return None;
    }
    let shared = common(before, now);
    if 2 * shared.len() < before.len() {
        return Some(Reason::Lost);
    }
    let mut gaps = between(&shared, before.len(), now.len());
    gaps.any(|(_, new)| new.len() > NEW_WORDS)
        .then_some(Reason::Gained)
}

// ---- the pass ----------------------------------------------------------

/// No word, or no line.
const NONE: usize = usize::MAX;
/// How far apart the lines of the base are in [`Line::rank`].
const GAP: u64 = 1 << 32;

struct Word<'a> {
    name: Name,
    text: &'a str,
    sep: Option<&'a str>,
    start: i64,
    end: i64,
    line: usize,
    hidden: bool,
    owner: Option<RowId>,
    edited: bool,
    prev: usize,
    next: usize,
}

/// The words of a line stand together: from `first` to `last`, both [`NONE`]
/// if it has none left.
#[derive(Debug, Clone, Copy)]
struct Line {
    person: Person,
    start: i64,
    end: i64,
    base: Option<usize>,
    first: usize,
    last: usize,
    next: usize,
    /// Ascending in reading order.
    rank: u64,
}

/// What an action changed, to take it back if one of its rows has no place.
enum Old {
    LineOf(usize, usize),
    Line(usize, Line),
}

struct Pass<'a> {
    run: ChannelRun<'a>,
    rows: &'a Rows,
    places: &'a Places,
    /// The base words first, each at its number.
    words: Vec<Word<'a>>,
    /// The first word in reading order.
    head: usize,
    lines: Vec<Line>,
    /// Where each typed word is, for those on screen.
    typed: HashMap<Name, usize>,
    /// One of the words of each text row that no other row replaced yet.
    held: HashMap<RowId, usize>,
    /// The passage of every text row as it sees it.
    chains: HashMap<RowId, Vec<RowId>>,
    old: Vec<Old>,
    /// The lines were numbered again since `old` was begun.
    ranked: bool,
    states: BTreeMap<RowId, State>,
    covered_by: BTreeMap<RowId, RowId>,
}

impl<'a> Pass<'a> {
    fn new(run: ChannelRun<'a>, rows: &'a Rows, places: &'a Places) -> Self {
        let n = run.words.len();
        let mut words = Vec::with_capacity(n + 64);
        let mut lines = Vec::with_capacity(run.lines.len() + 64);
        for (l, line) in run.lines.iter().enumerate() {
            let (first, last) = if line.words.is_empty() {
                (NONE, NONE)
            } else {
                (line.words.start, line.words.end - 1)
            };
            lines.push(Line {
                person: run.people[line.speaker],
                start: line.start_ms,
                end: line.end_ms,
                base: Some(l),
                first,
                last,
                next: if l + 1 < run.lines.len() { l + 1 } else { NONE },
                rank: (l as u64 + 1) * GAP,
            });
            for i in line.words.clone() {
                let w = &run.words[i];
                words.push(Word {
                    name: Name::Base(i),
                    text: &w.text,
                    sep: w.sep.as_deref(),
                    start: w.start_ms,
                    end: w.end_ms,
                    line: l,
                    hidden: false,
                    owner: None,
                    edited: false,
                    prev: i.checked_sub(1).unwrap_or(NONE),
                    next: if i + 1 < n { i + 1 } else { NONE },
                });
            }
        }
        Self {
            run,
            rows,
            places,
            words,
            head: if n > 0 { 0 } else { NONE },
            lines,
            typed: HashMap::new(),
            held: HashMap::new(),
            chains: HashMap::new(),
            old: Vec::new(),
            ranked: false,
            states: BTreeMap::new(),
            covered_by: BTreeMap::new(),
        }
    }

    fn apply_all(&mut self, active: &[&'a Row]) {
        for r in active.iter().filter(|r| r.text().is_some()) {
            self.chains.insert(r.id, chain(self.rows, r.id));
        }
        let usable = self.count_passages(active);
        for action in active.chunk_by(|a, b| a.action == b.action) {
            if action[0].text().is_some() {
                // The stretches of one save count each on its own.
                for &r in action.iter().filter(|r| usable.contains(&r.id)) {
                    self.apply_text(r);
                }
            } else {
                self.apply_together(action);
            }
        }
    }

    /// Decides which passages count: each by its newest row, the newest
    /// passage first. Gives the text rows that take part.
    fn count_passages(&mut self, active: &[&'a Row]) -> HashSet<RowId> {
        let newest: HashSet<RowId> = passages(self.rows).into_values().collect();
        let tops = active.iter().rev().copied();
        let tops = tops.filter(|r| newest.contains(&r.id));
        // Those that show and hide nothing here come last: they never wait
        // for another, but their steps take part only where none stands.
        let (tops, idle): (Vec<&Row>, Vec<&Row>) = tops.partition(|r| !self.is_idle(r));
        let first_idle = tops.len();
        let moves: Vec<(&Move, Option<&MovePlace>)> = active
            .iter()
            .filter_map(|r| match (&r.change, self.places.get(&r.id)) {
                (Change::Move(m), Some(Place::Move(p))) => Some((m, Some(p))),
                (Change::Move(m), _) => Some((m, None)),
                _ => None,
            })
            .collect();
        let mut counted: Vec<Step> = Vec::new();
        let mut usable = HashSet::new();
        for (n, r) in tops.into_iter().chain(idle).enumerate() {
            let passage = &self.chains[&r.id];
            let mut state = self.judge(r, passage, &moves);
            if !state.is_unplaced() {
                let part = self.taking_part(passage, r.id);
                let steps = self.steps(r, &part);
                let in_the_way = |newer: &&Step| {
                    let mut own = steps.iter();
                    own.any(|s| {
                        s.meets(newer) && (clash(s.place, newer.place) || self.twice(s, newer))
                    })
                };
                match counted.iter().find(in_the_way) {
                    None => {
                        usable.extend(part.iter().map(|(i, _)| *i));
                        counted.extend(steps);
                    }
                    Some(newer) if n < first_idle => {
                        state = State::unplaced(Reason::Covered);
                        self.covered_by.insert(r.id, newer.top.id);
                    }
                    Some(_) => {}
                }
            }
            for &i in passage {
                self.states.insert(i, state);
            }
        }
        usable
    }

    /// The rows of a passage that can be in another's way, from those that take
    /// part. One that shows and hides nothing is not.
    fn steps(&self, top: &'a Row, part: &[(RowId, &'a TextPlace)]) -> Vec<Step<'a>> {
        let shows = |(i, _): &&(RowId, &TextPlace)| !self.is_idle(&self.rows[i]);
        let step = |(i, place): &(RowId, &'a TextPlace)| {
            let replaces_it =
                |(m, _): &&(RowId, &TextPlace)| m != i && self.chains[m].binary_search(i).is_ok();
            let newer = part.iter().filter(replaces_it);
            Step {
                top,
                place,
                from: self.rows[i].order(),
                until: newer.map(|(m, _)| self.rows[m].order()).min(),
            }
        };
        part.iter().filter(shows).map(step).collect()
    }

    /// Shows nothing and hides nothing on this run, so it is in nobody's way:
    /// words typed and taken back again, or a deletion that finds nothing to
    /// delete.
    fn is_idle(&self, top: &Row) -> bool {
        let place = self.places.get(&top.id).and_then(Place::text);
        !has_words(top) && (place.is_none_or(TextPlace::is_gap) || self.is_taken_back(top))
    }

    /// Words typed between two others and taken back again. What the model has
    /// there on another run I never saw, so it stays visible.
    fn is_taken_back(&self, row: &Row) -> bool {
        !has_words(row) && !replaced_words(self.rows, &self.chains[&row.id], row)
    }

    /// Two corrections of one mistake, made on two runs: the older words would
    /// stand directly beside the newer passage, in one line, and that was made
    /// while they waited. On one screen this cannot happen, because typing
    /// beside typed words grows over them.
    fn twice(&self, older: &Step, newer: &Step) -> bool {
        let (p, q) = (older.place, newer.place);
        let at = match (p.hi == q.lo, q.hi == p.lo) {
            (true, _) => p.hi,
            (_, true) => p.lo,
            _ => return false,
        };
        // The word of a place that is next to the other one; for a gap the
        // word it stands beside.
        let line = |x: &TextPlace| {
            let before = if x.is_gap() {
                x.side == Some(Side::Left)
            } else {
                x.hi == at
            };
            self.run.line_of(at - usize::from(before && at > 0))
        };
        let unseen = |t: &Text| t.unseen.contains(&older.top.id);
        has_words(older.top) && line(p) == line(q) && newer.top.text().is_some_and(unseen)
    }

    /// The table of plan 22, section 4: the first line that fits counts. The
    /// same on every run, of this transcription or of another.
    fn judge(&self, top: &Row, passage: &[RowId], moves: &[(&Move, Option<&MovePlace>)]) -> State {
        let typed = has_words(top);
        let replaced = replaced_words(self.rows, passage, top);
        if !typed && !replaced {
            // Typed between two words and taken back again.
            return State::APPLIED;
        }
        let p = match self.places.get(&top.id) {
            Some(Place::Text(p)) if self.fits(p) => p,
            Some(Place::None(p)) => return State::unplaced(p.reason),
            _ => return State::unplaced(Reason::Place),
        };
        // Who speaks there; for a gap, at the word it stands beside. When a
        // deletion finds no words there is nothing to hear.
        let mut heard: Vec<Person> = match p.neighbour().filter(|_| p.is_gap()) {
            Some(i) if typed && i < self.run.words.len() => vec![self.run.heard(i)],
            _ => (p.lo..p.hi).map(|i| self.run.heard(i)).collect(),
        };
        heard.dedup();
        // A move that took words of the passage along says that I expect its
        // person there; one made while they were not on screen does not. Where
        // I have no word of my own, those of the model tell.
        let is_mine = |w: &TypedWord| w.keeps.and_then(Name::base).is_none();
        let has_mine = top.text().is_some_and(|t| t.words.iter().any(is_mine));
        let expected = |person: &Person| {
            let mut rows = passage.iter().filter_map(|i| self.rows.get(i));
            rows.any(|r| r.text().is_some_and(|t| t.who.contains(person)))
                || moves.iter().any(|(m, place)| {
                    let of = |n: &Name| n.row().is_some_and(|r| passage.binary_search(&r).is_ok());
                    let takes = |m: &MovePlace| (p.lo..p.hi).any(|i| m.takes(i));
                    m.to == *person
                        && (m.typed.iter().any(of) || (!has_mine && place.is_some_and(takes)))
                })
        };
        if !heard.iter().all(expected) {
            return State::unplaced(Reason::Speaker);
        }
        let said = self.run.reading(p.lo..p.hi);
        let made = top.made.text().map_or(0, |m| m.hi.saturating_sub(m.lo));
        if replaced && said.is_empty() {
            if typed {
                State::unplaced(Reason::NoneThere)
            } else {
                State::APPLIED
            }
        } else if known_readings(self.rows, passage, top)
            .iter()
            .any(|k| same_reading(&said, k))
        {
            State::APPLIED
        } else if p.hi - p.lo > made + NEW_WORDS {
            State::unplaced(Reason::NewSpeech)
        } else if !typed
            && !passage
                .iter()
                .filter_map(|i| self.rows.get(i))
                .any(|r| part_of(&said, &r.replaced()))
        {
            State::unplaced(Reason::OtherWords)
        } else {
            State::check(Reason::Wording)
        }
    }

    /// Whether a place can be one of this channel at all.
    fn fits(&self, p: &TextPlace) -> bool {
        p.run == self.run.id && p.lo <= p.hi && p.hi <= self.run.words.len()
    }

    /// The same for a boundary: -1 is the start of the channel, the number of
    /// its words the end.
    fn cut_fits(&self, p: &CutPlace) -> bool {
        let end = i64::try_from(self.run.words.len()).unwrap_or(i64::MAX);
        let mut sides = [p.left, p.right].into_iter().flatten();
        p.run == self.run.id && sides.all(|i| (-1..=end).contains(&i))
    }

    /// The rows of a passage that take part in the pass, and their places. An
    /// older row does so only if it has a place of its own inside that of
    /// every newer row that replaces it: the newest has all the words, the
    /// older ones matter for the splits and moves made in between.
    fn taking_part(&self, passage: &[RowId], newest: RowId) -> Vec<(RowId, &'a TextPlace)> {
        let places = self.places;
        let place = |i: &RowId| {
            let p = places.get(i).and_then(Place::text);
            p.filter(|p| self.fits(p))
        };
        if place(&newest).is_none() {
            return Vec::new();
        }
        let mut out: Vec<(RowId, &TextPlace)> = passage
            .iter()
            .filter_map(|i| Some((*i, place(i)?)))
            .collect();
        for newer in passage {
            let (Some(q), Some(older)) = (place(newer), self.chains.get(newer)) else {
                continue;
            };
            out.retain(|(i, p)| {
                i == newer || older.binary_search(i).is_err() || (q.lo <= p.lo && p.hi <= q.hi)
            });
        }
        out
    }

    /// A split, join or move: every row of the action, or none.
    fn apply_together(&mut self, action: &[&'a Row]) {
        self.old.clear();
        self.ranked = false;
        let (here, lines) = (self.run.id, self.lines.len());
        let mut got = Vec::with_capacity(action.len());
        for r in action {
            let result = match (&r.change, self.places.get(&r.id)) {
                (_, Some(Place::None(p))) => Err(p.reason),
                (Change::Move(m), Some(Place::Move(p))) if p.run == here => {
                    self.apply_move(r, m, p)
                }
                (Change::Split(c), Some(Place::Cut(p))) if self.cut_fits(p) => {
                    self.apply_split(c, p)
                }
                (Change::Join(c), Some(Place::Cut(p))) if self.cut_fits(p) => {
                    self.apply_join(r, c, p)
                }
                // Not on this run.
                _ => Err(Reason::Place),
            };
            got.push(result);
        }
        let waits = got.iter().any(Result::is_err);
        if waits {
            self.take_back(lines);
        }
        for (r, result) in action.iter().zip(got) {
            let state = match result {
                Err(reason) => State::unplaced(reason),
                Ok(_) if waits => State::unplaced(Reason::Action),
                Ok(None) => State::APPLIED,
                Ok(Some(reason)) => State::check(reason),
            };
            self.states.insert(r.id, state);
        }
    }

    fn take_back(&mut self, lines: usize) {
        while let Some(old) = self.old.pop() {
            match old {
                Old::LineOf(w, line) => self.words[w].line = line,
                Old::Line(l, line) => self.lines[l] = line,
            }
        }
        self.lines.truncate(lines);
        if self.ranked {
            self.rank_lines();
        }
    }

    // ---- reading

    fn find(&self, name: Name) -> Option<usize> {
        match name {
            Name::Base(i) => (i < self.run.words.len()).then_some(i),
            Name::Typed { .. } => self.typed.get(&name).copied(),
        }
    }

    fn base_word(&self, i: Option<i64>) -> Option<usize> {
        let i = usize::try_from(i?).ok()?;
        (i < self.run.words.len()).then_some(i)
    }

    /// A typed word that is not there because its row was closed.
    fn is_gone(&self, name: Name) -> bool {
        let row = name.row().and_then(|r| self.rows.get(&r));
        row.is_some_and(|r| r.closed.is_some())
    }

    fn rank(&self, line: usize) -> u64 {
        self.lines[line].rank
    }

    /// The outermost word of the passage that holds word `w`, on `side`.
    fn edge(&self, mut w: usize, side: Side) -> usize {
        let owner = self.words[w].owner;
        loop {
            let to = self.step(w, side);
            if owner.is_none() || to == NONE || self.words[to].owner != owner {
                return w;
            }
            w = to;
        }
    }

    fn step(&self, w: usize, side: Side) -> usize {
        match side {
            Side::Left => self.words[w].prev,
            Side::Right => self.words[w].next,
        }
    }

    /// The words from `first` to `last` in reading order.
    fn span(&self, first: usize, last: usize) -> Vec<usize> {
        let (mut out, mut w) = (Vec::new(), first);
        while w != NONE {
            out.push(w);
            if w == last {
                break;
            }
            w = self.words[w].next;
        }
        out
    }

    // ---- text

    fn apply_text(&mut self, r: &'a Row) {
        let (Some(text), Some(place)) = (r.text(), self.places.get(&r.id).and_then(Place::text))
        else {
            return;
        };
        if !self.replace(r.id, text, place) {
            // A row that takes part fits: no other passage stands between its
            // words, and its lines keep their order. Else it waits, and what
            // stood there stays.
            debug_assert!(false, "row {}: its place does not fit the words", r.id);
            for i in &self.chains[&r.id] {
                self.states.insert(*i, State::unplaced(Reason::Place));
            }
        }
    }

    /// The words of the place and of the rows this one replaces go or are
    /// hidden, its own come in. `false`: they do not stand together, or a line
    /// would stand in two places, and nothing was done.
    fn replace(&mut self, id: RowId, text: &'a Text, place: &TextPlace) -> bool {
        let older: Vec<RowId> = self.chains[&id]
            .iter()
            .copied()
            .filter(|i| *i != id)
            .collect();
        let Some(region) = self.region(place, &older) else {
            return false;
        };
        let neighbour = place.neighbour().and_then(|i| self.find(Name::Base(i)));
        // New words stand in the line of the lead; without it in that of the
        // first word covered, or of the neighbour.
        let lead = self.find(place.lead).or(region.first().copied());
        let Some(lead) = lead.or(neighbour) else {
            // Nothing is left on this channel: all is well if nothing was typed.
            return text.words.is_empty();
        };
        let line = self.words[lead].line;
        // The gap the region stands in.
        let (before, after) = match (region.first(), region.last(), neighbour) {
            (Some(&a), Some(&b), _) => (self.words[a].prev, self.words[b].next),
            // If a passage holds the neighbour, outside the whole passage.
            (_, _, Some(w)) if place.side == Some(Side::Left) => {
                let w = self.edge(w, Side::Right);
                (w, self.words[w].next)
            }
            (_, _, Some(w)) => {
                let w = self.edge(w, Side::Left);
                (self.words[w].prev, w)
            }
            _ => return text.words.is_empty(),
        };

        // My words: kept ones stay where they are.
        let mut left: HashMap<Name, usize> =
            region.iter().map(|&w| (self.words[w].name, w)).collect();
        let kept: HashMap<u32, usize> = place.kept.iter().copied().collect();
        let as_it_was = |&w: &usize| {
            let word = &self.words[w];
            (w, word.sep, word.hidden, word.owner)
        };
        let was: Vec<_> = region.iter().map(as_it_was).collect();
        let first_new = self.words.len();
        let mut out: Vec<(usize, bool)> = Vec::with_capacity(text.words.len());
        for (w, k) in text.words.iter().zip(0..) {
            let own = Name::Typed { row: id, k };
            let name = match w.keeps {
                // The word it is on this run; without one it is a typed word.
                Some(Name::Base(_)) => kept.get(&k).map_or(own, |&i| Name::Base(i)),
                Some(name) => name,
                None => own,
            };
            let old = left.remove(&name);
            let at = old.unwrap_or(self.words.len());
            if old.is_none() {
                self.words.push(Word {
                    name,
                    text: &w.text,
                    sep: None,
                    start: 0,
                    end: 0,
                    line,
                    hidden: false,
                    owner: None,
                    edited: true,
                    prev: NONE,
                    next: NONE,
                });
            }
            let word = &mut self.words[at];
            word.sep = w.sep.as_deref();
            word.hidden = false;
            word.owner = Some(id);
            out.push((at, old.is_none()));
        }
        self.keep_between(&out, before, after);

        let hidden: Vec<usize> = region
            .iter()
            .copied()
            .filter(|w| left.contains_key(&self.words[*w].name))
            .filter(|&w| self.words[w].name.base().is_some())
            .collect();
        let taken_back = self.is_taken_back(&self.rows[&id]);
        for &w in &hidden {
            self.words[w].hidden = !taken_back;
            self.words[w].owner = (!taken_back).then_some(id);
        }
        let words: Vec<usize> = out.into_iter().map(|(w, _)| w).collect();
        let words = self.put_hidden(&words, &hidden);
        if !self.keeps_lines_in_order(before, &words, after) {
            self.words.truncate(first_new);
            for (w, sep, hidden, owner) in was {
                let word = &mut self.words[w];
                (word.sep, word.hidden, word.owner) = (sep, hidden, owner);
            }
            return false;
        }

        for i in &older {
            self.held.remove(i);
        }
        for w in &region {
            self.typed.remove(&self.words[*w].name);
        }
        for &w in &words {
            if self.words[w].name.row().is_some() {
                self.typed.insert(self.words[w].name, w);
            }
        }
        if let Some(&w) = words.first().filter(|_| !taken_back) {
            self.held.insert(id, w);
        }
        self.link(&region, &words, before, after);
        self.time(&words);
        self.mark(&words);
        true
    }

    /// The words that `place` covers and those the `older` rows have now, in
    /// reading order. They stand together; `None` if they do not.
    fn region(&self, place: &TextPlace, older: &[RowId]) -> Option<Vec<usize>> {
        let covers = |w: usize| self.words[w].name.base().is_some_and(|i| place.covers(i));
        let holds = |w: usize| {
            let owner = self.words[w].owner;
            owner.is_some_and(|o| older.binary_search(&o).is_ok())
        };
        let held = older.iter().filter_map(|i| self.held.get(i).copied());
        let held: Vec<usize> = held.collect();
        let seed = if place.is_gap() {
            match held.first() {
                Some(&w) => w,
                None => return Some(Vec::new()),
            }
        } else {
            place.lo
        };
        let (mut first, mut last) = (seed, seed);
        while self.words[first].prev != NONE {
            let w = self.words[first].prev;
            if !covers(w) && !holds(w) {
                break;
            }
            first = w;
        }
        while self.words[last].next != NONE {
            let w = self.words[last].next;
            if !covers(w) && !holds(w) {
                break;
            }
            last = w;
        }
        let region = self.span(first, last);
        let all = region.iter().filter(|&&w| covers(w)).count() == place.hi - place.lo
            && held.iter().all(|w| region.contains(w));
        all.then_some(region)
    }

    /// The line of a word, if there is one.
    fn line_at(&self, w: usize) -> usize {
        self.words.get(w).map_or(NONE, |w| w.line)
    }

    /// Whether `words`, put between `before` and `after`, leave every line in
    /// one piece.
    fn keeps_lines_in_order(&self, before: usize, words: &[usize], after: usize) -> bool {
        let all = [before].into_iter().chain(words.iter().copied());
        let lines = all.chain([after]).filter(|w| *w != NONE);
        lines.map(|w| self.rank(self.words[w].line)).is_sorted()
    }

    /// A new word never stands in a line before that of the word on its left,
    /// or after that of the kept word on its right; `before` and `after` are
    /// the words beside the place. Where the correction was made this never
    /// acts.
    fn keep_between(&mut self, words: &[(usize, bool)], before: usize, after: usize) {
        let mut right = self.line_at(after);
        let mut limits = vec![NONE; words.len()];
        for (n, &(w, new)) in words.iter().enumerate().rev() {
            limits[n] = right;
            if !new {
                right = self.words[w].line;
            }
        }
        let mut left = self.line_at(before);
        for (&(w, new), &right) in words.iter().zip(&limits) {
            let mut line = self.words[w].line;
            if new {
                if right != NONE && self.rank(right) < self.rank(line) {
                    line = right;
                }
                if left != NONE && self.rank(left) > self.rank(line) {
                    line = left;
                }
                self.words[w].line = line;
            }
            left = line;
        }
    }

    /// Puts the hidden words among mine: in base order, each in its own line,
    /// there after the first word typed for it.
    fn put_hidden(&self, words: &[usize], hidden: &[usize]) -> Vec<usize> {
        let line = |w: usize| self.words[w].line;
        let mut out = Vec::with_capacity(words.len() + hidden.len());
        let mut hidden = hidden.iter().copied().peekable();
        let mut from = 0;
        while from < words.len() || hidden.peek().is_some() {
            // Up to the next kept word of the base, which has its own place.
            let is_base = |w: &usize| self.words[*w].name.base().is_some();
            let to = words[from..]
                .iter()
                .position(is_base)
                .map_or(words.len(), |n| from + n);
            let next = words.get(to).copied().unwrap_or(NONE);
            while let Some(first) = hidden.next_if(|&h| next == NONE || h < next) {
                let typed = &words[from..to];
                let own = line(first);
                let n = match typed.iter().position(|&w| line(w) == own) {
                    Some(n) => n + 1,
                    None => {
                        let earlier = |&w: &usize| self.rank(line(w)) < self.rank(own);
                        typed.iter().rposition(earlier).map_or(0, |n| n + 1)
                    }
                };
                out.extend_from_slice(&typed[..n]);
                from += n;
                out.push(first);
                while let Some(h) =
                    hidden.next_if(|&h| line(h) == own && (next == NONE || h < next))
                {
                    out.push(h);
                }
            }
            out.extend_from_slice(&words[from..to]);
            out.extend(words.get(to));
            from = to + 1;
        }
        out
    }

    /// Puts `words` where `region` stood, between `before` and `after`, and
    /// says anew where the lines they touch begin and end.
    fn link(&mut self, region: &[usize], words: &[usize], before: usize, after: usize) {
        let mut prev = before;
        for &w in words {
            self.words[w].prev = prev;
            self.set_next(prev, w);
            prev = w;
        }
        self.set_next(prev, after);
        if after != NONE {
            self.words[after].prev = prev;
        }
        let line_of = |pass: &Self, w: usize| if w == NONE { NONE } else { pass.words[w].line };
        let (left, right) = (line_of(self, before), line_of(self, after));
        let mut lines: Vec<usize> = Vec::new();
        for &w in region.iter().chain(words) {
            let l = self.words[w].line;
            if lines.last() != Some(&l) && !lines.contains(&l) {
                lines.push(l);
            }
        }
        for l in lines {
            if l != left {
                self.lines[l].first = if l == right { after } else { NONE };
            }
            if l != right {
                self.lines[l].last = if l == left { before } else { NONE };
            }
        }
        for &w in words.iter().rev() {
            let l = self.words[w].line;
            if l != left {
                self.lines[l].first = w;
            }
        }
        for &w in words {
            let l = self.words[w].line;
            if l != right {
                self.lines[l].last = w;
            }
        }
    }

    fn set_next(&mut self, w: usize, next: usize) {
        if w == NONE {
            self.head = next;
        } else {
            self.words[w].next = next;
        }
    }

    /// Typed words between two kept ones share the time of the base words
    /// they hide. Hiding none, they share the time between the word before
    /// and the word after, if both stand in their lines. Without time they
    /// have no length and stand at the smaller of the two edges.
    fn time(&mut self, words: &[usize]) {
        let stays = |pass: &Self, w: usize| {
            let word = &pass.words[w];
            word.name.base().is_some() && !word.hidden
        };
        let mut from = 0;
        while from < words.len() {
            let kept = words[from..].iter().position(|&w| stays(self, w));
            let to = kept.map_or(words.len(), |n| from + n);
            let group = &words[from..to];
            from = to + 1;
            let is_typed = |w: &&usize| self.words[**w].name.row().is_some();
            let typed: Vec<usize> = group.iter().filter(is_typed).copied().collect();
            let (Some(&first), Some(&last)) = (typed.first(), typed.last()) else {
                continue;
            };
            let there = |w: usize| Some(w).filter(|w| *w != NONE);
            let before = there(self.words[group[0]].prev);
            let after = there(self.words[group[group.len() - 1]].next);
            let hides = group
                .iter()
                .filter(|w| !is_typed(w))
                .map(|&w| &self.words[w]);
            let times = hides.fold(None, |t: Option<(i64, i64)>, w| {
                let (a, b) = t.unwrap_or((w.start, w.end));
                Some((a.min(w.start), b.max(w.end)))
            });
            let start_of = |w: usize| self.words[w].start;
            let (t0, t1) = match times {
                Some((t0, t1)) => (t0, after.map_or(t1, |a| t1.min(start_of(a)).max(t0))),
                None => {
                    let in_line = |w: Option<usize>, typed: usize| {
                        w.filter(|&w| self.words[w].line == self.words[typed].line)
                    };
                    let left = in_line(before, first).map(|w| self.words[w].end);
                    let right = in_line(after, last).map(start_of);
                    match (left, right) {
                        (Some(a), Some(b)) if a < b => (a, b),
                        _ => {
                            let t = left
                                .or(right)
                                .or(before.map(|w| self.words[w].end))
                                .or(after.map(start_of))
                                .unwrap_or(0);
                            let t = after.map_or(t, |a| t.min(start_of(a)));
                            (t, t)
                        }
                    }
                }
            };
            let n = typed.len() as i64;
            for (k, w) in typed.into_iter().enumerate() {
                let k = k as i64;
                self.words[w].start = t0 + (t1 - t0) * k / n;
                self.words[w].end = t0 + (t1 - t0) * (k + 1) / n;
            }
        }
    }

    /// A typed word is marked, unless it is one of the model's words again.
    fn mark(&mut self, words: &[usize]) {
        let (mut hidden, mut typed) = (Vec::new(), Vec::new());
        for &w in words {
            let word = &self.words[w];
            if word.name.row().is_some() {
                typed.push(w);
            } else if word.hidden {
                hidden.push(word.text);
            }
        }
        let texts: Vec<&str> = typed.iter().map(|&w| self.words[w].text).collect();
        let same = common(&hidden, &texts);
        for &w in &typed {
            self.words[w].edited = true;
        }
        for (_, n) in same {
            self.words[typed[n]].edited = false;
        }
    }

    // ---- moves, splits and joins: why the user should look, or why it waits

    fn apply_move(&mut self, r: &Row, m: &Move, p: &MovePlace) -> Result<Option<Reason>, Reason> {
        if p.hi > self.run.words.len() {
            return Err(Reason::Place);
        }
        let typed: HashSet<Name> = m.typed.iter().copied().collect();
        let out: HashSet<usize> = p.out.iter().copied().collect();
        let taken = |i: &usize| !out.contains(i);
        let mut lines: Vec<usize> = Vec::new();
        let words = (p.lo..p.hi).filter(taken);
        for w in words.chain(m.typed.iter().filter_map(|n| self.find(*n))) {
            let l = self.words[w].line;
            if lines.last() != Some(&l) && !lines.contains(&l) {
                lines.push(l);
            }
        }
        if lines.is_empty() {
            return Err(Reason::Words);
        }
        for l in lines {
            let line = self.lines[l];
            if line.person == m.to {
                continue;
            }
            // The line's words in turn: those that go, those that stay.
            let mut parts: Vec<(Person, usize, usize)> = Vec::new();
            for w in self.span(line.first, line.last) {
                let goes = match self.words[w].name {
                    Name::Base(i) => (p.lo..p.hi).contains(&i) && taken(&i),
                    name => typed.contains(&name),
                };
                let person = if goes { m.to } else { line.person };
                match parts.last_mut() {
                    Some(part) if part.0 == person => part.2 = w,
                    _ => parts.push((person, w, w)),
                }
            }
            self.divide(l, &parts);
        }
        let said = self.run.reading(p.lo..p.hi);
        if r.kept_over.iter().any(|k| same_reading(&said, k)) {
            return Ok(None);
        }
        if !p.out.is_empty() {
            return Ok(Some(Reason::Others));
        }
        Ok(lost_or_gained(&r.replaced(), &said))
    }

    fn apply_split(&mut self, c: &Cut, p: &CutPlace) -> Result<Option<Reason>, Reason> {
        let w = match self.find(p.word) {
            Some(w) => w,
            // It waits with its passage.
            None if c.inside && !self.is_gone(p.word) => return Err(Reason::Text),
            None => self.between_base_words(c, p).ok_or(Reason::Place)?,
        };
        // At the edge of a line it has no effect.
        if w != NONE && self.words[w].prev != NONE {
            let line = self.words[w].line;
            let (prev, l) = (self.words[w].prev, self.lines[line]);
            if self.words[prev].line == line {
                self.divide(line, &[(l.person, l.first, prev), (l.person, w, l.last)]);
            }
        }
        Ok(None)
    }

    /// The word after the boundary when its typed word is gone: between the
    /// two base words, directly beside the one its passage kept to. [`NONE`]:
    /// the end of the channel.
    fn between_base_words(&self, c: &Cut, p: &CutPlace) -> Option<usize> {
        if let (Some(left), true) = (p.left, c.keeps_to == Side::Left || p.right.is_none()) {
            return Some(match self.base_word(Some(left)) {
                Some(w) => self.words[self.edge(w, Side::Right)].next,
                None => self.head,
            });
        }
        p.right?;
        Some(match self.base_word(p.right) {
            Some(w) => self.edge(w, Side::Left),
            None => NONE,
        })
    }

    fn apply_join(&mut self, r: &Row, c: &Cut, p: &CutPlace) -> Result<Option<Reason>, Reason> {
        let waits = if c.inside {
            Reason::Text
        } else {
            Reason::Place
        };
        let a = self
            .beside_join(p.before, p.left, c.inside, c.in_line.0)
            .ok_or(waits)?;
        let b = self
            .beside_join(p.word, p.right, c.inside, c.in_line.1)
            .ok_or(waits)?;
        // Nothing is left of one of the two lines.
        let (Some(a), Some(b)) = (a, b) else {
            return Ok(None);
        };
        let (first, last) = (self.words[a].line, self.words[b].line);
        if c.inside && self.find(p.word).is_none() {
            // It took back a split inside those words, not a cut of the model.
            if self.lines[last].base.is_some() || self.another_split(r, p) {
                return Ok(None);
            }
        }
        if self.rank(first) > self.rank(last) {
            return Err(Reason::Place);
        }
        let (mut between, mut l) = (Vec::new(), first);
        while l != last {
            l = self.lines[l].next;
            between.push(l);
        }
        let person = self.lines[first].person;
        // A line can have lost its last word, a typed one.
        let has_word = |l: &&usize| self.lines[**l].first != NONE;
        if between
            .iter()
            .filter(has_word)
            .any(|&l| self.lines[l].person != person)
        {
            return Err(Reason::Speakers);
        }
        for l in between {
            self.append(first, l);
        }
        Ok(None)
    }

    /// The word beside a join; for a typed word that is gone, the base word on
    /// that side of the boundary, if it was in that line. `Some(None)`: the
    /// line had typed words only. `None`: it is not there.
    fn beside_join(
        &self,
        name: Name,
        base: Option<i64>,
        inside: bool,
        in_line: bool,
    ) -> Option<Option<usize>> {
        if let Some(w) = self.find(name) {
            return Some(Some(w));
        }
        if base.is_none() || (inside && !self.is_gone(name)) {
            return None;
        }
        if !in_line {
            return Some(None);
        }
        self.base_word(base).map(Some)
    }

    /// Another split between the same two base words, inside words that are
    /// gone too, that no later join took back.
    fn another_split(&self, join: &Row, p: &CutPlace) -> bool {
        let place = |r: &Row| self.places.get(&r.id).and_then(Place::cut);
        let active = || {
            let same = move |r: &&Row| r.channel == join.channel && r.closed.is_none();
            self.rows.values().filter(same)
        };
        active()
            .filter(|q| matches!(q.change, Change::Split(_)))
            .filter_map(|q| place(q).map(|at| (q, at)))
            .filter(|(_, at)| (at.left, at.right) == (p.left, p.right) && at.word != p.word)
            .filter(|(_, at)| self.is_gone(at.word))
            .any(|(q, at)| {
                !active().any(|x| {
                    matches!(x.change, Change::Join(_))
                        && x.order() > q.order()
                        && place(x).is_some_and(|x| x.word == at.word)
                })
            })
    }

    // ---- lines

    fn note_line(&mut self, l: usize) {
        self.old.push(Old::Line(l, self.lines[l]));
    }

    fn give_line(&mut self, first: usize, last: usize, line: usize) {
        for w in self.span(first, last) {
            self.old.push(Old::LineOf(w, self.words[w].line));
            self.words[w].line = line;
        }
    }

    /// A line becomes several, each a person and its first and last word. The
    /// first keeps the line. The outer ends keep their times, the inner ones
    /// take those of the words beside them, but stay inside the line: words
    /// typed in it can have later ones, and the next line has begun by then.
    fn divide(&mut self, line: usize, parts: &[(Person, usize, usize)]) {
        self.note_line(line);
        self.lines[line].person = parts[0].0;
        if parts.len() == 1 {
            return;
        }
        let (from, end) = (self.lines[line].start, self.lines[line].end);
        let inside = |t: i64| t.max(from).min(end);
        let mut at = line;
        for (n, &(person, first, last)) in parts.iter().enumerate() {
            let on_screen = |w: &usize| !self.words[*w].hidden;
            let mut words = self.span(first, last);
            if words.iter().any(on_screen) {
                words.retain(on_screen);
            }
            let start = if n == 0 {
                from
            } else {
                inside(self.words[words[0]].start)
            };
            let stop = if n + 1 == parts.len() {
                end
            } else {
                let ends = words.iter().map(|&w| self.words[w].end);
                inside(ends.max().unwrap_or(start))
            };
            if n > 0 {
                at = self.insert_line(at, person, start);
                self.give_line(first, last, at);
            }
            let l = &mut self.lines[at];
            (l.first, l.last, l.end) = (first, last, stop.max(start));
        }
    }

    /// A new line after line `at`.
    fn insert_line(&mut self, at: usize, person: Person, start: i64) -> usize {
        let new = self.lines.len();
        let next = self.lines[at].next;
        let room = |pass: &Self| {
            let low = pass.rank(at);
            let high = if next == NONE {
                low + 2 * GAP
            } else {
                pass.rank(next)
            };
            (low, high)
        };
        let (mut low, mut high) = room(self);
        if high - low < 2 {
            self.rank_lines();
            (low, high) = room(self);
        }
        self.note_line(at);
        self.lines[at].next = new;
        self.lines.push(Line {
            person,
            start,
            end: start,
            base: None,
            first: NONE,
            last: NONE,
            next,
            rank: low + (high - low) / 2,
        });
        new
    }

    /// Numbers the lines again, in reading order.
    fn rank_lines(&mut self) {
        self.ranked = true;
        // Line 0 is the first of the base and is never joined to another.
        let (mut l, mut rank) = (0, GAP);
        while l < self.lines.len() {
            self.lines[l].rank = rank;
            rank += GAP;
            l = self.lines[l].next;
        }
    }

    /// Puts the words of line `l`, the next one, at the end of line `to`.
    fn append(&mut self, to: usize, l: usize) {
        self.note_line(to);
        let gone = self.lines[l];
        if gone.first != NONE {
            self.give_line(gone.first, gone.last, to);
            if self.lines[to].first == NONE {
                self.lines[to].first = gone.first;
            }
            self.lines[to].last = gone.last;
        }
        let line = &mut self.lines[to];
        line.start = line.start.min(gone.start);
        line.end = line.end.max(gone.end);
        line.next = gone.next;
    }

    // ---- the result

    fn finish(&mut self, channel: Channel) -> ChannelView<'a> {
        let mut words = Vec::with_capacity(self.words.len());
        let mut lines = Vec::with_capacity(self.lines.len());
        let mut l = if self.lines.is_empty() { NONE } else { 0 };
        while l != NONE {
            let line = self.lines[l];
            let from = words.len();
            for w in self.span(line.first, line.last) {
                let w = &self.words[w];
                words.push(ViewWord {
                    name: w.name,
                    text: w.text,
                    sep: w.sep,
                    start_ms: w.start,
                    end_ms: w.end,
                    hidden: w.hidden,
                    owner: w.owner,
                    edited: w.edited,
                });
            }
            lines.push(ViewLine {
                person: line.person,
                start_ms: line.start,
                end_ms: line.end,
                base: line.base,
                words: from..words.len(),
                corrected: false,
            });
            l = line.next;
        }
        ChannelView {
            channel,
            words,
            lines,
        }
    }
}
