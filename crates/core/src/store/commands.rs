//! What the user does to a transcript, each command written once for both
//! stores over a [`CorrectionBackend`]: corrections by hand, Review, and the
//! names, colours and merges of speakers (docs/plans/22, sections 5 to 7).
//!
//! What a correction means is decided by the rules (`crate::corrections`).
//! Here its run is read, the rules are asked, and the difference between the
//! view before and after is written: only the lines a command touched. All
//! that can be refused is refused before the first write.
//!
//! The errors name ids, never what was said.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use super::corrections::{
    CorrectionBackend, EditRow, GivenName, Head, Identity, LineRow, NewLine, SpeakerRow,
};
use super::sqlite::now_ms;
use super::{is_hex_color, names, OriginalWords, StoreError, StoreResult};
use crate::corrections::format::{
    base_from_json, base_to_json, kept_over_from_json, kept_over_to_json, payload_from_json,
    payload_to_json, place_from_json, place_to_json,
};
use crate::corrections::people::{count_merged, heard_between};
use crate::corrections::{
    build, diff, place_all, translate_people, Around, AroundWord, Base, BaseChannel, BaseLine,
    BaseWord, Change, ClosedBy, Effects, FormatError, LineRef, Name, Patch, Person, Place, Places,
    Reason, Refused, Row, RowId, Rows, Run, Screen, Shown, SpeakerKey, View, ViewWord, Written,
};
use crate::transcript::{join_line, join_text};
use crate::types::{
    Channel, EditKind, EditRun, EditState, MeetingId, MeetingStatus, RunId, SegmentId, Speaker,
    SpeakerId, Word, WordId,
};
use crate::views::{
    default_speaker_name, AppliedCorrection, Corrected, Correction, MoveTarget, Refusal,
    ReviewItem, ReviewList, SeqShift, ShownAt, SpeakerView, Spot, TranscriptPage, TranscriptWords,
};

/// The label of a speaker the user made is this and a number.
const BY_USER: &str = "user_";

// ---- reading a transcript ------------------------------------------------------

pub(super) fn transcript_page(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    offset: u32,
    limit: u32,
) -> StoreResult<TranscriptPage> {
    let head = b.head(meeting)?;
    let mut page = TranscriptPage {
        run_id: head.run,
        rev: head.rev,
        total: 0,
        lines: Vec::new(),
    };
    if let Some(run) = head.run {
        let from = i64::from(offset);
        page.total = b.line_count(run)?;
        page.lines = b.line_views(run, from, from + i64::from(limit))?;
    }
    Ok(page)
}

pub(super) fn transcript_words(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    from: i64,
    to: i64,
) -> StoreResult<TranscriptWords> {
    let head = b.head(meeting)?;
    let words = match head.run {
        Some(run) => b.line_words(run, from, to)?,
        None => Vec::new(),
    };
    Ok(TranscriptWords {
        run_id: head.run,
        rev: head.rev,
        words,
    })
}

pub(super) fn all_speakers(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
) -> StoreResult<Vec<SpeakerView>> {
    let Some(run) = b.head(meeting)?.run else {
        return Ok(Vec::new());
    };
    let people = People::load(b, meeting, Some(run))?;
    let mut all = b.speaker_views(run)?;
    // A person can have a row left over that was only there for lines moved to
    // them, from before they were given a speaker.
    let is_theirs = |s: &SpeakerView| {
        let row = people.of(s.id).and_then(|person| people.row(person));
        s.segment_count > 0 || row.is_none_or(|row| row.speaker.id == s.id)
    };
    all.retain(is_theirs);
    Ok(all)
}

/// See [`super::RunStore::original_words`].
pub(super) fn original_words(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
) -> StoreResult<OriginalWords> {
    let head = b.head(meeting)?;
    let mut out = OriginalWords {
        run_id: head.run,
        rev: head.rev,
        lines: BTreeMap::new(),
    };
    let made = Made::of(b.edits(meeting)?);
    let Some(run_id) = head.run.filter(|_| !made.rows.is_empty()) else {
        return Ok(out);
    };
    let people = People::load(b, meeting, Some(run_id))?;
    let shown = Loaded::read(b, run_id, made, &people)?;
    let run = shown.run()?;
    let view = build(&run, &shown.rows, &shown.places);
    if !shown.heard.fits(&view, &people) {
        // The lines on screen are not these: none can be told.
        return Ok(out);
    }
    for (seq, &at) in view.shown.iter().enumerate() {
        if view.line(at).corrected {
            let heard = &shown.heard.base.channels[at.channel].words;
            let words = view.original(at).filter_map(|i| heard.get(i));
            out.lines.insert(seq as i64, words.cloned().collect());
        }
    }
    Ok(out)
}

/// The speakers the screen lists. One the user made is left out while it has
/// no lines and no merge; the dialog that moves a line still offers it.
pub(super) fn listed(speakers: Vec<SpeakerView>) -> Vec<SpeakerView> {
    let merged: BTreeSet<SpeakerId> = speakers.iter().filter_map(|s| s.merged_into).collect();
    let is_listed = |s: &SpeakerView| {
        !is_user_label(&s.engine_label)
            || s.segment_count > 0
            || s.merged_into.is_some()
            || merged.contains(&s.id)
    };
    speakers.into_iter().filter(is_listed).collect()
}

// ---- who is who ------------------------------------------------------------------

/// The person of a speaker that has none yet.
fn person_of(s: &Speaker) -> Identity {
    let name = s.display_name.clone();
    Identity {
        name: name.map_or(GivenName::None, GivenName::Set),
        color: s.color.clone(),
        ..Identity::new(s.meeting_id, made_by_user(s))
    }
}

pub(super) fn made_by_user(s: &Speaker) -> bool {
    is_user_label(&s.engine_label)
}

/// Whether the user made the speaker of this label, not a model.
pub(super) fn is_user_label(label: &str) -> bool {
    label.starts_with(BY_USER)
}

/// The name and the colour of somebody's speaker rows.
fn look_of(p: &Identity) -> (Option<String>, Option<String>) {
    let name = match &p.name {
        GivenName::Set(name) => Some(name.clone()),
        GivenName::None | GivenName::Cleared => None,
    };
    (name, p.color.clone())
}

/// `person` and who they are by now, one after the other: the `same_as` chain.
fn chain_of(all: &BTreeMap<i64, Identity>, person: i64) -> impl Iterator<Item = &Identity> {
    let next = move |p: &&Identity| all.get(&p.same_as?);
    // As many steps as there are persons at most, should the chain be a ring.
    std::iter::successors(all.get(&person), next).take(all.len())
}

/// Who `person` is by now: the end of the chain.
fn now_is(all: &BTreeMap<i64, Identity>, person: i64) -> i64 {
    chain_of(all, person).last().map_or(person, |p| p.id)
}

/// The speakers of a run and the persons of its meeting.
pub(super) struct People {
    /// By id. Each one has a person, also if it had none in the store.
    pub speakers: Vec<SpeakerRow>,
    pub all: BTreeMap<i64, Identity>,
    /// To write: rows of any run that got a person, and persons.
    pub linked: Vec<SpeakerRow>,
    pub changed: BTreeSet<i64>,
    /// Persons whose rows keep no line that a name was given from.
    pub forget: BTreeSet<i64>,
    /// Who was not the one they were taken for, that one, and that the
    /// corrections do not know it yet ([`count_wrong`]).
    pub wrong: Vec<(i64, i64)>,
    /// The first number that is free for a person and for a correction.
    pub next_id: i64,
}

impl People {
    pub fn load(
        b: &mut dyn CorrectionBackend,
        meeting: MeetingId,
        run: Option<RunId>,
    ) -> StoreResult<Self> {
        let all = b.identities(meeting)?;
        let is_first = all.is_empty();
        let mut people = Self {
            speakers: match run {
                Some(run) => b.speakers(run)?,
                None => Vec::new(),
            },
            all: all.into_iter().map(|p| (p.id, p)).collect(),
            linked: Vec::new(),
            changed: BTreeSet::new(),
            forget: BTreeSet::new(),
            wrong: Vec::new(),
            next_id: b.next_id()?,
        };
        people.link_all();
        if let Some(run) = run.filter(|_| is_first) {
            people.add_unplaced(b, meeting, run)?;
        }
        Ok(people)
    }

    /// On a meeting from before there were persons: whoever was named while
    /// recording and found no speaker afterwards. Their live transcript was
    /// kept for that (`engine_info.unplaced_names` of the run `shown`).
    fn add_unplaced(
        &mut self,
        b: &mut dyn CorrectionBackend,
        meeting: MeetingId,
        shown: RunId,
    ) -> StoreResult<()> {
        let unplaced = b.run(shown)?.engine_info["unplaced_names"].as_u64();
        if unplaced.unwrap_or(0) == 0 {
            return Ok(());
        }
        let runs = b.runs(meeting)?.into_iter();
        let Some(live) = runs.rev().find(|r| r.is_live && r.id != shown) else {
            return Ok(());
        };
        for row in b.speakers(live.id)? {
            let name = &row.speaker.display_name;
            let is_there = self
                .speakers
                .iter()
                .any(|s| s.speaker.display_name == *name);
            if name.is_some() && !is_there {
                self.person_for(&row);
            }
        }
        Ok(())
    }

    /// Gives every speaker without a person a new one.
    pub fn link_all(&mut self) {
        for n in 0..self.speakers.len() {
            let row = self.speakers[n].clone();
            self.speakers[n].person = Some(self.person_for(&row));
        }
    }

    /// The person of a row of any run, also one that is not written yet.
    pub fn person_of(&self, row: &SpeakerRow) -> Option<i64> {
        let is_it = |s: &&SpeakerRow| s.speaker.id == row.speaker.id;
        let linked = || self.linked.iter().find(is_it)?.person;
        row.person.or_else(linked)
    }

    /// The same, a new one if it has none.
    pub fn person_for(&mut self, row: &SpeakerRow) -> i64 {
        self.person_of(row).unwrap_or_else(|| {
            let person = self.add(person_of(&row.speaker));
            self.linked.push(SpeakerRow {
                speaker: row.speaker.clone(),
                person: Some(person),
            });
            person
        })
    }

    /// The number the user's screen has for somebody. Who is not stored yet has
    /// none that stays: it can be another one's by the time it is named. They
    /// go by a speaker of theirs, below zero.
    pub fn number_of(&self, person: Person) -> i64 {
        let own = self.linked.iter().find(|s| s.person == Some(person.0));
        own.map_or(person.0, |s| -s.speaker.id.0)
    }

    /// Who has this number.
    pub fn numbered(&self, b: &mut dyn CorrectionBackend, number: i64) -> StoreResult<i64> {
        if number >= 0 {
            return Ok(number);
        }
        let nobody = || StoreError::not_found("person", number);
        let row = b.speaker(SpeakerId(number.checked_neg().ok_or_else(nobody)?));
        let row = match row {
            Err(StoreError::NotFound { .. }) => return Err(nobody()),
            row => row?,
        };
        self.person_of(&row).ok_or_else(nobody)
    }

    pub fn add(&mut self, new: Identity) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.changed.insert(id);
        self.all.insert(id, Identity { id, ..new });
        id
    }

    /// Somebody new who is `person`: no run has two rows of one identity.
    pub fn twin(&mut self, person: i64) -> i64 {
        let new = self.all.get(&person).map(|p| Identity {
            same_as: Some(person),
            ..Identity::new(p.meeting, p.by_user)
        });
        new.map_or(person, |new| self.add(new))
    }

    /// `one` is `other`, who gets the name and the colour. Both are the end of
    /// their `same_as` chain. A guess can be taken back ([`People::decide`]).
    pub fn join(&mut self, one: Person, other: Person, is_guess: bool) {
        let Some(from) = self.all.get_mut(&one.0).filter(|_| one != other) else {
            return;
        };
        (from.same_as, from.is_guess) = (Some(other.0), is_guess);
        let (name, color) = (from.name.clone(), from.color.clone());
        if let Some(to) = self.all.get_mut(&other.0) {
            to.name = name;
            to.color = color.or(to.color.take());
        }
        self.changed.extend([one.0, other.0]);
    }

    /// Who `person` is if no guess counts.
    pub fn apart(&self, person: i64) -> Person {
        let mut chain = chain_of(&self.all, person);
        let is_last = |p: &&Identity| p.is_guess || p.same_as.is_none();
        Person(chain.find(is_last).map_or(person, |p| p.id))
    }

    /// The same, and whoever they are taken for: a name or a colour that is
    /// given to the one is the other one's, too.
    fn with_guess(&self, person: i64) -> Vec<i64> {
        let chain = chain_of(&self.all, self.apart(person).0);
        chain.map(|p| p.id).collect()
    }

    /// The name and the colour the user gave to somebody. Those they have only
    /// because they are taken for another one are not theirs.
    pub fn said_of(&self, person: i64) -> (GivenName, Option<String>) {
        let own = self.apart(person);
        let is_said = |_: &&Identity| !self.is_guessed(own);
        let said = self.all.get(&own.0).filter(is_said);
        said.map_or((GivenName::None, None), |p| {
            (p.name.clone(), p.color.clone())
        })
    }

    /// Whether the name of `person` is a guess.
    pub fn is_guessed(&self, person: Person) -> bool {
        let mut all = self.all.values();
        all.any(|p| p.is_guess && self.now(p.id) == person)
    }

    /// Ends the guesses about these persons. If one was right, the two are one
    /// from now on. If not, they are two again: the name goes back, and so
    /// does the colour, unless the user chose another one meanwhile; those of a
    /// merged voice are the ones of whoever has the name. The line the name was
    /// given from stays with the one who was named there, for whom it is still
    /// true. Whom they were taken for has it only from a switch.
    pub fn decide(&mut self, about: impl Fn(Person) -> bool, is_right: bool) {
        let guesses = self.all.values().filter(|p| p.is_guess);
        let guesses = guesses.filter(|p| about(self.now(p.id)));
        let guesses: Vec<Identity> = guesses.cloned().collect();
        for p in &guesses {
            if let Some(one) = self.all.get_mut(&p.id) {
                one.is_guess = false;
                one.same_as = p.same_as.filter(|_| is_right);
            }
            self.changed.insert(p.id);
            let other = p.same_as.filter(|_| !is_right);
            let mut colors = other.map_or(Vec::new(), |id| self.colors_of_name(id));
            colors.extend(p.color.clone());
            if let Some(other) = other.and_then(|id| self.all.get_mut(&id)) {
                // A guess goes only to somebody without a name.
                other.name = GivenName::None;
                other.color.take_if(|c| colors.contains(c));
                self.changed.insert(other.id);
                self.wrong.push((p.id, other.id));
            }
        }
        // Now that all of them are apart.
        for (_, other) in self.wrong.clone() {
            self.forget_line(other);
        }
    }

    /// The colours of everybody else who has the name of `person`.
    fn colors_of_name(&self, person: i64) -> Vec<String> {
        let name = |p: &Identity| look_of(p).0.map(|name| plain(&name));
        let theirs = self.all.get(&person).and_then(name);
        let others = self.all.values();
        let others = others.filter(|p| p.id != person && theirs.is_some() && name(p) == theirs);
        others.filter_map(|p| p.color.clone()).collect()
    }

    /// The line a name was given from says nothing about this person, on any
    /// run.
    fn forget_line(&mut self, person: i64) {
        let is_them = |p: &i64| self.now(*p) == self.now(person);
        let them: Vec<i64> = self.all.keys().copied().filter(is_them).collect();
        self.forget.extend(them);
        for s in &mut self.speakers {
            if s.person.is_some_and(|p| self.forget.contains(&p)) {
                (s.speaker.name_anchor_start_ms, s.speaker.name_anchor_end_ms) = (None, None);
            }
        }
    }

    /// Writes the persons that are new or changed, and who the speakers are
    /// that had none.
    pub fn write(&mut self, b: &mut dyn CorrectionBackend) -> StoreResult<()> {
        let ids = std::mem::take(&mut self.changed);
        let changed = || ids.iter().filter_map(|id| self.all.get(id));
        // Whoever another one is comes first: the row must be there.
        for person in changed().filter(|p| p.same_as.is_none()) {
            b.put_identity(person)?;
        }
        for person in changed().filter(|p| p.same_as.is_some()) {
            b.put_identity(person)?;
        }
        for row in self.linked.drain(..) {
            b.write_speaker(&row)?;
        }
        let forget = std::mem::take(&mut self.forget);
        let meeting = forget.first().and_then(|id| self.all.get(id));
        for run in meeting.map_or(Ok(Vec::new()), |p| b.runs(p.meeting))? {
            for mut row in b.speakers(run.id)? {
                let s = &mut row.speaker;
                let has_line = s.name_anchor_start_ms.is_some();
                if has_line && row.person.is_some_and(|p| forget.contains(&p)) {
                    (s.name_anchor_start_ms, s.name_anchor_end_ms) = (None, None);
                    b.write_speaker(&row)?;
                }
            }
        }
        Ok(())
    }

    pub fn now(&self, person: i64) -> Person {
        Person(now_is(&self.all, person))
    }

    fn get(&self, id: SpeakerId) -> Option<&SpeakerRow> {
        self.speakers.iter().find(|s| s.speaker.id == id)
    }

    /// The person of a speaker row; `None`: it is not one of this run.
    pub fn of(&self, id: SpeakerId) -> Option<Person> {
        Some(self.now(self.get(id)?.person?))
    }

    /// The row that stands for a person on this run. Two can, once the user
    /// said they are one: the older is the one the model heard.
    pub fn row(&self, person: Person) -> Option<&SpeakerRow> {
        let is_theirs = |s: &&SpeakerRow| s.person.map(|p| self.now(p)) == Some(person);
        self.speakers.iter().find(is_theirs)
    }

    /// Who is shown for a person: the one they were merged into, if any.
    pub fn shown_as(&self, person: Person) -> Person {
        let row = self.row(person);
        let root = row.and_then(|s| self.of(s.speaker.merged_into?));
        root.unwrap_or(person)
    }

    /// Their name on screen; `None`: not on this run, and without a name.
    fn name(&self, person: Person) -> Option<String> {
        let person = self.shown_as(person);
        if let Some(SpeakerRow { speaker: s, .. }) = self.row(person) {
            let name = s.display_name.clone();
            return Some(name.unwrap_or_else(|| default_speaker_name(&s.engine_label)));
        }
        match &self.all.get(&person.0)?.name {
            GivenName::Set(name) => Some(name.clone()),
            GivenName::None | GivenName::Cleared => None,
        }
    }

    /// The person a line is given to; `None`: there is no such speaker.
    fn target(&mut self, meeting: MeetingId, to: &MoveTarget) -> Option<Person> {
        match to {
            MoveTarget::Speaker(id) => self.of(*id).map(|p| self.shown_as(p)),
            MoveTarget::New { name } => {
                let name = name.as_deref().map_or("", str::trim);
                let new = Identity {
                    name: match name {
                        "" => GivenName::None,
                        name => GivenName::Set(name.to_owned()),
                    },
                    ..Identity::new(meeting, true)
                };
                Some(Person(self.add(new)))
            }
        }
    }

    /// The person of each speaker of the base of a run with these `rows`.
    pub fn of_base(&self, rows: &[SpeakerRow], heard: &Heard) -> StoreResult<Vec<Person>> {
        let person = |k: &SpeakerKey| {
            let row = rows.iter().find(|s| is_row_of(s, k));
            row.and_then(|s| s.person).map(|id| self.now(id))
        };
        let people = heard.base.speakers.iter().map(person);
        people.collect::<Option<_>>().ok_or_else(|| {
            StoreError::Backend(format!("run {} lacks a speaker of its base", heard.run))
        })
    }

    /// The name and the colour a person has, for each of their rows.
    pub fn look(&self, person: i64) -> (Option<String>, Option<String>) {
        let now = self.all.get(&now_is(&self.all, person));
        now.map_or((None, None), look_of)
    }

    /// A speaker row for somebody who has a line on this run and no row yet.
    pub fn new_row(
        &self,
        person: Person,
        run: RunId,
        meeting: MeetingId,
        channel: Channel,
    ) -> SpeakerRow {
        // No name on screen twice: "Speaker 3" can be `spk_2` or `user_3`.
        let number = |s: &SpeakerRow| -> u32 {
            let label = &s.speaker.engine_label;
            let heard = label.strip_prefix("spk_").and_then(|n| n.parse().ok());
            let heard = heard.map(|n: u32| n.saturating_add(1));
            let made = label.strip_prefix(BY_USER).and_then(|n| n.parse().ok());
            heard.or(made).unwrap_or(0)
        };
        let last = self.speakers.iter().map(number).max().unwrap_or(0);
        let (display_name, color) = self.look(person.0);
        SpeakerRow {
            speaker: Speaker {
                id: SpeakerId(0),
                run_id: run,
                meeting_id: meeting,
                channel,
                engine_label: format!("{BY_USER}{}", last.saturating_add(1)),
                display_name,
                color,
                global_id: None,
                merged_into: None,
                needs_review: false,
                name_anchor_start_ms: None,
                name_anchor_end_ms: None,
            },
            person: Some(person.0),
        }
    }

    /// The same, stored.
    fn add_row(
        &mut self,
        b: &mut dyn CorrectionBackend,
        person: Person,
        run: RunId,
        meeting: MeetingId,
        channel: Channel,
    ) -> StoreResult<SpeakerId> {
        let mut row = self.new_row(person, run, meeting, channel);
        let id = b.insert_speaker(&row)?;
        row.speaker.id = id;
        self.speakers.push(row);
        Ok(id)
    }
}

// ---- a run with its corrections ----------------------------------------------------

pub(super) fn is_row_of(s: &SpeakerRow, k: &SpeakerKey) -> bool {
    (s.speaker.channel, &s.speaker.engine_label) == (k.channel, &k.label)
}

pub(super) fn key_of(s: &SpeakerRow) -> SpeakerKey {
    SpeakerKey {
        channel: s.speaker.channel,
        label: s.speaker.engine_label.clone(),
    }
}

/// What the models heard on a run, and the lines it is stored as.
pub(super) struct Heard {
    pub run: RunId,
    pub base: Base,
    /// The base is not stored yet.
    pub is_new: bool,
    pub lines: Vec<LineRow>,
}

/// The base of a run, if one is stored. [`StoreError::Unreadable`]: it is, and
/// cannot be read.
pub(super) fn stored_base(b: &mut dyn CorrectionBackend, run: RunId) -> StoreResult<Option<Base>> {
    let Some(json) = b.base(run)? else {
        return Ok(None);
    };
    let base = base_from_json(&json);
    match base.and_then(|b| b.is_sound().then_some(b).ok_or(FormatError::Damaged)) {
        Ok(base) => Ok(Some(base)),
        Err(why) => {
            log::warn!("base of run {run} {why}");
            Err(StoreError::Unreadable(run))
        }
    }
}

impl Heard {
    /// `speakers` are those of the run.
    pub fn read(
        b: &mut dyn CorrectionBackend,
        run: RunId,
        speakers: &[SpeakerRow],
    ) -> StoreResult<Self> {
        match stored_base(b, run)? {
            Some(base) => Ok(Self {
                run,
                base,
                is_new: false,
                lines: b.lines(run)?,
            }),
            None => Self::from_lines(b, run, speakers),
        }
    }

    /// From the lines as they are stored, whatever was done to them.
    pub fn from_lines(
        b: &mut dyn CorrectionBackend,
        run: RunId,
        speakers: &[SpeakerRow],
    ) -> StoreResult<Self> {
        let lines = b.lines(run)?;
        let words = b.line_words(run, i64::MIN, i64::MAX)?;
        let base = base_of(speakers, &lines, words);
        if !base.is_sound() {
            return Err(StoreError::Backend(format!("the lines of run {run}")));
        }
        Ok(Self {
            run,
            base,
            is_new: true,
            lines,
        })
    }

    /// Whether the stored lines are those of `view`. If not, something wrote
    /// them past the corrections.
    pub fn fits(&self, view: &View, people: &People) -> bool {
        let same = |(n, (l, at)): (usize, (&LineRow, &LineRef))| {
            let v = view.line(*at);
            l.seq == n as i64
                && l.channel == view.channels[at.channel].channel
                && (l.start_ms, l.end_ms) == (v.start_ms, v.end_ms)
                && people.of(l.speaker) == Some(v.person)
                // A new base was made from the words: they are right.
                && (self.is_new || l.text == text_of(view, *at))
        };
        let stored = &self.lines;
        let lines = stored.iter().zip(&view.shown);
        stored.len() == view.shown.len() && lines.enumerate().all(same)
    }

    /// The run with `people`, one for each speaker of the base.
    pub fn with<'a>(&'a self, people: &'a [Person]) -> StoreResult<Run<'a>> {
        Run::new(self.run, &self.base, people)
            .ok_or_else(|| StoreError::Backend(format!("base of run {}", self.run)))
    }
}

/// See [`super::RunStore::heard`].
pub(super) fn heard(b: &mut dyn CorrectionBackend, run: RunId) -> StoreResult<Base> {
    b.run(run)?;
    let speakers = b.speakers(run)?;
    Ok(Heard::read(b, run, &speakers)?.base)
}

/// The text of a line on screen.
fn text_of(view: &View, at: LineRef) -> String {
    join_line(view.shown_words(at).map(|w| (w.text, w.sep)))
}

/// Every correction of a meeting, closed ones too.
#[derive(Default)]
pub(super) struct Made {
    pub rows: Rows,
    pub edits: HashMap<RowId, EditRow>,
    /// Moves from before corrections had places, by id. They have only their
    /// times, and are part of the base.
    pub old_moves: Vec<EditRow>,
    /// What cannot be read, damaged or from a newer version, is left out of
    /// everything but this. The rest of the meeting goes on without it.
    pub unread: Vec<EditRow>,
}

impl Made {
    pub fn of(edits: Vec<EditRow>) -> Self {
        let mut made = Self::default();
        for e in edits {
            match row_of(&e) {
                Ok(row) => {
                    made.rows.insert(e.id, row);
                    made.edits.insert(e.id, e);
                }
                Err(FormatError::NoVersion) if e.rev == 0 => made.old_moves.push(e),
                Err(_) => {
                    log::warn!("correction {} cannot be read and is left out", e.id);
                    made.unread.push(e);
                }
            }
        }
        made
    }

    /// Stores these corrections again: they know more persons now.
    pub fn store(&self, b: &mut dyn CorrectionBackend, ids: &BTreeSet<RowId>) -> StoreResult<()> {
        for id in ids {
            if let (Some(row), Some(e)) = (self.rows.get(id), self.edits.get(id)) {
                b.put_edit(&EditRow {
                    payload: payload_to_json(&row.change, &row.made),
                    ..e.clone()
                })?;
            }
        }
        Ok(())
    }

    /// What no view knows of, and why it waits.
    pub fn others(&self) -> Vec<(EditRow, Option<Reason>)> {
        let old = self.old_moves.iter().map(|e| (e, Some(Reason::Legacy)));
        let unread = self.unread.iter().map(|e| (e, None));
        old.chain(unread).map(|(e, why)| (e.clone(), why)).collect()
    }
}

/// Whoever is one of `pairs` is no surprise where a correction knows the other
/// one ([`count_merged`]). `made` are the corrections as they are stored, with
/// the persons each was made with, `rows` the same with those who they are by
/// now. Gives those to store again.
pub(super) fn count_also(
    made: &mut Rows,
    rows: &mut Rows,
    pairs: &[(Person, Person)],
) -> BTreeSet<RowId> {
    let mut out = BTreeSet::new();
    for (id, more) in count_merged(rows, pairs) {
        if let Some(who) = made.get_mut(&id).and_then(|r| r.change.known_mut()) {
            who.extend(more);
            who.sort_unstable();
        }
        out.insert(id);
    }
    out
}

/// The same for whoever was not the one they were taken for: the corrections
/// that count on the run `shown` were seen at the lines of both, and stay
/// there.
pub(super) fn count_wrong(
    b: &mut dyn CorrectionBackend,
    shown: Option<RunId>,
    people: &mut People,
    made: &mut Made,
    rows: &mut Rows,
) -> StoreResult<BTreeSet<RowId>> {
    let wrong = std::mem::take(&mut people.wrong).into_iter();
    let wrong = wrong.map(|(one, other)| (people.now(one), people.now(other)));
    // The next guess can be the same.
    let wrong: Vec<(Person, Person)> = wrong.filter(|(one, other)| one != other).collect();
    let Some(run) = shown.filter(|_| !wrong.is_empty()) else {
        return Ok(BTreeSet::new());
    };
    let mut counting = Rows::new();
    for r in b.edit_runs(run)? {
        if matches!(r.state, EditState::Applied | EditState::Check) {
            counting.extend(rows.remove_entry(&r.edit_id));
        }
    }
    let mut changed = count_also(&mut made.rows, &mut counting, &wrong);
    // Who was heard under a text in a line that was moved to the one they were
    // taken for was expected there because of the move.
    for (one, other) in wrong {
        let times = |id: &RowId| made.edits.get(id).map(|e| (e.start_ms, e.end_ms));
        let is_theirs = |r: &&Row| matches!(&r.change, Change::Move(m) if m.to == one);
        let moved = counting.values().filter(is_theirs);
        let moved: Vec<_> = moved
            .filter_map(|r| Some((r.channel, times(&r.id)?)))
            .collect();
        let is_moved = |r: &Row| {
            let mut moved = moved.iter().filter(|(channel, _)| *channel == r.channel);
            let at = times(&r.id);
            at.is_some_and(|at| moved.any(|(_, m)| at.0 < m.1 && m.0 < at.1))
        };
        let texts = counting
            .values()
            .filter(|r| matches!(r.change, Change::Text(_)) && is_moved(r));
        let texts: Vec<RowId> = texts.map(|r| r.id).collect();
        for id in texts {
            for r in [counting.get_mut(&id), made.rows.get_mut(&id)] {
                if let Some(who) = r.and_then(|r| r.change.known_mut()) {
                    who.push(other);
                    who.sort_unstable();
                    who.dedup();
                }
            }
            changed.insert(id);
        }
    }
    rows.append(&mut counting);
    Ok(changed)
}

/// What is stored of the corrections of one run: their places, and all of it.
type Placed = (Places, HashMap<RowId, EditRun>);

pub(super) fn placed_on(
    b: &mut dyn CorrectionBackend,
    run: RunId,
    rows: &Rows,
) -> StoreResult<Placed> {
    let mut places = Places::new();
    let mut stored = HashMap::new();
    for r in b.edit_runs(run)? {
        if !rows.contains_key(&r.edit_id) {
            continue;
        }
        match r.place.as_deref().map(place_from_json) {
            Some(Ok(place)) => {
                places.insert(r.edit_id, place);
            }
            // As if it had none there: the user can place it again.
            Some(Err(_)) => {
                log::warn!(
                    "the place of correction {} on run {run} cannot be read",
                    r.edit_id
                );
            }
            None => {}
        }
        stored.insert(r.edit_id, r);
    }
    Ok((places, stored))
}

/// What the view of a run is built from.
pub(super) struct Loaded {
    pub heard: Heard,
    /// The person of each of [`Base::speakers`].
    pub people: Vec<Person>,
    pub rows: Rows,
    /// The rows with the persons they were made with.
    made: Rows,
    pub places: Places,
    pub edits: HashMap<RowId, EditRow>,
    pub edit_runs: HashMap<RowId, EditRun>,
    /// See [`Made::others`].
    others: Vec<(EditRow, Option<Reason>)>,
}

fn row_of(e: &EditRow) -> Result<Row, FormatError> {
    let (change, made) = payload_from_json(&e.payload)?;
    Ok(Row {
        id: e.id,
        action: e.action_id,
        seq: e.seq,
        rev: e.rev,
        channel: e.channel,
        closed: e.closed_by,
        kept_over: kept_over_from_json(e.kept_over.as_deref())?,
        change,
        made,
    })
}

/// The base of a run without one: what is stored of it now.
fn base_of(speakers: &[SpeakerRow], lines: &[LineRow], words: Vec<Word>) -> Base {
    let numbers = speakers.iter().enumerate();
    let numbers: HashMap<SpeakerId, usize> = numbers.map(|(n, s)| (s.speaker.id, n)).collect();
    let mut channels: BTreeMap<Channel, BaseChannel> = BTreeMap::new();
    let mut words = words.into_iter().peekable();
    for (seq, l) in lines.iter().enumerate() {
        let c = channels.entry(l.channel).or_insert_with(|| BaseChannel {
            channel: l.channel,
            words: Vec::new(),
            lines: Vec::new(),
        });
        let from = c.words.len();
        while let Some(w) = words.next_if(|w| w.segment_id == l.id) {
            c.words.push(BaseWord {
                text: w.text,
                start_ms: w.start_ms,
                end_ms: w.end_ms,
                raw_text: w.raw_text,
                confidence: w.confidence,
                raw_label: w.raw_label,
                margin: w.margin,
                overlap: w.overlap,
                sep: w.sep,
            });
        }
        c.lines.push(BaseLine {
            words: from..c.words.len(),
            // One that is not there makes the base unsound.
            speaker: numbers.get(&l.speaker).copied().unwrap_or(usize::MAX),
            start_ms: l.start_ms,
            end_ms: l.end_ms,
            seq,
        });
    }
    Base {
        speakers: speakers.iter().map(key_of).collect(),
        channels: channels.into_values().collect(),
    }
}

impl Loaded {
    pub fn read(
        b: &mut dyn CorrectionBackend,
        run: RunId,
        made: Made,
        people: &People,
    ) -> StoreResult<Self> {
        let heard = Heard::read(b, run, &people.speakers)?;
        let of_base = people.of_base(&people.speakers, &heard)?;
        let others = made.others();
        let Made {
            rows: made, edits, ..
        } = made;
        let mut rows = made.clone();
        translate_people(&mut rows, |p| people.now(p.0));
        let (places, edit_runs) = placed_on(b, run, &rows)?;
        Ok(Self {
            heard,
            people: of_base,
            rows,
            made,
            places,
            edits,
            edit_runs,
            others,
        })
    }

    pub fn run(&self) -> StoreResult<Run<'_>> {
        self.heard.with(&self.people)
    }

    /// What to store of a row. The persons of an older one, or of a move that
    /// is placed by hand, stay those it was made with: that they are somebody
    /// else by now can be a guess.
    fn to_store(&self, r: &Row, closed: &[(RowId, ClosedBy)]) -> Change {
        let made = |id: &RowId| Some((&self.rows.get(id)?.change, &self.made.get(id)?.change));
        let mut change = r.change.clone();
        if let Some((_, made)) = made(&r.id).filter(|(now, _)| **now == change) {
            return made.clone();
        }
        if let Change::Move(m) = &mut change {
            let placed = closed.iter().filter(|(_, why)| *why == ClosedBy::Placed);
            for (now, made) in placed.filter_map(|(id, _)| made(id)) {
                if let (Change::Move(now), Change::Move(made)) = (now, made) {
                    if now.to == m.to {
                        m.to = made.to;
                    }
                }
            }
        }
        change
    }

    fn line(&self, id: SegmentId) -> Result<usize, Stop> {
        let line = self.heard.lines.iter().position(|l| l.id == id);
        line.ok_or(Stop::Refused(Refusal::NotThere))
    }
}

// ---- one correction ------------------------------------------------------------------

/// Why a correction ends early.
enum Stop {
    Stale(Head),
    /// See [`Corrected::AlsoRestores`].
    Also(Vec<SegmentId>),
    Refused(Refusal),
    Failed(StoreError),
}

impl From<StoreError> for Stop {
    fn from(e: StoreError) -> Self {
        Stop::Failed(e)
    }
}

impl From<Refused> for Stop {
    fn from(why: Refused) -> Self {
        Stop::Refused(match why {
            Refused::NoChange => Refusal::NoChange,
            Refused::Blank => Refusal::Blank,
            Refused::SamePerson => Refusal::SamePerson,
            Refused::Edge => Refusal::Edge,
            Refused::NoNextLine => Refusal::NoNextLine,
            Refused::NotWaiting => Refusal::NotWaiting,
            Refused::OtherChannel => Refusal::OtherChannel,
            Refused::NotThere => Refusal::NotThere,
        })
    }
}

pub(super) fn correct(
    b: &mut dyn CorrectionBackend,
    at: &ShownAt,
    change: &Correction,
) -> StoreResult<Corrected> {
    if !is_idle(b.head(at.meeting_id)?.status) {
        return Ok(Corrected::Refused { why: Refusal::Busy });
    }
    match apply(b, at, change) {
        Ok(done) => Ok(Corrected::Applied(Box::new(done))),
        Err(Stop::Stale(now)) => Ok(Corrected::Stale {
            run_id: now.run,
            rev: now.rev,
        }),
        Err(Stop::Also(lines)) => Ok(Corrected::AlsoRestores {
            run_id: at.run_id,
            rev: at.rev,
            lines,
        }),
        Err(Stop::Refused(why)) => Ok(Corrected::Refused { why }),
        Err(Stop::Failed(e)) => Err(e),
    }
}

/// Neither recorded nor processed.
pub(super) fn is_idle(status: MeetingStatus) -> bool {
    matches!(status, MeetingStatus::Done | MeetingStatus::Failed)
}

/// Gives a line that is on screen now to `to`, whatever the revision and
/// also while the meeting is busy ([`super::Store::reassign_segment`]).
pub(super) fn reassign(
    b: &mut dyn CorrectionBackend,
    line: SegmentId,
    to: SpeakerId,
) -> StoreResult<()> {
    let at = shown_now(b, line)?;
    if b.speaker(to)?.speaker.run_id != at.run_id {
        return Err(StoreError::Invalid(format!(
            "speaker {to} is not in the segment's run"
        )));
    }
    let to = MoveTarget::Speaker(to);
    let change = Correction::Move { line, to };
    let mut done = apply(b, &at, &change);
    if let Err(Stop::Stale(_)) = done {
        // The lines were written anew, and this one can still be there.
        let at = shown_now(b, line)?;
        done = apply(b, &at, &change);
    }
    match done {
        // It is theirs already.
        Ok(_) | Err(Stop::Refused(Refusal::SamePerson)) => Ok(()),
        Err(why) => Err(not_done(line, why)),
    }
}

/// The same for a split before `word`. Gives the id of the second half.
pub(super) fn split(
    b: &mut dyn CorrectionBackend,
    line: SegmentId,
    word: WordId,
) -> StoreResult<SegmentId> {
    let at = shown_now(b, line)?;
    let before = |before| Correction::Split {
        line,
        before,
        to: None,
    };
    let words = words_of(b, &at, line)?;
    let n = words.iter().position(|w| w.id == word);
    let mut done = apply(b, &at, &before(word));
    if let (Err(Stop::Stale(_)), Some(n)) = (&done, n) {
        // As above. Its words have other ids now.
        let at = shown_now(b, line)?;
        let again = words_of(b, &at, line)?;
        let same = again.get(n).filter(|w| w.text == words[n].text);
        done = apply(b, &at, &before(same.map_or(word, |w| w.id)));
    }
    let done = done.map_err(|why| not_done(line, why))?;
    let no_line = || StoreError::Backend(format!("segment {line} was split into nothing"));
    done.focus.ok_or_else(no_line)
}

fn words_of(
    b: &mut dyn CorrectionBackend,
    at: &ShownAt,
    line: SegmentId,
) -> StoreResult<Vec<Word>> {
    let seq = b.line(line)?.1.seq;
    b.line_words(at.run_id, seq, seq + 1)
}

/// The screen as it is, for a line of the run shown.
fn shown_now(b: &mut dyn CorrectionBackend, line: SegmentId) -> StoreResult<ShownAt> {
    let (meeting_id, l) = b.line(line)?;
    let run_id = b.speaker(l.speaker)?.speaker.run_id;
    let head = b.head(meeting_id)?;
    if head.run != Some(run_id) {
        return Err(StoreError::Conflict(format!(
            "segment {line} is not in the transcript shown"
        )));
    }
    Ok(ShownAt {
        meeting_id,
        run_id,
        rev: head.rev,
        undo_since: head.rev,
    })
}

fn not_done(line: SegmentId, why: Stop) -> StoreError {
    match why {
        Stop::Failed(e) => e,
        Stop::Stale(_) => {
            StoreError::Conflict(format!("the transcript of segment {line} was read anew"))
        }
        Stop::Refused(why) => {
            StoreError::Invalid(format!("segment {line} cannot be changed so: {why:?}"))
        }
        // Only a restore asks.
        Stop::Also(_) => StoreError::Invalid(format!("segment {line} cannot be changed alone")),
    }
}

/// Stops with an answer only before the first write of the correction.
fn apply(
    b: &mut dyn CorrectionBackend,
    at: &ShownAt,
    change: &Correction,
) -> Result<AppliedCorrection, Stop> {
    let head = b.head(at.meeting_id)?;
    let is_shown = (head.run, head.rev) == (Some(at.run_id), at.rev);
    if !is_shown || at.undo_since > at.rev {
        return Err(Stop::Stale(head));
    }
    let mut people = People::load(b, at.meeting_id, Some(at.run_id))?;
    let made = Made::of(b.edits(at.meeting_id)?);
    let old = Loaded::read(b, at.run_id, made, &people)?;
    let run = old.run()?;
    let before = build(&run, &old.rows, &old.places);
    if !old.heard.fits(&before, &people) {
        // What is written is the difference to these lines, and the command
        // names one of them. The screen reads the new ones and asks again.
        repair(b, at.meeting_id, &old, &mut people, &before)?;
        let now = Head {
            rev: head.rev + 1,
            ..head
        };
        b.set_rev(at.meeting_id, now.rev)?;
        return Err(Stop::Stale(now));
    }

    let wanted = Wanted::new(b, at, change, &old, &before, &mut people)?;
    let screen = Screen {
        run,
        rows: &old.rows,
        places: &old.places,
        view: &before,
        rev: head.rev,
        next_id: people.next_id,
    };
    let effects = wanted.ask(&screen)?;
    let (mut rows, mut places) = (old.rows.clone(), old.places.clone());
    effects.apply(&mut rows, &mut places);
    let after = build(&run, &rows, &places);
    let now = Screen {
        rows: &rows,
        places: &places,
        view: &after,
        rev: effects.rev,
        ..screen
    };
    let edits = edit_rows(at.meeting_id, &screen, &now, &effects, &old)?;
    let patch = diff(&before, &after);
    if let Correction::Restore { line, also } = change {
        let others = other_texts(&before, &after, &patch, &old, *line);
        // A set each: the user has agreed to these, whatever their order.
        let set = |ids: &[SegmentId]| ids.iter().copied().collect::<BTreeSet<_>>();
        if set(&others) != set(also) {
            return Err(Stop::Also(others));
        }
    }

    // Everything is decided. What fails from here on is an error.
    write_corrections(
        b,
        at.meeting_id,
        &old,
        &mut people,
        &effects,
        &edits,
        &after,
    )?;
    let written = write_lines(b, at.meeting_id, &old.heard, &mut people, &after, &patch)?;
    b.set_rev(at.meeting_id, effects.rev)?;

    let undo_since = match change {
        Correction::EditText { .. }
        | Correction::Move { .. }
        | Correction::Split { .. }
        | Correction::Join { .. } => at.undo_since,
        // Nothing before these is undone.
        Correction::Undo
        | Correction::Restore { .. }
        | Correction::KeepMine { .. }
        | Correction::UseModel { .. }
        | Correction::PlaceHere { .. }
        | Correction::Discard { .. } => effects.rev,
    };
    let mut done = AppliedCorrection {
        run_id: at.run_id,
        rev: effects.rev,
        removed: patch
            .removed
            .iter()
            .map(|&n| old.heard.lines[n].id)
            .collect(),
        shifted: shifts(&patch),
        lines: Vec::new(),
        words: Vec::new(),
        speakers: listed(b.speaker_views(at.run_id)?),
        focus: focus(change, &old, &patch, &written),
        undo_since,
        undo: last_action(&rows, undo_since).map(|(_, kind)| undo_label(kind).to_owned()),
        review: now.review().len() as u32,
    };
    for part in patch.written.chunk_by(|a, b| a.line + 1 == b.line) {
        let from = part[0].line as i64;
        let to = from + part.len() as i64;
        done.lines.extend(b.line_views(at.run_id, from, to)?);
        done.words.extend(b.line_words(at.run_id, from, to)?);
    }
    Ok(done)
}

/// A [`Correction`] with the lines, words and persons it names.
enum Wanted<'c> {
    Edit(usize, &'c str),
    Give(usize, Person),
    Split(usize, usize, Option<Person>),
    Join(usize),
    Undo(RowId),
    Restore(usize),
    KeepMine(RowId),
    UseModel(RowId),
    PlaceHere(RowId, usize, Range<usize>),
    Discard(RowId),
}

impl<'c> Wanted<'c> {
    fn new(
        b: &mut dyn CorrectionBackend,
        at: &ShownAt,
        change: &'c Correction,
        old: &Loaded,
        view: &View,
        people: &mut People,
    ) -> Result<Self, Stop> {
        // Not somebody the line is shown for already, whoever it was merged
        // from.
        let mut target = |line: usize, to: &MoveTarget| {
            let to = people.target(at.meeting_id, to);
            let to = to.ok_or(Stop::Refused(Refusal::NotThere))?;
            let from = people.shown_as(view.line(view.shown[line]).person);
            if from == to {
                return Err(Stop::Refused(Refusal::SamePerson));
            }
            Ok(to)
        };
        Ok(match change {
            Correction::EditText { line, text } => Self::Edit(old.line(*line)?, text),
            Correction::Move { line, to } => {
                let line = old.line(*line)?;
                Self::Give(line, target(line, to)?)
            }
            Correction::Split { line, before, to } => {
                let line = old.line(*line)?;
                let to = to.as_ref().map(|to| target(line, to)).transpose()?;
                Self::Split(line, word(b, at.run_id, line, *before)?, to)
            }
            Correction::Join { line } => Self::Join(old.line(*line)?),
            Correction::Undo => {
                let last = last_action(&old.rows, at.undo_since);
                let last = last.ok_or(Stop::Refused(Refusal::NothingToUndo))?;
                Self::Undo(last.0)
            }
            Correction::Restore { line, .. } => Self::Restore(old.line(*line)?),
            Correction::KeepMine { edit } => Self::KeepMine(*edit),
            Correction::UseModel { edit } => Self::UseModel(*edit),
            Correction::PlaceHere { edit, line, spot } => {
                let line = old.line(*line)?;
                Self::PlaceHere(*edit, line, selection(b, at.run_id, line, *spot)?)
            }
            Correction::Discard { edit } => Self::Discard(*edit),
        })
    }

    fn ask(self, screen: &Screen) -> Result<Effects, Refused> {
        match self {
            Self::Edit(line, text) => screen.edit(line, text),
            Self::Give(line, to) => screen.give(line, to),
            Self::Split(line, word, to) => screen.split(line, word, to),
            Self::Join(line) => screen.join(line),
            Self::Undo(action) => screen.undo(action),
            Self::Restore(line) => screen.restore(line),
            Self::KeepMine(row) => screen.keep_mine(row),
            Self::UseModel(row) => screen.use_model(row),
            Self::PlaceHere(row, line, words) => screen.place_here(row, line, words),
            Self::Discard(row) => screen.discard(row),
        }
    }
}

/// The number of a word in its line.
fn word(
    b: &mut dyn CorrectionBackend,
    run: RunId,
    line: usize,
    word: WordId,
) -> Result<usize, Stop> {
    let line = line as i64;
    let words = b.line_words(run, line, line + 1)?;
    let n = words.iter().position(|w| w.id == word);
    n.ok_or(Stop::Refused(Refusal::NotThere))
}

/// The words of a line that a spot means; an empty range is between two
/// words.
fn selection(
    b: &mut dyn CorrectionBackend,
    run: RunId,
    line: usize,
    spot: Spot,
) -> Result<Range<usize>, Stop> {
    match spot {
        Spot::Words { from, to } => {
            let (from, to) = (word(b, run, line, from)?, word(b, run, line, to)?);
            // The wrong way round it could look like an empty one.
            if to < from {
                return Err(Stop::Refused(Refusal::NotThere));
            }
            Ok(from..to + 1)
        }
        Spot::After(None) => Ok(0..0),
        Spot::After(Some(left)) => {
            let n = word(b, run, line, left)? + 1;
            Ok(n..n)
        }
    }
}

/// The lines on screen, but for `line`, that are gone afterwards or have
/// another text.
fn other_texts(
    before: &View,
    after: &View,
    patch: &Patch,
    old: &Loaded,
    line: SegmentId,
) -> Vec<SegmentId> {
    let differs = |w: &&Written| {
        let was = w.was.map(|n| text_of(before, before.shown[n]));
        was != Some(text_of(after, after.shown[w.line]))
    };
    let written = patch.written.iter().filter(differs);
    let changed: BTreeSet<usize> = written
        .filter_map(|w| w.was)
        .chain(patch.removed.iter().copied())
        .collect();
    let ids = changed.into_iter().map(|n| old.heard.lines[n].id);
    ids.filter(|id| *id != line).collect()
}

/// The newest correction that counts and was made after `since`, and what it
/// was.
fn last_action(rows: &Rows, since: i64) -> Option<(RowId, EditKind)> {
    let open = rows
        .values()
        .filter(|r| r.closed.is_none() && r.rev > since);
    let last = open.max_by_key(|r| (r.rev, r.action))?;
    Some((last.action, action_kind(rows, last)))
}

/// A split or join with its move is a split or join.
fn action_kind(rows: &Rows, row: &Row) -> EditKind {
    let action = rows.values().filter(|r| r.action == row.action);
    let mut kinds = action.map(Row::kind);
    let cut = kinds.find(|k| matches!(k, EditKind::Split | EditKind::Join));
    cut.unwrap_or(row.kind())
}

fn undo_label(kind: EditKind) -> &'static str {
    match kind {
        EditKind::Text => "Undo edit",
        EditKind::Reassign => "Undo move",
        EditKind::Split => "Undo split",
        EditKind::Join => "Undo join",
    }
}

/// Where the user goes on: at the line they worked on, after a split at its
/// second half. What Review or an undo changes can be anywhere.
fn focus(
    change: &Correction,
    old: &Loaded,
    patch: &Patch,
    written: &[SegmentId],
) -> Option<SegmentId> {
    let first = written.first().copied();
    let line = match change {
        Correction::Split { .. } => {
            let new = patch.written.iter().position(|w| w.was.is_none());
            return new.map(|n| written[n]).or(first);
        }
        Correction::EditText { line, .. }
        | Correction::Move { line, .. }
        | Correction::Join { line }
        | Correction::Restore { line, .. } => *line,
        _ => return first,
    };
    let gone = patch.removed.iter().any(|&n| old.heard.lines[n].id == line);
    if gone {
        first
    } else {
        Some(line)
    }
}

// ---- writing it --------------------------------------------------------------------

/// Makes the stored lines and states those of `view` again.
fn repair(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    old: &Loaded,
    people: &mut People,
    view: &View,
) -> StoreResult<()> {
    let run = old.heard.run;
    log::warn!("run {run}: its lines were not what its corrections make, all written anew");
    people.write(b)?;
    rewrite_lines(b, meeting, &old.heard, people, view)?;
    let place = |id: RowId| old.edit_runs.get(&id)?.place.clone();
    write_states(b, meeting, run, view, place, &old.edit_runs)?;
    let stored = b.edit_runs(run)?.into_iter();
    let stored = stored.map(|r| (r.edit_id, r)).collect();
    write_others(b, meeting, run, &old.others, &stored)
}

/// The rows of `edits` to write; `before` and `after` are the screens on
/// either side of the command.
fn edit_rows(
    meeting: MeetingId,
    before: &Screen,
    after: &Screen,
    effects: &Effects,
    old: &Loaded,
) -> StoreResult<Vec<EditRow>> {
    let now = now_ms();
    let mut out = Vec::new();
    for r in &effects.rows {
        let stored = old.edits.get(&r.id);
        let (start_ms, end_ms, source_run) = match stored {
            // On the clock of the run it was made on.
            Some(e) => (e.start_ms, e.end_ms, e.source_run),
            None => {
                // A split that is made again can move words that were typed
                // with it: they are not on the screen before.
                let time = before.time(r).or_else(|| after.time(r));
                let no_time = || StoreError::Backend(format!("correction {} has no time", r.id));
                let (start_ms, end_ms) = time.ok_or_else(no_time)?;
                (start_ms, end_ms, Some(old.heard.run))
            }
        };
        out.push(EditRow {
            id: r.id,
            meeting_id: meeting,
            action_id: r.action,
            seq: r.seq,
            kind: r.kind(),
            channel: r.channel,
            start_ms,
            end_ms,
            source_run,
            payload: payload_to_json(&old.to_store(r, &effects.closed), &r.made),
            kept_over: kept_over_to_json(&r.kept_over),
            rev: r.rev,
            created_at: stored.map_or(now, |e| e.created_at),
            undone_at: stored.and_then(|e| e.undone_at),
            closed_by: r.closed,
        });
    }
    for (id, why) in &effects.closed {
        // Only rows that are stored are closed.
        out.extend(old.edits.get(id).map(|e| EditRow {
            undone_at: Some(now),
            closed_by: Some(*why),
            ..e.clone()
        }));
    }
    Ok(out)
}

/// The base and the persons a correction needs, its rows, and what became of
/// every row on this run.
fn write_corrections(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    old: &Loaded,
    people: &mut People,
    effects: &Effects,
    edits: &[EditRow],
    after: &View,
) -> StoreResult<()> {
    if old.heard.is_new {
        b.put_base(old.heard.run, &base_to_json(&old.heard.base))?;
    }
    people.write(b)?;
    for e in edits {
        b.put_edit(e)?;
    }
    let placed: BTreeMap<RowId, &Place> = effects.places.iter().map(|(id, p)| (*id, p)).collect();
    let place = |id: RowId| match placed.get(&id) {
        Some(place) => Some(place_to_json(place)),
        None => old.edit_runs.get(&id).and_then(|r| r.place.clone()),
    };
    write_states(b, meeting, old.heard.run, after, place, &old.edit_runs)
}

/// What became of every row on `run`, where it is not `stored` already.
pub(super) fn write_states(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
    view: &View,
    place: impl Fn(RowId) -> Option<String>,
    stored: &HashMap<RowId, EditRun>,
) -> StoreResult<()> {
    for (id, state) in &view.states {
        let row = EditRun {
            edit_id: *id,
            run_id: run,
            state: state.state,
            reason: state.reason.map(|r| r.as_str().to_owned()),
            place: place(*id),
        };
        if stored.get(id) != Some(&row) {
            b.put_edit_run(meeting, &row)?;
        }
    }
    Ok(())
}

/// The same for [`Made::others`], which are in no view.
pub(super) fn write_others(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
    others: &[(EditRow, Option<Reason>)],
    stored: &HashMap<RowId, EditRun>,
) -> StoreResult<()> {
    for (e, why) in others {
        let (state, reason) = match e.undone_at {
            Some(_) => (EditState::Undone, None),
            None => (EditState::Unplaced, *why),
        };
        let stored = stored.get(&e.id);
        let is_unread = *why != Some(Reason::Legacy);
        let row = EditRun {
            edit_id: e.id,
            run_id: run,
            state,
            reason: reason.map(|r| r.as_str().to_owned()),
            // Whoever can read it later has it.
            place: stored.and_then(|r| r.place.clone()).filter(|_| is_unread),
        };
        if stored != Some(&row) {
            b.put_edit_run(meeting, &row)?;
        }
    }
    Ok(())
}

fn shifts(patch: &Patch) -> Vec<SeqShift> {
    let shifted = patch.shifted.iter();
    shifted
        .map(|s| SeqShift {
            from: s.lines.start as i64,
            to: s.lines.end as i64,
            by: s.by as i64,
        })
        .collect()
}

/// Gives the ids of [`Patch::written`].
pub(super) fn write_lines(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    old: &Heard,
    people: &mut People,
    after: &View,
    patch: &Patch,
) -> StoreResult<Vec<SegmentId>> {
    for &n in &patch.removed {
        b.remove_line(old.lines[n].id)?;
    }
    if !patch.shifted.is_empty() {
        b.shift_lines(old.run, &shifts(patch))?;
    }
    let mut ids = Vec::with_capacity(patch.written.len());
    let known = people.speakers.len();
    for w in &patch.written {
        let at = after.shown[w.line];
        let line = after.line(at);
        let channel = after.channels[at.channel].channel;
        let speaker = match people.row(line.person) {
            Some(row) => row.speaker.id,
            None => people.add_row(b, line.person, old.run, meeting, channel)?,
        };
        let heard = &old.base.channels[at.channel].words;
        ids.push(
            b.write_line(&NewLine {
                meeting,
                run: old.run,
                id: w.was.map(|n| old.lines[n].id),
                speaker,
                channel,
                start_ms: line.start_ms,
                end_ms: line.end_ms,
                seq: w.line as i64,
                text: text_of(after, at),
                corrected: line.corrected,
                words: after
                    .shown_words(at)
                    .map(|w| (stored_word(heard, w), w.edited))
                    .collect(),
            })?,
        );
    }
    if people.speakers.len() > known {
        // Whoever the user merged stays that, also with nothing but lines that
        // were moved to them, and into somebody who has not even those.
        let merged = merged_on(b, meeting, people, Some(old.run))?;
        for n in known..people.speakers.len() {
            let s = people.speakers[n].speaker.clone();
            let person = people.speakers[n].person.map(|p| people.now(p));
            let Some(&into) = person.and_then(|p| merged.get(&p)) else {
                continue;
            };
            let root = match people.row(into) {
                Some(r) => r.speaker.merged_into.unwrap_or(r.speaker.id),
                None => people.add_row(b, into, old.run, meeting, s.channel)?,
            };
            if root != s.id {
                people.speakers[n].speaker.merged_into = Some(root);
                b.write_speaker(&people.speakers[n])?;
            }
        }
    }
    Ok(ids)
}

/// Writes every line of `view`: the stored ones are not what the base and the
/// corrections make, or nobody knows which corrections they were made with.
pub(super) fn rewrite_lines(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    old: &Heard,
    people: &mut People,
    view: &View,
) -> StoreResult<()> {
    let mut lines = old.base.channels.iter().flat_map(|c| &c.lines);
    if lines.any(|l| l.words.is_empty()) {
        // Its text would be lost: no view has a line without words.
        return Err(StoreError::Conflict(format!(
            "run {} has a line without words",
            old.run
        )));
    }
    // A line that is still at its time keeps its id.
    let key = |channel, from: i64, to: i64| (channel, from, to);
    let ids = old.lines.iter().zip(0..);
    let mut ids: HashMap<_, usize> = ids
        .map(|(l, n)| (key(l.channel, l.start_ms, l.end_ms), n))
        .collect();
    let mut written = Vec::with_capacity(view.shown.len());
    for (line, &at) in view.shown.iter().enumerate() {
        let l = view.line(at);
        let key = key(view.channels[at.channel].channel, l.start_ms, l.end_ms);
        let was = ids.remove(&key);
        written.push(Written { line, was });
    }
    let kept: BTreeSet<usize> = written.iter().filter_map(|w| w.was).collect();
    let gone = (0..old.lines.len()).filter(|n| !kept.contains(n));
    let all = Patch {
        removed: gone.collect(),
        written,
        shifted: Vec::new(),
    };
    write_lines(b, meeting, old, people, view, &all)?;
    Ok(())
}

/// A word of the model keeps what is known of it; a typed one has nothing but
/// its text and times.
fn stored_word(heard: &[BaseWord], w: &ViewWord) -> BaseWord {
    let heard = match w.name {
        Name::Base(i) => heard.get(i).cloned().unwrap_or_default(),
        Name::Typed { .. } => BaseWord::default(),
    };
    BaseWord {
        text: w.text.to_owned(),
        sep: w.sep.map(str::to_owned),
        start_ms: w.start_ms,
        end_ms: w.end_ms,
        ..heard
    }
}

// ---- Review ----------------------------------------------------------------------------

pub(super) fn review(b: &mut dyn CorrectionBackend, meeting: MeetingId) -> StoreResult<ReviewList> {
    let head = b.head(meeting)?;
    let mut list = ReviewList {
        run_id: head.run,
        rev: head.rev,
        items: Vec::new(),
        names: Vec::new(),
    };
    let Some(run_id) = head.run else {
        return Ok(list);
    };
    let people = People::load(b, meeting, Some(run_id))?;
    list.names = names::unresolved_names(b, meeting, &people)?;
    let made = Made::of(b.edits(meeting)?);
    if made.rows.is_empty() {
        return Ok(list);
    }
    let shown = Loaded::read(b, run_id, made, &people)?;
    let run = shown.run()?;
    let view = build(&run, &shown.rows, &shown.places);
    let fits = shown.heard.fits(&view, &people);
    let screen = Screen {
        run,
        rows: &shown.rows,
        places: &shown.places,
        view: &view,
        rev: head.rev,
        next_id: people.next_id,
    };
    // Asking what a decision closes takes long, and it is nothing if no split
    // or join waits and no move is of typed words only.
    let may_go = |r: &Row| match r.change {
        Change::Text(_) => false,
        Change::Move(_) => r.closed.is_none() && r.moves_typed_only(),
        Change::Split(_) | Change::Join(_) => {
            view.states.get(&r.id).map(|s| s.state) == Some(EditState::Unplaced)
        }
    };
    let asks = shown.rows.values().any(may_go);
    let rows = screen.review().into_iter();
    let rows = rows.filter_map(|id| shown.rows.get(&id));
    list.items = rows
        .map(|r| ReviewItem {
            closes: if asks {
                closed_with(&screen, &shown, r)
            } else {
                Vec::new()
            },
            ..review_item(&screen, &shown, &people, r, fits)
        })
        .collect();
    Ok(list)
}

/// How many of the things Review lists the user should look at, and how many
/// wait.
pub(super) fn review_counts(screen: &Screen) -> (usize, usize) {
    let rows = screen.review().into_iter();
    let states: Vec<EditState> = rows
        .filter_map(|id| Some(screen.view.states.get(&id)?.state))
        .collect();
    let count = |state| states.iter().filter(|s| **s == state).count();
    (count(EditState::Check), count(EditState::Unplaced))
}

/// Without [`ReviewItem::closes`]. `fits`: the lines of the view are those that
/// are stored.
fn review_item(
    screen: &Screen,
    shown: &Loaded,
    people: &People,
    r: &Row,
    fits: bool,
) -> ReviewItem {
    let action = || shown.rows.values().filter(|x| x.action == r.action);
    let state_of = |r: &Row| screen.view.states.get(&r.id);
    let state = state_of(r).map_or(EditState::Unplaced, |s| s.state);
    // Not only that another row of its command waits.
    let reasons = || action().filter_map(|x| state_of(x)?.reason);
    let reason = reasons().find(|why| *why != Reason::Action);
    let waits = state == EditState::Unplaced;

    let place = shown.places.get(&r.id);
    let here = place.and_then(Place::around);
    let around = here.or(r.made.around());
    let context =
        |part: fn(&Around) -> &Vec<AroundWord>| around.map_or(String::new(), |a| spoken(part(a)));
    let stored = shown.edits.get(&r.id);
    let stored = stored.map_or((0, 0), |e| (e.start_ms, e.end_ms));
    let (start_ms, end_ms) = place.and_then(Place::time).unwrap_or(stored);

    let line = place.filter(|_| !waits);
    let line = line.and_then(|p| line_with(screen.view, r, p));
    let moved = action().find_map(|x| match &x.change {
        Change::Move(m) => Some(m),
        _ => None,
    });
    let who = match (line, &r.change, moved) {
        (Some(n), ..) => vec![screen.view.line(screen.view.shown[n]).person],
        (None, Change::Text(t), _) => t.who.clone(),
        (None, _, Some(m)) => vec![m.from],
        _ => Vec::new(),
    };
    let mut speakers: Vec<String> = who.into_iter().filter_map(|p| people.name(p)).collect();
    speakers.dedup();

    let text = match &r.change {
        Change::Text(t) => Some(t),
        _ => None,
    };
    let new = here.filter(|_| !waits);
    ReviewItem {
        edit: r.id,
        kind: action_kind(&shown.rows, r),
        state,
        reason,
        channel: r.channel,
        start_ms,
        end_ms,
        line: line.filter(|_| fits).map(|n| shown.heard.lines[n].id),
        speakers,
        to: moved.and_then(|m| people.name(m.to)),
        before: context(|a| &a.left),
        after: context(|a| &a.right),
        old: r.made.around().map_or(String::new(), |a| spoken(&a.words)),
        mine: text.map(|t| join_line(t.words.iter().map(|w| (w.text.as_str(), w.sep.as_deref())))),
        new: new.map(|a| spoken(&a.words)),
        closes: Vec::new(),
    }
}

fn spoken(words: &[AroundWord]) -> String {
    join_text(words.iter().map(|w| w.text.as_str()))
}

/// The line on screen with a word of the correction, also one it hides.
fn line_with(view: &View, r: &Row, place: &Place) -> Option<usize> {
    let is_of_it = |w: &ViewWord| match (&r.change, place) {
        (Change::Text(_), _) => w.owner == Some(r.id),
        (Change::Move(m), Place::Move(p)) => match w.name {
            Name::Base(i) => (p.lo..p.hi).contains(&i) && !p.out.contains(&i),
            name => m.typed.contains(&name),
        },
        (_, Place::Cut(p)) => w.name == p.word,
        _ => false,
    };
    let mut lines = view.shown.iter();
    lines.position(|&at| {
        view.channels[at.channel].channel == r.channel && view.words(at).iter().any(is_of_it)
    })
}

/// The other corrections that a decision against the words of `r` closes too.
fn closed_with(screen: &Screen, shown: &Loaded, r: &Row) -> Vec<EditKind> {
    if !matches!(r.change, Change::Text(_)) {
        return Vec::new();
    }
    let state = screen.view.states.get(&r.id);
    let waits = state.is_none_or(|s| s.state == EditState::Unplaced);
    let decided = if waits {
        screen.discard(r.id)
    } else {
        screen.use_model(r.id)
    };
    let closed = decided.map_or(Vec::new(), |e| e.closed);
    let closed = closed.iter().filter_map(|(id, _)| shown.rows.get(id));
    let others = closed.filter(|r| !matches!(r.change, Change::Text(_)));
    let others: BTreeMap<RowId, EditKind> = others
        .map(|r| (r.action, action_kind(&shown.rows, r)))
        .collect();
    others.into_values().collect()
}

// ---- names, colours, merges --------------------------------------------------------------

/// Where the speaker was talking when the user named them.
#[derive(Debug, Clone, Copy)]
pub(super) enum Anchor {
    /// Not said: an earlier one stays.
    Same,
    Line(SegmentId),
    Time(i64, i64),
}

impl From<Option<SegmentId>> for Anchor {
    fn from(line: Option<SegmentId>) -> Self {
        line.map_or(Anchor::Same, Anchor::Line)
    }
}

/// Every change of a speaker raises the revision, so that no answer about the
/// transcript before it fits the one after it. None is refused as stale: it
/// says whom it means, not what was on screen.
fn next_rev(b: &mut dyn CorrectionBackend, meeting: MeetingId) -> StoreResult<()> {
    let rev = b.head(meeting)?.rev;
    b.set_rev(meeting, rev + 1)
}

/// Writes the persons, and their names and colours to the speakers of the run
/// shown and of `other`: a change can come from a screen that has not seen the
/// last switch.
pub(super) fn write_people(
    b: &mut dyn CorrectionBackend,
    people: &mut People,
    other: Option<RunId>,
) -> StoreResult<()> {
    people.write(b)?;
    let shown = people.speakers.first().map(|s| s.speaker.run_id);
    let with_look = |people: &People, row: &SpeakerRow| -> Option<SpeakerRow> {
        let mut row = row.clone();
        let look = people.look(row.person?);
        let s = &mut row.speaker;
        if (&s.display_name, &s.color) == (&look.0, &look.1) {
            return None;
        }
        (s.display_name, s.color) = look;
        Some(row)
    };
    for n in 0..people.speakers.len() {
        if let Some(row) = with_look(people, &people.speakers[n]) {
            b.write_speaker(&row)?;
            people.speakers[n] = row;
        }
    }
    if let Some(run) = other.filter(|run| Some(*run) != shown) {
        for row in b.speakers(run)? {
            if let Some(row) = with_look(people, &row) {
                b.write_speaker(&row)?;
            }
        }
    }
    Ok(())
}

/// The user has said who this is: there is nothing to look at any more, on any
/// run. Whether somebody else is them can still be a guess.
pub(super) fn looked_at(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &mut People,
    person: Person,
) -> StoreResult<()> {
    for row in marked(b, meeting, people, person)? {
        b.write_speaker(&row)?;
    }
    for n in 0..people.speakers.len() {
        if people.speakers[n].person.map(|p| people.apart(p)) == Some(person) {
            people.speakers[n].speaker.needs_review = false;
        }
    }
    Ok(())
}

/// The speakers of any run that are `person` and have a mark, without it.
pub(super) fn marked(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &People,
    person: Person,
) -> StoreResult<Vec<SpeakerRow>> {
    let mut out = Vec::new();
    for run in b.runs(meeting)? {
        for mut row in b.speakers(run.id)? {
            let is_them = row.person.map(|p| people.apart(p)) == Some(person);
            if is_them && row.speaker.needs_review {
                row.speaker.needs_review = false;
                out.push(row);
            }
        }
    }
    Ok(out)
}

/// The lines of the run shown, read before somebody turns out to be another
/// person, or not to be one.
pub(super) struct Lines {
    old: Loaded,
    fits: bool,
}

impl Lines {
    /// `None`: no correction could be another one's then, or what the models
    /// heard cannot be read, and the lines stay as they are.
    pub fn read(
        b: &mut dyn CorrectionBackend,
        meeting: MeetingId,
        run: Option<RunId>,
        people: &People,
    ) -> StoreResult<Option<Self>> {
        let made = Made::of(b.edits(meeting)?);
        let Some(run) = run.filter(|_| !made.rows.is_empty()) else {
            return Ok(None);
        };
        let old = match Loaded::read(b, run, made, people) {
            Err(StoreError::Unreadable(_)) => return Ok(None),
            old => old?,
        };
        let view = build(&old.run()?, &old.rows, &old.places);
        let fits = old.heard.fits(&view, people);
        Ok(Some(Self { old, fits }))
    }

    /// Makes them again with the persons as they are now, who are written
    /// already. A line that was moved to somebody goes to the speaker who is
    /// that one, or to one made for it, and a correction that waited can have
    /// its place.
    pub fn write(
        &self,
        b: &mut dyn CorrectionBackend,
        meeting: MeetingId,
        people: &mut People,
    ) -> StoreResult<()> {
        let old = &self.old;
        let run = old.heard.run;
        if old.heard.is_new {
            b.put_base(run, &base_to_json(&old.heard.base))?;
        }
        let before = build(&old.run()?, &old.rows, &old.places);
        let mut rows = old.made.clone();
        translate_people(&mut rows, |p| people.now(p.0));
        let of_base = people.of_base(&people.speakers, &old.heard)?;
        let now = old.heard.with(&of_base)?;
        let places = place_all(&rows, &old.places, Shown::Same(now), &now, &old.places);
        let after = build(&now, &rows, &places);
        if self.fits {
            let patch = diff(&before, &after);
            write_lines(b, meeting, &old.heard, people, &after, &patch)?;
        } else {
            rewrite_lines(b, meeting, &old.heard, people, &after)?;
        }
        let place = |id| {
            let place = places.get(&id).or_else(|| old.places.get(&id));
            place.map(place_to_json)
        };
        write_states(b, meeting, run, &after, place, &old.edit_runs)
    }
}

/// The user has said that `person` is not the one they are taken for, if that
/// is a guess: the two are two again ([`People::decide`]). A line that was
/// moved to the other one is not this speaker's any more, but every correction
/// stays where the user saw it. `other` is a run whose speakers show it too.
///
/// A merged voice that came back has only the name of the merge as a guess. It
/// is who talks there, but nobody the user merged it with, on any run.
pub(super) fn not_them(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    shown: Option<RunId>,
    people: &mut People,
    person: Person,
    other: Option<RunId>,
) -> StoreResult<()> {
    if !people.is_guessed(person) {
        return Ok(());
    }
    let is_voice = |p: i64| people.now(p) == person && people.apart(p) != person;
    let is_voice = |s: &SpeakerRow| people.person_of(s).is_some_and(is_voice);
    let voices = merged_rows(b, meeting, is_voice)?;
    if !voices.is_empty() && !are_two(b, meeting, people, person)? {
        people.decide(|p| p == person, true);
        own_look_back(b, meeting, people, person)?;
        write_people(b, people, other)?;
        take_apart(b, voices)?;
        return looked_at(b, meeting, people, person);
    }
    let lines = Lines::read(b, meeting, shown, people)?;
    people.decide(|p| p == person, false);
    write_people(b, people, other)?;
    let mut made = Made::of(b.edits(meeting)?);
    let mut rows = made.rows.clone();
    translate_people(&mut rows, |p| people.now(p.0));
    let changed = count_wrong(b, shown, people, &mut made, &mut rows)?;
    made.store(b, &changed)?;
    if let Some(mut lines) = lines {
        lines.old.made = made.rows;
        lines.write(b, meeting, people)?;
    }
    looked_at(b, meeting, people, person)
}

/// Whether a run has a speaker who is `person` and a merged voice that is taken
/// for them: then it was only heard in their lines.
fn are_two(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &People,
    person: Person,
) -> StoreResult<bool> {
    let is_own = |s: &SpeakerRow| people.person_of(s) == Some(person.0);
    let is_now = |s: &SpeakerRow| people.person_of(s).map(|p| people.now(p)) == Some(person);
    let is_voice = |s: &SpeakerRow| s.speaker.merged_into.is_some() && is_now(s) && !is_own(s);
    for run in b.runs(meeting)? {
        let rows = b.speakers(run.id)?;
        if rows.iter().any(is_own) && rows.iter().any(is_voice) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A merged voice gave the speaker of `person` the name and the colour of the
/// merge. Once that is no guess any more, what the voice has itself is theirs
/// again: where the two are merged it is there for the day the user takes them
/// apart. A colour the user chose for the speaker stays. If the voice was only
/// heard in their lines, what it has is not theirs.
fn own_look_back(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &mut People,
    person: Person,
) -> StoreResult<()> {
    if are_two(b, meeting, people, person)? {
        return Ok(());
    }
    let mut voice = None;
    for run in b.runs(meeting)? {
        let mut rows = b.speakers(run.id)?;
        rows.retain(|s| s.speaker.merged_into.is_some());
        let merged = rows.iter().filter_map(|s| people.person_of(s));
        let mut chains = merged.flat_map(|p| chain_of(&people.all, p));
        voice = voice.or(chains.find(|p| p.same_as == Some(person.0)).cloned());
    }
    let of_merge = people.colors_of_name(person.0);
    if let (Some(voice), Some(p)) = (voice, people.all.get_mut(&person.0)) {
        p.name = voice.name;
        if p.color.as_ref().is_none_or(|c| of_merge.contains(c)) {
            p.color = voice.color;
        }
        people.changed.insert(person.0);
    }
    Ok(())
}

/// Capitals and blanks do not make another name.
fn plain(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// Whether the user typed the name that was there.
pub(super) fn is_same_name(one: &str, other: &str) -> bool {
    plain(one) == plain(other)
}

/// Whether both have a name, and it is the same.
fn have_one_name(people: &People, one: Person, other: Person) -> bool {
    let name = |p: Person| people.look(p.0).0;
    matches!((name(one), name(other)), (Some(a), Some(b)) if is_same_name(&a, &b))
}

/// Sets (trimmed) or clears (blank) a display name. A given anchor replaces
/// the name anchor; without one (a rename from the legend, or from a line
/// where the model heard somebody else) the anchor an earlier rename set
/// stays, so a new transcription still knows where the speaker talks: another
/// name is most often a better spelling. Clearing the name clears the anchor,
/// on every run.
///
/// If the name that was there is a guess, the user has said now whether it was
/// right ([`not_them`]).
pub(super) fn rename(
    b: &mut dyn CorrectionBackend,
    id: SpeakerId,
    name: &str,
    anchor: Anchor,
) -> StoreResult<()> {
    let row = b.speaker(id)?;
    let meeting = row.speaker.meeting_id;
    let anchor = match anchor {
        Anchor::Same => None,
        Anchor::Line(line) => {
            let (of, l) = b.line(line)?;
            if of != meeting {
                return Err(StoreError::Invalid(format!(
                    "segment {line} is not in the speaker's meeting"
                )));
            }
            is_talk_of(b, &row, &l)?.then_some((l.start_ms, l.end_ms))
        }
        Anchor::Time(start_ms, end_ms) if end_ms < start_ms => {
            return Err(StoreError::Invalid(format!(
                "name anchor ends before it starts ({start_ms} > {end_ms} ms)"
            )));
        }
        Anchor::Time(start_ms, end_ms) => Some((start_ms, end_ms)),
    };
    let name = Some(name.trim()).filter(|n| !n.is_empty());

    let shown = b.head(meeting)?.run;
    let mut people = People::load(b, meeting, shown)?;
    let own = people.person_for(&row);
    // On a run where the one who was named is heard as themselves, the user
    // says nothing about whom they are taken for on another one.
    let (person, was) = (people.apart(own), people.now(own));
    let old = people.all.get(&person.0).map(|p| p.name.clone());
    let is_same =
        matches!((name, &old), (Some(new), Some(GivenName::Set(old))) if is_same_name(new, old));
    if person == was && is_same {
        people.decide(|p| p == was, true);
    } else if person == was || name.is_none() {
        let other = Some(row.speaker.run_id);
        not_them(b, meeting, shown, &mut people, was, other)?;
    }
    let person = people.apart(own);
    let name = match (name, old) {
        (Some(name), _) => GivenName::Set(name.to_owned()),
        // There was none to take away.
        (None, None | Some(GivenName::None)) => GivenName::None,
        (None, _) => GivenName::Cleared,
    };
    if name == GivenName::Cleared {
        people.forget_line(person.0);
    }
    for id in people.with_guess(person.0) {
        if let Some(p) = people.all.get_mut(&id) {
            p.name = name.clone();
            people.changed.insert(id);
        }
    }
    write_people(b, &mut people, Some(row.speaker.run_id))?;
    let anchor = anchor.filter(|_| matches!(name, GivenName::Set(_)));
    if let Some((start_ms, end_ms)) = anchor {
        let mut row = b.speaker(id)?;
        row.speaker.name_anchor_start_ms = Some(start_ms);
        row.speaker.name_anchor_end_ms = Some(end_ms);
        b.write_speaker(&row)?;
        if let Some(s) = people.speakers.iter_mut().find(|s| s.speaker.id == id) {
            *s = row;
        }
    }
    looked_at(b, meeting, &mut people, person)?;
    merged_or_not(b, meeting, &mut people, person)?;
    next_rev(b, meeting)
}

/// Whether the model heard this speaker on the line. If it was moved, or
/// belongs to somebody merged with them, their talk is not there: on another
/// transcription the name would go to somebody else.
fn is_talk_of(
    b: &mut dyn CorrectionBackend,
    row: &SpeakerRow,
    line: &LineRow,
) -> StoreResult<bool> {
    let base = match stored_base(b, row.speaker.run_id) {
        Ok(Some(base)) => base,
        Ok(None) => return Ok(line.speaker == row.speaker.id),
        // Nobody knows. The name is good without a line.
        Err(StoreError::Unreadable(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    let heard = heard_between(&base, line.channel, line.start_ms, line.end_ms);
    Ok(heard.is_some_and(|s| is_row_of(row, &base.speakers[s])))
}

pub(super) fn recolour(
    b: &mut dyn CorrectionBackend,
    id: SpeakerId,
    color: &str,
) -> StoreResult<()> {
    let row = b.speaker(id)?;
    if !is_hex_color(color) {
        return Err(StoreError::Invalid(format!(
            "colour must be #rrggbb, got {color:?}"
        )));
    }
    let meeting = row.speaker.meeting_id;
    let shown = b.head(meeting)?.run;
    let mut people = People::load(b, meeting, shown)?;
    let own = people.person_for(&row);
    for id in people.with_guess(own) {
        if let Some(p) = people.all.get_mut(&id) {
            p.color = Some(color.to_ascii_lowercase());
            people.changed.insert(id);
        }
    }
    write_people(b, &mut people, Some(row.speaker.run_id))?;
    next_rev(b, meeting)
}

/// The lines stay with the speaker they have; only what they show changes, so
/// an unmerge is exact. Every run that has the two is changed, or a new
/// transcription could take the word of an older one. Somebody the user made
/// gets a speaker for that. Not where one of them has a mark, and not for whom
/// they are only taken: nobody has said who that is.
/// If the name of `from` is a guess, the user has said now who that is: the one
/// with this name, or not the one it was taken for.
pub(super) fn merge(
    b: &mut dyn CorrectionBackend,
    from: SpeakerId,
    into: SpeakerId,
) -> StoreResult<()> {
    let old = b.speaker(from)?.speaker;
    let target = b.speaker(into)?.speaker;
    if old.run_id != target.run_id {
        return Err(StoreError::Invalid(
            "speakers belong to different runs".into(),
        ));
    }
    let root = target.merged_into.unwrap_or(target.id);
    if root == from {
        return Err(StoreError::Invalid(format!(
            "merging speaker {from} into {into} would create a cycle"
        )));
    }
    is_the_one(b, from, root)?;
    merge_rows(b, old.run_id, from, root)?;
    let shown = b.head(old.meeting_id)?.run;
    let mut people = People::load(b, old.meeting_id, shown)?;
    let (one, other) = (b.speaker(from)?, b.speaker(root)?);
    let now = |s: &SpeakerRow| people.person_of(s).map(|p| people.now(p));
    if let (Some(voice), Some(into)) = (now(&one), now(&other)) {
        if have_one_name(&people, voice, into) {
            own_look_back(b, old.meeting_id, &mut people, voice)?;
            write_people(b, &mut people, Some(old.run_id))?;
        }
    }
    for run in b.runs(old.meeting_id)? {
        if run.id == old.run_id {
            continue;
        }
        // A command that is late is about the one the user sees now.
        let is_shown = Some(run.id) == shown;
        let who = |people: &People, s: &SpeakerRow| {
            let own = people.person_of(s)?;
            Some(if is_shown {
                people.now(own)
            } else {
                people.apart(own)
            })
        };
        people.speakers = b.speakers(run.id)?;
        let row = |people: &People, s: &SpeakerRow| {
            let person = who(people, s)?;
            let mut rows = people.speakers.iter();
            let row = rows.find(|r| who(people, r) == Some(person))?;
            Some(row.speaker.clone())
        };
        let Some(one) = row(&people, &one).filter(|s| is_shown || !s.needs_review) else {
            continue;
        };
        let root = match (row(&people, &other), who(&people, &other)) {
            (Some(s), _) if s.needs_review && !is_shown => continue,
            (Some(s), _) => s.merged_into.unwrap_or(s.id),
            (None, Some(p)) if people.all.get(&p.0).is_some_and(|p| p.by_user) => {
                people.add_row(b, p, run.id, old.meeting_id, one.channel)?
            }
            _ => continue,
        };
        if root != one.id {
            merge_rows(b, run.id, one.id, root)?;
        }
    }
    next_rev(b, old.meeting_id)
}

/// What a merge of `from` into `root` says about the guess `from` is.
fn is_the_one(b: &mut dyn CorrectionBackend, from: SpeakerId, root: SpeakerId) -> StoreResult<()> {
    let row = b.speaker(from)?;
    let (meeting, run) = (row.speaker.meeting_id, row.speaker.run_id);
    let shown = b.head(meeting)?.run;
    let mut people = People::load(b, meeting, shown)?;
    let Some(own) = people.person_of(&row) else {
        return Ok(());
    };
    let person = people.now(own);
    if people.apart(own) != person || !people.is_guessed(person) {
        return Ok(());
    }
    let root = b.speaker(root)?;
    let root = people.person_of(&root).map(|p| people.now(p));
    if root.is_some_and(|root| have_one_name(&people, person, root)) {
        people.decide(|p| p == person, true);
        people.write(b)?;
        return looked_at(b, meeting, &mut people, person);
    }
    not_them(b, meeting, shown, &mut people, person, Some(run))
}

/// `root` is not merged into anybody.
fn merge_rows(
    b: &mut dyn CorrectionBackend,
    run: RunId,
    from: SpeakerId,
    root: SpeakerId,
) -> StoreResult<()> {
    for mut row in b.speakers(run)? {
        // Chains stay one level deep.
        if row.speaker.id == from || row.speaker.merged_into == Some(from) {
            row.speaker.merged_into = Some(root);
            b.write_speaker(&row)?;
        }
    }
    Ok(())
}

/// On every run, for the same reason as in [`merge`]. If they are taken for
/// somebody only because of the merge, that ends, too.
pub(super) fn unmerge(b: &mut dyn CorrectionBackend, id: SpeakerId) -> StoreResult<()> {
    let row = b.speaker(id)?;
    let meeting = row.speaker.meeting_id;
    let shown = b.head(meeting)?.run;
    let mut people = People::load(b, meeting, shown)?;
    let merged = merged_as(b, meeting, &people, &row)?;
    if let Some(own) = row.person.filter(|_| !merged.is_empty()) {
        let (own, person) = (people.apart(own), people.now(own));
        let name = |p: Person| people.all.get(&p.0).map(|p| &p.name);
        if own != person && name(own) != name(person) {
            not_them(b, meeting, shown, &mut people, person, None)?;
        }
    }
    take_apart(b, merged)?;
    next_rev(b, meeting)
}

/// `row`, and whoever is the same person on any run: those that are merged into
/// somebody.
fn merged_as(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &People,
    row: &SpeakerRow,
) -> StoreResult<Vec<SpeakerId>> {
    let now = |s: &SpeakerRow| people.person_of(s).map(|p| people.now(p));
    merged_rows(b, meeting, |s| {
        s.speaker.id == row.speaker.id || (s.person.is_some() && now(s) == now(row))
    })
}

fn merged_rows(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    is_them: impl Fn(&SpeakerRow) -> bool,
) -> StoreResult<Vec<SpeakerId>> {
    let mut out = Vec::new();
    for run in b.runs(meeting)? {
        let rows = b.speakers(run.id)?.into_iter();
        let rows = rows.filter(|s| s.speaker.merged_into.is_some() && is_them(s));
        out.extend(rows.map(|s| s.speaker.id));
    }
    Ok(out)
}

fn take_apart(b: &mut dyn CorrectionBackend, merged: Vec<SpeakerId>) -> StoreResult<()> {
    for id in merged {
        let mut row = b.speaker(id)?;
        row.speaker.merged_into = None;
        b.write_speaker(&row)?;
    }
    Ok(())
}

/// Whom the user merged into whom on any run but `except`, the first run first.
pub(super) fn merges(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &People,
    except: Option<RunId>,
) -> StoreResult<Vec<(Person, Person)>> {
    let now = |s: &SpeakerRow| people.person_of(s).map(|p| people.now(p));
    let mut out = Vec::new();
    for run in b.runs(meeting)?.iter().filter(|r| Some(r.id) != except) {
        let rows = b.speakers(run.id)?;
        for s in &rows {
            let into = s.speaker.merged_into;
            let root = rows.iter().find(|r| Some(r.speaker.id) == into);
            out.extend(now(s).zip(root.and_then(now)));
        }
    }
    Ok(out)
}

/// The same. What the latest run says of somebody counts.
fn merged_on(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &People,
    except: Option<RunId>,
) -> StoreResult<BTreeMap<Person, Person>> {
    let merges = merges(b, meeting, people, except)?.into_iter();
    let mut merged: BTreeMap<Person, Person> = merges.collect();
    merged.retain(|one, other| one != other);
    Ok(merged)
}

/// The user has said who the speaker `person` is. If they are merged with
/// somebody on another run, and the two still have one name, they are one
/// speaker on the run shown, too, unless that would show another name. With
/// another name, or without one, they are themselves, and not merged anywhere.
pub(super) fn merged_or_not(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &mut People,
    person: Person,
) -> StoreResult<()> {
    let shown = people.speakers.first().map(|s| s.speaker.run_id);
    for (one, other) in merged_on(b, meeting, people, shown)? {
        let Some(from) = people.row(one) else {
            continue;
        };
        let row = b.speaker(from.speaker.id)?;
        let from = &row.speaker;
        if !have_one_name(people, one, other) {
            if one == person && from.merged_into.is_none() {
                let merged = merged_as(b, meeting, people, &row)?;
                take_apart(b, merged)?;
            }
            continue;
        }
        let Some(into) = people.row(other) else {
            continue;
        };
        let into = b.speaker(into.speaker.id)?.speaker;
        let root = into.merged_into.unwrap_or(into.id);
        let is_open = from.merged_into.is_none() && !from.needs_review && !into.needs_review;
        let is_named = have_one_name(people, one, people.shown_as(other));
        if is_open && is_named && root != from.id {
            own_look_back(b, meeting, people, one)?;
            write_people(b, people, None)?;
            merge_rows(b, from.run_id, from.id, root)?;
        }
    }
    Ok(())
}

/// "The name is right": the speaker is whoever they are taken for. For one
/// without a name it is "Leave as Speaker 3": there is nothing to look at.
pub(super) fn reviewed(b: &mut dyn CorrectionBackend, id: SpeakerId) -> StoreResult<()> {
    let mut row = b.speaker(id)?;
    let meeting = row.speaker.meeting_id;
    row.speaker.needs_review = false;
    b.write_speaker(&row)?;
    if let Some(own) = row.person {
        let shown = b.head(meeting)?.run;
        let mut people = People::load(b, meeting, shown)?;
        let person = people.now(own);
        people.decide(|p| p == person, true);
        people.write(b)?;
        looked_at(b, meeting, &mut people, person)?;
        merged_or_not(b, meeting, &mut people, person)?;
    }
    next_rev(b, meeting)
}
