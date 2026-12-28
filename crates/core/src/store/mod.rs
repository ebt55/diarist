//! The persistence seam: the [`Store`] trait (what the UI and the import
//! pipeline need), [`RunStore`] (run-level operations for the live path and
//! the post-pass), their error type, and both implementations:
//! [`MemoryStore`] (UI mock, reference) and [`SqliteStore`]
//! (`docs/02-data-model.md`). Both pass the same conformance suite
//! (`crates/core/tests/store_conformance.rs`). Methods are synchronous; the
//! Tauri layer calls them inside `spawn_blocking`.
//!
//! Semantics shared by all implementations:
//! - "Current run" means `meetings.current_run_id`; transcript queries return
//!   nothing (not an error) for a meeting without one.
//! - Speakers resolve through merges (`COALESCE(merged_into, id)`); names and
//!   colours fall back to [`crate::views::default_speaker_name`] and
//!   [`crate::views::default_speaker_color`].
//! - A missing id is [`StoreError::NotFound`]; bad arguments are
//!   [`StoreError::Invalid`]; writes that would break an invariant (a second
//!   transcript into the same run) are [`StoreError::Conflict`].

#[cfg(test)]
mod carried_tests;
mod commands;
#[cfg(test)]
mod commands_tests;
mod corrections;
#[cfg(test)]
mod corrections_tests;
mod live;
mod memory;
mod names;
#[cfg(test)]
mod names_model_tests;
#[cfg(test)]
mod names_tests;
#[cfg(test)]
mod plain_model_tests;
#[cfg(test)]
mod rebuild_tests;
#[cfg(test)]
mod repair_tests;
mod seed;
mod sqlite;
mod switch;
#[cfg(test)]
mod switch_tests;
#[cfg(test)]
pub(crate) mod watched;

pub use memory::MemoryStore;
pub use seed::SeedOptions;
pub use sqlite::SqliteStore;
pub use switch::{
    Activation, CarryOverReport, Completion, Expect, NotShown, Operation, SwitchReport,
};

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::corrections::{Base, BaseWord};
use crate::protocol::EngineWord;
use crate::transcript::SegmentOptions;
use crate::types::{
    AudioFormat, AudioTrack, Channel, ClockAnchor, EchoDroppedWord, EditRun, LiveUtterance,
    Meeting, MeetingId, MeetingStatus, ModelCapabilities, ModelFile, ModelRole, ModelSource, RunId,
    RunKind, RunStatus, Segment, SegmentId, Source, Speaker, SpeakerId, TrackChannel, TrackId,
    TranscriptRun, Word, WordId,
};
use crate::views::{
    Corrected, Correction, MeetingDetail, MeetingSummary, ReviewList, SearchHit, SegmentView,
    Settings, ShownAt, SpeakerView, TranscriptPage, TranscriptWords,
};

/// Errors returned by [`Store`] methods.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    /// No row with this id (`what` is the table's singular, e.g. "meeting").
    #[error("{what} {id} not found")]
    NotFound { what: &'static str, id: i64 },
    /// The arguments are not acceptable (bad colour, cycle, foreign speaker, ...).
    #[error("invalid request: {0}")]
    Invalid(String),
    /// The write would break an invariant.
    #[error("conflict: {0}")]
    Conflict(String),
    /// What the models heard on this run is damaged, or in a format of a later
    /// version. The lines can still be read.
    #[error(
        "this transcript cannot be corrected any more: what was stored of it is damaged. \
         Process again makes a new one and keeps names and corrections; \
         an imported file has to be imported again (run {0})"
    )]
    Unreadable(RunId),
    /// The storage backend failed (SQLite error, poisoned lock, I/O).
    #[error("storage error: {0}")]
    Backend(String),
}

impl StoreError {
    pub fn not_found(what: &'static str, id: impl Into<i64>) -> Self {
        StoreError::NotFound {
            what,
            id: id.into(),
        }
    }

    /// Another program had the database for longer than the store waits.
    pub fn is_locked(&self) -> bool {
        matches!(self, StoreError::Backend(why) if why.contains("database is locked"))
    }
}

/// `Result` with [`StoreError`].
pub type StoreResult<T> = Result<T, StoreError>;

/// A meeting to create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMeeting {
    pub title: String,
    pub source: Source,
    pub source_path: Option<String>,
    pub language: String,
    pub diarize_mic: bool,
    /// Unix ms, wall clock.
    pub started_at: i64,
    pub status: MeetingStatus,
}

/// An audio file to register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAudioTrack {
    pub meeting_id: MeetingId,
    pub channel: TrackChannel,
    pub path: String,
    pub format: AudioFormat,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_ms: Option<i64>,
    pub size_bytes: Option<i64>,
    /// Sample frames of each channel before the shorter one was padded
    /// (`[mic, loopback]` for the playback FLAC); `None` when unknown.
    #[serde(default)]
    pub channel_frames: Option<Vec<u64>>,
}

/// A complete transcript for one run, written in one transaction by
/// [`Store::insert_transcript`]. Rows refer to each other by index because
/// ids do not exist yet; `seq` is the segment's index.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewTranscript {
    pub speakers: Vec<NewSpeaker>,
    pub segments: Vec<NewSegment>,
    pub words: Vec<NewWord>,
}

impl NewTranscript {
    /// The same without the lines that have no words. No correction could be
    /// made on a run with one: there is nothing to name in it.
    fn without_empty_lines(&self) -> Cow<'_, Self> {
        let mut has_words = vec![false; self.segments.len()];
        for w in &self.words {
            has_words[w.segment] = true;
        }
        if has_words.iter().all(|has| *has) {
            return Cow::Borrowed(self);
        }
        // The number each line has then.
        let mut numbers = Vec::with_capacity(has_words.len());
        let mut out = self.clone();
        out.segments.clear();
        for (line, has) in self.segments.iter().zip(has_words) {
            numbers.push(out.segments.len());
            out.segments.extend(has.then(|| line.clone()));
        }
        for w in &mut out.words {
            w.segment = numbers[w.segment];
        }
        Cow::Owned(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewSpeaker {
    pub channel: Channel,
    /// Unique per channel within the run.
    pub engine_label: String,
    pub display_name: Option<String>,
    pub color: Option<String>,
    pub needs_review: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewSegment {
    /// Index into [`NewTranscript::speakers`].
    pub speaker: usize,
    /// Where it was recorded, if that is not the channel of the speaker.
    pub channel: Option<Channel>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewWord {
    /// Index into [`NewTranscript::segments`].
    pub segment: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub confidence: Option<f32>,
    pub raw_label: Option<String>,
    pub margin: Option<f32>,
    pub overlap: bool,
    /// The ASR's text where `text` (the display text) differs from it
    /// (punctuation, plan 16 section 3.5); `None` when they are the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
}

/// What the corrected lines of a transcript were before
/// ([`RunStore::original_words`]).
#[derive(Debug, Clone, PartialEq)]
pub struct OriginalWords {
    /// As in [`TranscriptPage`].
    pub run_id: Option<RunId>,
    pub rev: i64,
    /// The words of the model by the number of the line
    /// ([`SegmentView::seq`]), in order.
    pub lines: BTreeMap<i64, Vec<BaseWord>>,
}

/// One file as found by the model scanner, before it has a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedModelFile {
    /// Relative to the data root; the identity of the row.
    pub path: String,
    pub role: ModelRole,
    pub architecture: Option<String>,
    pub display_name: String,
    pub quant: Option<String>,
    pub size_bytes: i64,
    pub sha256: Option<String>,
    pub source: ModelSource,
    pub capabilities: ModelCapabilities,
    pub manifest_name: Option<String>,
}

/// Every query and mutation the UI and the import pipeline need.
///
/// Mirrors the command list in `docs/plans/03-phase2-desktop-ui.md`.
/// `engine_status` is not here: the Tauri layer fills
/// [`crate::views::EngineStatus`] from the `models` module.
pub trait Store: Send + Sync {
    // ---- Library and meeting view -------------------------------------

    /// All meetings, newest `started_at` first.
    fn list_meetings(&self) -> StoreResult<Vec<MeetingSummary>>;

    fn get_meeting(&self, id: MeetingId) -> StoreResult<MeetingDetail>;

    /// Segments of the current run in `seq` order, `offset`/`limit` for
    /// virtualized paging.
    fn get_segments(&self, id: MeetingId, offset: u32, limit: u32)
        -> StoreResult<Vec<SegmentView>>;

    /// Words of the current run overlapping `[from_ms, to_ms)`, by start time.
    fn get_words(&self, id: MeetingId, from_ms: i64, to_ms: i64) -> StoreResult<Vec<Word>>;

    /// Full-text search over the current runs of all meetings. Every
    /// whitespace-separated term must match (case-insensitive). A blank query
    /// returns nothing. Ranking is implementation-defined.
    fn search(&self, query: &str, limit: u32) -> StoreResult<Vec<SearchHit>>;

    /// Audio files of a meeting, by id.
    fn list_audio_tracks(&self, id: MeetingId) -> StoreResult<Vec<AudioTrack>>;

    /// The track the UI plays (see [`pick_playback_track`]): the newest
    /// `playback` track of a live meeting, the newest `original` of an
    /// import, otherwise the newest track. `None` when the meeting has no
    /// tracks. Whether the file still exists is the caller's business.
    fn playback_track(&self, id: MeetingId) -> StoreResult<Option<AudioTrack>>;

    // ---- User edits -----------------------------------------------------

    /// Sets the display name (trimmed); a blank name restores the default.
    /// `anchor_segment` is the segment the rename was invoked from: its time
    /// range is stored as the name anchor, which a new transcription follows.
    /// `None` (rename from the legend), or a line where the model heard
    /// somebody else, keeps the anchor an earlier rename set; a blank name
    /// clears both.
    fn rename_speaker(
        &self,
        id: SpeakerId,
        name: &str,
        anchor_segment: Option<SegmentId>,
    ) -> StoreResult<()>;

    /// Sets the display name like [`Store::rename_speaker`], with the name
    /// anchor given as a time range (meeting ms) instead of a segment: for
    /// renames made while recording, when the live run has no segments yet
    /// (the UI passes the range of the utterance the rename was invoked on).
    /// A new transcription gives the name to whoever speaks in that range
    /// there, however little the old speaker said. `Invalid` when `end_ms <
    /// start_ms`; a blank name restores the default and clears the anchor.
    fn rename_speaker_at(
        &self,
        id: SpeakerId,
        name: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> StoreResult<()>;

    /// `color` must be `#rrggbb`.
    fn set_speaker_color(&self, id: SpeakerId, color: &str) -> StoreResult<()>;

    /// Merges `from` into the root of `into` (same run). Speakers merged into
    /// `from` are repointed so chains stay one level deep. Merging a speaker
    /// into itself or into one of its own children is `Invalid`.
    fn merge_speakers(&self, from: SpeakerId, into: SpeakerId) -> StoreResult<()>;

    /// Clears `merged_into`; a no-op for a root.
    fn unmerge_speaker(&self, id: SpeakerId) -> StoreResult<()>;

    /// Clears `needs_review` (the "new label" badge) on one speaker row.
    fn mark_reviewed(&self, id: SpeakerId) -> StoreResult<()>;

    /// Gives a line of the run shown to `to` (a speaker of the same run):
    /// [`RunStore::correct`] for a caller without a screen, which also works
    /// while the meeting is processed. `Conflict` for a line of another run.
    fn reassign_segment(&self, segment: SegmentId, to: SpeakerId) -> StoreResult<()>;

    /// Splits a line of the run shown before `at_word` (which must be one of
    /// its words, not the first), like [`Store::reassign_segment`]. The second
    /// half becomes a new segment with the same speaker, inserted right after;
    /// later `seq` values shift by one. Returns the new segment's id.
    fn split_segment(&self, segment: SegmentId, at_word: WordId) -> StoreResult<SegmentId>;

    fn set_meeting_title(&self, id: MeetingId, title: &str) -> StoreResult<()>;

    /// Pin (`true`) or unpin the meeting's audio against retention.
    fn set_audio_keep(&self, id: MeetingId, keep: bool) -> StoreResult<()>;

    /// Deletes the meeting and everything that belongs to it. `SqliteStore`
    /// also removes the meeting's audio folder.
    fn delete_meeting(&self, id: MeetingId) -> StoreResult<()>;

    // ---- Settings -------------------------------------------------------

    fn get_settings(&self) -> StoreResult<Settings>;

    fn set_setting(&self, key: &str, value: &str) -> StoreResult<()>;

    /// Deletes a setting so its default applies again; a no-op when absent.
    fn remove_setting(&self, key: &str) -> StoreResult<()>;

    // ---- Model files (ComfyUI-style drop-in) -----------------------------

    /// Everything the scanner has seen, missing files included, ordered by
    /// role, then display name. Selections live in settings
    /// ([`crate::views::selection_key`]).
    fn list_model_files(&self) -> StoreResult<Vec<ModelFile>>;

    /// Applies one scan: rows are matched by `path`; found files are inserted
    /// or updated (`last_seen_at = now_ms`, `missing = false`, `first_seen_at`
    /// and `id` kept); known files not in `found` get `missing = true`.
    /// Returns the same list as [`Store::list_model_files`].
    fn sync_model_files(
        &self,
        found: &[ScannedModelFile],
        now_ms: i64,
    ) -> StoreResult<Vec<ModelFile>>;

    // ---- Pipeline writes ------------------------------------------------

    /// Creates a meeting with a fresh `uid`, no run and `audio_keep = false`.
    fn create_meeting(&self, new: NewMeeting) -> StoreResult<Meeting>;

    fn set_meeting_status(&self, id: MeetingId, status: MeetingStatus) -> StoreResult<()>;

    fn finish_meeting(&self, id: MeetingId, ended_at: i64, duration_ms: i64) -> StoreResult<()>;

    fn add_audio_track(&self, track: NewAudioTrack) -> StoreResult<AudioTrack>;

    /// Starts a run (`status = running`). It is not current until
    /// [`Store::set_current_run`].
    fn create_run(
        &self,
        meeting: MeetingId,
        kind: RunKind,
        engine_info: serde_json::Value,
    ) -> StoreResult<TranscriptRun>;

    /// Writes speakers, segments and words of a run in one transaction.
    /// `Conflict` if the run already has a transcript; `Invalid` for a bad
    /// index or a duplicate (channel, engine_label).
    fn insert_transcript(&self, run: RunId, transcript: &NewTranscript) -> StoreResult<()>;

    /// Marks a run finished with `status` (`done` or `failed`).
    fn finish_run(&self, run: RunId, status: RunStatus) -> StoreResult<()>;

    /// Makes `run` (which must belong to `meeting`) the one the UI shows, with
    /// every name and correction of the meeting: [`RunStore::activate`],
    /// whatever is shown now.
    fn set_current_run(&self, meeting: MeetingId, run: RunId) -> StoreResult<()>;
}

/// Run-level operations beyond [`Store`]: runs, live utterances and their
/// materialisation, the switch from one to another, corrections by hand, clock
/// anchors, uid lookup and backups. The live recorder, the post-pass and the desktop app take
/// `&dyn RunStore` (which upcasts to `&dyn Store`).
pub trait RunStore: Store {
    fn get_run(&self, run: RunId) -> StoreResult<TranscriptRun>;

    /// Runs of a meeting, oldest first.
    fn list_runs(&self, meeting: MeetingId) -> StoreResult<Vec<TranscriptRun>>;

    /// Deletes a run and its speakers, segments, words and live utterances.
    /// The meeting's `current_run_id` is cleared if it pointed there.
    fn delete_run(&self, run: RunId) -> StoreResult<()>;

    /// Every speaker row of a run, by id.
    fn run_speakers(&self, run: RunId) -> StoreResult<Vec<Speaker>>;

    /// What the models heard on `run` and whom they gave it to. What is made
    /// from a run is made from this: the lines and words stored have what the
    /// user corrected, and speakers can have come since. Moves from before
    /// corrections had places are part of it.
    fn heard(&self, run: RunId) -> StoreResult<Base>;

    /// What became of each correction on `run`, by edit id. The run shown has a
    /// row for every one of its meeting; another run gets them when it is
    /// shown.
    fn edit_runs(&self, run: RunId) -> StoreResult<Vec<EditRun>>;

    /// The one way to change the run a meeting shows (docs/plans/22, section
    /// 5), in one transaction: every person and every correction of the
    /// meeting is looked for on `run`, its lines are made anew from what the
    /// models heard and what the user did, and it is shown. Another run than
    /// expected is an answer, not an error, and changes nothing. A run that is
    /// shown already stays as it is.
    ///
    /// A waiting run that is older goes when another transcription is shown.
    /// `Invalid` for a run of another meeting.
    fn activate(&self, meeting: MeetingId, run: RunId, expect: Expect) -> StoreResult<Activation>;

    /// Marks `run` done and shows it, in one transaction. If it cannot be
    /// shown it is done all the same, and waits: a finished transcription is
    /// not lost over a failed switch, also one that failed on a full disk. A
    /// rebuild of a run that is not shown any more is of no use, so it is
    /// deleted.
    ///
    /// An error is the one that happened first. A transcription is still
    /// running then, and nothing else has changed.
    fn complete_run(
        &self,
        meeting: MeetingId,
        run: RunId,
        expect: Expect,
    ) -> StoreResult<Completion>;

    /// The finished transcription that waits to be shown
    /// ([`Completion::Pending`]): [`RunStore::activate`] finishes the switch.
    fn pending_run(&self, meeting: MeetingId) -> StoreResult<Option<RunId>>;

    /// Records what made `run`, and from which run of the meeting. It decides
    /// which runs are of one transcription.
    fn set_run_origin(
        &self,
        run: RunId,
        operation: Operation,
        parent: Option<RunId>,
    ) -> StoreResult<()>;

    /// Whether clean-up must keep `run`: it is shown, it waits to be shown, or
    /// nothing else is left to find somebody by whose name has no speaker on
    /// the run shown, or one that is only a guess.
    fn needed_as_evidence(&self, run: RunId) -> StoreResult<bool>;

    /// The user says that somebody named earlier who was not found
    /// ([`ReviewList::names`]) is this speaker of the run shown, who gets the
    /// name and the colour. Lines that were moved to them go there too.
    fn give_person(&self, meeting: MeetingId, person: i64, to: SpeakerId) -> StoreResult<()>;

    /// The user does not want to be asked about them any more.
    fn dismiss_person(&self, meeting: MeetingId, person: i64) -> StoreResult<()>;

    /// What [`RunStore::activate`] will say of `to_run`: a real one that is
    /// taken back. Writes nothing. Goes away with its last caller, who then
    /// reads the answer of the switch itself; which run is shown decides who
    /// is looked for, not `from_run`.
    fn carry_over(&self, from_run: RunId, to_run: RunId) -> StoreResult<CarryOverReport>;

    /// The same. Goes away, too.
    fn carry_over_identity(&self, from_run: RunId, to_run: RunId) -> StoreResult<CarryOverReport>;

    /// The segments of a run, current or not, in `seq` order; `speaker_id`
    /// is the segment's own speaker row, not the merge root a
    /// [`SegmentView`] shows.
    fn run_segments(&self, run: RunId) -> StoreResult<Vec<Segment>>;

    /// The words of a run, current or not, by `(start_ms, id)`.
    fn run_words(&self, run: RunId) -> StoreResult<Vec<Word>>;

    /// The words of the lines `from_seq..to_seq` of a run, line by line and in
    /// the order they stand in each: a line's text is these words. By time
    /// ([`RunStore::run_words`]) words with equal starts could change places.
    fn line_words(&self, run: RunId, from_seq: i64, to_seq: i64) -> StoreResult<Vec<Word>>;

    /// `limit` lines of the run shown from line `offset` on, with the run and
    /// the revision they are from, all of one state. A caller that reads
    /// several pages starts again when one says another run or revision than
    /// the first.
    fn transcript_page(
        &self,
        meeting: MeetingId,
        offset: u32,
        limit: u32,
    ) -> StoreResult<TranscriptPage>;

    /// The words of the lines `from_seq..to_seq` of the run shown, with the
    /// run and the revision they are from. They go with a
    /// [`RunStore::transcript_page`] that says the same.
    fn transcript_words(
        &self,
        meeting: MeetingId,
        from_seq: i64,
        to_seq: i64,
    ) -> StoreResult<TranscriptWords>;

    /// For every corrected line of the run shown ([`SegmentView::corrected`])
    /// the words of the model that "Restore original text" gives back to it.
    /// Where what was typed reaches over several lines, each has those that
    /// stand in it, if any: no word is there twice, and with the words of the
    /// other lines they are all the model heard.
    ///
    /// A corrected line that is missing here cannot be told.
    /// [`StoreError::Unreadable`]: none can.
    fn original_words(&self, meeting: MeetingId) -> StoreResult<OriginalWords>;

    /// Every speaker of the run shown, for the dialog that moves a line: also
    /// those the user made that have no lines now, which
    /// [`MeetingDetail::speakers`] leaves out.
    fn all_speakers(&self, meeting: MeetingId) -> StoreResult<Vec<SpeakerView>>;

    /// Makes, takes back or decides on a correction by hand, in one
    /// transaction (docs/plans/22, section 7). Not applied is an answer, not
    /// an error, and writes nothing: `Stale` when the meeting shows another
    /// run or revision than `at` says, `Refused` with the reason otherwise,
    /// also while the meeting is recorded or processed.
    fn correct(&self, at: &ShownAt, change: &Correction) -> StoreResult<Corrected>;

    /// What the user should look at on the run shown: corrections that wait or
    /// are marked, and names without a speaker.
    fn review(&self, meeting: MeetingId) -> StoreResult<ReviewList>;

    /// [`RunStore::activate`] while `expected` is shown on a meeting that is
    /// `done` or `failed`; whether it was.
    fn set_current_run_if(
        &self,
        meeting: MeetingId,
        expected: RunId,
        run: RunId,
    ) -> StoreResult<bool> {
        let done = self.activate(meeting, run, Expect::Run(expected))?;
        Ok(matches!(done, Activation::Shown(_)))
    }

    /// Appends one revision of a live utterance (append-only; a later `rev`
    /// of the same `(channel, utt)` supersedes earlier ones). Word times are
    /// stored in whole milliseconds. Returns the row id. A repeated
    /// `(run, channel, utt, rev)` is a `Conflict`.
    fn append_live_utterance(
        &self,
        run: RunId,
        channel: Channel,
        utt: u32,
        rev: u32,
        words: &[EngineWord],
    ) -> StoreResult<i64>;

    /// Every stored revision of a run's live utterances, in insertion order.
    fn list_live_utterances(&self, run: RunId) -> StoreResult<Vec<LiveUtterance>>;

    /// Turns the latest revision of every live utterance of `run` into the
    /// run's speakers, segments and words (one transaction). Mic words
    /// without a speaker become `me`; other untagged words `spk_unknown`.
    /// Speaker rows created earlier with [`RunStore::live_speaker`] are
    /// reused with everything the user set on them (name, colour, merges).
    /// `Conflict` if the run already has segments.
    fn materialise_live_run(&self, run: RunId, opts: &SegmentOptions) -> StoreResult<()> {
        self.materialise_live_run_except(run, opts, &|_, _| false)
    }

    /// [`RunStore::materialise_live_run`] without the words for which
    /// `skip(revision, word index)` is true (the live echo gate: every word
    /// stays stored in `live_utterances`; only the latest revisions are
    /// asked).
    fn materialise_live_run_except(
        &self,
        run: RunId,
        opts: &SegmentOptions,
        skip: &dyn Fn(&LiveUtterance, usize) -> bool,
    ) -> StoreResult<()>;

    /// The mic words the echo gate removed from `run`
    /// (`transcript_runs.echo_dropped`); `None` when the gate never ran on it.
    fn echo_dropped(&self, run: RunId) -> StoreResult<Option<Vec<EchoDroppedWord>>>;

    /// Records the words the echo gate removed from `run` (replacing any
    /// earlier list).
    fn set_echo_dropped(&self, run: RunId, words: &[EchoDroppedWord]) -> StoreResult<()>;

    /// The speaker row of `(channel, engine_label)` in a live run that has
    /// not been materialised yet, created on first use, so provisional
    /// speakers can be renamed, recoloured or merged while recording.
    /// `Invalid` for a run that is not `live`; `Conflict` once the run has
    /// segments.
    fn live_speaker(
        &self,
        run: RunId,
        channel: Channel,
        engine_label: &str,
    ) -> StoreResult<Speaker>;

    /// Removes one audio track row (the file is the caller's business), e.g.
    /// the per-channel WAVs once the stereo FLAC replaced them.
    fn delete_audio_track(&self, track: TrackId) -> StoreResult<()>;

    /// Replaces a run's `engine_info` (e.g. a note from crash recovery).
    fn set_run_engine_info(&self, run: RunId, engine_info: serde_json::Value) -> StoreResult<()>;

    /// Inserts (or replaces) clock anchors.
    fn add_clock_anchors(&self, anchors: &[ClockAnchor]) -> StoreResult<()>;

    /// Anchors of one channel by sample index.
    fn clock_anchors(&self, meeting: MeetingId, channel: Channel) -> StoreResult<Vec<ClockAnchor>>;

    /// Looks a meeting up by its ULID.
    fn meeting_id_by_uid(&self, uid: &str) -> StoreResult<Option<MeetingId>>;

    /// Writes a consistent copy of the database to `dest` (temp file, then
    /// rename). `MemoryStore` has nothing to back up and returns `Invalid`.
    fn backup(&self, dest: &Path) -> StoreResult<()>;
}

/// The track to play for a meeting of `source`: a live meeting's newest
/// `playback` track (the stereo FLAC), an import's newest `original` (the
/// user's file), otherwise the newest track of any kind (e.g. the per-channel
/// WAVs while a post-pass has not encoded the FLAC yet).
pub fn pick_playback_track(source: Source, tracks: &[AudioTrack]) -> Option<AudioTrack> {
    let newest =
        |f: &dyn Fn(&AudioTrack) -> bool| tracks.iter().filter(|t| f(t)).max_by_key(|t| t.id);
    let preferred = match source {
        Source::Live => newest(&|t| t.channel == TrackChannel::Playback),
        Source::File => newest(&|t| t.format == AudioFormat::Original),
    };
    preferred.or_else(|| newest(&|_| true)).cloned()
}

/// Validates a `#rrggbb` colour.
pub(crate) fn is_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}
