//! What both stores share for corrections by hand (docs/plans/22): the plain
//! reads and writes the commands are written over ([`CorrectionBackend`]; the
//! commands are in `store::commands`), and which run accounts for which
//! correction (`edit_runs`).
//!
//! A run may become the one shown only when it has a fitting row for every
//! edit of its meeting (docs/plans/22, section 5). In SQLite the trigger
//! `meetings_current_run` asks the same, as a last line of defence.

use std::collections::HashMap;

use super::sqlite::now_ms;
use super::{Operation, StoreError, StoreResult};
use crate::corrections::{BaseWord, ClosedBy};
use crate::types::{
    Channel, EditKind, EditRun, EditState, MeetingId, MeetingStatus, RunId, SegmentId, Speaker,
    SpeakerId, Word,
};
use crate::views::{SegmentView, SeqShift, SpeakerView};

// ---- the rows ----------------------------------------------------------------

/// What a meeting shows, and whether it may be corrected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Head {
    pub status: MeetingStatus,
    pub run: Option<RunId>,
    /// `meetings.correction_rev`.
    pub rev: i64,
}

/// A row of `transcript_runs`, as a switch looks at it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RunRow {
    pub id: RunId,
    pub meeting: MeetingId,
    pub engine_info: serde_json::Value,
    pub operation: Option<Operation>,
    pub parent: Option<RunId>,
    /// Of kind `live`, or a copy of one.
    pub is_live: bool,
    /// Finished, and waits to be the run shown.
    pub pending: bool,
}

/// A row of `speakers`, with its person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SpeakerRow {
    pub speaker: Speaker,
    /// `speakers.identity_id`; `None`: nothing needed it yet.
    pub person: Option<i64>,
}

/// A row of `speaker_identities`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    pub id: i64,
    pub meeting: MeetingId,
    /// Made by the user, not heard by a model (`origin`).
    pub by_user: bool,
    pub name: GivenName,
    pub color: Option<String>,
    /// Who this is by now.
    pub same_as: Option<i64>,
    /// `same_as` is what a switch made of it, and the user has not looked yet
    /// (`same_as_guess`).
    pub is_guess: bool,
    pub dismissed_at: Option<i64>,
    pub created_at: i64,
}

impl Identity {
    /// Somebody new, to whom nothing was done yet. The store gives the id.
    pub fn new(meeting: MeetingId, by_user: bool) -> Self {
        Self {
            id: 0,
            meeting,
            by_user,
            name: GivenName::None,
            color: None,
            same_as: None,
            is_guess: false,
            dismissed_at: None,
            created_at: now_ms(),
        }
    }
}

/// `name` and `name_state`: a name that was taken away is remembered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GivenName {
    None,
    Set(String),
    Cleared,
}

/// A row of `edits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EditRow {
    pub id: i64,
    pub meeting_id: MeetingId,
    pub action_id: i64,
    pub seq: u32,
    pub kind: EditKind,
    pub channel: Channel,
    pub start_ms: i64,
    pub end_ms: i64,
    pub source_run: Option<RunId>,
    /// JSON, see `corrections::format`; without a version in it: a move that
    /// has only its times ([`crate::types::ReassignTarget`]).
    pub payload: String,
    pub kept_over: Option<String>,
    pub rev: i64,
    pub created_at: i64,
    pub undone_at: Option<i64>,
    pub closed_by: Option<ClosedBy>,
}

/// A line as it is stored, without its words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LineRow {
    pub id: SegmentId,
    pub speaker: SpeakerId,
    /// The channel it was recorded on.
    pub channel: Channel,
    pub start_ms: i64,
    pub end_ms: i64,
    pub seq: i64,
    pub text: String,
}

/// A line to write with all its words.
pub(super) struct NewLine {
    pub meeting: MeetingId,
    pub run: RunId,
    /// The line it replaces; `None`: a new one.
    pub id: Option<SegmentId>,
    pub speaker: SpeakerId,
    pub channel: Channel,
    pub start_ms: i64,
    pub end_ms: i64,
    pub seq: i64,
    pub text: String,
    /// See [`SegmentView::corrected`].
    pub corrected: bool,
    /// In the order they stand in, and whether the user typed them.
    pub words: Vec<(BaseWord, bool)>,
}

/// Plain reads and writes of one meeting, inside one transaction. What to
/// write is decided in `store::commands`, for both stores.
pub(super) trait CorrectionBackend {
    fn head(&mut self, meeting: MeetingId) -> StoreResult<Head>;
    fn run(&mut self, id: RunId) -> StoreResult<RunRow>;
    /// The runs of a meeting, by id.
    fn runs(&mut self, meeting: MeetingId) -> StoreResult<Vec<RunRow>>;
    fn speaker(&mut self, id: SpeakerId) -> StoreResult<SpeakerRow>;
    /// Every speaker row of a run, by id.
    fn speakers(&mut self, run: RunId) -> StoreResult<Vec<SpeakerRow>>;
    /// The same as the screen shows them.
    fn speaker_views(&mut self, run: RunId) -> StoreResult<Vec<SpeakerView>>;
    fn identities(&mut self, meeting: MeetingId) -> StoreResult<Vec<Identity>>;
    /// `run_base.data`.
    fn base(&mut self, run: RunId) -> StoreResult<Option<String>>;
    /// Every edit of the meeting, closed ones too, by id.
    fn edits(&mut self, meeting: MeetingId) -> StoreResult<Vec<EditRow>>;
    /// By edit id.
    fn edit_runs(&mut self, run: RunId) -> StoreResult<Vec<EditRun>>;
    /// A line and its meeting, whichever run it is on.
    fn line(&mut self, id: SegmentId) -> StoreResult<(MeetingId, LineRow)>;
    /// The lines of a run, in order.
    fn lines(&mut self, run: RunId) -> StoreResult<Vec<LineRow>>;
    fn line_count(&mut self, run: RunId) -> StoreResult<u32>;
    /// The lines `from..to` (`seq`) as the screen shows them.
    fn line_views(&mut self, run: RunId, from: i64, to: i64) -> StoreResult<Vec<SegmentView>>;
    /// The words of the lines `from..to` (`seq`), in the order they stand in.
    fn line_words(&mut self, run: RunId, from: i64, to: i64) -> StoreResult<Vec<Word>>;
    /// The first number that is free in `edits` and in `speaker_identities`,
    /// like every one after it.
    fn next_id(&mut self) -> StoreResult<i64>;

    fn set_rev(&mut self, meeting: MeetingId, rev: i64) -> StoreResult<()>;
    fn put_base(&mut self, run: RunId, data: &str) -> StoreResult<()>;
    /// Adds it or writes every field of the one with its id, like the next
    /// two.
    fn put_identity(&mut self, person: &Identity) -> StoreResult<()>;
    fn put_edit(&mut self, edit: &EditRow) -> StoreResult<()>;
    fn put_edit_run(&mut self, meeting: MeetingId, row: &EditRun) -> StoreResult<()>;
    /// Adds a speaker; the id in `row` is not used.
    fn insert_speaker(&mut self, row: &SpeakerRow) -> StoreResult<SpeakerId>;
    /// Writes every field the user or a switch can change, empty ones too.
    fn write_speaker(&mut self, row: &SpeakerRow) -> StoreResult<()>;
    fn remove_line(&mut self, id: SegmentId) -> StoreResult<()>;
    /// Gives lines another `seq`. The ranges say which ones they had before
    /// the call and do not overlap; what they have after it can.
    fn shift_lines(&mut self, run: RunId, shifts: &[SeqShift]) -> StoreResult<()>;
    fn write_line(&mut self, line: &NewLine) -> StoreResult<SegmentId>;

    /// Makes `run` the one its meeting shows. `Conflict` if it has no fitting
    /// row for an edit ([`check_accounts`]).
    fn show_run(&mut self, meeting: MeetingId, run: RunId) -> StoreResult<()>;
    /// Marks a run `done`.
    fn finish_run(&mut self, run: RunId) -> StoreResult<()>;
    fn set_pending(&mut self, run: RunId, pending: bool) -> StoreResult<()>;
    /// Deletes a run with all it has.
    fn delete_run(&mut self, run: RunId) -> StoreResult<()>;

    /// From here on what is written to `meeting` can be taken back alone.
    /// Each one ends with one of the next two.
    fn savepoint(&mut self, meeting: MeetingId) -> StoreResult<()>;
    fn keep(&mut self) -> StoreResult<()>;
    fn take_back(&mut self) -> StoreResult<()>;
}

// ---- which run accounts for which correction -----------------------------------

/// What the rule needs to know of an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EditMark {
    pub id: i64,
    /// Not undone.
    pub active: bool,
}

/// Refuses `run` as the one to show unless its `rows` have a fitting one for
/// every edit: `undone` belongs to an edit that was undone, every other state
/// to one that counts.
pub(super) fn check_accounts(edits: &[EditMark], rows: &[EditRun], run: RunId) -> StoreResult<()> {
    let states: HashMap<i64, EditState> = rows.iter().map(|r| (r.edit_id, r.state)).collect();
    let fits = |e: &EditMark| {
        let state = states.get(&e.id);
        state.is_some_and(|s| e.active == (*s != EditState::Undone))
    };
    if edits.iter().all(fits) {
        return Ok(());
    }
    Err(StoreError::Conflict(format!(
        "run {run} does not account for every correction"
    )))
}
