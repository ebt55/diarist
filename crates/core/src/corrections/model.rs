//! The base, the rows and the places.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::audio::echo::text::norm;
use crate::types::{Channel, EditKind, EditState, RunId};

/// `edits.id`.
pub type RowId = i64;

/// Every correction of a meeting, closed ones too.
pub type Rows = BTreeMap<RowId, Row>;

/// Where the rows sit on one run.
pub type Places = BTreeMap<RowId, Place>;

/// One person of the meeting (`speaker_identities.id`), whatever run they
/// appear in: always the end of the `same_as` chain, in a [`Run`] and in the
/// rows ([`translate_people`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Person(pub i64);

// ---- the base ----------------------------------------------------------

/// A run's transcript as the pipeline made it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Base {
    /// Every speaker row of the run, also those without a word.
    pub speakers: Vec<SpeakerKey>,
    pub channels: Vec<BaseChannel>,
}

/// What names a speaker within a run: a label alone is not unique.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SpeakerKey {
    pub channel: Channel,
    pub label: String,
}

/// The words recorded on one channel, in order, and the lines they stand in.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseChannel {
    pub channel: Channel,
    pub words: Vec<BaseWord>,
    /// One after the other they cover all words.
    pub lines: Vec<BaseLine>,
}

/// A stored word. Its number in its channel is its name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BaseWord {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// The model's own text where `text` differs from it (punctuation).
    pub raw_text: Option<String>,
    pub confidence: Option<f32>,
    pub raw_label: Option<String>,
    pub margin: Option<f32>,
    pub overlap: bool,
    /// What stands before the word; `None`: one space.
    pub sep: Option<String>,
}

impl BaseWord {
    /// The model's own text of the word: `raw_text`, else `text`.
    pub fn asr_text(&self) -> &str {
        self.raw_text.as_deref().unwrap_or(&self.text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseLine {
    pub words: Range<usize>,
    /// Index into [`Base::speakers`]: the one the model heard.
    pub speaker: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    /// The line's place among all lines of the run (`segments.seq`).
    pub seq: usize,
}

impl Base {
    /// Every channel is there once, its lines cover its words without a gap,
    /// and every line names a speaker there is. [`build`](super::build)
    /// relies on it.
    pub fn is_sound(&self) -> bool {
        self.channels.iter().enumerate().all(|(n, c)| {
            if self.channels[..n].iter().any(|o| o.channel == c.channel) {
                return false;
            }
            let mut next = 0;
            let covered = c.lines.iter().all(|l| {
                let fits = l.words.start == next && l.words.end >= next;
                next = l.words.end;
                fits && l.speaker < self.speakers.len()
            });
            covered && next == c.words.len()
        })
    }
}

/// A run, for the view and for placement.
#[derive(Debug, Clone, Copy)]
pub struct Run<'a> {
    pub(super) id: RunId,
    pub(super) base: &'a Base,
    pub(super) people: &'a [Person],
}

impl<'a> Run<'a> {
    /// `people` has the person of each of [`Base::speakers`]; `None` if it
    /// does not.
    pub fn new(id: RunId, base: &'a Base, people: &'a [Person]) -> Option<Self> {
        (people.len() == base.speakers.len()).then_some(Self { id, base, people })
    }

    /// The lines and words of `channel`; a run can lack one.
    pub(super) fn channel(&self, channel: Channel) -> ChannelRun<'a> {
        let c = self.base.channels.iter().find(|c| c.channel == channel);
        ChannelRun {
            id: self.id,
            words: c.map_or(&[][..], |c| &c.words),
            lines: c.map_or(&[][..], |c| &c.lines),
            people: self.people,
        }
    }
}

/// One recorded channel of a [`Run`].
#[derive(Debug, Clone, Copy)]
pub(super) struct ChannelRun<'a> {
    pub id: RunId,
    pub words: &'a [BaseWord],
    pub lines: &'a [BaseLine],
    pub people: &'a [Person],
}

impl ChannelRun<'_> {
    /// The number of the line that has base word `i`.
    pub fn line_of(&self, i: usize) -> usize {
        self.lines.partition_point(|l| l.words.end <= i)
    }

    /// The person the model hears at base word `i`.
    pub fn heard(&self, i: usize) -> Person {
        self.people[self.lines[self.line_of(i)].speaker]
    }

    /// The model's words `range`, as a reading.
    pub fn reading(&self, range: Range<usize>) -> Reading {
        reading_of(self.words[range].iter().map(|w| w.asr_text()))
    }

    /// The words `lo..hi` and up to [`CONTEXT`] on either side.
    pub fn around(&self, lo: usize, hi: usize) -> Around {
        let words = |r: Range<usize>| self.words[r].iter().map(AroundWord::of).collect();
        Around {
            left: words(lo.saturating_sub(CONTEXT)..lo),
            words: words(lo..hi),
            right: words(hi..(hi + CONTEXT).min(self.words.len())),
        }
    }
}

/// How many words on either side a place remembers.
pub(super) const CONTEXT: usize = 6;

// ---- names and readings ------------------------------------------------

/// What corrections refer to: never a position or a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Name {
    /// The word of this number in the base of the run a place is on.
    Base(usize),
    /// Word `k` of a text row; a row's words never change.
    Typed { row: RowId, k: u32 },
}

impl Name {
    pub(super) fn base(self) -> Option<usize> {
        match self {
            Name::Base(i) => Some(i),
            Name::Typed { .. } => None,
        }
    }

    pub(super) fn row(self) -> Option<RowId> {
        match self {
            Name::Base(_) => None,
            Name::Typed { row, .. } => Some(row),
        }
    }
}

/// `b7`, or `t3.0`.
impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Name::Base(i) => write!(f, "b{i}"),
            Name::Typed { row, k } => write!(f, "t{row}.{k}"),
        }
    }
}

impl FromStr for Name {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const BAD: &str = "not the name of a word";
        if let Some(i) = s.strip_prefix('b') {
            return i.parse().map(Name::Base).map_err(|_| BAD);
        }
        let (row, k) = s
            .strip_prefix('t')
            .and_then(|s| s.split_once('.'))
            .ok_or(BAD)?;
        Ok(Name::Typed {
            row: row.parse().map_err(|_| BAD)?,
            k: k.parse().map_err(|_| BAD)?,
        })
    }
}

/// Words as they are compared: without case and marks, empty ones left out.
pub type Reading = Vec<String>;

/// [`norm`], without its cost for the plain words most transcripts consist of.
pub(super) fn key(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    if bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(norm(text))
    }
}

pub(super) fn reading_of<'t>(words: impl Iterator<Item = &'t str>) -> Reading {
    words
        .map(key)
        .filter(|k| !k.is_empty())
        .map(Cow::into_owned)
        .collect()
}

// ---- the corrections ---------------------------------------------------

/// One row of `edits`.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: RowId,
    /// The rows of one command share it.
    pub action: RowId,
    pub seq: u32,
    /// When it was made.
    pub rev: i64,
    pub channel: Channel,
    pub closed: Option<ClosedBy>,
    /// Other readings of the model that are no surprise: the user kept this over
    /// them, or the correction Place here made it from knew them.
    pub kept_over: Vec<Reading>,
    pub change: Change,
    /// Where it was made.
    pub made: Place,
}

impl Row {
    /// `edits.kind`.
    pub fn kind(&self) -> EditKind {
        match self.change {
            Change::Text(_) => EditKind::Text,
            Change::Move(_) => EditKind::Reassign,
            Change::Split(_) => EditKind::Split,
            Change::Join(_) => EditKind::Join,
        }
    }

    /// A move that took no word of the model along.
    pub(crate) fn moves_typed_only(&self) -> bool {
        matches!((&self.change, &self.made), (Change::Move(_), Place::Move(p)) if p.lo == p.hi)
    }

    pub(super) fn order(&self) -> (i64, RowId, u32) {
        (self.rev, self.action, self.seq)
    }

    pub(super) fn text(&self) -> Option<&Text> {
        match &self.change {
            Change::Text(t) => Some(t),
            _ => None,
        }
    }

    pub(super) fn cut(&self) -> Option<&Cut> {
        match &self.change {
            Change::Split(c) | Change::Join(c) => Some(c),
            _ => None,
        }
    }

    /// The model's words where the correction was made: those a text row
    /// replaced, those between the ends of a move.
    pub(super) fn replaced(&self) -> Reading {
        self.made.around().map(Around::reading).unwrap_or_default()
    }
}

/// An enum with the string each variant is stored as.
macro_rules! stored_as {
    ($(#[$meta:meta])* $name:ident { $( $(#[$vmeta:meta])* $variant:ident => $text:literal, )+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $( $(#[$vmeta])* #[serde(rename = $text)] $variant, )+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }

            pub fn parse(s: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|v| v.as_str() == s)
            }
        }
    };
}

stored_as! {
    /// Why a row does not count any more (`edits.closed_by`).
    ClosedBy {
        /// Taken back.
        Undo => "undo",
        /// The line has the model's words again.
        Restore => "restore",
        /// The model was right, says the user in Review.
        UseModel => "use_model",
        /// It waited, and the user does not need it.
        Discard => "discard",
        /// Place here made it again somewhere else.
        Placed => "placed",
    }
}

/// Rows keep the persons they were made with. When the user says that one
/// person is another ("Give to a speaker"), a [`Run`] has the one that stays,
/// and the rows must have it too, before they are placed or put into a view:
/// or they would wait for a person nobody expects. `now` says who a person is
/// by then. Places name nobody.
pub fn translate_people(rows: &mut Rows, now: impl Fn(Person) -> Person) {
    for r in rows.values_mut() {
        let who = match &mut r.change {
            Change::Text(t) => &mut t.who,
            Change::Move(m) => {
                (m.from, m.to) = (now(m.from), now(m.to));
                &mut m.who
            }
            Change::Split(_) | Change::Join(_) => continue,
        };
        for p in who.iter_mut() {
            *p = now(*p);
        }
        who.sort_unstable();
        who.dedup();
    }
}

/// What a row does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Text(Text),
    Move(Move),
    Split(Cut),
    Join(Cut),
}

/// Other words for the words of its place.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Text {
    /// The text rows it replaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<RowId>,
    pub words: Vec<TypedWord>,
    /// The persons who are no surprise there: heard or shown when it was made,
    /// or known to the correction Place here made it from.
    pub who: Vec<Person>,
    /// The text rows that waited then, so that the user could not see them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unseen: Vec<RowId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypedWord {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sep: Option<String>,
    /// The word on screen it was; `None`: typed with this row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeps: Option<Name>,
}

/// A line, or part of one, given to another person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Move {
    /// The typed words it took along; the base words are in its place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub typed: Vec<Name>,
    pub from: Person,
    pub to: Person,
    /// The persons who are no surprise there: heard when it was made, or known
    /// to the correction Place here made it from.
    pub who: Vec<Person>,
}

/// What a split or a join knows of its boundary beyond the place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    /// Both words beside the boundary belong to one passage.
    pub inside: bool,
    /// The base word the boundary keeps to when its typed word is gone.
    pub keeps_to: Side,
    /// For a join: whether the base word on the left, and on the right, was
    /// in the line on that side.
    pub in_line: (bool, bool),
}

/// Which of its two neighbours a boundary, or a word typed between them,
/// belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
}

// ---- the places --------------------------------------------------------

/// A word of a place, kept so that the place can be read without its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AroundWord {
    pub text: String,
    /// The model's own text.
    pub own: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

impl AroundWord {
    fn of(w: &BaseWord) -> Self {
        Self {
            text: w.text.clone(),
            own: w.asr_text().to_owned(),
            start_ms: w.start_ms,
            end_ms: w.end_ms,
        }
    }
}

/// The words of a place and up to six on either side, in reading order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Around {
    pub left: Vec<AroundWord>,
    pub words: Vec<AroundWord>,
    pub right: Vec<AroundWord>,
}

impl Around {
    pub(super) fn reading(&self) -> Reading {
        reading_of(self.words.iter().map(|w| w.own.as_str()))
    }

    /// When it was said, start and end: its words, or for a place between two
    /// words the earlier of the two edges, twice.
    fn time(&self) -> Option<(i64, i64)> {
        if let Some(end) = self.words.iter().map(|w| w.end_ms).max() {
            return Some((self.words[0].start_ms, end));
        }
        let left = self.left.last().map(|w| w.end_ms);
        let right = self.right.first().map(|w| w.start_ms);
        let at = left.into_iter().chain(right).min()?;
        Some((at, at))
    }

    /// The same place on a clock that is `ms` ahead.
    pub(super) fn moved(mut self, ms: i64) -> Self {
        let parts = [&mut self.left, &mut self.words, &mut self.right];
        for w in parts.into_iter().flatten() {
            w.start_ms += ms;
            w.end_ms += ms;
        }
        self
    }
}

/// Where a row sits on a run. Its numbers and names of base words are those
/// of the run it says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Text(TextPlace),
    Move(MovePlace),
    Cut(CutPlace),
    None(NoPlace),
}

impl Place {
    pub(super) fn text(&self) -> Option<&TextPlace> {
        match self {
            Place::Text(p) => Some(p),
            _ => None,
        }
    }

    pub(super) fn cut(&self) -> Option<&CutPlace> {
        match self {
            Place::Cut(p) => Some(p),
            _ => None,
        }
    }

    /// `None` where nothing of the base is part of it.
    pub fn around(&self) -> Option<&Around> {
        match self {
            Place::Text(p) => Some(&p.around),
            Place::Move(p) => p.around.as_ref(),
            Place::Cut(p) => Some(&p.around),
            Place::None(p) => p.last.as_ref().and_then(|p| p.around()),
        }
    }

    /// When it was said, start and end, on the clock of the run it names. For
    /// one that is not on this run, that is an older one. `None` where nothing
    /// of the base is part of it: see [`Screen::time`](super::Screen::time).
    pub fn time(&self) -> Option<(i64, i64)> {
        self.around().and_then(Around::time)
    }

    /// Whether its numbers can be those of a place at all.
    pub(super) fn is_sound(&self) -> bool {
        match self {
            Place::Text(p) => {
                (p.lo < p.hi || (p.is_gap() && p.side.is_some()))
                    && p.kept.iter().all(|&(_, i)| p.covers(i))
            }
            Place::Move(p) => p.lo <= p.hi,
            Place::Cut(_) => true,
            Place::None(p) => p.last.as_ref().is_none_or(|p| p.is_sound()),
        }
    }
}

/// The base words `lo..hi`; `lo == hi` is the gap before word `lo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextPlace {
    pub run: RunId,
    pub lo: usize,
    pub hi: usize,
    /// For a gap: the neighbour it stands beside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    /// The word that gives new words their line.
    pub lead: Name,
    /// The base word each kept word is here, by its number in the row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<(u32, usize)>,
    pub around: Around,
    /// The last place that had words, while this one has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Around>,
}

impl TextPlace {
    pub(super) fn is_gap(&self) -> bool {
        self.lo == self.hi
    }

    /// Whether base word `i` is part of it.
    pub(super) fn covers(&self, i: usize) -> bool {
        (self.lo..self.hi).contains(&i)
    }

    /// The word a gap stands beside.
    pub(super) fn neighbour(&self) -> Option<usize> {
        match self.side {
            Some(Side::Left) => self.lo.checked_sub(1),
            _ => Some(self.lo),
        }
    }
}

/// The base words `lo..hi` without those in `out`. `lo == hi`: typed words
/// only, or none of its base words is on this run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovePlace {
    pub run: RunId,
    pub lo: usize,
    pub hi: usize,
    /// Words between the ends that stay where they are: the model hears
    /// somebody else there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around: Option<Around>,
    /// The oldest passage, as long as one of its end words is not found again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Around>,
}

impl MovePlace {
    /// Of typed words only.
    pub(super) fn without_words(run: RunId) -> Self {
        Self {
            run,
            lo: 0,
            hi: 0,
            out: Vec::new(),
            around: None,
            last: None,
        }
    }

    pub(super) fn takes(&self, i: usize) -> bool {
        (self.lo..self.hi).contains(&i) && !self.out.contains(&i)
    }
}

/// A boundary: between the words `before` and `word`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutPlace {
    pub run: RunId,
    pub before: Name,
    pub word: Name,
    /// The base word on its left, hidden ones counted; -1: the start of the
    /// channel. `None`: not found, the boundary rests on a typed word.
    pub left: Option<i64>,
    /// The one on its right; the number of words: the end of the channel.
    pub right: Option<i64>,
    pub around: Around,
}

/// Not found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoPlace {
    pub reason: Reason,
    /// The last sure place, its times moved to this run's clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Box<Place>>,
}

// ---- the states --------------------------------------------------------

/// What became of a row on the run (`edit_runs.state`, `edit_runs.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub state: EditState,
    /// For `check` and `unplaced`.
    pub reason: Option<Reason>,
}

impl State {
    pub(super) const APPLIED: State = State {
        state: EditState::Applied,
        reason: None,
    };
    pub(super) const UNDONE: State = State {
        state: EditState::Undone,
        reason: None,
    };

    pub(super) const fn check(reason: Reason) -> State {
        State {
            state: EditState::Check,
            reason: Some(reason),
        }
    }

    pub(super) const fn unplaced(reason: Reason) -> State {
        State {
            state: EditState::Unplaced,
            reason: Some(reason),
        }
    }

    pub(super) fn is_unplaced(self) -> bool {
        self.state == EditState::Unplaced
    }
}

stored_as! {
    /// Why a row waits in Review, or is shown there (`edit_runs.reason`).
    #[derive(TS)]
    #[ts(export)]
    Reason {
        // No place was found.
        /// The words beside it are not there.
        Neighbours => "neighbours",
        /// They are, but at another time.
        Time => "time",
        /// The model hears something new, and too little around it is the same.
        Context => "context",
        /// Another place fits as well.
        Second => "second",
        /// A word or phrase is not repeated as often as before.
        Repeats => "repeats",
        /// None of its words is there.
        Words => "words",
        /// Neither end of a moved line was found.
        Ends => "ends",
        /// Never placed.
        Place => "place",
        // It has a place, but does not count.
        /// The model hears a person there nobody expects.
        Speaker => "speaker",
        /// The model has no words where some were replaced.
        NoneThere => "none_there",
        /// Too many words are there that were not when it was made.
        NewSpeech => "new_speech",
        /// A deletion would hide a word that was not deleted.
        OtherWords => "other_words",
        /// A newer correction stands there.
        Covered => "covered",
        /// A boundary waits with the typed words it is in.
        Text => "text",
        /// A join of two persons.
        Speakers => "speakers",
        /// Another row of its command waits.
        Action => "action",
        // It counts, and the user should look at it.
        /// The model says something new there.
        Wording => "wording",
        /// Words of a moved line stay with others.
        Others => "others",
        /// Most words of a moved line are not there any more.
        Lost => "lost",
        /// Several new words stand next to each other in it.
        Gained => "gained",
        /// A move from before corrections had places: nobody looked for it yet.
        /// Only the store gives this.
        Legacy => "legacy",
    }
}

// ---- the passages ------------------------------------------------------

/// The rows that count, in the order they are applied.
pub(super) fn in_order<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Vec<&'a Row> {
    let mut out: Vec<&Row> = rows.into_iter().filter(|r| r.closed.is_none()).collect();
    out.sort_by_key(|r| r.order());
    out
}

/// The row and every row it replaces, directly or through others, ascending:
/// the passage as `row` sees it.
pub(super) fn chain(rows: &Rows, row: RowId) -> Vec<RowId> {
    let (mut seen, mut todo) = (HashSet::new(), vec![row]);
    while let Some(i) = todo.pop() {
        let Some(r) = rows.get(&i) else { continue };
        if seen.insert(i) {
            todo.extend(r.text().into_iter().flat_map(|t| &t.replaces));
        }
    }
    let mut out: Vec<RowId> = seen.into_iter().collect();
    out.sort_unstable();
    out
}

/// The newest row of the passage of each active text row. Only active rows
/// count, so undoing an edit that joined two passages parts them again.
pub(super) fn passages(rows: &Rows) -> HashMap<RowId, RowId> {
    let texts: Vec<&Row> = in_order(rows.values())
        .into_iter()
        .filter(|r| r.text().is_some())
        .collect();
    let replaced: HashSet<RowId> = texts
        .iter()
        .flat_map(|r| {
            r.text()
                .into_iter()
                .flat_map(|t| t.replaces.iter().copied())
        })
        .collect();
    let mut top = HashMap::new();
    for r in texts.iter().filter(|r| !replaced.contains(&r.id)) {
        for i in chain(rows, r.id) {
            top.insert(i, r.id);
        }
    }
    top
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fast_key_is_the_echo_gates_norm() {
        for t in [
            "yes",
            "don't",
            "Okay.",
            "25",
            "a b",
            " x ",
            "",
            "\u{2014}",
            "\u{fc}ber",
            "\u{4f1a}\u{8b70}",
            "\u{c9}",
            "e\u{301}",
            "10\u{a0}000",
        ] {
            assert_eq!(key(t), norm(t), "{t:?}");
        }
        assert!(matches!(key("yes"), Cow::Borrowed(_)));
    }

    #[test]
    fn accents_combining_marks_and_blanks_in_a_word() {
        // Case and punctuation go, an accent stays.
        assert_eq!(key("CAF\u{c9},"), "caf\u{e9}");
        assert_ne!(key("caf\u{e9}"), key("cafe"));
        // An accent written as a mark of its own goes: these are two words.
        assert_eq!(key("cafe\u{301}"), "cafe");
        assert_eq!(key("\u{130}zmir"), "izmir");
        // Vowel signs are letters. The sign that joins two consonants is not.
        assert_eq!(
            key("\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}\u{964}"),
            "\u{939}\u{93f}\u{928}\u{926}\u{940}"
        );
        // Blanks inside a word stay as they are, those around it go.
        assert_eq!(key(" New  York. "), "new  york");
        assert_eq!(key("10\u{a0}000"), "10\u{a0}000");
        let one = reading_of(["New York", "\u{2014}"].into_iter());
        assert_eq!(one, ["new york"]);
        assert_ne!(one, reading_of(["New", "York"].into_iter()));
    }

    #[test]
    fn names_round_trip() {
        for n in [
            Name::Base(0),
            Name::Base(59_999),
            Name::Typed { row: 12, k: 3 },
        ] {
            assert_eq!(n.to_string().parse(), Ok(n));
        }
        for bad in ["", "b", "t1", "x3", "b-1", "t1.x"] {
            assert!(bad.parse::<Name>().is_err(), "{bad}");
        }
    }

    #[test]
    fn stored_strings_are_read_back() {
        for &r in Reason::ALL {
            assert_eq!(
                serde_json::to_string(&r).unwrap(),
                format!("\"{}\"", r.as_str())
            );
            assert_eq!(Reason::parse(r.as_str()), Some(r));
        }
        let closed = ClosedBy::ALL.iter().map(|c| c.as_str());
        // The CHECK of `edits.closed_by`.
        assert!(closed.eq(["undo", "restore", "use_model", "discard", "placed"]));
        assert_eq!(ClosedBy::parse("redo"), None);
    }
}
