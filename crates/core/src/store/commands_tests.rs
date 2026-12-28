//! The commands of `store::commands`, each on both stores.
//!
//! A [`Desk`] is a store and a screen that is opened once and then changed
//! only by what the answers say. After every command it checks that
//! the screen is what a freshly opened one would be, that the stored rows are
//! what [`build`] makes of the base and the corrections, and that search
//! finds the text shown and no other.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use super::commands;
use super::corrections::{
    CorrectionBackend, EditRow, GivenName, Head, Identity, LineRow, NewLine, RunRow, SpeakerRow,
};
use super::{
    Activation, Expect, MemoryStore, NewMeeting, NewSegment, NewSpeaker, NewTranscript, NewWord,
    Operation, RunStore, SqliteStore, Store, StoreError, StoreResult,
};
use crate::corrections::format::{
    base_from_json, kept_over_from_json, payload_from_json, place_from_json, FormatError,
};
use crate::corrections::{
    build, translate_people, Base, BaseWord, ClosedBy, LineRef, Name, Person, Places, Reason, Row,
    Rows, Run, SpeakerKey, View,
};
use crate::transcript::join_line;
use crate::types::{
    Channel, EditKind, EditRun, EditState, MeetingId, MeetingStatus, ReassignTarget, RunId,
    RunKind, RunStatus, SegmentId, Source, Speaker, SpeakerId, Word, WordId,
};
use crate::views::{
    AppliedCorrection, Corrected, Correction, MoveTarget, Refusal, ReviewItem, SegmentView,
    SeqShift, ShownAt, SpeakerView, Spot,
};

use Channel::{Loopback, Mic};

// ---- the log ---------------------------------------------------------------

thread_local! {
    static LOGGED: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

struct Recorder;

impl log::Log for Recorder {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        LOGGED.with_borrow_mut(|lines| {
            if let Some(lines) = lines {
                lines.push(record.args().to_string());
            }
        });
    }

    fn flush(&self) {}
}

/// What is logged on this thread while `run` goes.
pub(super) fn logged(run: impl FnOnce()) -> Vec<String> {
    // The next test finds it set.
    let _ = log::set_logger(&Recorder);
    log::set_max_level(log::LevelFilter::Trace);
    LOGGED.set(Some(Vec::new()));
    log::info!("the first line");
    run();
    let lines = LOGGED.take().unwrap();
    assert_eq!(lines[0], "the first line", "there is another logger");
    lines
}

// ---- the stores ------------------------------------------------------------

// A test has one or two of them.
#[allow(clippy::large_enum_variant)]
pub(super) enum Db {
    Sqlite(SqliteStore),
    Memory(MemoryStore),
}

impl Db {
    pub fn each() -> [Db; 2] {
        [
            Db::Sqlite(SqliteStore::open_in_memory().unwrap()),
            Db::Memory(MemoryStore::new()),
        ]
    }

    pub fn store(&self) -> &dyn RunStore {
        match self {
            Db::Sqlite(s) => s,
            Db::Memory(s) => s,
        }
    }

    pub fn transact<T>(
        &self,
        m: MeetingId,
        f: impl FnOnce(&mut dyn CorrectionBackend) -> StoreResult<T>,
    ) -> StoreResult<T> {
        match self {
            Db::Sqlite(s) => s.transact(f),
            Db::Memory(s) => s.transact(m, f),
        }
    }

    /// The corrections that count on this run.
    pub fn counting(&self, run: RunId) -> BTreeSet<i64> {
        let rows = self.store().edit_runs(run).unwrap().into_iter();
        let count = rows.filter(|r| matches!(r.state, EditState::Applied | EditState::Check));
        count.map(|r| r.edit_id).collect()
    }

    /// Something else is stored as the base of a run.
    pub fn write_base(&self, run: RunId, json: &str) {
        match self {
            Db::Sqlite(s) => s.execute(&format!(
                "UPDATE run_base SET data = '{}' WHERE run_id = {run}",
                json.replace('\'', "''")
            )),
            Db::Memory(s) => {
                s.lock().unwrap().bases.insert(run, json.to_owned());
            }
        }
    }

    /// The base of a run cannot be read any more.
    pub fn damage_base(&self, run: RunId) {
        match self {
            Db::Sqlite(s) => s.execute(&format!(
                "UPDATE run_base SET data = substr(data, 1, 40) WHERE run_id = {run}"
            )),
            Db::Memory(s) => {
                let mut st = s.lock().unwrap();
                st.bases.get_mut(&run).unwrap().truncate(40);
            }
        }
    }

    /// Everything stored of the meeting that a command could change.
    pub fn whole(&self, m: MeetingId) -> String {
        let runs = self.store().list_runs(m).unwrap();
        self.transact(m, |b| {
            let mut out = format!("{:?}\n{:?}\n", b.head(m)?, b.identities(m)?);
            out += &format!("{runs:?}\n{:?}\n{:?}\n", b.runs(m)?, b.edits(m)?);
            for run in runs.iter().map(|r| r.id) {
                out += &format!("{:?}\n{:?}\n", b.speakers(run)?, b.base(run)?);
                out += &format!("{:?}\n{:?}\n", b.edit_runs(run)?, b.lines(run)?);
                out += &format!("{:?}\n", b.line_views(run, i64::MIN, i64::MAX)?);
                out += &format!("{:?}\n", b.line_words(run, i64::MIN, i64::MAX)?);
            }
            Ok(out)
        })
        .unwrap()
    }
}

/// Runs `case` on a meeting in each kind of store.
pub(super) fn both(case: impl Fn(Desk)) {
    for db in Db::each() {
        // Shown when the case fails.
        eprintln!(
            "{}",
            if matches!(db, Db::Sqlite(_)) {
                "SQLite"
            } else {
                "memory"
            }
        );
        case(Desk::new(db));
    }
}

// ---- what is said ----------------------------------------------------------

/// Channel, speaker, start and words of a line.
pub(super) type Said = (Channel, &'static str, i64, &'static str);

pub(super) const SAID: [Said; 6] = [
    (Loopback, "spk_0", 0, "alpha bravo charlie delta."),
    (Mic, "me", 500, "echo foxtrot golf"),
    (Loopback, "spk_1", 2_000, "hotel india juliet kilo"),
    (Loopback, "spk_0", 4_000, "lima mike november oscar"),
    (Mic, "me", 5_500, "papa quebec romeo"),
    (Loopback, "spk_1", 7_000, "sierra tango uniform victor"),
];
const SPEAKERS: [(Channel, &str); 3] = [(Mic, "me"), (Loopback, "spk_0"), (Loopback, "spk_1")];

/// The words of a line, 300 ms apart. The model heard no full stops.
fn words_of(said: &Said) -> Vec<BaseWord> {
    let (_, label, start, text) = said;
    let words = text.split(' ').zip(0..);
    words
        .map(|(text, k)| BaseWord {
            text: text.to_owned(),
            start_ms: start + 300 * k,
            end_ms: start + 300 * k + 250,
            raw_text: text.strip_suffix('.').map(str::to_owned),
            confidence: Some(0.5),
            raw_label: Some((*label).to_owned()),
            margin: Some(0.25),
            overlap: k == 1,
            sep: None,
        })
        .collect()
}

pub(super) fn transcript(said: &[Said]) -> NewTranscript {
    let mut out = NewTranscript::default();
    out.speakers
        .extend(SPEAKERS.map(|(channel, label)| NewSpeaker {
            channel,
            engine_label: label.into(),
            display_name: None,
            color: None,
            needs_review: false,
        }));
    for (segment, line) in said.iter().enumerate() {
        let words = words_of(line);
        out.segments.push(NewSegment {
            speaker: SPEAKERS
                .iter()
                .position(|s| *s == (line.0, line.1))
                .unwrap(),
            channel: None,
            start_ms: words[0].start_ms,
            end_ms: words[words.len() - 1].end_ms,
            text: line.3.into(),
        });
        out.words.extend(words.into_iter().map(|w| NewWord {
            segment,
            start_ms: w.start_ms,
            end_ms: w.end_ms,
            text: w.text,
            confidence: w.confidence,
            raw_label: w.raw_label,
            margin: w.margin,
            overlap: w.overlap,
            raw_text: w.raw_text,
        }));
    }
    out
}

pub(super) fn add_run(store: &dyn RunStore, m: MeetingId, transcript: &NewTranscript) -> RunId {
    let info = serde_json::json!({});
    let run = store.create_run(m, RunKind::File, info).unwrap().id;
    store.insert_transcript(run, transcript).unwrap();
    store.finish_run(run, RunStatus::Done).unwrap();
    run
}

pub(super) fn add_meeting(store: &dyn RunStore, transcript: &NewTranscript) -> (MeetingId, RunId) {
    let new = NewMeeting {
        title: "Corrections".into(),
        source: Source::File,
        source_path: None,
        language: "en".into(),
        diarize_mic: false,
        started_at: 1_791_000_000_000,
        status: MeetingStatus::Done,
    };
    let m = store.create_meeting(new).unwrap().id;
    let run = add_run(store, m, transcript);
    store.set_current_run(m, run).unwrap();
    (m, run)
}

/// Moves a line the way it was done before corrections had places: the line
/// has another speaker, and the edit only its times. Gives the id of the edit.
pub(super) fn old_move(
    b: &mut dyn CorrectionBackend,
    line: SegmentId,
    to: SpeakerId,
) -> StoreResult<i64> {
    let (meeting, l) = b.line(line)?;
    let target = b.speaker(to)?.speaker;
    let run = target.run_id;
    let words = b.line_words(run, l.seq, l.seq + 1)?;
    let text = b.line_views(run, l.seq, l.seq + 1)?.remove(0).text;
    b.write_line(&NewLine {
        meeting,
        run,
        id: Some(line),
        speaker: to,
        channel: l.channel,
        start_ms: l.start_ms,
        end_ms: l.end_ms,
        seq: l.seq,
        text,
        corrected: false,
        words: words.into_iter().map(stored).collect(),
    })?;
    let id = b.next_id()?;
    let root = match target.merged_into {
        Some(root) => b.speaker(root)?.speaker,
        None => target,
    };
    let payload = ReassignTarget {
        to_display_name: root.display_name,
        to_engine_label: Some(root.engine_label),
    };
    b.put_edit(&EditRow {
        id,
        meeting_id: meeting,
        action_id: id,
        seq: 0,
        kind: EditKind::Reassign,
        channel: l.channel,
        start_ms: l.start_ms,
        end_ms: l.end_ms,
        source_run: None,
        payload: serde_json::to_string(&payload).unwrap(),
        kept_over: None,
        rev: 0,
        created_at: id,
        undone_at: None,
        closed_by: None,
    })?;
    let shown = b.head(meeting)?.run;
    for run_id in shown.into_iter().filter(|r| *r != run).chain([run]) {
        b.put_edit_run(
            meeting,
            &EditRun {
                edit_id: id,
                run_id,
                state: EditState::Unplaced,
                reason: Some("legacy".into()),
                place: None,
            },
        )?;
    }
    Ok(id)
}

/// A word as it is stored, and whether it was typed.
pub(super) fn stored(w: Word) -> (BaseWord, bool) {
    let word = BaseWord {
        text: w.text,
        start_ms: w.start_ms,
        end_ms: w.end_ms,
        raw_text: w.raw_text,
        confidence: w.confidence,
        raw_label: w.raw_label,
        margin: w.margin,
        overlap: w.overlap,
        sep: w.sep,
    };
    (word, w.edited)
}

// ---- the screen ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Screen {
    pub run: RunId,
    pub rev: i64,
    pub lines: Vec<(SegmentView, Vec<Word>)>,
    pub speakers: Vec<SpeakerView>,
}

impl Screen {
    pub fn open(store: &dyn RunStore, m: MeetingId) -> Self {
        let page = store.transcript_page(m, 0, u32::MAX).unwrap();
        assert_eq!(page.total as usize, page.lines.len());
        let run = page.run_id.unwrap();
        let mut words: HashMap<SegmentId, Vec<Word>> = HashMap::new();
        for w in store.line_words(run, i64::MIN, i64::MAX).unwrap() {
            words.entry(w.segment_id).or_default().push(w);
        }
        let lines = page.lines.into_iter();
        Self {
            run,
            rev: page.rev,
            lines: lines
                .map(|l| {
                    let words = words.remove(&l.id).unwrap_or_default();
                    (l, words)
                })
                .collect(),
            speakers: store.get_meeting(m).unwrap().speakers,
        }
    }

    /// Takes over an answer, and nothing else.
    pub fn take(&mut self, a: &AppliedCorrection) {
        assert_eq!(a.run_id, self.run);
        self.rev = a.rev;
        self.speakers = a.speakers.clone();
        let written: BTreeSet<_> = a.lines.iter().map(|l| l.id.0).collect();
        self.lines
            .retain(|(l, _)| !a.removed.contains(&l.id) && !written.contains(&l.id.0));
        for (l, _) in &mut self.lines {
            let of = |s: &&SeqShift| (s.from..s.to).contains(&l.seq);
            l.seq += a.shifted.iter().find(of).map_or(0, |s| s.by);
        }
        for l in &a.lines {
            let words = a.words.iter().filter(|w| w.segment_id == l.id);
            self.lines.push((l.clone(), words.cloned().collect()));
        }
        self.lines.sort_by_key(|(l, _)| l.seq);
    }

    /// Without ids: the same in both stores and after an undo.
    pub fn plain(&self) -> String {
        let mut out = String::new();
        for (l, words) in &self.lines {
            let (name, color) = (&l.speaker_name, &l.speaker_color);
            out += &format!("{} {:?} {name} {color} ", l.seq, l.channel);
            let corrected = if l.corrected { " corrected" } else { "" };
            out += &format!("{}..{} {:?}{corrected}\n", l.start_ms, l.end_ms, l.text);
            for w in words {
                let raw = (&w.raw_text, &w.raw_label, w.confidence, w.margin, w.overlap);
                out += &format!("  {:?} {:?} {}..{}", w.text, w.sep, w.start_ms, w.end_ms);
                out += &format!(" {} {raw:?}\n", w.edited);
            }
        }
        let number = |id: SpeakerId| self.speakers.iter().position(|s| s.id == id);
        for s in &self.speakers {
            out += &format!(
                "{:?} {} {:?} {}",
                s.channel, s.engine_label, s.display_name, s.color
            );
            let into = s.merged_into.map(number);
            out += &format!(
                " {into:?} {} {} {}\n",
                s.needs_review, s.segment_count, s.talk_ms
            );
        }
        out
    }
}

// ---- a store and its screen ------------------------------------------------

pub(super) struct Desk {
    pub db: Db,
    pub m: MeetingId,
    pub run: RunId,
    pub screen: Screen,
    undo_since: i64,
    /// What the last applied answer offers to undo.
    undo: Option<String>,
    /// Every word there ever was on screen, for the search. Each check looks
    /// for one in `sample` of them.
    seen: BTreeSet<String>,
    pub sample: usize,
}

impl Desk {
    pub fn new(db: Db) -> Self {
        let (m, run) = add_meeting(db.store(), &transcript(&SAID));
        Self::open(db, m, run)
    }

    pub fn open(db: Db, m: MeetingId, run: RunId) -> Self {
        let screen = Screen::open(db.store(), m);
        let mut desk = Self {
            db,
            m,
            run,
            undo_since: screen.rev,
            screen,
            undo: None,
            seen: BTreeSet::new(),
            sample: 1,
        };
        desk.remember();
        desk
    }

    /// The user leaves the meeting and opens it again.
    pub fn reopen(&mut self) {
        self.reload();
        (self.undo_since, self.undo) = (self.screen.rev, None);
    }

    /// Something else was changed; the screen reads all again.
    pub fn reload(&mut self) {
        self.screen = Screen::open(self.db.store(), self.m);
        self.remember();
        self.check();
    }

    pub fn at(&self) -> ShownAt {
        ShownAt {
            meeting_id: self.m,
            run_id: self.screen.run,
            rev: self.screen.rev,
            undo_since: self.undo_since,
        }
    }

    // ---- what is on screen

    pub fn texts(&self) -> Vec<String> {
        let lines = self.screen.lines.iter();
        lines
            .map(|(l, _)| format!("{}: {}", l.speaker_name, l.text))
            .collect()
    }

    /// The first word that reads like this, and the number of its line. If
    /// there is none, the one that did before it got marks and capitals.
    fn find(&self, word: &str) -> (usize, WordId) {
        let words = || {
            let lines = self.screen.lines.iter().enumerate();
            lines.flat_map(|(n, (_, words))| words.iter().map(move |w| (n, w)))
        };
        let plain = |w: &Word| w.asr_text().eq_ignore_ascii_case(word);
        let shown = words().find(|(_, w)| w.text == word);
        let (n, w) = shown
            .or_else(|| words().find(|(_, w)| plain(w)))
            .unwrap_or_else(|| panic!("no word {word:?} in {:?}", self.texts()));
        (n, w.id)
    }

    /// The number of the line with this word.
    pub fn n(&self, word: &str) -> usize {
        self.find(word).0
    }

    pub fn line(&self, word: &str) -> SegmentId {
        self.screen.lines[self.n(word)].0.id
    }

    pub fn word(&self, word: &str) -> WordId {
        self.find(word).1
    }

    /// Every speaker row of the run, hidden ones too.
    pub fn rows(&self) -> Vec<Speaker> {
        self.db.store().run_speakers(self.run).unwrap()
    }

    pub fn speaker(&self, label: &str) -> SpeakerId {
        let rows = self.rows();
        rows.iter().find(|s| s.engine_label == label).unwrap().id
    }

    pub fn people(&self) -> Vec<Identity> {
        self.db.transact(self.m, |b| b.identities(self.m)).unwrap()
    }

    // ---- commands

    pub fn edit(&self, word: &str, text: &str) -> Correction {
        Correction::EditText {
            line: self.line(word),
            text: text.into(),
        }
    }

    pub fn give(&self, word: &str, to: MoveTarget) -> Correction {
        Correction::Move {
            line: self.line(word),
            to,
        }
    }

    pub fn split(&self, word: &str, to: Option<MoveTarget>) -> Correction {
        Correction::Split {
            line: self.line(word),
            before: self.word(word),
            to,
        }
    }

    pub fn join(&self, word: &str) -> Correction {
        Correction::Join {
            line: self.line(word),
        }
    }

    pub fn restore(&self, word: &str) -> Correction {
        Correction::Restore {
            line: self.line(word),
            also: Vec::new(),
        }
    }

    /// What Review lists first belongs over these words, `from` to `to`, in
    /// the line of `from`.
    pub fn place(&self, from: &str, to: &str) -> Correction {
        Correction::PlaceHere {
            edit: self.review()[0].edit,
            line: self.line(from),
            spot: Spot::Words {
                from: self.word(from),
                to: self.word(to),
            },
        }
    }

    /// It belongs into the line of `of`, behind `left`, or at its start.
    pub fn place_after(&self, of: &str, left: Option<&str>) -> Correction {
        Correction::PlaceHere {
            edit: self.review()[0].edit,
            line: self.line(of),
            spot: Spot::After(left.map(|w| self.word(w))),
        }
    }

    /// If a restore reaches into other lines, the user agrees.
    pub fn command(&mut self, change: &Correction) -> Corrected {
        let before = self.db.whole(self.m);
        let mut answer = self.db.store().correct(&self.at(), change).unwrap();
        let mut agreed: Vec<SegmentId> = Vec::new();
        if let (Correction::Restore { line, .. }, Corrected::AlsoRestores { run_id, rev, lines }) =
            (change, &answer)
        {
            assert_eq!((*run_id, *rev), (self.run, self.screen.rev));
            assert_eq!(self.db.whole(self.m), before, "{change:?} wrote something");
            let order = self.screen.lines.iter().map(|(l, _)| l.id);
            let order: Vec<SegmentId> = order.filter(|id| lines.contains(id)).collect();
            assert!(!lines.is_empty() && order == *lines);
            agreed = lines.iter().rev().copied().collect();
            let change = Correction::Restore {
                line: *line,
                also: agreed.clone(),
            };
            answer = self.db.store().correct(&self.at(), &change).unwrap();
        }
        if let (Correction::Restore { line, .. }, Corrected::Applied(_)) = (change, &answer) {
            // Exactly those it named have another text.
            let now = Screen::open(self.db.store(), self.m);
            let now: BTreeMap<_, _> = now.lines.into_iter().map(|(l, _)| (l.id, l.text)).collect();
            let was = self.screen.lines.iter().map(|(l, _)| l);
            let others = was.filter(|l| l.id != *line && now.get(&l.id) != Some(&l.text));
            let others: BTreeSet<SegmentId> = others.map(|l| l.id).collect();
            assert_eq!(others, agreed.into_iter().collect(), "{:?}", self.texts());
        }
        match &answer {
            Corrected::Applied(a) => {
                self.screen.take(a);
                self.undo_since = a.undo_since;
                self.undo.clone_from(&a.undo);
                self.remember();
                assert_eq!(a.review as usize, self.review().len());
            }
            _ => assert_eq!(self.db.whole(self.m), before, "{change:?} wrote something"),
        }
        self.check();
        answer
    }

    pub fn apply(&mut self, change: Correction) -> AppliedCorrection {
        match self.command(&change) {
            Corrected::Applied(a) => *a,
            other => panic!("{change:?}: {other:?}"),
        }
    }

    pub fn refused(&mut self, change: Correction) -> Refusal {
        match self.command(&change) {
            Corrected::Refused { why } => why,
            other => panic!("{change:?}: {other:?}"),
        }
    }

    // ---- what must hold

    pub fn remember(&mut self) {
        let words = self.screen.lines.iter().flat_map(|(l, _)| spoken(&l.text));
        self.seen.extend(words.collect::<Vec<_>>());
    }

    pub fn check(&self) {
        let fresh = Screen::open(self.db.store(), self.m);
        assert_eq!(self.screen, fresh, "the answer does not say all");
        self.db
            .transact(self.m, |b| {
                assert_built(b, self.m, self.run);
                Ok(())
            })
            .unwrap();
        let first = self.screen.rev as usize % self.sample;
        for word in self.seen.iter().skip(first).step_by(self.sample) {
            self.check_search(word);
        }
    }

    /// The lines that have `word`, and no other: SQLite finds the start of a
    /// word, the memory store any part.
    pub fn check_search(&self, word: &str) {
        let hits = self.db.store().search(word, u32::MAX).unwrap();
        let hits = hits.iter().filter(|h| h.meeting_id == self.m);
        let mut found: Vec<i64> = hits.map(|h| h.segment_id.0).collect();
        found.sort_unstable();
        let lines = self.screen.lines.iter();
        let hit = |w: &str| match self.db {
            Db::Sqlite(_) => w.starts_with(word),
            Db::Memory(_) => w.contains(word),
        };
        let has = |l: &SegmentView| spoken(&l.text).any(|w| hit(&w));
        let mut shown: Vec<i64> = lines.filter(|(l, _)| has(l)).map(|(l, _)| l.id.0).collect();
        shown.sort_unstable();
        assert_eq!(found, shown, "search for {word:?} in {:?}", self.texts());
    }

    pub fn review(&self) -> Vec<ReviewItem> {
        let list = self.db.store().review(self.m).unwrap();
        assert_eq!((list.run_id, list.rev), (Some(self.run), self.screen.rev));
        list.items
    }

    pub fn edits(&self) -> Vec<EditRow> {
        self.db.transact(self.m, |b| b.edits(self.m)).unwrap()
    }

    /// Every correction ever made, in the order of the ids, and what became
    /// of it on the run shown.
    pub fn made(&self) -> Vec<(EditKind, Option<ClosedBy>, EditState)> {
        let states = self.db.store().edit_runs(self.run).unwrap();
        let edits = self.edits().into_iter().zip(states);
        edits.map(|(e, r)| (e.kind, e.closed_by, r.state)).collect()
    }

    /// What is stored, without ids and times of the clock.
    pub fn plain(&self) -> String {
        let mut out = self.screen.plain();
        self.db
            .transact(self.m, |b| {
                let speakers = b.speakers(self.run)?;
                for s in &speakers {
                    let x = &s.speaker;
                    let into = x
                        .merged_into
                        .and_then(|r| speakers.iter().position(|s| s.speaker.id == r));
                    out += &format!(
                        "{} {:?} {:?} {into:?}\n",
                        x.engine_label, x.display_name, x.color
                    );
                }
                for p in b.identities(self.m)? {
                    out += &format!("{} {:?} {:?}\n", p.by_user, p.name, p.color);
                }
                let edits = b.edits(self.m)?;
                for (e, r) in edits.iter().zip(b.edit_runs(self.run)?) {
                    let action = edits.iter().position(|a| a.id == e.action_id);
                    out += &format!("{action:?} {} {:?} {:?}", e.seq, e.kind, e.channel);
                    out += &format!(" {}..{} rev {}", e.start_ms, e.end_ms, e.rev);
                    out += &format!(
                        " {:?} {:?} {:?} {:?}\n",
                        e.kept_over, e.closed_by, r.state, r.reason
                    );
                }
                Ok(())
            })
            .unwrap();
        out
    }

    // ---- another transcription

    /// Shows another transcription, in which this was heard. Its speakers are
    /// the same persons by label, as if it had been shown before: too little
    /// is said here to find them by.
    pub fn hear(&mut self, said: &[Said]) {
        let run = add_run(self.db.store(), self.m, &transcript(said));
        let link = |b: &mut dyn CorrectionBackend| {
            let known = b.speakers(self.run)?;
            for mut s in b.speakers(run)? {
                let label = |s: &SpeakerRow| (s.speaker.channel, s.speaker.engine_label.clone());
                s.person = known.iter().find(|k| label(k) == label(&s)).unwrap().person;
                b.write_speaker(&s)?;
            }
            Ok(())
        };
        self.db.transact(self.m, link).unwrap();
        self.db.store().set_current_run(self.m, run).unwrap();
        self.run = run;
        self.reopen();
    }
}

/// The words of a text as search sees them.
fn spoken(text: &str) -> impl Iterator<Item = String> + '_ {
    let words = text.split(|c: char| !c.is_alphanumeric());
    words.filter(|w| !w.is_empty()).map(str::to_lowercase)
}

// ---- the stored rows, and what they should be --------------------------------

/// The base and the corrections of a run, read without `store::commands`.
struct Loaded {
    id: RunId,
    base: Base,
    people: Vec<Person>,
    rows: Rows,
    places: Places,
}

impl Loaded {
    fn read(b: &mut dyn CorrectionBackend, m: MeetingId, run: RunId) -> Self {
        let json = b
            .base(run)
            .unwrap()
            .expect("a run with corrections has a base");
        let base = base_from_json(&json).unwrap();
        assert!(base.is_sound());
        let speakers = b.speakers(run).unwrap();
        let now = who_is_now(b, m);
        let person = |k: &SpeakerKey| {
            let same = |s: &&SpeakerRow| {
                (s.speaker.channel, &s.speaker.engine_label) == (k.channel, &k.label)
            };
            Person(now(speakers.iter().find(same).unwrap().person.unwrap()))
        };
        let mut rows = Rows::new();
        for e in b.edits(m).unwrap() {
            // It has only its times, or is damaged: in no view.
            let Ok((change, made)) = payload_from_json(&e.payload) else {
                continue;
            };
            let row = Row {
                id: e.id,
                action: e.action_id,
                seq: e.seq,
                rev: e.rev,
                channel: e.channel,
                closed: e.closed_by,
                kept_over: kept_over_from_json(e.kept_over.as_deref()).unwrap(),
                change,
                made,
            };
            assert_eq!(row.kind(), e.kind);
            assert_eq!(e.undone_at.is_some(), e.closed_by.is_some());
            rows.insert(e.id, row);
        }
        translate_people(&mut rows, |p| Person(now(p.0)));
        let places = b.edit_runs(run).unwrap().into_iter();
        let places = places.filter(|r| rows.contains_key(&r.edit_id));
        let places = places.filter_map(|r| Some((r.edit_id, place_from_json(&r.place?).ok()?)));
        Self {
            id: run,
            people: base.speakers.iter().map(person).collect(),
            places: places.collect(),
            base,
            rows,
        }
    }

    fn run(&self) -> Run<'_> {
        Run::new(self.id, &self.base, &self.people).unwrap()
    }
}

/// Says who a person is by now.
fn who_is_now(b: &mut dyn CorrectionBackend, m: MeetingId) -> impl Fn(i64) -> i64 {
    let people = b.identities(m).unwrap().into_iter();
    let same_as: HashMap<i64, i64> = people.filter_map(|p| Some((p.id, p.same_as?))).collect();
    move |mut person| {
        while let Some(now) = same_as.get(&person) {
            person = *now;
        }
        person
    }
}

/// All that is stored of a line, but for its ids.
#[derive(Debug, PartialEq)]
struct FullLine {
    seq: i64,
    person: i64,
    channel: Channel,
    start_ms: i64,
    end_ms: i64,
    text: String,
    words: Vec<(BaseWord, bool)>,
}

fn built_lines(base: &Base, view: &View) -> Vec<FullLine> {
    let line = |(seq, at)| {
        let (seq, at): (i64, LineRef) = (seq, at);
        let l = view.line(at);
        let words = view.shown_words(at).map(|w| {
            let heard = match w.name {
                Name::Base(i) => base.channels[at.channel].words[i].clone(),
                _ => BaseWord::default(),
            };
            let word = BaseWord {
                text: w.text.into(),
                sep: w.sep.map(str::to_owned),
                start_ms: w.start_ms,
                end_ms: w.end_ms,
                ..heard
            };
            (word, w.edited)
        });
        FullLine {
            seq,
            person: l.person.0,
            channel: view.channels[at.channel].channel,
            start_ms: l.start_ms,
            end_ms: l.end_ms,
            text: join_line(view.shown_words(at).map(|w| (w.text, w.sep))),
            words: words.collect(),
        }
    };
    (0..).zip(view.shown.iter().copied()).map(line).collect()
}

fn stored_lines(b: &mut dyn CorrectionBackend, m: MeetingId, run: RunId) -> Vec<FullLine> {
    let now = who_is_now(b, m);
    let person: HashMap<SpeakerId, i64> = {
        let speakers = b.speakers(run).unwrap().into_iter();
        let speakers = speakers.map(|s| (s.speaker.id, now(s.person.unwrap())));
        speakers.collect()
    };
    let mut words: HashMap<SegmentId, Vec<(BaseWord, bool)>> = HashMap::new();
    for w in b.line_words(run, i64::MIN, i64::MAX).unwrap() {
        words.entry(w.segment_id).or_default().push(stored(w));
    }
    let views = b.line_views(run, i64::MIN, i64::MAX).unwrap();
    let lines = b.lines(run).unwrap().into_iter().zip(views);
    lines
        .map(|(l, v)| {
            assert_eq!((l.id, l.seq, l.channel), (v.id, v.seq, v.channel));
            FullLine {
                seq: l.seq,
                person: person[&l.speaker],
                channel: l.channel,
                start_ms: l.start_ms,
                end_ms: l.end_ms,
                text: v.text,
                words: words.remove(&l.id).unwrap_or_default(),
            }
        })
        .collect()
}

/// The rows of a run are what its base and the corrections make.
pub(super) fn assert_built(b: &mut dyn CorrectionBackend, m: MeetingId, run: RunId) {
    // Every correction has a state on the run shown.
    let marks = |b: &mut dyn CorrectionBackend| -> Vec<(i64, bool)> {
        let edits = b.edits(m).unwrap().into_iter();
        edits.map(|e| (e.id, e.undone_at.is_some())).collect()
    };
    let states = b.edit_runs(run).unwrap().into_iter();
    let states = states.map(|r| (r.edit_id, r.state == EditState::Undone));
    assert_eq!(states.collect::<Vec<_>>(), marks(b));
    let views = b.line_views(run, i64::MIN, i64::MAX).unwrap().into_iter();
    let corrected: Vec<bool> = views.map(|l| l.corrected).collect();
    if b.base(run).unwrap().is_none() {
        assert!(!corrected.contains(&true));
        let edits = b.edits(m).unwrap();
        let is_old = |e: &EditRow| payload_from_json(&e.payload) == Err(FormatError::NoVersion);
        assert!(edits.iter().all(is_old), "a correction without a base");
        return;
    }
    let loaded = Loaded::read(b, m, run);
    let view = build(&loaded.run(), &loaded.rows, &loaded.places);
    let (stored, built) = (stored_lines(b, m, run), built_lines(&loaded.base, &view));
    for (stored, built) in stored.iter().zip(&built) {
        assert_eq!(stored, built);
    }
    assert_eq!(stored.len(), built.len());
    // The screen offers Restore where it does something, and only there.
    let screen = crate::corrections::Screen {
        run: loaded.run(),
        rows: &loaded.rows,
        places: &loaded.places,
        view: &view,
        rev: 0,
        next_id: i64::MAX / 2,
    };
    let restores = (0..built.len()).map(|n| screen.restore(n).is_ok());
    assert_eq!(corrected, restores.collect::<Vec<_>>());
    let states = b.edit_runs(run).unwrap().into_iter();
    let (states, others): (Vec<_>, Vec<_>) =
        states.partition(|r| loaded.rows.contains_key(&r.edit_id));
    let waits = |r: &EditRun| matches!(r.state, EditState::Unplaced | EditState::Undone);
    assert!(others.iter().all(waits), "{others:?}");
    let states = states.into_iter();
    let states: Vec<_> = states.map(|r| (r.edit_id, r.state, r.reason)).collect();
    let built = view.states.iter();
    let built = built.map(|(id, s)| (*id, s.state, s.reason.map(|r| r.as_str().to_owned())));
    assert_eq!(states, built.collect::<Vec<_>>());
}

// ---- the commands ------------------------------------------------------------

#[test]
fn a_line_reads_what_was_typed() {
    both(|mut d| {
        let ids: Vec<_> = d.screen.lines.iter().map(|(l, _)| l.id).collect();
        let a = d.apply(d.edit("india", "hotel  indigo juliet kilo lift"));
        assert_eq!(d.texts()[2], "Speaker 2: hotel  indigo juliet kilo lift");
        // Every line is the same one still, and only one was written.
        let now: Vec<_> = d.screen.lines.iter().map(|(l, _)| l.id).collect();
        assert_eq!(now, ids);
        assert_eq!((a.lines.len(), a.focus), (1, Some(ids[2])));
        assert!(a.removed.is_empty() && a.shifted.is_empty());
        let edited: Vec<_> = a
            .words
            .iter()
            .map(|w| (w.text.as_str(), w.edited))
            .collect();
        assert_eq!(
            edited,
            [
                ("hotel", false),
                ("indigo", true),
                ("juliet", false),
                ("kilo", false),
                ("lift", true)
            ]
        );
        assert_eq!((a.rev, a.undo.as_deref()), (1, Some("Undo edit")));
        assert_eq!(a.review, 0);
        d.apply(d.edit("indigo", "hotel"));
        assert_eq!(d.texts()[2], "Speaker 2: hotel");
    });
}

/// The first words of the lines that offer Restore.
fn corrected(d: &Desk) -> Vec<&str> {
    let lines = d.screen.lines.iter().filter(|(l, _)| l.corrected);
    lines.map(|(_, words)| words[0].text.as_str()).collect()
}

#[test]
fn a_line_says_whether_restore_does_something() {
    both(|mut d| {
        assert_eq!(corrected(&d), [""; 0]);
        // Not what is done to whole lines.
        let me = MoveTarget::Speaker(d.speaker("me"));
        d.apply(d.give("sierra", me));
        d.apply(d.split("uniform", None));
        d.apply(d.join("sierra"));
        assert_eq!(corrected(&d), [""; 0]);

        let a = d.apply(d.edit("india", "hotel indigo blue kilo"));
        assert!(a.lines[0].corrected);
        assert_eq!(corrected(&d), ["hotel"]);
        // Also where words were only taken away.
        d.apply(d.edit("lima", "lima oscar"));
        assert_eq!(corrected(&d), ["hotel", "lima"]);
        d.apply(Correction::Undo);
        assert_eq!(corrected(&d), ["hotel"]);

        // Both halves of a text that is split, and the line it is joined to.
        d.apply(d.split("blue", None));
        assert_eq!(corrected(&d), ["hotel", "blue"]);
        d.apply(d.join("blue"));
        assert_eq!(
            d.texts()[3],
            "Speaker 2: blue kilo lima mike november oscar"
        );
        assert_eq!(corrected(&d), ["hotel", "blue"]);

        d.apply(d.restore("indigo"));
        assert_eq!(corrected(&d), [""; 0]);
        // The split stays, behind what the text was typed over.
        assert_eq!(d.texts()[2], "Speaker 2: hotel india juliet");
        assert_eq!(d.texts()[3], "Speaker 2: kilo lima mike november oscar");
    });
}

#[test]
fn a_correction_that_waits_offers_no_restore() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        let first = d.run;
        d.hear(&SAID);
        assert_eq!(d.made()[0].2, EditState::Applied);
        assert_eq!(corrected(&d), ["hotel"]);
        d.hear(&INDIUM);
        assert_eq!(d.made()[0].2, EditState::Check);
        assert_eq!(corrected(&d), ["hotel"]);
        d.hear(&NOTHING_LIKE_IT);
        assert_eq!(d.made()[0].2, EditState::Unplaced);
        assert_eq!(corrected(&d), [""; 0]);
        d.db.store().set_current_run(d.m, first).unwrap();
        d.run = first;
        d.reopen();
        assert_eq!(corrected(&d), ["hotel"]);
    });
}

/// Restore on the line behind one that is not on screen brings that one back,
/// so that line says so, with the same words as before.
#[test]
fn a_line_that_is_gone_is_restored_from_the_next_one() {
    let two_lines: Vec<Said> = SAID
        .iter()
        .flat_map(|&said| match said.0 {
            Loopback if said.2 == 2_000 => vec![
                (Loopback, "spk_1", 2_000, "hotel"),
                (Loopback, "spk_1", 2_300, "india juliet kilo"),
            ],
            _ => vec![said],
        })
        .collect();
    both(|mut d| {
        d.apply(d.edit("india", "hotel"));
        assert_eq!(corrected(&d), ["hotel"]);
        d.hear(&two_lines);
        assert_eq!(d.texts()[2], "Speaker 2: hotel");
        assert_eq!(d.texts()[3], "Speaker 1: lima mike november oscar");
        assert_eq!(corrected(&d), ["lima"]);
        let a = d.apply(d.restore("lima"));
        assert_eq!(a.lines.len(), 2);
        assert_eq!(d.texts()[3], "Speaker 2: india juliet kilo");
        assert_eq!(corrected(&d), [""; 0]);
    });
}

#[test]
fn a_line_goes_to_another_speaker() {
    both(|mut d| {
        let to = d.speaker("me");
        let a = d.apply(d.give("india", MoveTarget::Speaker(to)));
        assert_eq!(d.texts()[2], "Me: hotel india juliet kilo");
        assert_eq!(a.undo.as_deref(), Some("Undo move"));
        // It is still what the loopback recorded.
        assert_eq!(a.lines[0].channel, Loopback);
        let same = d.give("india", MoveTarget::Speaker(to));
        assert_eq!(d.refused(same), Refusal::SamePerson);
    });
}

#[test]
fn a_line_goes_to_somebody_new() {
    both(|mut d| {
        let name = Some(" Dana ".to_owned());
        d.apply(d.give("india", MoveTarget::New { name }));
        assert_eq!(d.texts()[2], "Dana: hotel india juliet kilo");
        // Not "Speaker 1" or "Speaker 2": those are there already.
        d.apply(d.give("lima", MoveTarget::New { name: None }));
        assert_eq!(d.texts()[3], "Speaker 4: lima mike november oscar");
        let added: Vec<_> = d.people().into_iter().filter(|p| p.by_user).collect();
        assert_eq!(added[0].name, GivenName::Set("Dana".into()));
        assert_eq!(added[1].name, GivenName::None);
        let dana = d.speaker("user_3");
        d.apply(d.give("mike", MoveTarget::Speaker(dana)));
        assert_eq!(d.texts()[3], "Dana: lima mike november oscar");
        // Somebody the user made is listed only with a line, but can still
        // get one.
        d.apply(Correction::Undo);
        let listed = |d: &Desk| d.screen.speakers.iter().any(|s| s.id == dana);
        assert!(listed(&d));
        let back = MoveTarget::Speaker(d.speaker("spk_1"));
        d.apply(d.give("india", back));
        assert!(!listed(&d));
        let all = d.db.store().all_speakers(d.m).unwrap();
        let hidden: Vec<_> = all
            .iter()
            .filter(|s| !d.screen.speakers.contains(s))
            .map(|s| (s.name.as_str(), s.segment_count))
            .collect();
        assert_eq!(hidden, [("Dana", 0)]);
        assert_eq!(all.len(), d.screen.speakers.len() + 1);
        d.apply(d.give("india", MoveTarget::Speaker(dana)));
        assert!(listed(&d));
    });
}

#[test]
fn a_split_and_its_move_are_one_command() {
    both(|mut d| {
        let first = d.line("alpha");
        let before = d.screen.plain();
        let a = d.apply(d.split("charlie", None));
        assert_eq!(
            d.texts()[..3],
            [
                "Speaker 1: alpha bravo",
                // It began before the second half.
                "Me: echo foxtrot golf",
                "Speaker 1: charlie delta."
            ]
        );
        assert_eq!(d.line("alpha"), first);
        assert_eq!(a.focus, Some(d.line("charlie")));
        assert_eq!(a.undo.as_deref(), Some("Undo split"));
        d.apply(Correction::Undo);
        assert_eq!(d.screen.plain(), before);

        let to = MoveTarget::Speaker(d.speaker("spk_1"));
        d.apply(d.split(
            "juliet",
            Some(MoveTarget::New {
                name: Some("Eve".into()),
            }),
        ));
        assert_eq!(
            d.texts()[2..4],
            ["Speaker 2: hotel india", "Eve: juliet kilo"]
        );
        d.apply(Correction::Undo);
        assert_eq!(d.screen.plain(), before);

        assert_eq!(d.refused(d.split("alpha", None)), Refusal::Edge);
        assert_eq!(d.refused(d.split("india", Some(to))), Refusal::SamePerson);
    });
}

#[test]
fn a_join_takes_the_next_line_of_the_channel() {
    both(|mut d| {
        let (first, before) = (d.line("alpha"), d.screen.plain());
        let gone = d.line("hotel");
        let a = d.apply(d.join("alpha"));
        let joined = "Speaker 1: alpha bravo charlie delta. hotel india juliet kilo";
        assert_eq!(d.texts()[..2], [joined, "Me: echo foxtrot golf"]);
        assert_eq!((a.focus, d.line("hotel")), (Some(first), first));
        assert_eq!(a.removed, [gone]);
        assert_eq!(a.undo.as_deref(), Some("Undo join"));
        // The lines after it moved up by one.
        let shift = SeqShift {
            from: 3,
            to: 6,
            by: -1,
        };
        assert_eq!(a.shifted, [shift]);
        d.apply(Correction::Undo);
        assert_eq!(d.screen.plain(), before);
        assert_eq!(d.refused(d.join("sierra")), Refusal::NoNextLine);
    });
}

#[test]
fn only_what_was_done_since_the_meeting_was_opened_is_undone() {
    both(|mut d| {
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);
        d.apply(d.edit("alpha", "able bravo charlie delta."));
        d.reopen();
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);

        // What is refused, and names, leave what can be undone as it was.
        let before = d.screen.plain();
        d.apply(d.edit("able", "able baker charlie delta."));
        assert_eq!(d.refused(d.join("sierra")), Refusal::NoNextLine);
        let speaker = d.speaker("spk_1");
        d.db.store().rename_speaker(speaker, "Bob", None).unwrap();
        d.db.store().rename_speaker(speaker, "", None).unwrap();
        d.reload();
        let a = d.apply(Correction::Undo);
        assert_eq!(d.screen.plain(), before);
        assert_eq!((a.undo_since, a.undo), (a.rev, None));
        // One step only.
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);

        // Not past a restore.
        d.apply(d.edit("echo", "easy foxtrot golf"));
        let a = d.apply(d.restore("able"));
        assert_eq!(
            d.texts()[..2],
            [
                "Speaker 1: alpha bravo charlie delta.",
                "Me: easy foxtrot golf"
            ]
        );
        assert_eq!((a.undo_since, a.undo), (a.rev, None));
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);
    });
}

/// One text over three lines. Restoring one of them names the other two, and
/// nothing happens until the user has agreed to exactly those.
#[test]
fn a_restore_asks_before_it_changes_other_lines() {
    both(|mut d| {
        d.apply(d.edit("alpha", "able baker cable dover eagle"));
        d.apply(d.split("cable", None));
        d.apply(d.split("eagle", None));
        let [able, cable, eagle] = ["able", "cable", "eagle"].map(|w| d.line(w));
        let restore = |also: &[SegmentId]| {
            let also = also.to_vec();
            let change = Correction::Restore { line: cable, also };
            d.db.store().correct(&d.at(), &change).unwrap()
        };
        let before = d.db.whole(d.m);
        let asks = Corrected::AlsoRestores {
            run_id: d.run,
            rev: d.screen.rev,
            lines: vec![able, eagle],
        };
        let echo = d.line("echo");
        for also in [
            &[][..],
            &[able],
            &[able, eagle, cable],
            &[able, eagle, echo],
        ] {
            assert_eq!(restore(also), asks, "{also:?}");
        }
        assert_eq!(d.db.whole(d.m), before);
        let done = restore(&[eagle, able, eagle]);
        assert!(matches!(done, Corrected::Applied(_)));
        d.reload();
        assert_eq!(d.texts()[0], "Speaker 1: alpha bravo charlie delta.");
        assert_eq!(d.texts()[1], "Me: echo foxtrot golf");

        // A line of its own is restored at once, and none other is taken.
        d.apply(d.edit("echo", "easy foxtrot golf"));
        let line = d.line("easy");
        let change = |also| Correction::Restore { line, also };
        let other = d.line("alpha");
        let answer = d.db.store().correct(&d.at(), &change(vec![other]));
        let nothing_else = Corrected::AlsoRestores {
            run_id: d.run,
            rev: d.screen.rev,
            lines: Vec::new(),
        };
        assert_eq!(answer.unwrap(), nothing_else);
        d.apply(change(Vec::new()));
    });
}

#[test]
fn each_undo_label_names_the_command() {
    both(|mut d| {
        let me = MoveTarget::Speaker(d.speaker("me"));
        let commands = [
            (d.split("bravo", Some(me)), "Undo split"),
            (d.join("lima"), "Undo join"),
        ];
        for (change, label) in commands {
            assert_eq!(d.apply(change).undo.as_deref(), Some(label));
            assert_eq!(d.apply(Correction::Undo).undo, None);
        }
    });
}

#[test]
fn restore_gives_the_words_of_the_model_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrections.db");
    let store = SqliteStore::open(&path).unwrap();
    let mut d = Desk::new(Db::Sqlite(store));
    let before = d.screen.plain();
    d.apply(d.edit("alpha", "able bravo charlie delta."));
    d.apply(d.edit("able", "able baker charlie"));
    let (m, run) = (d.m, d.run);
    drop(d);
    let store = SqliteStore::open(&path).unwrap();
    let mut d = Desk::open(Db::Sqlite(store), m, run);
    assert_eq!(d.texts()[0], "Speaker 1: able baker charlie");
    assert_eq!(d.refused(d.restore("echo")), Refusal::NoChange);
    d.apply(d.restore("able"));
    assert_eq!(d.screen.plain(), before);
}

#[test]
fn an_answer_to_an_older_screen_is_stale() {
    both(|mut d| {
        let other = add_meeting(d.db.store(), &transcript(&SAID));
        d.apply(d.edit("alpha", "able bravo charlie delta."));
        let (now, change) = (d.at(), d.edit("echo", "easy foxtrot golf"));
        let outdated = [
            ShownAt {
                rev: 0,
                undo_since: 0,
                ..now
            },
            ShownAt {
                rev: now.rev + 1,
                ..now
            },
            ShownAt {
                rev: i64::MAX,
                ..now
            },
            ShownAt {
                rev: i64::MIN,
                undo_since: i64::MIN,
                ..now
            },
            ShownAt {
                run_id: other.1,
                ..now
            },
            ShownAt {
                run_id: RunId(i64::MAX),
                ..now
            },
            // It can never have been told this.
            ShownAt {
                undo_since: now.rev + 1,
                ..now
            },
        ];
        let before = (d.db.whole(d.m), d.db.whole(other.0));
        let stale = Corrected::Stale {
            run_id: Some(now.run_id),
            rev: now.rev,
        };
        for at in &outdated {
            for change in [&change, &Correction::Undo] {
                assert_eq!(d.db.store().correct(at, change).unwrap(), stale, "{at:?}");
            }
        }
        assert_eq!((d.db.whole(d.m), d.db.whole(other.0)), before);
        // A meeting that shows nothing yet.
        let new = NewMeeting {
            title: "Empty".into(),
            source: Source::File,
            source_path: None,
            language: "en".into(),
            diarize_mic: false,
            started_at: 1,
            status: MeetingStatus::Done,
        };
        let empty = d.db.store().create_meeting(new).unwrap().id;
        let at = ShownAt {
            meeting_id: empty,
            ..now
        };
        let nothing = Corrected::Stale {
            run_id: None,
            rev: 0,
        };
        assert_eq!(d.db.store().correct(&at, &change).unwrap(), nothing);
        let page = d.db.store().transcript_page(empty, 0, 10).unwrap();
        assert_eq!(
            (page.run_id, page.rev, page.total, page.lines),
            (None, 0, 0, vec![])
        );
        assert!(d.db.store().review(empty).unwrap().items.is_empty());
        let words = d.db.store().transcript_words(empty, 0, 10).unwrap();
        assert_eq!((words.run_id, words.rev, words.words), (None, 0, vec![]));
        assert!(d.db.store().all_speakers(empty).unwrap().is_empty());
        // One that is not there.
        let at = ShownAt {
            meeting_id: MeetingId(i64::MAX),
            ..now
        };
        let missing = d.db.store().correct(&at, &change);
        assert!(matches!(
            missing,
            Err(StoreError::NotFound {
                what: "meeting",
                ..
            })
        ));
    });
}

#[test]
fn a_meeting_is_not_corrected_while_it_is_recorded_or_processed() {
    both(|mut d| {
        for status in [MeetingStatus::Recording, MeetingStatus::Processing] {
            d.db.store().set_meeting_status(d.m, status).unwrap();
            assert_eq!(d.refused(d.join("alpha")), Refusal::Busy);
            // Names can be given all the time.
            let id = d.speaker("me");
            d.db.store()
                .rename_speaker(id, status.as_str(), None)
                .unwrap();
            d.reload();
        }
        d.db.store()
            .set_meeting_status(d.m, MeetingStatus::Failed)
            .unwrap();
        d.apply(d.join("alpha"));
    });
}

#[test]
fn what_changes_nothing_or_is_not_there_is_refused() {
    both(|mut d| {
        assert_eq!(d.refused(d.edit("alpha", " \n ")), Refusal::Blank);
        let same = "alpha bravo charlie delta.";
        assert_eq!(d.refused(d.edit("alpha", same)), Refusal::NoChange);
        let other = add_meeting(d.db.store(), &transcript(&SAID));
        let theirs = Screen::open(d.db.store(), other.0);
        let (line, word) = (theirs.lines[0].0.id, theirs.lines[0].1[1].id);
        let to = MoveTarget::Speaker(theirs.speakers[0].id);
        let ours = d.line("alpha");
        let text = "x".to_owned();
        let somebody = MoveTarget::New { name: None };
        let not_there = [
            Correction::EditText { line, text },
            Correction::Move { line, to: somebody },
            Correction::Move {
                line: ours,
                to: to.clone(),
            },
            Correction::Split {
                line: ours,
                before: word,
                to: None,
            },
            Correction::Split {
                line: ours,
                before: d.word("echo"),
                to: None,
            },
            Correction::Split {
                line: ours,
                before: d.word("bravo"),
                to: Some(to),
            },
            Correction::Join { line },
            Correction::Restore {
                line: SegmentId(i64::MIN),
                also: Vec::new(),
            },
            Correction::KeepMine { edit: 77 },
            Correction::UseModel { edit: 77 },
            Correction::Discard { edit: i64::MAX },
            Correction::PlaceHere {
                edit: 77,
                line: ours,
                spot: Spot::After(None),
            },
            Correction::PlaceHere {
                edit: 77,
                line: ours,
                spot: Spot::After(Some(word)),
            },
        ];
        for change in not_there {
            assert_eq!(d.refused(change), Refusal::NotThere);
        }
    });
}

#[test]
fn a_transcript_is_read_in_pages_of_one_state() {
    both(|mut d| {
        d.apply(d.split("charlie", None));
        let page = |offset, limit| d.db.store().transcript_page(d.m, offset, limit).unwrap();
        let pages = [page(0, 3), page(3, 3), page(6, 3), page(9, 3)];
        for p in &pages {
            assert_eq!((p.run_id, p.rev, p.total), (Some(d.run), 1, 7));
        }
        let sizes = pages.each_ref().map(|p| p.lines.len());
        assert_eq!(sizes, [3, 3, 1, 0]);
        let lines: Vec<_> = pages.into_iter().flat_map(|p| p.lines).collect();
        assert_eq!(lines, d.db.store().get_segments(d.m, 0, 10).unwrap());
        assert!(page(0, 0).lines.is_empty());
        assert!(page(u32::MAX, u32::MAX).lines.is_empty());

        let words = |from, to| d.db.store().transcript_words(d.m, from, to).unwrap();
        let some = words(1, 3);
        assert_eq!((some.run_id, some.rev), (Some(d.run), 1));
        let shown = d.screen.lines[1..3].iter().flat_map(|(_, w)| w.clone());
        assert_eq!(some.words, shown.collect::<Vec<_>>());
        let texts: Vec<_> = some.words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, ["echo", "foxtrot", "golf", "charlie", "delta."]);
        for (from, to) in [(3, 3), (3, 1), (7, 9), (i64::MIN, 0)] {
            assert!(words(from, to).words.is_empty());
        }
    });
}

/// Rows of before migration 0006: no channel on the line, no order of the
/// words. A line moved back then is part of what a restore goes back to.
#[test]
fn an_older_transcript_gets_its_base_from_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("older.db");
    let store = SqliteStore::open(&path).unwrap();
    let (m, run) = add_meeting(&store, &transcript(&SAID));
    let screen = Screen::open(&store, m);
    let me = screen.speakers.iter().find(|s| s.engine_label == "me");
    let (line, me) = (screen.lines[2].0.id, me.unwrap().id);
    store.transact(|b| old_move(b, line, me)).unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&path).unwrap();
    // The moved line keeps the channel the migration finds for it.
    conn.execute_batch(
        "UPDATE words SET ord = 0;
         UPDATE segments SET channel = NULL WHERE seq <> 2;",
    )
    .unwrap();
    drop(conn);
    let store = SqliteStore::open(&path).unwrap();
    let mut d = Desk::open(Db::Sqlite(store), m, run);
    let before = d.screen.plain();
    assert_eq!(d.texts()[2], "Me: hotel india juliet kilo");
    d.apply(d.edit("india", "hotel indigo juliet kilo"));
    d.apply(d.restore("indigo"));
    assert_eq!(d.screen.plain(), before);
    // The old move is still there; new ones are not of its form.
    let to = MoveTarget::Speaker(d.speaker("spk_0"));
    d.apply(d.give("india", to));
    let made = d.edits();
    let is_old = |e: &&EditRow| payload_from_json(&e.payload) == Err(FormatError::NoVersion);
    assert_eq!(made.iter().filter(is_old).count(), 1);
    assert_eq!(made.len(), 3);
}

// ---- names and merges ----------------------------------------------------------

#[test]
fn names_colours_and_merges_raise_the_revision_and_are_never_stale() {
    both(|mut d| {
        let (a, b) = (d.speaker("spk_0"), d.speaker("spk_1"));
        let at = d.at();
        let store = d.db.store();
        store.rename_speaker(a, " Anna ", None).unwrap();
        store.rename_speaker_at(b, "Bob", 10, 20).unwrap();
        store.set_speaker_color(a, "#ABCDEF").unwrap();
        store.merge_speakers(a, b).unwrap();
        store.unmerge_speaker(a).unwrap();
        store.mark_reviewed(a).unwrap();
        assert_eq!(store.transcript_page(d.m, 0, 1).unwrap().rev, 6);
        let stale = Corrected::Stale {
            run_id: Some(d.run),
            rev: 6,
        };
        let change = d.join("alpha");
        assert_eq!(d.db.store().correct(&at, &change).unwrap(), stale);

        let person = |name: GivenName, color: Option<&str>| (name, color.map(str::to_owned));
        let people =
            |d: &Desk| -> Vec<_> { d.people().into_iter().map(|p| (p.name, p.color)).collect() };
        let set = |name: &str| GivenName::Set(name.into());
        let anna = person(set("Anna"), Some("#abcdef"));
        // The first persons of a meeting are made together.
        let me = person(GivenName::None, None);
        assert_eq!(people(&d), [me, anna, person(set("Bob"), None)]);
        // A name that is taken away stays known as taken away.
        let store = d.db.store();
        store.rename_speaker(b, "", None).unwrap();
        store.rename_speaker(d.speaker("me"), " ", None).unwrap();
        let names: Vec<_> = people(&d).into_iter().map(|p| p.0).collect();
        assert_eq!(names, [GivenName::None, set("Anna"), GivenName::Cleared]);
        d.reload();
    });
}

#[test]
fn a_move_to_a_merged_speaker_goes_to_the_one_that_stayed() {
    both(|mut d| {
        let (a, b) = (d.speaker("spk_0"), d.speaker("spk_1"));
        d.db.store().merge_speakers(b, a).unwrap();
        d.reload();
        d.apply(d.give("echo", MoveTarget::Speaker(b)));
        assert_eq!(d.texts()[1], "Speaker 1: echo foxtrot golf");
        d.db.store().unmerge_speaker(b).unwrap();
        d.reload();
        assert_eq!(d.texts()[1], "Speaker 1: echo foxtrot golf");
    });
}

/// The lines of a merged speaker are still theirs, whatever is corrected in
/// them meanwhile.
#[test]
fn an_unmerge_is_exact_after_corrections() {
    let correct = |d: &mut Desk| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.apply(d.split("juliet", None));
        d.apply(d.join("juliet"));
        d.apply(d.split("uniform", Some(MoveTarget::Speaker(d.speaker("me")))));
        d.apply(d.edit("sierra", "sierra tangle"));
    };
    both(|mut d| {
        let (a, b) = (d.speaker("spk_0"), d.speaker("spk_1"));
        d.db.store().merge_speakers(b, a).unwrap();
        d.reload();
        let hotel = "Speaker 1: hotel india juliet kilo";
        assert_eq!(d.texts()[2], hotel);
        // Both are one person now.
        for (word, to) in [("india", a), ("india", b), ("alpha", b)] {
            let same = d.give(word, MoveTarget::Speaker(to));
            assert_eq!(d.refused(same), Refusal::SamePerson);
            let same = d.split("bravo", Some(MoveTarget::Speaker(to)));
            assert_eq!(d.refused(same), Refusal::SamePerson);
        }
        correct(&mut d);
        let merged = d.texts();
        assert_eq!(merged[3], "Speaker 1: juliet kilo lima mike november oscar");
        d.db.store().unmerge_speaker(b).unwrap();
        d.reload();
        let unmerged = d.texts();

        let mut same = Desk::new(match d.db {
            Db::Sqlite(_) => Db::Sqlite(SqliteStore::open_in_memory().unwrap()),
            Db::Memory(_) => Db::Memory(MemoryStore::new()),
        });
        correct(&mut same);
        assert_eq!(unmerged, same.texts());
    });
}

// ---- Review --------------------------------------------------------------------

/// "indium" where the first transcription had "india".
const INDIUM: [Said; 6] = {
    let mut said = SAID;
    said[2].3 = "hotel indium juliet kilo";
    said
};
/// Other words around it, too.
pub(super) const NOTHING_LIKE_IT: [Said; 6] = {
    let mut said = SAID;
    said[2].3 = "whatever else they heard";
    said
};
/// Nothing left of the first line and of the last.
const OTHER_ENDS: [Said; 6] = {
    let mut said = SAID;
    said[0].3 = "nobody said any of";
    said[5].3 = "that was all then";
    said
};

#[test]
fn review_lists_what_the_user_should_look_at() {
    both(|mut d| {
        assert!(d.review().is_empty());
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        let edit = d.edits()[0].id;
        assert!(d.review().is_empty());

        d.hear(&INDIUM);
        assert_eq!(d.texts()[2], "Speaker 2: hotel indigo juliet kilo");
        let expected = ReviewItem {
            edit,
            kind: EditKind::Text,
            state: EditState::Check,
            reason: Some(Reason::Wording),
            channel: Loopback,
            start_ms: 2_300,
            end_ms: 2_550,
            line: Some(d.line("indigo")),
            speakers: vec!["Speaker 2".into()],
            to: None,
            before: "alpha bravo charlie delta. hotel".into(),
            after: "juliet kilo lima mike november oscar".into(),
            old: "india".into(),
            mine: Some("indigo".into()),
            new: Some("indium".into()),
            closes: vec![],
        };
        assert_eq!(d.review(), std::slice::from_ref(&expected));

        d.hear(&NOTHING_LIKE_IT);
        assert_eq!(d.texts()[2], "Speaker 2: whatever else they heard");
        let items = d.review();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!((item.edit, item.state), (edit, EditState::Unplaced));
        assert_eq!((item.line, item.new.as_deref()), (None, None));
        assert_eq!((item.start_ms, item.end_ms), (2_300, 2_550));
        assert_eq!(item.speakers, ["Speaker 2"]);
        assert_eq!(
            (item.old.as_str(), item.mine.as_deref()),
            ("india", Some("indigo"))
        );
        assert_eq!(item.after, expected.after);
    });
}

/// Something wrote the lines past the corrections. What waits is still listed,
/// and the next command writes them anew instead of building on them.
#[test]
fn lines_that_do_not_fit_are_written_anew() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.hear(&INDIUM);
        let mut items = d.review();
        assert!(items[0].line.is_some());
        let (before, gone) = (d.screen.clone(), d.line("bravo"));
        d.db.transact(d.m, |b| b.remove_line(gone)).unwrap();
        items[0].line = None;
        assert_eq!(d.review(), items);

        let edit = items[0].edit;
        let keep = Correction::KeepMine { edit };
        let answer = d.db.store().correct(&d.at(), &keep).unwrap();
        let (run_id, rev) = (Some(d.run), before.rev + 1);
        assert_eq!(answer, Corrected::Stale { run_id, rev });
        d.reload();
        assert_eq!(d.screen.plain(), before.plain());
        // The lines that were there are the same ones.
        let ids = |s: &Screen| -> Vec<_> { s.lines.iter().skip(1).map(|(l, _)| l.id).collect() };
        assert_eq!(ids(&d.screen), ids(&before));
        assert_eq!(d.apply(keep).review, 0);
    });
}

#[test]
fn keep_mine_is_not_asked_again() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.hear(&INDIUM);
        let edit = d.review()[0].edit;
        d.apply(d.edit("echo", "easy foxtrot golf"));
        let a = d.apply(Correction::KeepMine { edit });
        assert_eq!((a.review, a.undo_since, a.undo), (0, a.rev, None));
        assert_eq!(d.texts()[2], "Speaker 2: hotel indigo juliet kilo");
        assert!(d.review().is_empty());
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);
        assert_eq!(
            d.refused(Correction::KeepMine { edit }),
            Refusal::NotWaiting
        );
        d.hear(&INDIUM);
        assert!(d.review().is_empty());
    });
}

/// Restore takes back what counts and Undo what was done last. A decision is
/// for what Review lists.
#[test]
fn there_is_no_decision_on_what_counts() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        let edit = d.edits()[0].id;
        for change in [
            Correction::KeepMine { edit },
            Correction::UseModel { edit },
            Correction::Discard { edit },
        ] {
            assert_eq!(d.refused(change), Refusal::NotWaiting);
        }
    });
}

#[test]
fn the_words_of_the_model_can_be_taken_instead() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.hear(&INDIUM);
        let edit = d.review()[0].edit;
        // Nothing before the decision is undone.
        d.apply(d.edit("echo", "easy foxtrot golf"));
        let a = d.apply(Correction::UseModel { edit });
        assert_eq!((a.review, a.undo_since, a.undo), (0, a.rev, None));
        assert_eq!(a.focus, Some(d.line("indium")));
        assert_eq!(d.texts()[2], "Speaker 2: hotel indium juliet kilo");
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);
        assert_eq!(d.texts()[1], "Me: easy foxtrot golf");
    });
}

#[test]
fn a_discard_is_not_undone_and_nothing_before_it() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.hear(&NOTHING_LIKE_IT);
        let edit = d.review()[0].edit;
        d.apply(d.edit("echo", "easy foxtrot golf"));
        let a = d.apply(Correction::Discard { edit });
        assert_eq!((a.review, a.undo_since, a.undo), (0, a.rev, None));
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);
        assert_eq!(d.texts()[1], "Me: easy foxtrot golf");
        // What comes after it is.
        d.apply(d.edit("lima", "lima mike"));
        d.apply(Correction::Undo);
        assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);
    });
}

/// On the clock of the run shown, so that the screen plays what is meant.
#[test]
fn review_says_when_a_correction_was_or_is() {
    let later = |said: &[Said]| -> Vec<Said> {
        let said = said.iter();
        said.map(|&(c, who, at, text)| (c, who, at + 160, text))
            .collect()
    };
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.hear(&later(&INDIUM));
        let word = &d.screen.lines[2].1[1];
        let item = &d.review()[0];
        assert_eq!((item.start_ms, item.end_ms), (word.start_ms, word.end_ms));
        assert_eq!((item.start_ms, item.end_ms), (2_460, 2_710));
        // It waits: where it was last.
        d.hear(&later(&NOTHING_LIKE_IT));
        let item = &d.review()[0];
        assert_eq!(item.state, EditState::Unplaced);
        assert_eq!((item.start_ms, item.end_ms), (2_460, 2_710));
    });
}

/// After Place here: it made what it should, nothing waits, and nothing is
/// undone.
fn assert_placed(d: &mut Desk, a: &AppliedCorrection) {
    assert_eq!((a.review, a.undo_since, &a.undo), (0, a.rev, &None));
    assert_eq!(d.refused(Correction::Undo), Refusal::NothingToUndo);
}

const PLACED: (Option<ClosedBy>, EditState) = (Some(ClosedBy::Placed), EditState::Undone);
const COUNTS: (Option<ClosedBy>, EditState) = (None, EditState::Applied);

#[test]
fn a_text_is_placed_over_words_and_can_be_discarded() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.apply(d.give("sierra", MoveTarget::Speaker(d.speaker("me"))));
        d.hear(&NOTHING_LIKE_IT);
        // From the last word to the first, words of two lines, or another
        // channel. "they" to "else" must not look like the gap between them.
        assert_eq!(d.refused(d.place("they", "else")), Refusal::NotThere);
        assert_eq!(d.refused(d.place("heard", "whatever")), Refusal::NotThere);
        assert_eq!(d.refused(d.place("else", "lima")), Refusal::NotThere);
        assert_eq!(d.refused(d.place("echo", "echo")), Refusal::OtherChannel);

        let old = d.edits()[0].clone();
        let a = d.apply(d.place("else", "they"));
        assert_eq!(d.texts()[2], "Speaker 2: whatever indigo heard");
        assert_placed(&mut d, &a);
        let kinds = [
            (EditKind::Text, PLACED.0, PLACED.1),
            (EditKind::Reassign, COUNTS.0, COUNTS.1),
            (EditKind::Text, COUNTS.0, COUNTS.1),
        ];
        assert_eq!(d.made(), kinds);
        let edits = d.edits();
        // The old one stays what it was, but for being closed.
        let closed = EditRow {
            undone_at: edits[0].undone_at,
            closed_by: Some(ClosedBy::Placed),
            ..old
        };
        assert_eq!(edits[0], closed);
        // The new one is of this run, and knows what the old one replaced.
        let new = &edits[2];
        assert_eq!((new.source_run, new.rev), (Some(d.run), a.rev));
        assert_eq!((new.start_ms, new.end_ms), (2_300, 2_850));
        assert!(new.kept_over.as_ref().unwrap().contains("india"));

        // The passage waits again, and is not needed.
        d.hear(&SAID);
        let edit = d.review()[0].edit;
        let before = d.texts();
        let a = d.apply(Correction::Discard { edit });
        assert_eq!((a.review, a.lines.len(), a.focus), (0, 0, None));
        assert_eq!(d.texts(), before);
    });
}

#[test]
fn a_text_is_placed_between_two_words() {
    let spots = [
        (Some("else"), "whatever else indigo they heard"),
        (None, "indigo whatever else they heard"),
        (Some("heard"), "whatever else they heard indigo"),
    ];
    for (left, text) in spots {
        both(|mut d| {
            d.apply(d.edit("india", "hotel indigo juliet kilo"));
            d.hear(&NOTHING_LIKE_IT);
            // Behind a word of another line.
            assert_eq!(
                d.refused(d.place_after("else", Some("lima"))),
                Refusal::NotThere
            );
            let a = d.apply(d.place_after("else", left));
            assert_eq!(d.texts()[2], format!("Speaker 2: {text}"));
            assert_eq!(a.focus, Some(d.line("indigo")));
            assert_placed(&mut d, &a);
            let kinds = [PLACED, COUNTS].map(|(by, state)| (EditKind::Text, by, state));
            assert_eq!(d.made(), kinds);
        });
    }
}

#[test]
fn a_deletion_is_placed_over_words_only() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel juliet kilo"));
        d.hear(&NOTHING_LIKE_IT);
        assert_eq!(d.review()[0].mine.as_deref(), Some(""));
        assert_eq!(d.refused(d.place("whatever", "heard")), Refusal::Blank);
        let between = d.place_after("else", Some("else"));
        assert_eq!(d.refused(between), Refusal::NoChange);
        let a = d.apply(d.place("else", "they"));
        assert_eq!(d.texts()[2], "Speaker 2: whatever heard");
        assert_placed(&mut d, &a);
    });
}

#[test]
fn a_move_is_placed_on_a_line() {
    both(|mut d| {
        d.apply(d.give("sierra", MoveTarget::Speaker(d.speaker("me"))));
        d.hear(&OTHER_ENDS);
        assert_eq!(d.texts()[5], "Speaker 2: that was all then");
        let item = &d.review()[0];
        assert_eq!(
            (item.kind, item.state),
            (EditKind::Reassign, EditState::Unplaced)
        );
        assert_eq!(
            (&item.speakers[..], item.to.as_deref()),
            (&["Speaker 2".to_owned()][..], Some("Me"))
        );
        let a = d.apply(d.place_after("that", None));
        assert_eq!(d.texts()[5], "Me: that was all then");
        assert_eq!(a.lines[0].channel, Loopback);
        assert_placed(&mut d, &a);
        let kinds = [PLACED, COUNTS].map(|(by, state)| (EditKind::Reassign, by, state));
        assert_eq!(d.made(), kinds);
    });
}

#[test]
fn a_split_is_placed_with_its_move() {
    // Before a word that is chosen, or between two words.
    for between in [false, true] {
        both(|mut d| {
            let eve = MoveTarget::New {
                name: Some("Eve".into()),
            };
            d.apply(d.split("juliet", Some(eve)));
            d.hear(&NOTHING_LIKE_IT);
            assert_eq!(d.texts()[2], "Speaker 2: whatever else they heard");
            let items = d.review();
            assert_eq!(items.len(), 1);
            assert_eq!(
                (items[0].kind, items[0].to.as_deref()),
                (EditKind::Split, Some("Eve"))
            );
            // Behind the last word there is nothing to cut off.
            let end = d.place_after("heard", Some("heard"));
            assert_eq!(d.refused(end), Refusal::Edge);
            let a = d.apply(if between {
                d.place_after("else", Some("else"))
            } else {
                d.place("they", "they")
            });
            assert_eq!(
                d.texts()[2..4],
                ["Speaker 2: whatever else", "Eve: they heard"]
            );
            assert_placed(&mut d, &a);
            let kinds = [
                (EditKind::Split, PLACED.0, PLACED.1),
                (EditKind::Reassign, PLACED.0, PLACED.1),
                (EditKind::Split, COUNTS.0, COUNTS.1),
                (EditKind::Reassign, COUNTS.0, COUNTS.1),
            ];
            assert_eq!(d.made(), kinds);
        });
    }
}

#[test]
fn at_the_start_of_a_line_a_split_is_only_its_move() {
    both(|mut d| {
        let me = MoveTarget::Speaker(d.speaker("me"));
        d.apply(d.split("juliet", Some(me)));
        d.hear(&NOTHING_LIKE_IT);
        let a = d.apply(d.place_after("whatever", None));
        assert_eq!(d.texts()[2], "Me: whatever else they heard");
        assert_placed(&mut d, &a);
        assert_eq!(d.made()[2..], [(EditKind::Reassign, COUNTS.0, COUNTS.1)]);
    });
    both(|mut d| {
        d.apply(d.split("juliet", None));
        d.hear(&NOTHING_LIKE_IT);
        let start = d.place_after("whatever", None);
        assert_eq!(d.refused(start), Refusal::Edge);
    });
}

#[test]
fn a_join_is_placed_with_its_move() {
    both(|mut d| {
        d.apply(d.join("alpha"));
        d.hear(&OTHER_ENDS);
        let apart = [
            "Speaker 1: nobody said any of",
            "Speaker 2: hotel india juliet kilo",
        ];
        assert_eq!([&d.texts()[0], &d.texts()[2]], apart);
        assert_eq!(d.review()[0].kind, EditKind::Join);
        let last = d.place_after("that", None);
        assert_eq!(d.refused(last), Refusal::NoNextLine);
        let a = d.apply(d.place_after("nobody", None));
        assert_eq!(
            d.texts()[0],
            "Speaker 1: nobody said any of hotel india juliet kilo"
        );
        assert_eq!((a.removed.len(), a.focus), (1, Some(d.line("nobody"))));
        assert_placed(&mut d, &a);
        let kinds = [
            (EditKind::Reassign, PLACED.0, PLACED.1),
            (EditKind::Join, PLACED.0, PLACED.1),
            (EditKind::Reassign, COUNTS.0, COUNTS.1),
            (EditKind::Join, COUNTS.0, COUNTS.1),
        ];
        assert_eq!(d.made(), kinds);
    });
}

/// The splits inside the words are made again, each as a correction of its
/// own; what follows one can be nothing but words typed by the same decision.
#[test]
fn splits_inside_a_text_are_placed_with_it() {
    both(|mut d| {
        let me = MoveTarget::Speaker(d.speaker("me"));
        d.apply(d.edit("kilo", "hotel india juliet kilo in the go"));
        d.apply(d.split("the", Some(me)));
        d.hear(&NOTHING_LIKE_IT);
        let before = d.screen.rev;
        let a = d.apply(d.place_after("heard", Some("heard")));
        assert_eq!(
            d.texts()[2..4],
            ["Speaker 2: whatever else they heard in", "Me: the go"]
        );
        assert_eq!(a.rev, before + 2);
        assert_placed(&mut d, &a);
        let kinds = [
            (EditKind::Text, PLACED.0, PLACED.1),
            (EditKind::Split, PLACED.0, PLACED.1),
            (EditKind::Reassign, PLACED.0, PLACED.1),
            (EditKind::Text, COUNTS.0, COUNTS.1),
            (EditKind::Split, COUNTS.0, COUNTS.1),
            (EditKind::Reassign, COUNTS.0, COUNTS.1),
        ];
        assert_eq!(d.made(), kinds);
        let edits = d.edits();
        let new: Vec<_> = edits[3..].iter().map(|e| (e.rev, e.seq)).collect();
        assert_eq!(new, [(before + 1, 0), (before + 2, 0), (before + 2, 1)]);
        // The move has the times of its words as they are on screen now.
        let line = &d.screen.lines[d.n("the")].0;
        let moved = &edits[5];
        assert_eq!((moved.start_ms, moved.end_ms), (line.start_ms, line.end_ms));
    });
}

/// A split inside typed words waits when they are typed anew; a decision on
/// the words takes it along, and Review says so before.
/// Each new person has a speaker of their own, also if one command, or a
/// switch, makes two of them.
#[test]
fn two_new_people_are_two_speakers() {
    let new = |name: &str| MoveTarget::New {
        name: Some(name.into()),
    };
    let made = |d: &Desk| -> Vec<(String, Option<String>)> {
        let rows = d.rows().into_iter();
        let rows = rows.map(|s| (s.engine_label, s.display_name));
        rows.filter(|(label, _)| label.starts_with("user_"))
            .collect()
    };
    let who = |labels: [&str; 2]| {
        let names = ["Dana", "Eve"].into_iter().zip(labels);
        let names = names.map(|(name, label)| (label.to_owned(), Some(name.to_owned())));
        names.collect::<Vec<_>>()
    };
    both(|mut d| {
        // Two lines, and another transcription.
        d.apply(d.give("alpha", new("Dana")));
        d.apply(d.give("india", new("Eve")));
        let texts = d.texts();
        assert_eq!(made(&d), who(["user_3", "user_4"]));
        d.hear(&SAID);
        assert_eq!(d.texts(), texts);
        assert_eq!(made(&d), who(["user_3", "user_4"]));
    });
    both(|mut d| {
        // Two parts of one text that waits, placed with one decision.
        d.apply(d.edit("india", "hotel in the go juliet kilo"));
        d.apply(d.split("the", Some(new("Dana"))));
        d.apply(d.split("go", Some(new("Eve"))));
        d.hear(&NOTHING_LIKE_IT);
        assert_eq!(made(&d), []);
        let a = d.apply(d.place("else", "they"));
        assert_placed(&mut d, &a);
        assert_eq!(
            d.texts()[2..5],
            ["Speaker 2: whatever in", "Dana: the", "Eve: go heard"]
        );
        assert_eq!(made(&d), who(["user_3", "user_4"]));
    });
}

#[test]
fn review_says_what_a_decision_closes_with_it() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel in the go juliet kilo"));
        d.apply(d.split("the", None));
        d.hear(&NOTHING_LIKE_IT);
        let items = d.review();
        let kinds: Vec<_> = items
            .iter()
            .map(|i| (i.kind, i.closes.as_slice()))
            .collect();
        assert_eq!(
            kinds,
            [
                (EditKind::Text, &[EditKind::Split][..]),
                (EditKind::Split, &[])
            ]
        );
        let edit = items[0].edit;
        assert_eq!(d.apply(Correction::Discard { edit }).review, 0);
    });
}

/// What Review lists, and what the decision against each closes with it.
fn closes(d: &Desk) -> Vec<(EditKind, Vec<EditKind>)> {
    let items = d.review().into_iter();
    items.map(|i| (i.kind, i.closes)).collect()
}

#[test]
fn review_names_the_moves_a_discard_closes() {
    use EditKind::{Reassign, Split, Text};
    let discard = |d: &mut Desk| {
        let edit = d.review()[0].edit;
        d.apply(Correction::Discard { edit });
        closes(d)
    };
    let to = |d: &Desk, label: &str| MoveTarget::Speaker(d.speaker(label));
    // The split stands behind a word of the model, so it waits by itself.
    both(|mut d| {
        d.apply(d.edit("hotel", "hotel india juliet kilo so there"));
        d.apply(d.split("so", None));
        d.apply(d.give("so", to(&d, "spk_0")));
        d.hear(&NOTHING_LIKE_IT);
        let listed = [(Text, vec![Reassign]), (Split, vec![]), (Reassign, vec![])];
        assert_eq!(closes(&d), listed);
        assert_eq!(discard(&mut d), [(Split, vec![])]);
    });
    both(|mut d| {
        d.apply(d.edit("hotel", "hotel india juliet kilo so there"));
        d.apply(d.split("so", None));
        d.apply(d.give("so", to(&d, "spk_0")));
        d.apply(d.give("so", to(&d, "me")));
        d.hear(&NOTHING_LIKE_IT);
        assert_eq!(closes(&d)[0], (Text, vec![Reassign, Reassign]));
        assert_eq!(discard(&mut d), [(Split, vec![])]);
    });
    both(|mut d| {
        d.apply(d.edit("juliet", "hotel india oh so there"));
        d.apply(d.split("so", None));
        d.apply(d.give("so", to(&d, "spk_0")));
        d.hear(&NOTHING_LIKE_IT);
        assert_eq!(closes(&d)[0], (Text, vec![Split, Reassign]));
        assert_eq!(discard(&mut d), []);
    });
    // One command is one correction.
    both(|mut d| {
        d.apply(d.edit("juliet", "hotel india oh so there"));
        d.apply(d.split("so", Some(to(&d, "spk_0"))));
        d.hear(&NOTHING_LIKE_IT);
        assert_eq!(closes(&d), [(Text, vec![Split]), (Split, vec![])]);
        assert_eq!(discard(&mut d), []);
    });
}

/// The move is on screen and not in Review, and nothing waits: only this says
/// that it goes.
#[test]
fn review_names_the_move_that_goes_with_the_words_of_the_model() {
    both(|mut d| {
        let to = MoveTarget::Speaker(d.speaker("spk_0"));
        d.apply(d.edit("juliet", "hotel india oh so there"));
        d.apply(d.split("so", None));
        d.apply(d.give("so", to));
        let mut said = SAID;
        said[2].3 = "hotel india julia kilo";
        d.hear(&said);
        let item = &d.review()[0];
        assert_eq!(item.state, EditState::Check);
        assert_eq!(closes(&d), [(EditKind::Text, vec![EditKind::Reassign])]);
        let lines = ["Speaker 2: hotel india oh", "Speaker 1: so there"];
        assert_eq!(d.texts()[2..4], lines);
        let edit = item.edit;
        assert_eq!(d.apply(Correction::UseModel { edit }).review, 0);
        assert_eq!(d.texts()[2], "Speaker 2: hotel india julia kilo");
    });
}

/// Of a move with a word of the model nothing goes, and nothing is said.
#[test]
fn review_names_no_move_that_stays() {
    both(|mut d| {
        let to = MoveTarget::Speaker(d.speaker("spk_0"));
        d.apply(d.edit("juliet", "hotel india so kilo"));
        d.apply(d.split("so", Some(to)));
        let mut said = SAID;
        said[2].3 = "hotel india julia kilo";
        d.hear(&said);
        assert_eq!(closes(&d), [(EditKind::Text, vec![])]);
    });
}

/// Nothing brings its words back, so it would stay in Review for good.
#[test]
fn a_move_of_typed_words_only_goes_with_them() {
    both(|mut d| {
        let before = d.screen.plain();
        for in_one in [true, false] {
            let to = MoveTarget::Speaker(d.speaker("spk_0"));
            d.apply(d.edit("juliet", "hotel india oh so there"));
            if in_one {
                d.apply(d.split("so", Some(to)));
            } else {
                d.apply(d.split("so", None));
                d.apply(d.give("so", to));
            }
            assert_eq!(d.texts()[3], "Speaker 1: so there");
            assert_eq!(d.apply(d.restore("so")).review, 0);
            assert_eq!(d.review(), []);
            assert_eq!(d.screen.plain(), before);
        }
    });
}

/// It holds a word of the model as well.
#[test]
fn a_move_that_has_a_word_left_stays() {
    both(|mut d| {
        let to = MoveTarget::Speaker(d.speaker("spk_0"));
        d.apply(d.edit("juliet", "hotel india so kilo"));
        d.apply(d.split("so", Some(to)));
        assert_eq!(d.texts()[3], "Speaker 1: so kilo");
        assert_eq!(d.apply(d.restore("so")).review, 0);
        let lines = ["Speaker 2: hotel india", "Speaker 1: juliet kilo"];
        assert_eq!(d.texts()[2..4], lines);
    });
}

#[test]
fn a_discarded_text_takes_the_move_of_its_words_along() {
    both(|mut d| {
        let to = MoveTarget::Speaker(d.speaker("spk_0"));
        d.apply(d.edit("juliet", "hotel india oh so there"));
        d.apply(d.split("so", None));
        d.apply(d.give("so", to));
        d.hear(&NOTHING_LIKE_IT);
        let edit = d.review()[0].edit;
        assert_eq!(d.apply(Correction::Discard { edit }).review, 0);
        assert_eq!(d.review(), []);
    });
}

// ---- the lines in the stores -----------------------------------------------------

/// The ranges are those before the call: no line is moved twice, whichever is
/// written first.
#[test]
fn several_ranges_of_lines_get_other_numbers_at_once() {
    let shift = |from, to, by| SeqShift { from, to, by };
    let mut shifts = [shift(1, 3, 2), shift(3, 6, 3)];
    for _ in 0..2 {
        both(|d| {
            let ids = |b: &mut dyn CorrectionBackend| -> StoreResult<Vec<(i64, SegmentId)>> {
                let lines = b.lines(d.run)?.into_iter();
                Ok(lines.map(|l| (l.seq, l.id)).collect())
            };
            let before = d.db.transact(d.m, ids).unwrap();
            let write = |b: &mut dyn CorrectionBackend| b.shift_lines(d.run, &shifts);
            d.db.transact(d.m, write).unwrap();
            let after = d.db.transact(d.m, ids).unwrap();
            let ids = before.into_iter().map(|(_, id)| id);
            let numbers = [0, 3, 4, 6, 7, 8].into_iter();
            assert_eq!(after, numbers.zip(ids).collect::<Vec<_>>());
        });
        shifts.reverse();
    }
}

/// What stands before a word is part of what the model wrote, so the base has
/// it.
#[test]
fn a_base_keeps_what_stands_between_the_words() {
    both(|mut d| {
        let line = |b: &mut dyn CorrectionBackend| {
            let mut line = as_stored(b, d.m, d.run, 2)?;
            line.words[2].0.sep = Some("-".into());
            line.text = "hotel india-juliet kilo".into();
            b.write_line(&line)
        };
        d.db.transact(d.m, line).unwrap();
        d.reopen();
        let before = d.screen.plain();
        d.apply(d.edit("hotel", "motel india-juliet kilo"));
        assert_eq!(d.texts()[2], "Speaker 2: motel india-juliet kilo");
        d.apply(d.restore("motel"));
        assert_eq!(d.screen.plain(), before);
    });
}

/// A line to be written as it is.
pub(super) fn as_stored(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
    seq: usize,
) -> StoreResult<NewLine> {
    let l = b.lines(run)?.swap_remove(seq);
    let words = b.line_words(run, l.seq, l.seq + 1)?;
    Ok(NewLine {
        meeting,
        run,
        id: Some(l.id),
        speaker: l.speaker,
        channel: l.channel,
        start_ms: l.start_ms,
        end_ms: l.end_ms,
        seq: l.seq,
        text: l.text,
        corrected: false,
        words: words.into_iter().map(stored).collect(),
    })
}

// ---- failures --------------------------------------------------------------------

/// Fails the write after `left` others, and all after it unless `once`.
pub(super) struct FailAfter<'a> {
    pub b: &'a mut dyn CorrectionBackend,
    pub left: usize,
    pub once: bool,
}

macro_rules! backend {
    (reads { $(fn $read:ident($($a:ident: $at:ty),*) -> $r:ty;)* }
     writes { $(fn $write:ident($($b:ident: $bt:ty),*) -> $w:ty;)* }) => {
        impl CorrectionBackend for FailAfter<'_> {
            $(fn $read(&mut self, $($a: $at),*) -> StoreResult<$r> {
                self.b.$read($($a),*)
            })*
            $(fn $write(&mut self, $($b: $bt),*) -> StoreResult<$w> {
                match self.left.checked_sub(1) {
                    Some(left) => self.left = left,
                    None => {
                        self.left = if self.once { usize::MAX } else { 0 };
                        return Err(StoreError::Backend("no space left".into()));
                    }
                }
                self.b.$write($($b),*)
            })*
        }
    };
}

backend! {
    reads {
        fn head(m: MeetingId) -> Head;
        fn run(id: RunId) -> RunRow;
        fn runs(m: MeetingId) -> Vec<RunRow>;
        fn speaker(id: SpeakerId) -> SpeakerRow;
        fn speakers(run: RunId) -> Vec<SpeakerRow>;
        fn speaker_views(run: RunId) -> Vec<SpeakerView>;
        fn identities(m: MeetingId) -> Vec<Identity>;
        fn base(run: RunId) -> Option<String>;
        fn edits(m: MeetingId) -> Vec<EditRow>;
        fn edit_runs(run: RunId) -> Vec<EditRun>;
        fn line(id: SegmentId) -> (MeetingId, LineRow);
        fn lines(run: RunId) -> Vec<LineRow>;
        fn line_count(run: RunId) -> u32;
        fn line_views(run: RunId, from: i64, to: i64) -> Vec<SegmentView>;
        fn line_words(run: RunId, from: i64, to: i64) -> Vec<Word>;
        fn next_id() -> i64;
    }
    writes {
        fn set_rev(m: MeetingId, rev: i64) -> ();
        fn put_base(run: RunId, data: &str) -> ();
        fn put_identity(person: &Identity) -> ();
        fn put_edit(edit: &EditRow) -> ();
        fn put_edit_run(m: MeetingId, row: &EditRun) -> ();
        fn insert_speaker(row: &SpeakerRow) -> SpeakerId;
        fn write_speaker(row: &SpeakerRow) -> ();
        fn remove_line(id: SegmentId) -> ();
        fn shift_lines(run: RunId, shifts: &[SeqShift]) -> ();
        fn write_line(line: &NewLine) -> SegmentId;
        fn show_run(m: MeetingId, run: RunId) -> ();
        fn finish_run(run: RunId) -> ();
        fn set_pending(run: RunId, pending: bool) -> ();
        fn delete_run(run: RunId) -> ();
        fn savepoint(m: MeetingId) -> ();
        fn keep() -> ();
        fn take_back() -> ();
    }
}

impl Desk {
    /// `f` with every one of its writes failing once: nothing is left of it.
    /// Then without a failure. Gives the number of writes.
    pub fn fail_each_write(
        &mut self,
        f: impl Fn(&mut dyn CorrectionBackend) -> StoreResult<()>,
    ) -> usize {
        let before = self.db.whole(self.m);
        for n in 0.. {
            let done = self.db.transact(self.m, |b| {
                let (left, once) = (n, false);
                f(&mut FailAfter { b, left, once })
            });
            if done.is_ok() {
                self.reload();
                return n;
            }
            assert_eq!(self.db.whole(self.m), before, "write {n}");
            self.check();
        }
        unreachable!()
    }

    pub fn fail_each_write_of(&mut self, change: Correction) {
        let at = self.at();
        let writes = self.fail_each_write(|b| match commands::correct(b, &at, &change)? {
            Corrected::Applied(_) => Ok(()),
            other => panic!("{change:?}: {other:?}"),
        });
        assert!(writes >= 2, "{change:?}: {writes}");
    }
}

#[test]
fn a_command_that_fails_half_way_changes_nothing() {
    both(|mut d| {
        let somebody = |name: &str| MoveTarget::New {
            name: Some(name.into()),
        };
        // The first one writes the base, too.
        d.fail_each_write_of(d.edit("india", "hotel in digo juliet kilo"));
        d.fail_each_write_of(d.split("digo", Some(somebody("Dana"))));
        d.fail_each_write_of(d.join("alpha"));
        d.fail_each_write_of(d.give("lima", somebody("Eve")));
        d.fail_each_write_of(Correction::Undo);
        d.fail_each_write_of(d.edit("papa", "pepper quebec romeo"));
        d.fail_each_write_of(d.restore("pepper"));

        let (a, b) = (d.speaker("spk_0"), d.speaker("spk_1"));
        use commands::Anchor;
        d.fail_each_write(|x| commands::rename(x, a, "Anna", Anchor::Time(1, 2)));
        d.fail_each_write(|x| commands::recolour(x, a, "#123456"));
        d.fail_each_write(|x| commands::merge(x, a, b));
        d.fail_each_write(|x| commands::unmerge(x, a));
        d.fail_each_write(|x| commands::reviewed(x, a));
    });
}

#[test]
fn a_decision_that_fails_half_way_changes_nothing() {
    both(|mut d| {
        d.apply(d.edit("india", "hotel indigo juliet kilo"));
        d.apply(d.edit("tango", "sierra tangle uniform victor"));
        d.hear(&INDIUM);
        d.fail_each_write_of(Correction::KeepMine {
            edit: d.review()[0].edit,
        });
        d.hear(&NOTHING_LIKE_IT);
        d.fail_each_write_of(d.place("else", "they"));
        d.hear(&INDIUM);
        d.fail_each_write_of(Correction::Discard {
            edit: d.review()[0].edit,
        });
        d.apply(d.edit("mike", "lima mice november oscar"));
        let mut said = SAID;
        said[3].3 = "lima mines november oscar";
        d.hear(&said);
        d.fail_each_write_of(Correction::UseModel {
            edit: d.review()[0].edit,
        });
    });
    // Two corrections in one decision, and a line for somebody who has no row
    // on this run.
    both(|mut d| {
        let eve = MoveTarget::New { name: None };
        d.apply(d.edit("india", "hotel in the go juliet kilo"));
        d.apply(d.split("the", Some(eve)));
        d.hear(&NOTHING_LIKE_IT);
        d.fail_each_write_of(d.place("else", "they"));
    });
}

// ---- two connections ---------------------------------------------------------------

/// The app and a second window or the command line on one database file.
fn two_stores() -> (tempfile::TempDir, [SqliteStore; 2], MeetingId) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.db");
    let first = SqliteStore::open(&path).unwrap();
    let (m, _) = add_meeting(&first, &transcript(&SAID));
    let second = SqliteStore::open(&path).unwrap();
    (dir, [first, second], m)
}

#[test]
fn the_second_of_two_edits_on_one_revision_is_stale() {
    let (_dir, [first, second], m) = two_stores();
    let screens = [&first, &second].map(|s| Screen::open(s, m));
    let at = |s: &Screen| ShownAt {
        meeting_id: m,
        run_id: s.run,
        rev: s.rev,
        undo_since: s.rev,
    };
    let edit = |s: &Screen, line: usize, text: &str| Correction::EditText {
        line: s.lines[line].0.id,
        text: text.into(),
    };
    let done = first
        .correct(&at(&screens[0]), &edit(&screens[0], 0, "able"))
        .unwrap();
    assert!(matches!(done, Corrected::Applied(_)));
    let late = second
        .correct(&at(&screens[1]), &edit(&screens[1], 1, "easy"))
        .unwrap();
    assert!(matches!(late, Corrected::Stale { rev: 1, .. }), "{late:?}");
    let now = Screen::open(&second, m);
    assert_eq!((now.lines[0].0.text.as_str(), now.rev), ("able", 1));
    let done = second.correct(&at(&now), &edit(&now, 1, "easy")).unwrap();
    assert!(matches!(done, Corrected::Applied(_)));
}

#[test]
fn two_connections_at_the_same_time_lose_no_edit() {
    const EACH: usize = 25;
    let (_dir, stores, m) = two_stores();
    std::thread::scope(|scope| {
        for (who, store) in stores.iter().enumerate() {
            scope.spawn(move || {
                for n in 0..EACH {
                    // Adds a word to a line, again and again until it is in.
                    loop {
                        let s = Screen::open(store, m);
                        let line = &s.lines[(n + who) % s.lines.len()].0;
                        let at = ShownAt {
                            meeting_id: m,
                            run_id: s.run,
                            rev: s.rev,
                            undo_since: s.rev,
                        };
                        let change = Correction::EditText {
                            line: line.id,
                            text: format!("{} from{who}no{n}", line.text),
                        };
                        match store.correct(&at, &change).unwrap() {
                            Corrected::Applied(_) => break,
                            Corrected::Stale { .. } => {}
                            other => panic!("{other:?}"),
                        }
                    }
                }
            });
        }
    });
    let s = Screen::open(&stores[0], m);
    assert_eq!(s.rev, 2 * EACH as i64);
    let mut typed: Vec<String> = s.lines.iter().flat_map(|(l, _)| spoken(&l.text)).collect();
    typed.retain(|w| w.starts_with("from"));
    assert_eq!(typed.len(), 2 * EACH);
}

// ---- random commands -----------------------------------------------------------------

/// Numbers that look random and are the same every time.
pub(super) struct Dice(pub u64);

impl Dice {
    pub fn roll(&mut self, sides: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % sides
    }
}

/// New speech in the middle of three lines.
const MORE_SAID: [Said; 6] = {
    let mut said = SAID;
    said[2] = (
        Loopback,
        "spk_1",
        1_500,
        "hotel india so then we juliet kilo",
    );
    said[3] = (
        Loopback,
        "spk_0",
        3_500,
        "lima mike so then we november oscar",
    );
    said[5] = (
        Loopback,
        "spk_1",
        6_500,
        "sierra tango so then we uniform victor",
    );
    said
};
const HEARD: [&[Said]; 5] = [&SAID, &INDIUM, &NOTHING_LIKE_IT, &OTHER_ENDS, &MORE_SAID];

/// A command without ids, for both stores.
#[derive(Debug, Clone)]
enum Order {
    Edit(usize, String),
    Move(usize, Target),
    Split(usize, usize, Option<Target>),
    Join(usize),
    Undo,
    Restore(usize),
    KeepMine(usize),
    UseModel(usize),
    Discard(usize),
    /// Over these words of the line; if the first number is the higher one,
    /// into the gap before the second word.
    PlaceHere(usize, usize, usize, usize),
    /// Another transcription is shown.
    Hear(usize),
    Rename(usize, &'static str),
    Colour(usize),
    Merge(usize, usize),
    Unmerge(usize),
    Reviewed(usize),
    Reopen,
}

#[derive(Debug, Clone)]
enum Target {
    Row(usize),
    New(&'static str),
}

impl Order {
    fn random(dice: &mut Dice, d: &Desk, typed: &mut usize) -> Order {
        let lines = &d.screen.lines;
        let line = dice.roll(lines.len());
        let speakers = d.rows().len();
        let names = ["", "Anna", "Bob"];
        let target = |dice: &mut Dice| match dice.roll(5) {
            0 => Target::New(names[dice.roll(3)]),
            _ => Target::Row(dice.roll(speakers)),
        };
        let words = lines[line].1.len();
        // What waits for a decision is rare: it is decided on more often.
        let review = d.review();
        match dice.roll(if review.is_empty() { 22 } else { 44 }) {
            0..=5 => Order::Edit(line, retyped(dice, &lines[line].1, typed)),
            7 | 8 => Order::Move(line, target(dice)),
            9 | 10 => {
                let to = (dice.roll(2) == 0).then(|| target(dice));
                Order::Split(line, dice.roll(words), to)
            }
            11 | 12 => Order::Join(line),
            13 | 14 => Order::Undo,
            15 => Order::Restore(line),
            6 | 16 | 17 => Order::Hear(dice.roll(HEARD.len())),
            18 | 22..=43 => {
                let item = dice.roll(review.len().max(1));
                let waits = review
                    .get(item)
                    .is_some_and(|i| i.state == EditState::Unplaced);
                // Mostly one of the two that the screen offers for it.
                match (dice.roll(8), waits) {
                    (0, _) | (1..=3, false) => Order::KeepMine(item),
                    (1, true) => Order::Discard(item),
                    (7, true) | (4..=7, false) => Order::UseModel(item),
                    _ => Order::PlaceHere(item, line, dice.roll(words), dice.roll(words)),
                }
            }
            19 | 20 => match dice.roll(5) {
                0 => Order::Rename(dice.roll(speakers), names[dice.roll(3)]),
                1 => Order::Colour(dice.roll(speakers)),
                2 => Order::Merge(dice.roll(speakers), dice.roll(speakers)),
                3 => Order::Unmerge(dice.roll(speakers)),
                _ => Order::Reviewed(dice.roll(speakers)),
            },
            _ => Order::Reopen,
        }
    }

    fn is_command(&self) -> bool {
        use Order::{Edit, Join, Move, Split};
        matches!(self, Edit(..) | Move(..) | Split(..) | Join(_))
    }

    /// The command for the ids of `d`; `None`: nothing in Review, or none.
    fn on(&self, d: &Desk) -> Option<Correction> {
        let line = |n: usize| d.screen.lines[n].0.id;
        let word = |n: usize, k: usize| d.screen.lines[n].1[k].id;
        let rows = d.rows();
        let target = |t: &Target| match t {
            Target::Row(n) => MoveTarget::Speaker(rows[*n].id),
            Target::New(name) => MoveTarget::New {
                name: Some((*name).to_owned()),
            },
        };
        let edit = |n: usize| d.review().get(n).map(|i| i.edit);
        Some(match self {
            Order::Edit(n, text) => Correction::EditText {
                line: line(*n),
                text: text.clone(),
            },
            Order::Move(n, to) => Correction::Move {
                line: line(*n),
                to: target(to),
            },
            Order::Split(n, k, to) => Correction::Split {
                line: line(*n),
                before: word(*n, *k),
                to: to.as_ref().map(target),
            },
            Order::Join(n) => Correction::Join { line: line(*n) },
            Order::Undo => Correction::Undo,
            Order::Restore(n) => Correction::Restore {
                line: line(*n),
                also: Vec::new(),
            },
            Order::KeepMine(i) => Correction::KeepMine { edit: edit(*i)? },
            Order::UseModel(i) => Correction::UseModel { edit: edit(*i)? },
            Order::Discard(i) => Correction::Discard { edit: edit(*i)? },
            Order::PlaceHere(i, n, from, to) => Correction::PlaceHere {
                edit: edit(*i)?,
                line: line(*n),
                spot: if from <= to {
                    Spot::Words {
                        from: word(*n, *from),
                        to: word(*n, *to),
                    }
                } else {
                    Spot::After(to.checked_sub(1).map(|k| word(*n, k)))
                },
            },
            _ => return None,
        })
    }

    /// A name, colour or merge; gives whether it was accepted.
    fn on_speakers(&self, d: &Desk) -> bool {
        let (store, rows) = (d.db.store(), d.rows());
        match *self {
            Order::Rename(n, name) => store.rename_speaker(rows[n].id, name, None),
            Order::Colour(n) => store.set_speaker_color(rows[n].id, "#0a0b0c"),
            Order::Merge(a, b) => store.merge_speakers(rows[a].id, rows[b].id),
            Order::Unmerge(n) => store.unmerge_speaker(rows[n].id),
            Order::Reviewed(n) => store.mark_reviewed(rows[n].id),
            _ => Ok(()),
        }
        .is_ok()
    }
}

/// The line with something changed: words replaced, taken out or put in, some
/// of them those the model heard.
pub(super) fn retyped(dice: &mut Dice, words: &[Word], typed: &mut usize) -> String {
    let mut words: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
    for _ in 0..=dice.roll(2) {
        *typed += 1;
        let new = match dice.roll(5) {
            0 => ["india", "alpha", "echo", "lima"][dice.roll(4)].to_owned(),
            _ => format!("typed{typed}"),
        };
        let at = dice.roll(words.len() + 1);
        match dice.roll(5) {
            0 | 1 if at < words.len() => words[at] = new,
            2 if at < words.len() => {
                words.remove(at);
            }
            3 if at + 1 < words.len() => {
                words.splice(at..at + 2, [new]);
            }
            _ => words.insert(at, new),
        }
    }
    words.join(if dice.roll(6) == 0 { "  " } else { " " })
}

/// What an answer says, without ids.
fn plain_answer(d: &Desk, answer: &Corrected) -> String {
    let Corrected::Applied(a) = answer else {
        return format!("{answer:?}").replace(&format!("{:?}", d.run), "run");
    };
    let focus = d
        .screen
        .lines
        .iter()
        .position(|(l, _)| Some(l.id) == a.focus);
    assert_eq!(focus.is_some(), a.focus.is_some());
    let lines: Vec<_> = a.lines.iter().map(|l| (l.seq, &l.text)).collect();
    let since = (a.rev, a.undo_since, &a.undo, a.review);
    format!(
        "{} {:?} {lines:?} {focus:?} {since:?}",
        a.removed.len(),
        a.shifted
    )
}

/// The same commands on both stores. Gives the kinds of those applied.
fn random_commands(seed: u64) -> Vec<String> {
    const COMMANDS: usize = 12;
    let mut desks = Db::each().map(Desk::new);
    for d in &mut desks {
        d.sample = 16;
    }
    let (mut dice, mut typed) = (Dice(seed), 0);
    // The screen before the last command, as long as an undo leads there.
    let mut before: Option<String> = None;
    let mut orders = Vec::new();
    let mut done = Vec::new();
    for _ in 0..COMMANDS {
        let order = Order::random(&mut dice, &desks[0], &mut typed);
        orders.push(order.clone());
        let was = desks[0].screen.plain();
        // Whether it was applied; `None`: not a correction.
        let mut applied = None;
        let answers = desks.each_mut().map(|d| match order.on(d) {
            Some(change) => {
                let answer = d.command(&change);
                applied = Some(matches!(answer, Corrected::Applied(_)));
                plain_answer(d, &answer)
            }
            None => {
                let done = order.on_speakers(d);
                match order {
                    Order::Reopen => d.reopen(),
                    Order::Hear(n) => d.hear(HEARD[n]),
                    _ => d.reload(),
                }
                done.to_string()
            }
        });
        assert_eq!(answers[0], answers[1], "seed {seed}: {orders:?}");
        let plain = desks.each_ref().map(Desk::plain);
        assert_eq!(plain[0], plain[1], "seed {seed}: {orders:?}");
        if applied == Some(true) {
            let kind = format!("{order:?}");
            done.push(kind.split('(').next().unwrap_or_default().to_owned());
        }
        let is_undo = matches!(order, Order::Undo);
        before = match applied {
            // Nothing happened.
            Some(false) => {
                assert!(!is_undo || before.is_none(), "seed {seed}: {orders:?}");
                before
            }
            Some(true) if is_undo => {
                if let Some(before) = before {
                    assert_eq!(desks[0].screen.plain(), before, "seed {seed}: {orders:?}");
                }
                None
            }
            Some(true) if order.is_command() => Some(was),
            _ => None,
        };
    }
    done
}

#[test]
fn random_commands_keep_both_stores_in_step() {
    const SEQUENCES: u64 = 2_400;
    const THREADS: u64 = 4;
    let mut done: BTreeMap<String, usize> = BTreeMap::new();
    std::thread::scope(|scope| {
        let part = |t: u64| {
            let seeds = (t..SEQUENCES).step_by(THREADS as usize);
            move || seeds.flat_map(random_commands).collect::<Vec<_>>()
        };
        let threads: Vec<_> = (0..THREADS).map(|t| scope.spawn(part(t))).collect();
        for kind in threads.into_iter().flat_map(|t| t.join().unwrap()) {
            *done.entry(kind).or_default() += 1;
        }
    });
    // Commands that are all refused would agree as well.
    println!("applied: {done:?}");
    let kinds = "Edit Move Split Join Undo Restore KeepMine UseModel Discard PlaceHere";
    for kind in kinds.split(' ') {
        let n = done.get(kind).copied().unwrap_or(0);
        assert!(n >= 50, "{kind} was applied {n} times");
    }
}

// ---- random transcripts ----------------------------------------------------------------

/// Words at the same time, over each other and with pauses, of up to three
/// speakers on one or two channels.
fn random_transcript(dice: &mut Dice) -> NewTranscript {
    use crate::transcript::{build_transcript_channels, SegmentOptions, TranscriptWord};
    let vocabulary = [
        "yes", "yes", "no", "okay.", "we", "go", "there", "now", "Then", "India,", "alpha",
        "beta?", "it's", "10", "so", "um", "right.", "they", "thank", "you", "thank", "you",
    ];
    let channels: &[Channel] = match dice.roll(4) {
        0 => &[Channel::Source],
        1 => &[Loopback],
        _ => &[Mic, Loopback],
    };
    let mut out = Vec::new();
    for &channel in channels {
        let (mut at, mut speaker) = (dice.roll(3_000) as i64, 0);
        let mut words = Vec::new();
        for _ in 0..=dice.roll(40) {
            if dice.roll(6) == 0 {
                speaker = dice.roll(3);
            }
            let long = [0, 50, 250, 900][dice.roll(4)];
            let text = vocabulary[dice.roll(vocabulary.len())];
            let speaker = format!("spk_{speaker}");
            words.push(TranscriptWord {
                channel,
                start_ms: at,
                end_ms: at + long,
                text: text.to_owned(),
                confidence: (dice.roll(3) > 0).then_some(0.5),
                raw_label: (channel != Mic).then(|| speaker.clone()),
                speaker,
                raw_text: (dice.roll(4) == 0).then(|| text.to_lowercase()),
                margin: None,
                overlap: dice.roll(5) == 0,
            });
            at += [0, long / 2, long, long + 100, long + 2_500][dice.roll(5)];
        }
        out.push((channel, words));
    }
    let max_words = 1 + dice.roll(9);
    let options = SegmentOptions {
        max_words,
        ..SegmentOptions::default()
    };
    build_transcript_channels(out, &options)
}

/// A line as the user knows it: id, speaker, channel, times and words.
type Known = (SegmentId, String, Channel, (i64, i64), Vec<String>);

fn known_lines(d: &Desk) -> Vec<Known> {
    let line = |(l, words): &(SegmentView, Vec<Word>)| {
        let words: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
        // More than one space between two words is kept.
        let text: Vec<&str> = l.text.split_whitespace().collect();
        assert_eq!(text, words);
        let times = (l.start_ms, l.end_ms);
        (l.id, l.speaker_name.clone(), l.channel, times, words)
    };
    d.screen.lines.iter().map(line).collect()
}

/// What a command may change on screen, said without the rules: its own line,
/// and no other.
fn assert_only(order: &Order, was: &[Known], now: &[Known], log: &str) {
    let old = |l: &Known| was.iter().any(|w| w.0 == l.0);
    let next = |n: usize| was.iter().skip(n + 1).find(|l| l.2 == was[n].2).expect(log);
    let (n, more) = match order {
        Order::Edit(n, _) | Order::Move(n, _) => (*n, 0),
        Order::Split(n, ..) => (*n, 1),
        Order::Join(n) => (*n, -1),
        _ => return,
    };
    let line = &was[n];
    let gone = match order {
        Order::Join(_) => Some(next(n).0),
        _ => None,
    };
    let others = |lines: &[Known]| -> Vec<Known> {
        let others = lines.iter().filter(|l| l.0 != line.0 && Some(l.0) != gone);
        others.filter(|l| old(l)).cloned().collect()
    };
    assert_eq!(others(was), others(now), "{log}");
    assert_eq!(was.len() as i64 + more, now.len() as i64, "{log}");
    // Its id goes with its first word, which can be typed over.
    let is = now.iter().find(|l| l.0 == line.0);
    let is = is.or_else(|| now.get(n).filter(|_| matches!(order, Order::Edit(..))));
    let is = is.expect(log);
    assert_eq!(is.2, line.2, "{log}");
    match order {
        Order::Edit(_, text) => {
            let words: Vec<&str> = text.split_whitespace().collect();
            assert_eq!(
                (&is.1, is.3, is.4.join(" ")),
                (&line.1, line.3, words.join(" ")),
                "{log}"
            );
        }
        Order::Move(..) => assert_eq!((is.3, &is.4), (line.3, &line.4), "{log}"),
        Order::Split(_, word, _) => {
            let half = now.iter().find(|l| !old(l)).expect(log);
            let halves = (&is.4[..], &half.4[..]);
            assert_eq!(halves, line.4.split_at(*word), "{log}");
            assert_eq!(
                (&is.1, half.2, is.3 .0),
                (&line.1, line.2, line.3 .0),
                "{log}"
            );
        }
        Order::Join(_) => {
            let both = [&line.4[..], &next(n).4].concat();
            assert_eq!((&is.1, &is.4), (&line.1, &both), "{log}");
        }
        _ => {}
    }
}

/// Commands on a random transcript. Gives how many were applied.
fn random_talk(seed: u64) -> usize {
    const COMMANDS: usize = 20;
    let mut dice = Dice(seed ^ 0x5EED);
    let heard = random_transcript(&mut dice);
    let mut desks = Db::each().map(|db| {
        let (m, run) = add_meeting(db.store(), &heard);
        Desk::open(db, m, run)
    });
    for d in &mut desks {
        d.sample = 16;
    }
    let model = known_lines(&desks[0]);
    let (mut typed, mut applied) = (0, 0);
    let mut log = format!("seed {seed}");
    for _ in 0..COMMANDS {
        let order = Order::random(&mut dice, &desks[0], &mut typed);
        if matches!(order, Order::Hear(_)) {
            continue;
        }
        log += &format!("\n{order:?}");
        for d in &mut desks {
            let was = known_lines(d);
            let Some(change) = order.on(d) else {
                order.on_speakers(d);
                d.reload();
                continue;
            };
            if matches!(d.command(&change), Corrected::Applied(_)) {
                assert_only(&order, &was, &known_lines(d), &log);
                applied += 1;
            }
        }
        assert_eq!(desks[0].plain(), desks[1].plain(), "{log}");
    }
    // Every word of the model comes back.
    let d = &mut desks[0];
    let mut n = 0;
    while n < d.screen.lines.len() {
        let line = d.screen.lines[n].0.id;
        let also = Vec::new();
        n = match d.command(&Correction::Restore { line, also }) {
            Corrected::Applied(_) => 0,
            _ => n + 1,
        };
    }
    for item in d.review() {
        d.command(&Correction::Discard { edit: item.edit });
    }
    let words = |lines: &[Known], channel| -> Vec<String> {
        let lines = lines.iter().filter(|l| l.2 == channel);
        lines.flat_map(|l| l.4.clone()).collect()
    };
    let now = known_lines(d);
    for channel in [Mic, Loopback, Channel::Source] {
        assert_eq!(words(&now, channel), words(&model, channel), "{log}");
    }
    applied
}

#[test]
fn a_command_changes_its_own_line_on_any_transcript() {
    const SEQUENCES: u64 = 240;
    const THREADS: u64 = 4;
    let applied: usize = std::thread::scope(|scope| {
        let part = |t: u64| {
            let seeds = (t..SEQUENCES).step_by(THREADS as usize);
            move || seeds.map(random_talk).sum::<usize>()
        };
        let threads: Vec<_> = (0..THREADS).map(|t| scope.spawn(part(t))).collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    println!("{applied} commands applied");
    assert!(applied > 2_000, "{applied}");
}

// ---- what is not said ----------------------------------------------------------------

#[test]
fn a_command_in_a_log_does_not_say_what_was_typed() {
    let line = SegmentId(3);
    let said = "secret";
    let name = Some(said.to_owned());
    let to = MoveTarget::New { name };
    let commands = [
        Correction::EditText {
            line,
            text: said.into(),
        },
        Correction::Move {
            line,
            to: to.clone(),
        },
        Correction::Split {
            line,
            before: WordId(4),
            to: Some(to),
        },
    ];
    let logged = commands.map(|c| format!("{c:?}"));
    assert!(logged.iter().all(|c| !c.contains(said)), "{logged:?}");
}

// ---- speed ---------------------------------------------------------------------------

const LINES: usize = 3_000;
const CORRECTIONS: usize = 200;

/// 60,000 words.
fn long_transcript() -> NewTranscript {
    let mut dice = Dice(7);
    let mut t = NewTranscript {
        speakers: transcript(&[]).speakers,
        ..NewTranscript::default()
    };
    for segment in 0..LINES {
        let words: Vec<_> = (0..20).map(|_| format!("w{}", dice.roll(3_000))).collect();
        let start = 6_000 * segment as i64;
        t.segments.push(NewSegment {
            speaker: 1 + segment % 2,
            channel: None,
            start_ms: start,
            end_ms: start + 5_950,
            text: words.join(" "),
        });
        t.words.extend((0..).zip(words).map(|(k, text)| NewWord {
            segment,
            start_ms: start + 300 * k,
            end_ms: start + 300 * k + 250,
            raw_text: (k == 19).then(|| text.to_lowercase()),
            text,
            confidence: Some(0.9),
            raw_label: Some("spk_0".into()),
            margin: Some(0.4),
            overlap: false,
        }));
    }
    t
}

/// Makes the `n`th correction of a long meeting, in a line of it. Says how
/// long that took.
fn corrector(
    store: &SqliteStore,
    m: MeetingId,
) -> impl FnMut(usize, usize) -> (Correction, std::time::Duration) + '_ {
    let me = store.get_meeting(m).unwrap().speakers;
    let me = me.iter().find(|s| s.engine_label == "me").unwrap().id;
    let mut screen = Screen::open(store, m);
    move |line, n| {
        let (l, words) = &screen.lines[line];
        let change = match n % 10 {
            7 => Correction::Split {
                line: l.id,
                before: words[8].id,
                to: Some(MoveTarget::Speaker(me)),
            },
            8 => Correction::Join { line: l.id },
            9 => Correction::Move {
                line: l.id,
                to: MoveTarget::New { name: None },
            },
            _ => Correction::EditText {
                line: l.id,
                text: l.text.replacen(&words[9].text, &format!("typed{n}"), 1),
            },
        };
        let at = ShownAt {
            meeting_id: m,
            run_id: screen.run,
            rev: screen.rev,
            undo_since: 0,
        };
        let start = Instant::now();
        let answer = store.correct(&at, &change).unwrap();
        let took = start.elapsed();
        match answer {
            Corrected::Applied(a) => screen.take(&a),
            other => panic!("{change:?}: {other:?}"),
        }
        (change, took)
    }
}

/// `cargo test --release -p diarist-core --lib -- --ignored --nocapture
/// sixty_thousand`
#[test]
#[ignore = "a measurement, for a release build"]
fn sixty_thousand_words_and_two_hundred_corrections() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("long.db")).unwrap();
    let (m, _) = add_meeting(&store, &long_transcript());
    let mut correct = corrector(&store, m);
    println!("the first, with the base: {:?}", correct(0, 0).1);
    for n in 1..CORRECTIONS {
        correct(n * LINES / CORRECTIONS, n);
    }
    let mut slowest = std::time::Duration::ZERO;
    // Near the start, where most lines get another number, and near the end.
    for line in [3, LINES - 40] {
        for n in [7, 8, 9, 10] {
            let (change, took) = correct(line, n);
            println!("one more: {took:?} {change:?}");
            slowest = slowest.max(took);
        }
    }
    assert!(slowest.as_millis() <= 100, "{slowest:?}");
}

/// Review, when a run hears nothing of what a thousand corrections are about.
#[test]
#[ignore = "a measurement, for a release build"]
fn the_review_of_a_thousand_texts_in_sixty_thousand_words() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("long.db")).unwrap();
    let heard = long_transcript();
    let (m, _) = add_meeting(&store, &heard);
    let mut other = heard.clone();
    for w in &mut other.words {
        w.text = format!("x{}", w.text);
    }
    for (n, s) in other.segments.iter_mut().enumerate() {
        let words = other.words[20 * n..20 * n + 20].iter();
        let words: Vec<&str> = words.map(|w| w.text.as_str()).collect();
        s.text = words.join(" ");
    }
    let mut correct = corrector(&store, m);
    for n in 0..1_000 {
        correct(2 * n, 0);
    }
    let mut took = Vec::new();
    for (n, with_a_split) in [(10, false), (20, true)] {
        if with_a_split {
            let first = store.list_runs(m).unwrap()[0].id;
            store.activate(m, first, Expect::Anything).unwrap();
            corrector(&store, m)(1, 7);
        }
        let run = add_run(&store, m, &other);
        let start = Instant::now();
        store.activate(m, run, Expect::Anything).unwrap();
        println!("shown: {:?}", start.elapsed());
        let start = Instant::now();
        let items = store.review(m).unwrap().items;
        took.push(start.elapsed());
        println!("{} items: {:?}", items.len(), took[took.len() - 1]);
        assert!(items.len() >= 1_000);
        // It only counts them.
        println!("one more: {:?}", corrector(&store, m)(LINES - 1, n).1);
    }
    assert!(took[0].as_millis() <= 200, "{took:?}");
    assert!(took[1].as_millis() <= 750, "{took:?}");
}

/// The same meeting, shown as other runs.
#[test]
#[ignore = "a measurement, for a release build"]
fn showing_sixty_thousand_words_with_two_hundred_corrections() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("long.db")).unwrap();
    let t = long_transcript();
    let (m, first) = add_meeting(&store, &t);
    let mut correct = corrector(&store, m);
    for n in 0..CORRECTIONS {
        correct(n * LINES / CORRECTIONS, n);
    }
    drop(correct);
    // The post-pass: other labels, every word a little earlier, some other
    // words, and other lines.
    let mut heard = t.clone();
    let mut dice = Dice(8);
    heard.speakers[1].engine_label = "spk_1".into();
    heard.speakers[2].engine_label = "spk_0".into();
    for w in &mut heard.words {
        w.start_ms = (w.start_ms - 160 + 40 * dice.roll(3) as i64).max(0);
        w.end_ms = w.start_ms + 250;
        if dice.roll(20) == 0 {
            w.text = format!("x{}", dice.roll(3_000));
        }
    }
    for (n, s) in heard.segments.iter_mut().enumerate() {
        let words = heard.words[20 * n..20 * n + 20].iter();
        let words: Vec<&str> = words.map(|w| w.text.as_str()).collect();
        s.text = words.join(" ");
        s.start_ms = heard.words[20 * n].start_ms;
        s.end_ms = heard.words[20 * n + 19].end_ms;
    }
    let post_pass = add_run(&store, m, &heard);
    let rebuilt = add_run(&store, m, &heard);
    store
        .set_run_origin(rebuilt, Operation::Punctuate, Some(post_pass))
        .unwrap();
    let mut slowest = std::time::Duration::ZERO;
    let mut review = std::time::Duration::ZERO;
    for (what, run) in [
        ("another transcription", post_pass),
        ("a rebuild of it", rebuilt),
        ("the first run again", first),
        ("the rebuild again", rebuilt),
    ] {
        let start = Instant::now();
        let done = store.activate(m, run, Expect::Anything).unwrap();
        let took = start.elapsed();
        let Activation::Shown(r) = done else {
            panic!("not shown");
        };
        let (applied, check, waiting) = (r.applied, r.check, r.waiting);
        println!("{what}: {took:?} ({applied} applied, {check} to check, {waiting} waiting)");
        slowest = slowest.max(took);
        let start = Instant::now();
        let items = store.review(m).unwrap().items.len();
        let took = start.elapsed();
        println!("  Review, {items} items: {took:?}");
        review = review.max(took);
    }

    // Two speakers merged on every run, heard as one, and looked for after that.
    let rows = store.run_speakers(rebuilt).unwrap();
    let row = |label: &str| rows.iter().find(|s| s.engine_label == label).unwrap().id;
    let mut merge = std::time::Duration::ZERO;
    for command in [
        &|| store.merge_speakers(row("spk_1"), row("spk_0")),
        &|| store.unmerge_speaker(row("spk_1")),
        &|| store.merge_speakers(row("spk_1"), row("spk_0")),
    ] as [&dyn Fn() -> StoreResult<()>; 3]
    {
        let start = Instant::now();
        command().unwrap();
        println!("a merge or an unmerge: {:?}", start.elapsed());
        merge = merge.max(start.elapsed());
    }
    store.rename_speaker(row("spk_0"), "Anna", None).unwrap();
    let mut as_one = heard.clone();
    let of = |label: &str| heard.speakers.iter().position(|s| s.engine_label == label);
    let (one, other) = (of("spk_0").unwrap(), of("spk_1").unwrap());
    for s in as_one.segments.iter_mut().filter(|s| s.speaker == other) {
        s.speaker = one;
    }
    for (what, heard) in [
        ("heard as one", &as_one),
        ("still", &as_one),
        ("as two", &heard),
    ] {
        let run = add_run(&store, m, heard);
        let start = Instant::now();
        store.activate(m, run, Expect::Anything).unwrap();
        println!("merged, {what}: {:?}", start.elapsed());
        slowest = slowest.max(start.elapsed());
    }
    let marked = store.run_speakers(store.list_runs(m).unwrap().last().unwrap().id);
    assert!(
        marked.unwrap().iter().any(|s| s.needs_review),
        "it was looked for"
    );
    assert!(slowest.as_millis() <= 750, "{slowest:?}");
    assert!(review.as_millis() <= 100, "{review:?}");
    assert!(merge.as_millis() <= 100, "{merge:?}");
}
