//! [`SqliteStore`]: the persistent [`Store`] over one SQLite file
//! (`docs/02-data-model.md` v0.3).
//!
//! - rusqlite with the bundled SQLite (FTS5 compiled in), WAL, foreign keys on,
//!   `busy_timeout` 5 s.
//! - Schema changes are numbered SQL files under `migrations/`, embedded with
//!   `include_str!` and applied in order by `PRAGMA user_version`. Before
//!   pending migrations run on an existing database, the backup API copies it
//!   to `<db>.bak-<old version>` next to it (only the newest such copy is
//!   kept, and the one the last release can open: [`RELEASED_SCHEMA`]).
//! - Meeting and run ids come from the `counters` table (migration 0002), so
//!   an id is never handed out twice, even after the newest row is deleted.
//! - Full-text search uses the external-content FTS5 table `segments_fts`
//!   (kept in sync by triggers) and only returns segments of each meeting's
//!   current run. Snippets are split into [`SnippetPart`]s, never HTML.
//! - [`RunStore`]: runs and clock anchors, live utterances and their
//!   materialisation, and online backups. Corrections, names and the switch
//!   of the run shown are written once for both stores (`store::commands`,
//!   `store::names`, `store::switch`).
//!
//! One connection behind a mutex: the desktop app calls the store from
//! `spawn_blocking`, and SQLite serialises writers anyway.

mod corrections;
mod live;
mod opening;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::Type;
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};

use super::commands::{self, Anchor};
use super::{
    is_hex_color, names, pick_playback_track, switch, Activation, Completion, Expect,
    NewAudioTrack, NewMeeting, NewTranscript, Operation, OriginalWords, RunStore, ScannedModelFile,
    Store, StoreError, StoreResult,
};
use crate::corrections::Base;
use crate::error::CoreError;
use crate::protocol::EngineWord;
use crate::transcript::SegmentOptions;
use crate::types::{
    new_id, AudioTrack, Channel, ClockAnchor, EchoDroppedWord, EditRun, LiveUtterance, Meeting,
    MeetingId, MeetingStatus, ModelCapabilities, ModelFile, ModelFileId, RunId, RunKind, RunStatus,
    Segment, SegmentId, Speaker, SpeakerId, TrackId, TranscriptRun, Word, WordId,
};
use crate::views::{
    default_speaker_color, default_speaker_name, Corrected, Correction, MeetingDetail,
    MeetingSummary, ReviewList, SearchHit, SegmentView, Settings, ShownAt, SnippetPart,
    SpeakerView, TranscriptPage, TranscriptWords,
};

/// Numbered migrations; entry `i` moves `user_version` from `i` to `i + 1`.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("migrations/0001_init.sql")),
    (
        "0002_counters",
        include_str!("migrations/0002_counters.sql"),
    ),
    (
        "0003_echo_dropped",
        include_str!("migrations/0003_echo_dropped.sql"),
    ),
    (
        "0004_raw_text",
        include_str!("migrations/0004_raw_text.sql"),
    ),
    (
        "0005_track_frames",
        include_str!("migrations/0005_track_frames.sql"),
    ),
    (
        "0006_corrections",
        include_str!("migrations/0006_corrections.sql"),
    ),
];

/// Characters of transcript text in [`MeetingSummary::preview`].
const PREVIEW_CHARS: usize = 200;
/// Tokens of context in a search snippet (FTS5 `snippet()` limit is 64).
const SNIPPET_TOKENS: i64 = 32;
/// Private-use characters that delimit hits in `snippet()` output.
const HIT_OPEN: char = '\u{E000}';
const HIT_CLOSE: char = '\u{E001}';

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Backend(e.to_string())
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The persistent [`Store`]. See the module docs.
pub struct SqliteStore {
    conn: Mutex<Connection>,
    /// The database file (`None` for an in-memory store).
    path: Option<PathBuf>,
    /// `<data root>/audio`: meeting folders `audio/<uid>` removed by
    /// `delete_meeting` (`None` for an in-memory store).
    audio_root: Option<PathBuf>,
    /// The copy made before this open migrated the database, if it did.
    migration_backup: Option<PathBuf>,
}

impl SqliteStore {
    /// Opens (creating if needed) the database at `path` and applies pending
    /// migrations. Meeting audio folders are expected in `audio/` next to it
    /// (`docs/01` data layout); see [`SqliteStore::with_audio_root`]. A
    /// long path works ([`sqlite_path`]); the store keeps `path` as given.
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Backend(format!("create {}: {e}", parent.display())))?;
        }
        let conn = Connection::open(sqlite_path(path))?;
        let audio_root = path.parent().map(|p| p.join("audio"));
        Self::init(conn, Some(path.to_owned()), audio_root)
    }

    /// A fresh in-memory database (tests, conformance suite).
    pub fn open_in_memory() -> StoreResult<Self> {
        Self::init(Connection::open_in_memory()?, None, None)
    }

    /// Overrides where meeting audio folders live (`<root>/<uid>`).
    pub fn with_audio_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.audio_root = Some(root.into());
        self
    }

    fn init(
        mut conn: Connection,
        path: Option<PathBuf>,
        audio_root: Option<PathBuf>,
    ) -> StoreResult<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // In-memory databases answer "memory"; that is fine.
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let migration_backup = match &path {
            Some(db) => backup_before_migration(&conn, db)?,
            None => None,
        };
        migrate(&mut conn)?;
        // A transaction that reads first and then writes would not wait for
        // another program that writes, but fail at once.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        Ok(Self {
            conn: Mutex::new(conn),
            path,
            audio_root,
            migration_backup,
        })
    }

    /// The copy of the database made before this open applied pending
    /// migrations (`<db>.bak-<old version>`), for the caller to log.
    pub fn migration_backup(&self) -> Option<&Path> {
        self.migration_backup.as_deref()
    }

    fn lock(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        // After a panic the store goes on, a recording must: the transaction
        // was rolled back.
        Ok(self.conn.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// For tests that need what no method writes.
    #[cfg(test)]
    pub(super) fn execute(&self, sql: &str) {
        self.lock().unwrap().execute_batch(sql).unwrap();
    }

    /// The database file, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Folder of a meeting's audio files (`<audio root>/<uid>`).
    pub fn audio_dir(&self, uid: &str) -> Option<PathBuf> {
        self.audio_root.as_ref().map(|r| r.join(uid))
    }

    /// `PRAGMA user_version`: number of migrations applied.
    pub fn schema_version(&self) -> StoreResult<u32> {
        user_version(&*self.lock()?)
    }

    /// Applies pending migrations (a no-op when up to date). Returns the
    /// resulting schema version.
    pub fn migrate(&self) -> StoreResult<u32> {
        migrate(&mut *self.lock()?)
    }
}

impl RunStore for SqliteStore {
    fn get_run(&self, run: RunId) -> StoreResult<TranscriptRun> {
        get_run(&*self.lock()?, run)
    }

    fn list_runs(&self, meeting: MeetingId) -> StoreResult<Vec<TranscriptRun>> {
        let conn = self.lock()?;
        meeting_exists(&conn, meeting)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_COLS} FROM transcript_runs WHERE meeting_id = ?1 ORDER BY id"
        ))?;
        let runs = stmt
            .query_map([meeting.0], run_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(runs)
    }

    fn delete_run(&self, run: RunId) -> StoreResult<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        get_run(&tx, run)?;
        delete_run(&tx, run)?;
        tx.commit()?;
        Ok(())
    }

    fn run_speakers(&self, run: RunId) -> StoreResult<Vec<Speaker>> {
        let conn = self.lock()?;
        get_run(&conn, run)?;
        run_speakers(&conn, run)
    }

    fn heard(&self, run: RunId) -> StoreResult<Base> {
        self.read(|b| commands::heard(b, run))
    }

    fn edit_runs(&self, run: RunId) -> StoreResult<Vec<EditRun>> {
        let conn = self.lock()?;
        get_run(&conn, run)?;
        corrections::edit_runs(&conn, run)
    }

    fn activate(&self, meeting: MeetingId, run: RunId, expect: Expect) -> StoreResult<Activation> {
        self.transact(|b| switch::activate(b, meeting, run, expect))
    }

    fn complete_run(
        &self,
        meeting: MeetingId,
        run: RunId,
        expect: Expect,
    ) -> StoreResult<Completion> {
        let done = self.transact(|b| switch::complete_run(b, meeting, run, expect));
        done.or_else(|first| {
            let kept = self.transact(|b| switch::keep_finished(b, meeting, run, &first));
            kept.map_err(|_| first)
        })
    }

    fn pending_run(&self, meeting: MeetingId) -> StoreResult<Option<RunId>> {
        let pending = "SELECT id FROM transcript_runs WHERE meeting_id = ?1 AND pending = 1";
        let conn = self.lock()?;
        let run = conn.query_row(pending, [meeting.0], |r| r.get(0));
        Ok(run.optional()?.map(RunId))
    }

    fn set_run_origin(
        &self,
        run: RunId,
        operation: Operation,
        parent: Option<RunId>,
    ) -> StoreResult<()> {
        let conn = self.lock()?;
        let meeting = get_run(&conn, run)?.meeting_id;
        if let Some(parent) = parent {
            run_of_meeting(&conn, parent, meeting)?;
        }
        conn.execute(
            "UPDATE transcript_runs SET operation = ?2, parent_run_id = ?3 WHERE id = ?1",
            params![run.0, operation.as_str(), parent.map(|p| p.0)],
        )?;
        Ok(())
    }

    fn needed_as_evidence(&self, run: RunId) -> StoreResult<bool> {
        self.read(|b| names::needed_as_evidence(b, run))
    }

    fn give_person(&self, meeting: MeetingId, person: i64, to: SpeakerId) -> StoreResult<()> {
        self.transact(|b| names::give(b, meeting, person, to))
    }

    fn dismiss_person(&self, meeting: MeetingId, person: i64) -> StoreResult<()> {
        self.transact(|b| names::dismiss(b, meeting, person))
    }

    fn run_segments(&self, run: RunId) -> StoreResult<Vec<Segment>> {
        let conn = self.lock()?;
        get_run(&conn, run)?;
        let mut stmt = conn.prepare(
            "SELECT s.id, s.run_id, s.meeting_id, s.speaker_id, s.start_ms, s.end_ms, s.text,
                    s.seq, COALESCE(s.channel, sp.channel)
             FROM segments s JOIN speakers sp ON sp.id = s.speaker_id
             WHERE s.run_id = ?1 ORDER BY s.seq, s.id",
        )?;
        let rows = stmt
            .query_map([run.0], |r| {
                Ok(Segment {
                    id: SegmentId(r.get(0)?),
                    run_id: RunId(r.get(1)?),
                    meeting_id: MeetingId(r.get(2)?),
                    speaker_id: SpeakerId(r.get(3)?),
                    start_ms: r.get(4)?,
                    end_ms: r.get(5)?,
                    text: r.get(6)?,
                    seq: r.get(7)?,
                    channel: parse_enum(r, 8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn run_words(&self, run: RunId) -> StoreResult<Vec<Word>> {
        let conn = self.lock()?;
        get_run(&conn, run)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {WORD_COLS}
             FROM words w JOIN segments s ON s.id = w.segment_id
             WHERE s.run_id = ?1 ORDER BY w.start_ms, w.id"
        ))?;
        let rows = stmt
            .query_map([run.0], word_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn line_words(&self, run: RunId, from_seq: i64, to_seq: i64) -> StoreResult<Vec<Word>> {
        let conn = self.lock()?;
        get_run(&conn, run)?;
        line_words(&conn, run, from_seq, to_seq)
    }

    fn transcript_page(
        &self,
        meeting: MeetingId,
        offset: u32,
        limit: u32,
    ) -> StoreResult<TranscriptPage> {
        self.read(|b| commands::transcript_page(b, meeting, offset, limit))
    }

    fn transcript_words(
        &self,
        meeting: MeetingId,
        from_seq: i64,
        to_seq: i64,
    ) -> StoreResult<TranscriptWords> {
        self.read(|b| commands::transcript_words(b, meeting, from_seq, to_seq))
    }

    fn all_speakers(&self, meeting: MeetingId) -> StoreResult<Vec<SpeakerView>> {
        self.read(|b| commands::all_speakers(b, meeting))
    }

    fn correct(&self, at: &ShownAt, change: &Correction) -> StoreResult<Corrected> {
        self.transact(|b| commands::correct(b, at, change))
    }

    fn original_words(&self, meeting: MeetingId) -> StoreResult<OriginalWords> {
        self.read(|b| commands::original_words(b, meeting))
    }

    fn review(&self, meeting: MeetingId) -> StoreResult<ReviewList> {
        self.read(|b| commands::review(b, meeting))
    }

    fn append_live_utterance(
        &self,
        run: RunId,
        channel: Channel,
        utt: u32,
        rev: u32,
        words: &[EngineWord],
    ) -> StoreResult<i64> {
        self.append_live_utterance_impl(run, channel, utt, rev, words)
    }

    fn list_live_utterances(&self, run: RunId) -> StoreResult<Vec<LiveUtterance>> {
        self.list_live_utterances_impl(run)
    }

    fn materialise_live_run_except(
        &self,
        run: RunId,
        opts: &SegmentOptions,
        skip: &dyn Fn(&LiveUtterance, usize) -> bool,
    ) -> StoreResult<()> {
        self.materialise_live_run_impl(run, opts, skip)
    }

    fn echo_dropped(&self, run: RunId) -> StoreResult<Option<Vec<EchoDroppedWord>>> {
        let conn = self.lock()?;
        get_run(&conn, run)?;
        let json: Option<String> = conn.query_row(
            "SELECT echo_dropped FROM transcript_runs WHERE id = ?1",
            [run.0],
            |r| r.get(0),
        )?;
        json.map(|j| {
            serde_json::from_str(&j)
                .map_err(|e| StoreError::Invalid(format!("echo_dropped of run {run}: {e}")))
        })
        .transpose()
    }

    fn set_echo_dropped(&self, run: RunId, words: &[EchoDroppedWord]) -> StoreResult<()> {
        let json = serde_json::to_string(words)
            .map_err(|e| StoreError::Invalid(format!("echo_dropped: {e}")))?;
        let n = self.lock()?.execute(
            "UPDATE transcript_runs SET echo_dropped = ?2 WHERE id = ?1",
            params![run.0, json],
        )?;
        not_found_if_zero(n, "run", run.0)
    }

    fn live_speaker(
        &self,
        run: RunId,
        channel: Channel,
        engine_label: &str,
    ) -> StoreResult<Speaker> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let r = get_run(&tx, run)?;
        if r.kind != RunKind::Live {
            return Err(StoreError::Invalid(format!("run {run} is not a live run")));
        }
        if run_has_segments(&tx, run)? {
            return Err(StoreError::Conflict(format!(
                "run {run} is already materialised"
            )));
        }
        tx.execute(
            "INSERT OR IGNORE INTO speakers (run_id, meeting_id, channel, engine_label, needs_review)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![run.0, r.meeting_id.0, channel.as_str(), engine_label],
        )?;
        let s = tx.query_row(
            &format!(
                "SELECT {SPEAKER_COLS} FROM speakers
                 WHERE run_id = ?1 AND channel = ?2 AND engine_label = ?3"
            ),
            params![run.0, channel.as_str(), engine_label],
            speaker_from_row,
        )?;
        tx.commit()?;
        Ok(s)
    }

    fn delete_audio_track(&self, track: TrackId) -> StoreResult<()> {
        let n = self
            .lock()?
            .execute("DELETE FROM audio_tracks WHERE id = ?1", [track.0])?;
        if n == 0 {
            return Err(StoreError::not_found("audio track", track));
        }
        Ok(())
    }

    fn set_run_engine_info(&self, run: RunId, engine_info: serde_json::Value) -> StoreResult<()> {
        let n = self.lock()?.execute(
            "UPDATE transcript_runs SET engine_info = ?2 WHERE id = ?1",
            params![run.0, to_json(&engine_info)?],
        )?;
        not_found_if_zero(n, "run", run.0)
    }

    fn add_clock_anchors(&self, anchors: &[ClockAnchor]) -> StoreResult<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO clock_anchors (meeting_id, channel, sample_index, qpc_100ns)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for a in anchors {
                meeting_exists(&tx, a.meeting_id)?;
                stmt.execute(params![
                    a.meeting_id.0,
                    a.channel.as_str(),
                    a.sample_index,
                    a.qpc_100ns
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn clock_anchors(&self, meeting: MeetingId, channel: Channel) -> StoreResult<Vec<ClockAnchor>> {
        let conn = self.lock()?;
        meeting_exists(&conn, meeting)?;
        let mut stmt = conn.prepare(
            "SELECT sample_index, qpc_100ns FROM clock_anchors
             WHERE meeting_id = ?1 AND channel = ?2 ORDER BY sample_index",
        )?;
        let rows = stmt
            .query_map(params![meeting.0, channel.as_str()], |r| {
                Ok(ClockAnchor {
                    meeting_id: meeting,
                    channel,
                    sample_index: r.get(0)?,
                    qpc_100ns: r.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// With `synchronous = NORMAL` a commit stays in the log, which reaches the
    /// disk at a checkpoint. A passive one waits for nobody.
    fn flush(&self) -> StoreResult<()> {
        let row = |r: &Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
        let (busy, log, written): (i64, i64, i64) =
            self.lock()?
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], row)?;
        if busy != 0 || log != written {
            let why = "another program is reading the database";
            return Err(StoreError::Backend(why.into()));
        }
        Ok(())
    }

    fn meeting_id_by_uid(&self, uid: &str) -> StoreResult<Option<MeetingId>> {
        Ok(self
            .lock()?
            .query_row("SELECT id FROM meetings WHERE uid = ?1", [uid], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .map(MeetingId))
    }

    /// Online backup API into `<dest>.tmp`, then renamed over `dest`.
    fn backup(&self, dest: &Path) -> StoreResult<()> {
        let mut tmp = dest.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let _ = std::fs::remove_file(&tmp);
        {
            let conn = self.lock()?;
            conn.backup(rusqlite::MAIN_DB, sqlite_path(&tmp), None)?;
        }
        std::fs::rename(&tmp, dest)
            .map_err(|e| StoreError::Backend(format!("rename backup to {}: {e}", dest.display())))
    }
}

/// A database path as SQLite gets it: the extended-length form (`\\?\`)
/// when it is long, since SQLite's Windows layer opens the plain form only
/// below `MAX_PATH` ("unable to open database file"); short paths as they
/// are. Only for the open call: never stored or shown.
pub(crate) fn sqlite_path(path: &Path) -> PathBuf {
    PathBuf::from(crate::engine::process::path_arg(path))
}

/// File name prefix of the pre-migration copies of `db` (`diarist.db.bak-`).
pub fn migration_backup_prefix(db: &Path) -> String {
    let name = db
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "diarist.db".into());
    format!("{name}.bak-")
}

/// The schema version of the newest published release (0.1.0-beta.8: 6).
/// Its pre-migration copy (`<db>.bak-6`) is never deleted, so going back to
/// that release always finds a database it can open, however many
/// migrations the builds after it apply one by one (each makes a copy of
/// its own: 6 to 7 to 8 leaves `bak-6` and `bak-7`). The upgrade to this
/// release from 0.1.0-beta.7 (5 to 6) leaves `bak-5`, its own copy. Raised
/// to `MIGRATIONS.len()` when a release ships.
pub const RELEASED_SCHEMA: u32 = 6;

/// Before pending migrations run on an existing database (schema version
/// 1 or later), copies it with the backup API to `<db>.bak-<version>` next to
/// it and, if that copy is whole, deletes older ones, except the one of
/// [`RELEASED_SCHEMA`]. A copy that cannot be made stops the open: the
/// migration does not run without one.
fn backup_before_migration(conn: &Connection, db: &Path) -> StoreResult<Option<PathBuf>> {
    loop {
        let current = user_version(conn)?;
        if current == 0 || current as usize >= MIGRATIONS.len() {
            return Ok(None);
        }
        if let Some(copy) = copy_at_version(conn, db, current)? {
            return Ok(Some(copy));
        }
    }
}

/// The copy [`backup_before_migration`] makes of a database at `version`.
/// `None`, with every earlier copy left as it is, when another program has
/// upgraded the database since its version was read.
fn copy_at_version(conn: &Connection, db: &Path, version: u32) -> StoreResult<Option<PathBuf>> {
    let prefix = migration_backup_prefix(db);
    let dest = db.with_file_name(format!("{prefix}{version}"));
    let tmp = db.with_file_name(format!("{prefix}{version}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let target = sqlite_path(&tmp);
    conn.backup(rusqlite::MAIN_DB, &target, None).map_err(|e| {
        StoreError::Backend(format!(
            "cannot back up {} before upgrading it: {e}",
            db.display()
        ))
    })?;
    if user_version(&Connection::open(&target)?)? != version {
        let _ = std::fs::remove_file(&tmp);
        return Ok(None);
    }
    std::fs::rename(&tmp, &dest)
        .map_err(|e| StoreError::Backend(format!("rename backup to {}: {e}", dest.display())))?;
    // The copy the last release can open stays, whatever came after it.
    let released = format!("{prefix}{RELEASED_SCHEMA}");
    let mut older = Vec::new();
    if let Some(dir) = db.parent().and_then(|d| std::fs::read_dir(d).ok()) {
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) && entry.path() != dest && name != released {
                older.push(entry.path());
            }
        }
    }
    // The copy of a damaged database is damaged: an older one may be the last
    // that is good.
    if !older.is_empty() && opening::is_whole(&dest) {
        for copy in older {
            let _ = std::fs::remove_file(copy);
        }
    }
    Ok(Some(dest))
}

/// The next id for `table` from `counters` (never below `max(id) + 1`), and
/// advances the counter. Runs inside the caller's transaction, before the
/// INSERT that uses the id.
fn take_id(conn: &Connection, key: &str, table: &str) -> StoreResult<i64> {
    let id: i64 = conn.query_row(
        &format!(
            "SELECT MAX(COALESCE((SELECT value FROM counters WHERE key = ?1), 1),
                        (SELECT COALESCE(MAX(id), 0) + 1 FROM {table}))"
        ),
        [key],
        |r| r.get(0),
    )?;
    conn.execute(
        "INSERT INTO counters (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, id + 1],
    )?;
    Ok(id)
}

/// `PRAGMA user_version`: the number of migrations applied.
fn user_version(conn: &Connection) -> StoreResult<u32> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// [`user_version`], or an error when a newer build has upgraded the file.
fn supported_version(conn: &Connection) -> StoreResult<u32> {
    let current = user_version(conn)?;
    if current as usize > MIGRATIONS.len() {
        return Err(StoreError::Backend(format!(
            "database schema version {current} is newer than this build supports ({})",
            MIGRATIONS.len()
        )));
    }
    Ok(current)
}

fn migrate(conn: &mut Connection) -> StoreResult<u32> {
    let current = supported_version(conn)?;
    for (i, (name, sql)) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        // Another program may be upgrading the same file: wait for it, then
        // leave out the steps it has made.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if supported_version(&tx)? as usize > i {
            continue;
        }
        tx.execute_batch(sql)
            .map_err(|e| StoreError::Backend(format!("migration {name}: {e}")))?;
        tx.pragma_update(None, "user_version", (i + 1) as u32)?;
        tx.commit()?;
    }
    Ok(MIGRATIONS.len() as u32)
}

// ---- row mapping -------------------------------------------------------------

fn parse_enum<T: FromStr<Err = CoreError>>(r: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let s: String = r.get(idx)?;
    s.parse::<T>()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e)))
}

fn parse_json<T: serde::de::DeserializeOwned>(r: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let s: String = r.get(idx)?;
    serde_json::from_str(&s)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e)))
}

fn to_json<T: serde::Serialize>(v: &T) -> StoreResult<String> {
    serde_json::to_string(v).map_err(|e| StoreError::Backend(format!("json: {e}")))
}

const MEETING_COLS: &str = "id, uid, title, source, source_path, language, diarize_mic, \
    started_at, ended_at, duration_ms, status, current_run_id, audio_keep, created_at, updated_at";

fn meeting_from_row(r: &Row<'_>) -> rusqlite::Result<Meeting> {
    Ok(Meeting {
        id: MeetingId(r.get(0)?),
        uid: r.get(1)?,
        title: r.get(2)?,
        source: parse_enum(r, 3)?,
        source_path: r.get(4)?,
        language: r.get(5)?,
        diarize_mic: r.get(6)?,
        started_at: r.get(7)?,
        ended_at: r.get(8)?,
        duration_ms: r.get(9)?,
        status: parse_enum(r, 10)?,
        current_run_id: r.get::<_, Option<i64>>(11)?.map(RunId),
        audio_keep: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
    })
}

const RUN_COLS: &str = "id, meeting_id, kind, engine_info, started_at, finished_at, status";

fn run_from_row(r: &Row<'_>) -> rusqlite::Result<TranscriptRun> {
    Ok(TranscriptRun {
        id: RunId(r.get(0)?),
        meeting_id: MeetingId(r.get(1)?),
        kind: parse_enum(r, 2)?,
        engine_info: parse_json(r, 3)?,
        started_at: r.get(4)?,
        finished_at: r.get(5)?,
        status: parse_enum(r, 6)?,
    })
}

const SPEAKER_COLS: &str = "id, run_id, meeting_id, channel, engine_label, display_name, color, \
    global_id, merged_into, needs_review, name_anchor_start_ms, name_anchor_end_ms";

fn speaker_from_row(r: &Row<'_>) -> rusqlite::Result<Speaker> {
    Ok(Speaker {
        id: SpeakerId(r.get(0)?),
        run_id: RunId(r.get(1)?),
        meeting_id: MeetingId(r.get(2)?),
        channel: parse_enum(r, 3)?,
        engine_label: r.get(4)?,
        display_name: r.get(5)?,
        color: r.get(6)?,
        global_id: r.get(7)?,
        merged_into: r.get::<_, Option<i64>>(8)?.map(SpeakerId),
        needs_review: r.get(9)?,
        name_anchor_start_ms: r.get(10)?,
        name_anchor_end_ms: r.get(11)?,
    })
}

const WORD_COLS: &str =
    "w.id, w.segment_id, w.meeting_id, w.start_ms, w.end_ms, w.text, w.confidence, \
     w.raw_label, w.margin, w.overlap, w.raw_text, w.edited, w.sep";

fn word_from_row(r: &Row<'_>) -> rusqlite::Result<Word> {
    Ok(Word {
        id: WordId(r.get(0)?),
        segment_id: SegmentId(r.get(1)?),
        meeting_id: MeetingId(r.get(2)?),
        start_ms: r.get(3)?,
        end_ms: r.get(4)?,
        text: r.get(5)?,
        confidence: r.get::<_, Option<f64>>(6)?.map(|v| v as f32),
        raw_label: r.get(7)?,
        margin: r.get::<_, Option<f64>>(8)?.map(|v| v as f32),
        overlap: r.get(9)?,
        raw_text: r.get(10)?,
        edited: r.get(11)?,
        sep: r.get(12)?,
    })
}

/// Columns of a [`SegmentView`]: a line `s` and the speaker `r` it shows,
/// which [`LINE_VIEW_SPEAKER`] joins.
const LINE_VIEW_COLS: &str = "s.id, s.seq, s.start_ms, s.end_ms, s.text, \
    COALESCE(s.channel, own.channel), r.id, r.engine_label, r.display_name, r.color, r.needs_review, \
    s.corrected";
const LINE_VIEW_SPEAKER: &str = "JOIN speakers own ON own.id = s.speaker_id \
    JOIN speakers r ON r.id = COALESCE(own.merged_into, own.id)";

fn line_view_from_row(r: &Row<'_>) -> rusqlite::Result<SegmentView> {
    let label: String = r.get(7)?;
    Ok(SegmentView {
        id: SegmentId(r.get(0)?),
        seq: r.get(1)?,
        start_ms: r.get(2)?,
        end_ms: r.get(3)?,
        text: r.get(4)?,
        channel: parse_enum(r, 5)?,
        speaker_id: SpeakerId(r.get(6)?),
        speaker_name: display_name(&label, r.get(8)?),
        speaker_color: display_color(&label, r.get(9)?),
        needs_review: r.get(10)?,
        corrected: r.get(11)?,
    })
}

const TRACK_COLS: &str = "id, meeting_id, channel, path, format, sample_rate, channels,      duration_ms, size_bytes, channel_frames";

fn track_from_row(r: &Row<'_>) -> rusqlite::Result<AudioTrack> {
    Ok(AudioTrack {
        id: TrackId(r.get(0)?),
        meeting_id: MeetingId(r.get(1)?),
        channel: parse_enum(r, 2)?,
        path: r.get(3)?,
        format: parse_enum(r, 4)?,
        sample_rate: r.get(5)?,
        channels: r.get(6)?,
        duration_ms: r.get(7)?,
        size_bytes: r.get(8)?,
        channel_frames: r
            .get::<_, Option<String>>(9)?
            .and_then(|s| serde_json::from_str(&s).ok()),
    })
}

const MODEL_COLS: &str = "id, path, role, architecture, display_name, quant, size_bytes, sha256, \
    source, capabilities, manifest_name, first_seen_at, last_seen_at, missing";

fn model_from_row(r: &Row<'_>) -> rusqlite::Result<ModelFile> {
    Ok(ModelFile {
        id: ModelFileId(r.get(0)?),
        path: r.get(1)?,
        role: parse_enum(r, 2)?,
        architecture: r.get(3)?,
        display_name: r.get(4)?,
        quant: r.get(5)?,
        size_bytes: r.get(6)?,
        sha256: r.get(7)?,
        source: parse_enum(r, 8)?,
        capabilities: parse_json::<ModelCapabilities>(r, 9)?,
        manifest_name: r.get(10)?,
        first_seen_at: r.get(11)?,
        last_seen_at: r.get(12)?,
        missing: r.get(13)?,
    })
}

// ---- shared queries ------------------------------------------------------------

fn get_meeting_row(conn: &Connection, id: MeetingId) -> StoreResult<Meeting> {
    conn.query_row(
        &format!("SELECT {MEETING_COLS} FROM meetings WHERE id = ?1"),
        [id.0],
        meeting_from_row,
    )
    .optional()?
    .ok_or_else(|| StoreError::not_found("meeting", id))
}

fn meeting_exists(conn: &Connection, id: MeetingId) -> StoreResult<()> {
    let found: Option<i64> = conn
        .query_row("SELECT id FROM meetings WHERE id = ?1", [id.0], |r| {
            r.get(0)
        })
        .optional()?;
    found
        .map(|_| ())
        .ok_or_else(|| StoreError::not_found("meeting", id))
}

fn get_run(conn: &Connection, run: RunId) -> StoreResult<TranscriptRun> {
    conn.query_row(
        &format!("SELECT {RUN_COLS} FROM transcript_runs WHERE id = ?1"),
        [run.0],
        run_from_row,
    )
    .optional()?
    .ok_or_else(|| StoreError::not_found("run", run))
}

/// `Invalid` unless `run` is a run of `meeting`.
fn run_of_meeting(conn: &Connection, run: RunId, meeting: MeetingId) -> StoreResult<()> {
    if get_run(conn, run)?.meeting_id != meeting {
        return Err(StoreError::Invalid(format!(
            "run {run} does not belong to meeting {meeting}"
        )));
    }
    Ok(())
}

fn get_speaker(conn: &Connection, id: SpeakerId) -> StoreResult<Speaker> {
    conn.query_row(
        &format!("SELECT {SPEAKER_COLS} FROM speakers WHERE id = ?1"),
        [id.0],
        speaker_from_row,
    )
    .optional()?
    .ok_or_else(|| StoreError::not_found("speaker", id))
}

fn run_speakers(conn: &Connection, run: RunId) -> StoreResult<Vec<Speaker>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SPEAKER_COLS} FROM speakers WHERE run_id = ?1 ORDER BY id"
    ))?;
    let rows = stmt
        .query_map([run.0], speaker_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The lines `from..to` (`seq`) of a run as the screen shows them.
fn line_views(conn: &Connection, run: RunId, from: i64, to: i64) -> StoreResult<Vec<SegmentView>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {LINE_VIEW_COLS} FROM segments s {LINE_VIEW_SPEAKER}
         WHERE s.run_id = ?1 AND s.seq >= ?2 AND s.seq < ?3 ORDER BY s.seq, s.id"
    ))?;
    let rows = stmt
        .query_map(params![run.0, from, to], line_view_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The words of the lines `from..to` (`seq`) of a run, line by line.
fn line_words(conn: &Connection, run: RunId, from: i64, to: i64) -> StoreResult<Vec<Word>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {WORD_COLS}, w.ord
         FROM words w JOIN segments s ON s.id = w.segment_id
         WHERE s.run_id = ?1 AND s.seq >= ?2 AND s.seq < ?3
         ORDER BY s.seq, s.id"
    ))?;
    let ord = stmt.column_index("ord")?;
    let mut words = stmt
        .query_map(params![run.0, from, to], |r| {
            Ok((r.get::<_, i64>(ord)?, word_from_row(r)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    // Each line's words are put in order here: SQLite would sort all of them
    // at once. Words from before migration 0006 all have `ord` 0.
    for line in words.chunk_by_mut(|(_, a), (_, b)| a.segment_id == b.segment_id) {
        line.sort_unstable_by_key(|(ord, w)| (*ord, w.start_ms, w.id));
    }
    Ok(words.into_iter().map(|(_, w)| w).collect())
}

fn delete_run(conn: &Connection, run: RunId) -> StoreResult<()> {
    // Segments first: `segments.speaker_id` has no ON DELETE action.
    conn.execute("DELETE FROM segments WHERE run_id = ?1", [run.0])?;
    conn.execute("DELETE FROM transcript_runs WHERE id = ?1", [run.0])?;
    Ok(())
}

fn display_name(label: &str, name: Option<String>) -> String {
    name.unwrap_or_else(|| default_speaker_name(label))
}

fn display_color(label: &str, color: Option<String>) -> String {
    color.unwrap_or_else(|| default_speaker_color(label).to_owned())
}

/// Builds an FTS5 query: every whitespace-separated term must match, each as
/// a quoted prefix phrase. Terms without letters or digits are dropped.
fn fts_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| {
            let clean: String = t
                .chars()
                .filter(|c| *c != HIT_OPEN && *c != HIT_CLOSE)
                .collect();
            format!("\"{}\"*", clean.replace('"', "\"\""))
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" AND "))
}

/// Splits `snippet()` output (hits wrapped in [`HIT_OPEN`]/[`HIT_CLOSE`]) into parts.
fn snippet_parts(marked: &str) -> Vec<SnippetPart> {
    let mut parts: Vec<SnippetPart> = Vec::new();
    let mut cur = String::new();
    let mut hit = false;
    let flush = |cur: &mut String, hit: bool, parts: &mut Vec<SnippetPart>| {
        if !cur.is_empty() {
            parts.push(SnippetPart {
                text: std::mem::take(cur),
                hit,
            });
        }
    };
    for c in marked.chars() {
        match c {
            HIT_OPEN => {
                flush(&mut cur, hit, &mut parts);
                hit = true;
            }
            HIT_CLOSE => {
                flush(&mut cur, hit, &mut parts);
                hit = false;
            }
            c => cur.push(c),
        }
    }
    flush(&mut cur, hit, &mut parts);
    parts
}

fn speaker_views(conn: &Connection, run: RunId) -> StoreResult<Vec<SpeakerView>> {
    let mut stmt = conn.prepare(
        "SELECT sp.id, sp.channel, sp.engine_label, sp.display_name, sp.color, sp.merged_into,
                sp.needs_review, COUNT(s.id), COALESCE(SUM(s.end_ms - s.start_ms), 0)
         FROM speakers sp LEFT JOIN segments s ON s.speaker_id = sp.id
         WHERE sp.run_id = ?1 GROUP BY sp.id ORDER BY sp.id",
    )?;
    struct Row0 {
        id: SpeakerId,
        channel: Channel,
        label: String,
        name: Option<String>,
        color: Option<String>,
        merged_into: Option<SpeakerId>,
        needs_review: bool,
        count: u32,
        talk: i64,
    }
    let rows: Vec<Row0> = stmt
        .query_map([run.0], |r| {
            Ok(Row0 {
                id: SpeakerId(r.get(0)?),
                channel: parse_enum(r, 1)?,
                label: r.get(2)?,
                name: r.get(3)?,
                color: r.get(4)?,
                merged_into: r.get::<_, Option<i64>>(5)?.map(SpeakerId),
                needs_review: r.get(6)?,
                count: r.get(7)?,
                talk: r.get(8)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut child_totals: HashMap<SpeakerId, (u32, i64)> = HashMap::new();
    for r in &rows {
        if let Some(root) = r.merged_into {
            let e = child_totals.entry(root).or_default();
            e.0 += r.count;
            e.1 += r.talk;
        }
    }
    let mut views: Vec<SpeakerView> = rows
        .into_iter()
        .map(|r| {
            let (mut count, mut talk) = (r.count, r.talk);
            if r.merged_into.is_none() {
                if let Some((c, t)) = child_totals.get(&r.id) {
                    count += c;
                    talk += t;
                }
            }
            SpeakerView {
                id: r.id,
                channel: r.channel,
                name: display_name(&r.label, r.name.clone()),
                color: display_color(&r.label, r.color),
                engine_label: r.label,
                display_name: r.name,
                merged_into: r.merged_into,
                needs_review: r.needs_review,
                segment_count: count,
                talk_ms: talk,
            }
        })
        .collect();
    views.sort_by(|a, b| {
        (a.merged_into.is_some(), -a.talk_ms, a.id).cmp(&(
            b.merged_into.is_some(),
            -b.talk_ms,
            b.id,
        ))
    });
    Ok(views)
}

fn summary(conn: &Connection, m: Meeting) -> StoreResult<MeetingSummary> {
    let (speaker_count, preview) = match m.current_run_id {
        None => (0, String::new()),
        Some(run) => {
            // A speaker and their lines are of one run. From the lines, every
            // line of every meeting in the list would be read.
            let mut stmt = conn.prepare_cached(
                "SELECT COUNT(DISTINCT COALESCE(sp.merged_into, sp.id)) FROM speakers sp
                 WHERE sp.run_id = ?1
                   AND EXISTS (SELECT 1 FROM segments s WHERE s.speaker_id = sp.id)",
            )?;
            let count: u32 = stmt.query_row([run.0], |r| r.get(0))?;
            let mut stmt =
                conn.prepare_cached("SELECT text FROM segments WHERE run_id = ?1 ORDER BY seq")?;
            let mut rows = stmt.query([run.0])?;
            let mut preview = String::new();
            let mut chars = 0usize;
            while let Some(row) = rows.next()? {
                if chars >= PREVIEW_CHARS {
                    break;
                }
                let text: String = row.get(0)?;
                if !preview.is_empty() {
                    preview.push(' ');
                    chars += 1;
                }
                for c in text.chars() {
                    if chars >= PREVIEW_CHARS {
                        break;
                    }
                    preview.push(c);
                    chars += 1;
                }
            }
            (count, preview)
        }
    };
    Ok(MeetingSummary {
        id: m.id,
        uid: m.uid,
        title: m.title,
        source: m.source,
        status: m.status,
        started_at: m.started_at,
        duration_ms: m.duration_ms,
        speaker_count,
        preview,
        audio_keep: m.audio_keep,
        created_at: m.created_at,
    })
}

fn not_found_if_zero(n: usize, what: &'static str, id: i64) -> StoreResult<()> {
    if n == 0 {
        Err(StoreError::not_found(what, id))
    } else {
        Ok(())
    }
}

/// Validates a transcript like `MemoryStore` does.
fn validate_transcript(t: &NewTranscript) -> StoreResult<()> {
    let mut labels = HashSet::new();
    for s in &t.speakers {
        if !labels.insert((s.channel, s.engine_label.as_str())) {
            return Err(StoreError::Invalid(format!(
                "duplicate speaker {} on channel {}",
                s.engine_label, s.channel
            )));
        }
        if let Some(c) = &s.color {
            if !is_hex_color(c) {
                return Err(StoreError::Invalid(format!("bad colour {c:?}")));
            }
        }
    }
    for (i, seg) in t.segments.iter().enumerate() {
        if seg.speaker >= t.speakers.len() {
            return Err(StoreError::Invalid(format!(
                "segment {i} refers to speaker index {}",
                seg.speaker
            )));
        }
        if seg.end_ms < seg.start_ms {
            return Err(StoreError::Invalid(format!(
                "segment {i} ends before it starts"
            )));
        }
    }
    for (i, w) in t.words.iter().enumerate() {
        if w.segment >= t.segments.len() {
            return Err(StoreError::Invalid(format!(
                "word {i} refers to segment index {}",
                w.segment
            )));
        }
    }
    Ok(())
}

/// Writes a validated transcript into `run` (inside the caller's
/// transaction). With `reuse_speakers`, speaker rows the run already has
/// (from `live_speaker`) are used for matching `(channel, engine_label)`.
fn write_transcript(
    tx: &Transaction<'_>,
    run: RunId,
    meeting: MeetingId,
    t: &NewTranscript,
    reuse_speakers: bool,
) -> StoreResult<()> {
    let t = &*t.without_empty_lines();
    let mut speaker_ids = Vec::with_capacity(t.speakers.len());
    {
        let mut stmt = tx.prepare(
            "INSERT INTO speakers (run_id, meeting_id, channel, engine_label, display_name, color, needs_review)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut find = tx.prepare(
            "SELECT id FROM speakers WHERE run_id = ?1 AND channel = ?2 AND engine_label = ?3",
        )?;
        for s in &t.speakers {
            if reuse_speakers {
                let found: Option<i64> = find
                    .query_row(params![run.0, s.channel.as_str(), s.engine_label], |r| {
                        r.get(0)
                    })
                    .optional()?;
                if let Some(id) = found {
                    speaker_ids.push(id);
                    continue;
                }
            }
            stmt.execute(params![
                run.0,
                meeting.0,
                s.channel.as_str(),
                s.engine_label,
                s.display_name,
                s.color.as_ref().map(|c| c.to_ascii_lowercase()),
                s.needs_review
            ])?;
            speaker_ids.push(tx.last_insert_rowid());
        }
    }
    let mut segment_ids = Vec::with_capacity(t.segments.len());
    {
        let mut stmt = tx.prepare(
            "INSERT INTO segments (run_id, meeting_id, speaker_id, start_ms, end_ms, text, seq,
                channel)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for (i, s) in t.segments.iter().enumerate() {
            stmt.execute(params![
                run.0,
                meeting.0,
                speaker_ids[s.speaker],
                s.start_ms,
                s.end_ms,
                s.text,
                i as i64,
                s.channel.unwrap_or(t.speakers[s.speaker].channel).as_str()
            ])?;
            segment_ids.push(tx.last_insert_rowid());
        }
    }
    {
        let mut stmt = tx.prepare(
            "INSERT INTO words (segment_id, meeting_id, start_ms, end_ms, text, confidence, raw_label, margin, overlap, raw_text, ord)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        let mut line_len = vec![0i64; t.segments.len()];
        for w in &t.words {
            stmt.execute(params![
                segment_ids[w.segment],
                meeting.0,
                w.start_ms,
                w.end_ms,
                w.text,
                w.confidence.map(f64::from),
                w.raw_label,
                w.margin.map(f64::from),
                w.overlap,
                w.raw_text,
                line_len[w.segment]
            ])?;
            line_len[w.segment] += 1;
        }
    }
    Ok(())
}

fn run_has_segments(conn: &Connection, run: RunId) -> StoreResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM segments WHERE run_id = ?1)",
        [run.0],
        |r| r.get(0),
    )?)
}

fn run_has_transcript(conn: &Connection, run: RunId) -> StoreResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM speakers WHERE run_id = ?1)
             OR EXISTS(SELECT 1 FROM segments WHERE run_id = ?1)",
        [run.0],
        |r| r.get(0),
    )?)
}

impl Store for SqliteStore {
    fn list_meetings(&self) -> StoreResult<Vec<MeetingSummary>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEETING_COLS} FROM meetings ORDER BY started_at DESC, id DESC"
        ))?;
        let meetings = stmt
            .query_map([], meeting_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        meetings.into_iter().map(|m| summary(&conn, m)).collect()
    }

    fn get_meeting(&self, id: MeetingId) -> StoreResult<MeetingDetail> {
        let conn = self.lock()?;
        let meeting = get_meeting_row(&conn, id)?;
        let (current_run, speakers) = match meeting.current_run_id {
            Some(run) => (
                Some(get_run(&conn, run)?),
                commands::listed(speaker_views(&conn, run)?),
            ),
            None => (None, Vec::new()),
        };
        Ok(MeetingDetail {
            meeting,
            current_run,
            speakers,
        })
    }

    fn get_segments(
        &self,
        id: MeetingId,
        offset: u32,
        limit: u32,
    ) -> StoreResult<Vec<SegmentView>> {
        let conn = self.lock()?;
        meeting_exists(&conn, id)?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {LINE_VIEW_COLS}
             FROM meetings m
             JOIN segments s ON s.run_id = m.current_run_id
             {LINE_VIEW_SPEAKER}
             WHERE m.id = ?1 ORDER BY s.seq LIMIT ?2 OFFSET ?3"
        ))?;
        let rows = stmt
            .query_map(params![id.0, limit, offset], line_view_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn get_words(&self, id: MeetingId, from_ms: i64, to_ms: i64) -> StoreResult<Vec<Word>> {
        let conn = self.lock()?;
        meeting_exists(&conn, id)?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {WORD_COLS}
             FROM words w JOIN segments s ON s.id = w.segment_id
             JOIN meetings m ON m.id = s.meeting_id
             WHERE w.meeting_id = ?1 AND m.id = ?1 AND s.run_id = m.current_run_id
               AND w.end_ms > ?2 AND w.start_ms < ?3
             ORDER BY w.start_ms, w.id"
        ))?;
        let rows = stmt
            .query_map(params![id.0, from_ms, to_ms], word_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn search(&self, query: &str, limit: u32) -> StoreResult<Vec<SearchHit>> {
        let Some(fts) = fts_query(query) else {
            return Ok(Vec::new());
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT m.id, m.title, m.started_at, s.id, s.start_ms, r.engine_label, r.display_name,
                    snippet(segments_fts, 0, ?2, ?3, '…', ?4)
             FROM segments_fts
             JOIN segments s ON s.id = segments_fts.rowid
             JOIN meetings m ON m.id = s.meeting_id AND m.current_run_id = s.run_id
             JOIN speakers own ON own.id = s.speaker_id
             JOIN speakers r ON r.id = COALESCE(own.merged_into, own.id)
             WHERE segments_fts MATCH ?1
             ORDER BY bm25(segments_fts), m.started_at DESC, s.seq
             LIMIT ?5",
        )?;
        let rows = stmt
            .query_map(
                params![
                    fts,
                    HIT_OPEN.to_string(),
                    HIT_CLOSE.to_string(),
                    SNIPPET_TOKENS,
                    limit
                ],
                |r| {
                    let label: String = r.get(5)?;
                    let marked: String = r.get(7)?;
                    Ok(SearchHit {
                        meeting_id: MeetingId(r.get(0)?),
                        meeting_title: r.get(1)?,
                        meeting_started_at: r.get(2)?,
                        segment_id: SegmentId(r.get(3)?),
                        start_ms: r.get(4)?,
                        speaker_name: display_name(&label, r.get(6)?),
                        snippet: snippet_parts(&marked),
                    })
                },
            )
            .map_err(|e| StoreError::Invalid(format!("search: {e}")))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn list_audio_tracks(&self, id: MeetingId) -> StoreResult<Vec<AudioTrack>> {
        let conn = self.lock()?;
        meeting_exists(&conn, id)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {TRACK_COLS} FROM audio_tracks WHERE meeting_id = ?1 ORDER BY id"
        ))?;
        let rows = stmt
            .query_map([id.0], track_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn playback_track(&self, id: MeetingId) -> StoreResult<Option<AudioTrack>> {
        let source = get_meeting_row(&*self.lock()?, id)?.source;
        Ok(pick_playback_track(source, &self.list_audio_tracks(id)?))
    }

    fn rename_speaker(
        &self,
        id: SpeakerId,
        name: &str,
        anchor_segment: Option<SegmentId>,
    ) -> StoreResult<()> {
        self.transact(|b| commands::rename(b, id, name, Anchor::from(anchor_segment)))
    }

    fn rename_speaker_at(
        &self,
        id: SpeakerId,
        name: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> StoreResult<()> {
        self.transact(|b| commands::rename(b, id, name, Anchor::Time(start_ms, end_ms)))
    }

    fn set_speaker_color(&self, id: SpeakerId, color: &str) -> StoreResult<()> {
        self.transact(|b| commands::recolour(b, id, color))
    }

    fn merge_speakers(&self, from: SpeakerId, into: SpeakerId) -> StoreResult<()> {
        self.transact(|b| commands::merge(b, from, into))
    }

    fn unmerge_speaker(&self, id: SpeakerId) -> StoreResult<()> {
        self.transact(|b| commands::unmerge(b, id))
    }

    fn mark_reviewed(&self, id: SpeakerId) -> StoreResult<()> {
        self.transact(|b| commands::reviewed(b, id))
    }

    fn reassign_segment(&self, segment: SegmentId, to: SpeakerId) -> StoreResult<()> {
        self.transact(|b| commands::reassign(b, segment, to))
    }

    fn split_segment(&self, segment: SegmentId, at_word: WordId) -> StoreResult<SegmentId> {
        self.transact(|b| commands::split(b, segment, at_word))
    }

    fn set_meeting_title(&self, id: MeetingId, title: &str) -> StoreResult<()> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE meetings SET title = ?2, updated_at = ?3 WHERE id = ?1",
            params![id.0, title.trim(), now_ms()],
        )?;
        not_found_if_zero(n, "meeting", id.0)
    }

    fn set_audio_keep(&self, id: MeetingId, keep: bool) -> StoreResult<()> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE meetings SET audio_keep = ?2, updated_at = ?3 WHERE id = ?1",
            params![id.0, keep, now_ms()],
        )?;
        not_found_if_zero(n, "meeting", id.0)
    }

    fn delete_meeting(&self, id: MeetingId) -> StoreResult<()> {
        let uid = {
            let mut conn = self.lock()?;
            let tx = conn.transaction()?;
            let uid = get_meeting_row(&tx, id)?.uid;
            // Segments first: `segments.speaker_id` has no ON DELETE action, so
            // deleting them explicitly keeps the cascade order irrelevant.
            tx.execute("DELETE FROM segments WHERE meeting_id = ?1", [id.0])?;
            tx.execute("DELETE FROM meetings WHERE id = ?1", [id.0])?;
            tx.commit()?;
            uid
        };
        if let Some(dir) = self.audio_dir(&uid) {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(StoreError::Backend(format!(
                        "meeting deleted but its audio folder {} was not: {e}",
                        dir.display()
                    )))
                }
            }
        }
        Ok(())
    }

    fn get_settings(&self) -> StoreResult<Settings> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT key, value FROM settings ORDER BY key")?;
        let map = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(Settings(map))
    }

    fn set_setting(&self, key: &str, value: &str) -> StoreResult<()> {
        if key.trim().is_empty() {
            return Err(StoreError::Invalid("setting key must not be empty".into()));
        }
        self.lock()?.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    fn remove_setting(&self, key: &str) -> StoreResult<()> {
        if key.trim().is_empty() {
            return Err(StoreError::Invalid("setting key must not be empty".into()));
        }
        self.lock()?
            .execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }

    fn list_model_files(&self) -> StoreResult<Vec<ModelFile>> {
        list_model_files(&*self.lock()?)
    }

    fn sync_model_files(
        &self,
        found: &[ScannedModelFile],
        now_ms: i64,
    ) -> StoreResult<Vec<ModelFile>> {
        let seen: HashSet<&str> = found.iter().map(|f| f.path.as_str()).collect();
        if seen.len() != found.len() {
            return Err(StoreError::Invalid("duplicate path in scan".into()));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        {
            let mut update = tx.prepare(
                "UPDATE model_files SET role = ?2, architecture = ?3, display_name = ?4, quant = ?5,
                    size_bytes = ?6, sha256 = ?7, source = ?8, capabilities = ?9, manifest_name = ?10,
                    last_seen_at = ?11, missing = 0
                 WHERE path = ?1",
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO model_files (path, role, architecture, display_name, quant, size_bytes,
                    sha256, source, capabilities, manifest_name, first_seen_at, last_seen_at, missing)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, 0)",
            )?;
            for f in found {
                let caps = to_json(&f.capabilities)?;
                let values = params![
                    f.path,
                    f.role.as_str(),
                    f.architecture,
                    f.display_name,
                    f.quant,
                    f.size_bytes,
                    f.sha256,
                    f.source.as_str(),
                    caps,
                    f.manifest_name,
                    now_ms
                ];
                if update.execute(values)? == 0 {
                    insert.execute(values)?;
                }
            }
            let mut all = tx.prepare("SELECT id, path FROM model_files")?;
            let rows: Vec<(i64, String)> = all
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let mut mark = tx.prepare("UPDATE model_files SET missing = 1 WHERE id = ?1")?;
            for (id, path) in rows {
                if !seen.contains(path.as_str()) {
                    mark.execute([id])?;
                }
            }
        }
        let files = list_model_files(&tx)?;
        tx.commit()?;
        Ok(files)
    }

    fn create_meeting(&self, new: NewMeeting) -> StoreResult<Meeting> {
        let mut conn = self.lock()?;
        let now = now_ms();
        let tx = conn.transaction()?;
        let id = take_id(&tx, "next_meeting_id", "meetings")?;
        tx.execute(
            "INSERT INTO meetings (id, uid, title, source, source_path, language, diarize_mic,
                started_at, status, audio_keep, created_at, updated_at)
             VALUES (?10, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9)",
            params![
                new_id(),
                new.title,
                new.source.as_str(),
                new.source_path,
                new.language,
                new.diarize_mic,
                new.started_at,
                new.status.as_str(),
                now,
                id
            ],
        )?;
        let meeting = get_meeting_row(&tx, MeetingId(id))?;
        tx.commit()?;
        Ok(meeting)
    }

    fn set_meeting_status(&self, id: MeetingId, status: MeetingStatus) -> StoreResult<()> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE meetings SET status = ?2, updated_at = ?3 WHERE id = ?1",
            params![id.0, status.as_str(), now_ms()],
        )?;
        not_found_if_zero(n, "meeting", id.0)
    }

    fn finish_meeting(&self, id: MeetingId, ended_at: i64, duration_ms: i64) -> StoreResult<()> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE meetings SET ended_at = ?2, duration_ms = ?3, updated_at = ?4 WHERE id = ?1",
            params![id.0, ended_at, duration_ms, now_ms()],
        )?;
        not_found_if_zero(n, "meeting", id.0)
    }

    fn add_audio_track(&self, track: NewAudioTrack) -> StoreResult<AudioTrack> {
        let conn = self.lock()?;
        meeting_exists(&conn, track.meeting_id)?;
        conn.execute(
            "INSERT INTO audio_tracks (meeting_id, channel, path, format, sample_rate, channels,
                duration_ms, size_bytes, channel_frames)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                track.meeting_id.0,
                track.channel.as_str(),
                track.path,
                track.format.as_str(),
                track.sample_rate,
                track.channels,
                track.duration_ms,
                track.size_bytes,
                track
                    .channel_frames
                    .as_ref()
                    .map(|f| serde_json::json!(f).to_string())
            ],
        )?;
        let id = conn.last_insert_rowid();
        Ok(conn.query_row(
            &format!("SELECT {TRACK_COLS} FROM audio_tracks WHERE id = ?1"),
            [id],
            track_from_row,
        )?)
    }

    fn create_run(
        &self,
        meeting: MeetingId,
        kind: RunKind,
        engine_info: serde_json::Value,
    ) -> StoreResult<TranscriptRun> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        meeting_exists(&tx, meeting)?;
        let id = take_id(&tx, "next_run_id", "transcript_runs")?;
        tx.execute(
            "INSERT INTO transcript_runs (id, meeting_id, kind, engine_info, started_at, status)
             VALUES (?5, ?1, ?2, ?3, ?4, 'running')",
            params![
                meeting.0,
                kind.as_str(),
                to_json(&engine_info)?,
                now_ms(),
                id
            ],
        )?;
        let run = get_run(&tx, RunId(id))?;
        tx.commit()?;
        Ok(run)
    }

    fn insert_transcript(&self, run: RunId, transcript: &NewTranscript) -> StoreResult<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let meeting = get_run(&tx, run)?.meeting_id;
        if run_has_transcript(&tx, run)? {
            return Err(StoreError::Conflict(format!(
                "run {run} already has a transcript"
            )));
        }
        validate_transcript(transcript)?;
        write_transcript(&tx, run, meeting, transcript, false)?;
        tx.commit()?;
        Ok(())
    }

    fn finish_run(&self, run: RunId, status: RunStatus) -> StoreResult<()> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE transcript_runs SET status = ?2, finished_at = ?3 WHERE id = ?1",
            params![run.0, status.as_str(), now_ms()],
        )?;
        not_found_if_zero(n, "run", run.0)
    }

    fn set_current_run(&self, meeting: MeetingId, run: RunId) -> StoreResult<()> {
        self.activate(meeting, run, Expect::Anything).map(|_| ())
    }
}

fn list_model_files(conn: &Connection) -> StoreResult<Vec<ModelFile>> {
    let mut stmt = conn.prepare(&format!("SELECT {MODEL_COLS} FROM model_files"))?;
    let mut files = stmt
        .query_map([], model_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    files.sort_by(|a, b| (a.role, &a.display_name, a.id).cmp(&(b.role, &b.display_name, b.id)));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corrections::format::{payload_from_json, FormatError};
    use crate::punct::fixture::FixturePunctuator;
    use crate::punct::{rebuild_run, PunctSource, RebuildWhy, WordLabel};
    use crate::store::commands_tests::old_move as move_line;
    use crate::store::corrections::{check_accounts, EditRow};
    use crate::store::{NewSegment, NewSpeaker, NewWord, NotShown, Operation};
    use crate::types::{AudioFormat, EditState, ReassignTarget, Source, TrackChannel};

    /// Another program writes at the same moment: every write waits for it.
    #[test]
    fn a_write_waits_for_another_program() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diarist.db");
        let s = SqliteStore::open(&path).unwrap();
        let m = meeting(&s, "Waits").id;
        let live = s.create_run(m, RunKind::Live, serde_json::json!({}));
        let live = live.unwrap().id;
        let file = s.create_run(m, RunKind::File, serde_json::json!({}));
        let file = file.unwrap().id;
        let opts = SegmentOptions::default();
        let writes: [(&str, &dyn Fn() -> StoreResult<()>); 9] = [
            ("a speaker", &|| {
                s.live_speaker(live, Channel::Mic, "me").map(drop)
            }),
            ("the live run", &|| s.materialise_live_run(live, &opts)),
            ("a transcript", &|| {
                s.insert_transcript(file, &transcript(&["one two"]))
            }),
            ("anchors", &|| s.add_clock_anchors(&[])),
            ("models", &|| s.sync_model_files(&[], 0).map(drop)),
            ("a switch", &|| s.set_current_run(m, file)),
            ("a new meeting", &|| {
                meeting(&s, "Other");
                Ok(())
            }),
            ("no run", &|| s.delete_run(live)),
            ("no meeting", &|| s.delete_meeting(m)),
        ];
        for (what, write) in writes {
            let other = Connection::open(&path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            let done = std::thread::scope(|t| {
                t.spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    other.execute_batch("ROLLBACK").unwrap();
                });
                write()
            });
            assert_eq!(done, Ok(()), "{what}");
        }
    }

    /// Shows `run` while `expected` is shown; whether it was.
    fn switch_if(s: &SqliteStore, m: MeetingId, expected: RunId, run: RunId) -> StoreResult<bool> {
        let done = s.activate(m, run, Expect::Run(expected))?;
        Ok(matches!(done, Activation::Shown(_)))
    }

    fn meeting(store: &SqliteStore, title: &str) -> Meeting {
        store
            .create_meeting(NewMeeting {
                title: title.into(),
                source: Source::File,
                source_path: None,
                language: "fr".into(),
                diarize_mic: false,
                started_at: 1_700_000_000_000,
                status: MeetingStatus::Done,
            })
            .unwrap()
    }

    /// One speaker, one segment per text, words split on spaces.
    fn transcript(texts: &[&str]) -> NewTranscript {
        let mut t = NewTranscript {
            speakers: vec![NewSpeaker {
                channel: Channel::Source,
                engine_label: "spk_0".into(),
                display_name: None,
                color: None,
                needs_review: false,
            }],
            ..Default::default()
        };
        for (i, text) in texts.iter().enumerate() {
            let start = i as i64 * 10_000;
            t.segments.push(NewSegment {
                speaker: 0,
                channel: None,
                start_ms: start,
                end_ms: start + 5_000,
                text: (*text).into(),
            });
            for (k, w) in text.split(' ').enumerate() {
                t.words.push(NewWord {
                    segment: i,
                    start_ms: start + k as i64 * 400,
                    end_ms: start + k as i64 * 400 + 300,
                    text: w.into(),
                    confidence: None,
                    raw_label: Some("spk_0".into()),
                    margin: None,
                    overlap: false,
                    raw_text: None,
                });
            }
        }
        t
    }

    fn current(store: &SqliteStore, m: MeetingId, texts: &[&str]) -> RunId {
        let run = store
            .create_run(m, RunKind::File, serde_json::json!({}))
            .unwrap();
        store.insert_transcript(run.id, &transcript(texts)).unwrap();
        store.set_current_run(m, run.id).unwrap();
        run.id
    }

    /// Gives the first line of `run` to the run's first speaker, as a move
    /// that has only its times. Returns the id of its edit.
    fn move_first_line(store: &SqliteStore, run: RunId) -> i64 {
        let line = store.run_segments(run).unwrap()[0].id;
        let to = store.run_speakers(run).unwrap()[0].id;
        store.transact(|b| move_line(b, line, to)).unwrap()
    }

    /// The moves of a meeting that have only their times.
    fn old_moves(store: &SqliteStore, m: MeetingId) -> Vec<EditRow> {
        let is_old = |e: &EditRow| payload_from_json(&e.payload) == Err(FormatError::NoVersion);
        let edits = store.transact(|b| b.edits(m)).unwrap().into_iter();
        edits.filter(is_old).collect()
    }

    fn fts_rows(store: &SqliteStore) -> (i64, i64) {
        let conn = store.lock().unwrap();
        let docs: i64 = conn
            .query_row("SELECT COUNT(*) FROM segments_fts_docsize", [], |r| {
                r.get(0)
            })
            .unwrap();
        let segs: i64 = conn
            .query_row("SELECT COUNT(*) FROM segments", [], |r| r.get(0))
            .unwrap();
        (docs, segs)
    }

    fn integrity_ok(store: &SqliteStore) {
        store
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO segments_fts(segments_fts, rank) VALUES ('integrity-check', 1)",
                [],
            )
            .unwrap();
    }

    /// Nothing broken in the file, no row that points nowhere.
    fn assert_sound(conn: &Connection) {
        let sound: (String, i64) = conn
            .query_row(
                "SELECT (SELECT integrity_check FROM pragma_integrity_check),
                        (SELECT COUNT(*) FROM pragma_foreign_key_check)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sound, ("ok".to_owned(), 0));
    }

    // ---- databases of older versions ----------------------------------------
    // Written with plain SQL that names its columns: today's store may write
    // columns an old schema does not have. The columns named here are in
    // every schema.

    /// A new database file at schema `n` as the app of that version left it:
    /// the first `n` migrations, nothing undone. Drop the connection before
    /// opening the store on the file.
    fn database_at(db: &Path, n: usize) -> Connection {
        let mut conn = Connection::open(db).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let _mode: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        for (i, (_, sql)) in MIGRATIONS[..n].iter().enumerate() {
            let tx = conn.transaction().unwrap();
            tx.execute_batch(sql).unwrap();
            tx.pragma_update(None, "user_version", (i + 1) as u32)
                .unwrap();
            tx.commit().unwrap();
        }
        conn
    }

    /// Runs `sql`, which must write exactly one row.
    fn one_row(conn: &Connection, sql: &str, params: impl rusqlite::Params) {
        assert_eq!(conn.execute(sql, params).unwrap(), 1, "{sql}");
    }

    fn old_meeting(conn: &Connection, id: i64, source: &str, title: &str) {
        let started_at = 1_790_000_000_000 + id * 3_600_000;
        one_row(
            conn,
            "INSERT INTO meetings (id, uid, title, source, language, started_at, ended_at,
                duration_ms, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'en', ?5, ?5 + 70000, 70000, 'done', ?5, ?5)",
            params![id, new_id(), title, source, started_at],
        );
    }

    fn old_run(conn: &Connection, id: i64, meeting: i64, kind: &str) {
        one_row(
            conn,
            "INSERT INTO transcript_runs (id, meeting_id, kind, engine_info, started_at,
                finished_at, status)
             VALUES (?1, ?2, ?3, '{}', ?1, ?1 + 1, 'done')",
            params![id, meeting, kind],
        );
    }

    fn old_speaker(
        conn: &Connection,
        id: i64,
        run: i64,
        channel: &str,
        label: &str,
        name: Option<&str>,
    ) {
        one_row(
            conn,
            "INSERT INTO speakers (id, run_id, meeting_id, channel, engine_label, display_name)
             SELECT ?1, id, meeting_id, ?3, ?4, ?5 FROM transcript_runs WHERE id = ?2",
            params![id, run, channel, label, name],
        );
    }

    /// A line of `speaker`, one word a second, each 900 ms long.
    fn old_line(conn: &Connection, id: i64, speaker: i64, seq: i64, start_ms: i64, text: &str) {
        let words: Vec<&str> = text.split(' ').collect();
        let end_ms = start_ms + words.len() as i64 * 1_000 - 100;
        one_row(
            conn,
            "INSERT INTO segments (id, run_id, meeting_id, speaker_id, start_ms, end_ms, text, seq)
             SELECT ?1, run_id, meeting_id, id, ?3, ?4, ?5, ?6 FROM speakers WHERE id = ?2",
            params![id, speaker, start_ms, end_ms, text, seq],
        );
        for (k, word) in words.iter().enumerate() {
            let start_ms = start_ms + k as i64 * 1_000;
            one_row(
                conn,
                "INSERT INTO words (segment_id, meeting_id, start_ms, end_ms, text, raw_label)
                 SELECT ?1, meeting_id, ?3, ?3 + 900, ?4, NULLIF(engine_label, 'me')
                 FROM speakers WHERE id = ?2",
                params![id, speaker, start_ms, word],
            );
        }
    }

    fn old_show(conn: &Connection, meeting: i64, run: i64) {
        one_row(
            conn,
            "UPDATE meetings SET current_run_id = ?2 WHERE id = ?1",
            [meeting, run],
        );
    }

    /// An imported meeting with one line, shown. The ids of its run, speaker
    /// and line are the meeting's.
    fn old_import(conn: &Connection, id: i64, title: &str, text: &str) {
        old_meeting(conn, id, "file", title);
        old_run(conn, id, id, "file");
        old_speaker(conn, id, id, "source", "spk_0", None);
        old_line(conn, id, id, 0, 0, text);
        old_show(conn, id, id);
    }

    /// The ids handed out next, since schema 2.
    fn old_counters(conn: &Connection, next_meeting: i64, next_run: i64) {
        for (key, value) in [("next_meeting_id", next_meeting), ("next_run_id", next_run)] {
            one_row(
                conn,
                "UPDATE counters SET value = ?2 WHERE key = ?1",
                params![key, value],
            );
        }
    }

    /// A line given to the speaker `to`, up to schema 5: the edit has the
    /// line's times, the channel of the speaker it had until then, and the
    /// target's name and label of that moment.
    fn old_move(conn: &Connection, line: i64, to: i64) {
        one_row(
            conn,
            "INSERT INTO edits (meeting_id, kind, channel, start_ms, end_ms, payload, created_at)
             SELECT s.meeting_id, 'reassign', had.channel, s.start_ms, s.end_ms,
                json_object('to_display_name', root.display_name,
                            'to_engine_label', root.engine_label),
                1791000000000 + (SELECT COUNT(*) FROM edits)
             FROM segments s
             JOIN speakers had ON had.id = s.speaker_id
             JOIN speakers target ON target.id = ?2
             JOIN speakers root ON root.id = COALESCE(target.merged_into, target.id)
             WHERE s.id = ?1",
            [line, to],
        );
        one_row(
            conn,
            "UPDATE segments SET speaker_id = ?2 WHERE id = ?1",
            [line, to],
        );
    }

    /// Every row of every table, read without the store. Text and blobs are
    /// compared as they are.
    fn every_row(conn: &Connection) -> Vec<String> {
        let mut tables = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .unwrap();
        let tables = tables.query_map([], |r| r.get(0)).unwrap();
        let tables: Vec<String> = tables.collect::<Result<_, _>>().unwrap();
        let mut out = Vec::new();
        for table in tables {
            let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let n = stmt.column_count();
            let rows = stmt.query_map([], |r| {
                let values: Vec<rusqlite::types::Value> =
                    (0..n).map(|i| r.get(i)).collect::<Result<_, _>>()?;
                Ok(format!("{table} {values:?}"))
            });
            out.extend(rows.unwrap().map(Result::unwrap));
        }
        out
    }

    /// The lines whose recorded channel is written down, by id.
    fn recorded_channels(conn: &Connection) -> Vec<(i64, String)> {
        let mut stmt = conn
            .prepare("SELECT id, channel FROM segments WHERE channel IS NOT NULL ORDER BY id")
            .unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)));
        rows.unwrap().map(Result::unwrap).collect()
    }

    /// Two recorded meetings with corrections by hand, as the app of schema
    /// 5 left them, in a database from [`database_at`]. The ids are fixed, so
    /// that a test can name a row. The live words come 150 ms later than the
    /// post-pass's and have no marks.
    ///
    /// Meeting 1, "Budget", shows its post-pass (run 2) and kept the live run
    /// (1). On run 2 the user named and coloured Anna, merged a second label
    /// into her, cleared the name "Visitor", moved two lines recorded on the
    /// mic to speakers of the loopback (the second one twice, first to the
    /// wrong person), and split a line where the segmenter would not.
    ///
    /// Meeting 2, "Interview", has two people at the mic, a live run (3) and
    /// a post-pass (4). It showed a copy with the echo words restored (5), on
    /// which the echo of Dan's line went from one person at the mic to the
    /// other. That run is deleted, so no transcript is shown, and the times of
    /// the move are now those of a line it never touched: Dan's own, on run 4.
    fn schema_5_meetings(conn: &Connection) {
        const DAN: &str = "thank you for the invitation";
        let unmarked = |text: &str| text.to_lowercase().replace([',', '.', '?'], "");

        old_meeting(conn, 1, "live", "Budget");
        old_run(conn, 1, 1, "live");
        old_run(conn, 2, 1, "post_pass");
        for (id, run, channel, label, name) in [
            (1, 1, "mic", "me", None),
            (2, 1, "loopback", "spk_0", Some("Anna")),
            (3, 1, "loopback", "spk_1", Some("Bob")),
            (4, 1, "loopback", "spk_2", Some("Visitor")),
            // The post-pass counts Anna and Bob the other way round.
            (5, 2, "mic", "me", None),
            (6, 2, "loopback", "spk_0", Some("Bob")),
            (7, 2, "loopback", "spk_1", Some("Anna")),
            (8, 2, "loopback", "spk_2", None), // was "Visitor"
            (9, 2, "loopback", "spk_3", None),
        ] {
            old_speaker(conn, id, run, channel, label, name);
        }
        // (start on the post-pass, speaker on the live run, on the post-pass)
        for (i, (start, live, post, text)) in [
            (0, 2, 7, "Good morning, let us start with the budget."),
            (12_000, 1, 5, "The travel costs are too low."),
            (19_000, 3, 6, "We had to pay more for the hotels this year."),
            (31_000, 2, 7, "We take ten percent more. Who notes it down?"),
            (42_000, 1, 5, "Happy to do that by Friday."),
            (50_000, 1, 5, "The printer is broken again."),
            (56_000, 4, 8, "Could someone look at it?"),
            (62_000, 2, 9, "Let us do that after lunch."),
        ]
        .into_iter()
        .enumerate()
        {
            let i = i as i64;
            old_line(conn, 1 + i, live, i, start + 150, &unmarked(text));
            old_line(conn, 9 + i, post, i, start, text);
        }
        old_show(conn, 1, 2);
        conn.execute_batch(
            "-- Anna was named while recording, from her first line.
             UPDATE speakers SET name_anchor_start_ms = 150, name_anchor_end_ms = 8050
               WHERE id = 2;
             UPDATE speakers SET name_anchor_start_ms = 0, name_anchor_end_ms = 7900,
               color = '#c0392b' WHERE id = 7;
             UPDATE speakers SET merged_into = 7, needs_review = 1 WHERE id = 9;",
        )
        .unwrap();
        old_move(conn, 10, 6);
        old_move(conn, 14, 7);
        old_move(conn, 14, 6);
        // The split, before "Who": only the rows of the line tell of it.
        conn.execute_batch(
            "UPDATE segments SET seq = seq + 1 WHERE run_id = 2 AND seq > 3;
             INSERT INTO segments (id, run_id, meeting_id, speaker_id, start_ms, end_ms, text, seq)
               SELECT 17, run_id, meeting_id, speaker_id, 36000, end_ms, 'Who notes it down?', 4
               FROM segments WHERE id = 12;
             UPDATE words SET segment_id = 17 WHERE segment_id = 12 AND start_ms >= 36000;
             UPDATE segments SET end_ms = 35900, text = 'We take ten percent more.'
               WHERE id = 12;",
        )
        .unwrap();

        old_meeting(conn, 2, "live", "Interview");
        for (run, kind) in [(3, "live"), (4, "post_pass"), (5, "post_pass")] {
            old_run(conn, run, 2, kind);
            // Speakers 10 to 18 and lines 18 to 26, three for each run.
            let (speaker, line) = (3 * run + 1, 3 * run + 9);
            old_speaker(conn, speaker, run, "mic", "spk_0", Some("Carol"));
            old_speaker(conn, speaker + 1, run, "mic", "spk_1", None);
            old_speaker(conn, speaker + 2, run, "loopback", "spk_0", Some("Dan"));
            let late = if run == 3 { 150 } else { 0 };
            old_line(conn, line, speaker, 0, late, "welcome to the interview");
            old_line(conn, line + 1, speaker + 2, 1, 6_000 + late, DAN);
            old_line(conn, line + 2, speaker + 1, 2, 12_000 + late, "and why us");
        }
        old_line(conn, 27, 16, 3, 6_000, DAN);
        old_show(conn, 2, 5);
        old_move(conn, 27, 17);
        conn.execute_batch(
            "UPDATE meetings SET diarize_mic = 1 WHERE id = 2;
             UPDATE transcript_runs
               SET engine_info = json_object('punctuation',
                  json_object('applied', json('true'), 'reason', 'ok'))
               WHERE id = 2;
             UPDATE words SET raw_text = lower(rtrim(text, '.,?'))
               WHERE text <> lower(rtrim(text, '.,?'));
             INSERT INTO live_utterances (run_id, channel, utt, rev, start_ms, end_ms, raw_label,
                words_json)
               SELECT s.run_id, sp.channel, s.seq, 0, s.start_ms, s.end_ms,
                  NULLIF(sp.engine_label, 'me'),
                  (SELECT json_group_array(json_object('t0', w.start_ms, 't1', w.end_ms,
                      'text', w.text, 'spk', w.raw_label) ORDER BY w.id)
                   FROM words w WHERE w.segment_id = s.id)
               FROM segments s
               JOIN speakers sp ON sp.id = s.speaker_id
               JOIN transcript_runs r ON r.id = s.run_id AND r.kind = 'live';
             DELETE FROM segments WHERE run_id = 5;
             DELETE FROM transcript_runs WHERE id = 5;",
        )
        .unwrap();
        old_counters(conn, 3, 6);
    }

    /// The lines of the first of the [`schema_5_meetings`].
    fn assert_schema_5_shown(store: &SqliteStore) {
        // The moved lines are Bob's, the merged label's is
        // Anna's, the cleared name is the default again.
        let lines = store.get_segments(MeetingId(1), 0, 100).unwrap();
        let shown: Vec<String> = lines
            .iter()
            .map(|l| {
                let (id, name) = (l.id, &l.speaker_name);
                format!("{id} {}-{} {name}: {}", l.start_ms, l.end_ms, l.text)
            })
            .collect();
        assert_eq!(
            shown,
            [
                "9 0-7900 Anna: Good morning, let us start with the budget.",
                "10 12000-17900 Bob: The travel costs are too low.",
                "11 19000-28900 Bob: We had to pay more for the hotels this year.",
                "12 31000-35900 Anna: We take ten percent more.",
                "17 36000-39900 Anna: Who notes it down?",
                "13 42000-47900 Me: Happy to do that by Friday.",
                "14 50000-54900 Bob: The printer is broken again.",
                "15 56000-60900 Speaker 3: Could someone look at it?",
                "16 62000-67900 Anna: Let us do that after lunch.",
            ]
        );
        assert!(lines.iter().enumerate().all(|(i, l)| l.seq == i as i64));
        assert_eq!(lines[0].speaker_color, "#c0392b");
    }

    /// What [`schema_5_meetings`] shows, whatever schema the store has
    /// brought the file to since.
    fn assert_schema_5_meetings(store: &SqliteStore) {
        assert_schema_5_shown(store);
        let (budget, interview) = (MeetingId(1), MeetingId(2));
        let meetings = store.list_meetings().unwrap();
        let meetings: Vec<(&str, u32)> = meetings
            .iter()
            .map(|m| (m.title.as_str(), m.speaker_count))
            .collect();
        assert_eq!(meetings, [("Interview", 0), ("Budget", 4)]);

        let lines = store.get_segments(budget, 0, 100).unwrap();
        // Every line is its words, and the model's text is behind them.
        let words = store.get_words(budget, i64::MIN, i64::MAX).unwrap();
        for l in &lines {
            let own = words.iter().filter(|w| w.segment_id == l.id);
            let own: Vec<&str> = own.map(|w| w.text.as_str()).collect();
            assert_eq!(own.join(" "), l.text);
        }
        let first: Vec<(&str, Option<&str>)> = words[..3]
            .iter()
            .map(|w| (w.text.as_str(), w.raw_text.as_deref()))
            .collect();
        assert_eq!(
            first,
            [
                ("Good", Some("good")),
                ("morning,", Some("morning")),
                ("let", None)
            ]
        );

        let speakers = store.run_speakers(RunId(2)).unwrap();
        let anna = &speakers[2];
        assert_eq!(anna.display_name.as_deref(), Some("Anna"));
        assert_eq!(
            (anna.name_anchor_start_ms, anna.name_anchor_end_ms),
            (Some(0), Some(7_900))
        );
        assert_eq!(speakers[3].display_name, None);
        assert_eq!(speakers[4].merged_into, Some(anna.id));
        assert!(speakers[4].needs_review);

        // The live run has the name that was cleared later, and its words.
        let live = store.run_speakers(RunId(1)).unwrap();
        assert_eq!(live[3].display_name.as_deref(), Some("Visitor"));
        let live_words = store.run_words(RunId(1)).unwrap();
        assert_eq!(live_words.len(), words.len());
        assert!(live_words
            .iter()
            .zip(&words)
            .all(|(l, w)| l.text == w.asr_text() && l.start_ms == w.start_ms + 150));
        let utterances = store.list_live_utterances(RunId(1)).unwrap();
        assert_eq!(utterances.len(), 8);
        assert_eq!(
            utterances.iter().map(|u| u.words.len()).sum::<usize>(),
            words.len()
        );
        assert_eq!(utterances[1].words[1].text, "travel");
        assert_eq!(utterances[1].words[1].spk, None);

        let moves = |m| -> Vec<String> {
            let edits = old_moves(store, m).into_iter();
            edits
                .map(|e| {
                    let to: ReassignTarget = serde_json::from_str(&e.payload).unwrap();
                    let name = to.to_display_name.unwrap_or("nobody".into());
                    let label = to.to_engine_label.unwrap();
                    let (start, end) = (e.start_ms, e.end_ms);
                    format!("{start}-{end} to {name} ({label})")
                })
                .collect()
        };
        assert_eq!(
            moves(budget),
            [
                "12000-17900 to Bob (spk_0)",
                "50000-54900 to Anna (spk_1)",
                "50000-54900 to Bob (spk_0)",
            ]
        );
        assert_eq!(moves(interview), ["6000-10900 to nobody (spk_1)"]);

        // The second meeting shows nothing and still has its other runs.
        let detail = store.get_meeting(interview).unwrap();
        assert!(detail.current_run.is_none() && detail.meeting.diarize_mic);
        assert!(store.get_segments(interview, 0, 100).unwrap().is_empty());
        let runs = |m| -> Vec<(i64, RunKind)> {
            let runs = store.list_runs(m).unwrap();
            runs.iter().map(|r| (r.id.0, r.kind)).collect()
        };
        assert_eq!(runs(budget), [(1, RunKind::Live), (2, RunKind::PostPass)]);
        assert_eq!(
            runs(interview),
            [(3, RunKind::Live), (4, RunKind::PostPass)]
        );
        assert_eq!(store.run_segments(RunId(4)).unwrap().len(), 3);

        let hits = store.search("printer", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].speaker_name, "Bob");
        assert!(store.search("invitation", 10).unwrap().is_empty());
        integrity_ok(store);
    }

    #[test]
    fn migration_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db").join("diarist.db");
        {
            let store = SqliteStore::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len() as u32);
            assert_eq!(store.migrate().unwrap(), MIGRATIONS.len() as u32);
            meeting(&store, "kept");
            let mode: String = store
                .lock()
                .unwrap()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode.to_lowercase(), "wal");
            let fk: i64 = store
                .lock()
                .unwrap()
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap();
            assert_eq!(fk, 1);
        }
        // Reopening applies nothing and keeps the data.
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len() as u32);
        assert_eq!(store.list_meetings().unwrap().len(), 1);
        assert_eq!(
            store.audio_dir("X"),
            Some(path.parent().unwrap().join("audio").join("X"))
        );
    }

    #[test]
    fn refuses_a_newer_schema() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        assert!(matches!(migrate(&mut conn), Err(StoreError::Backend(_))));
    }

    #[test]
    fn fts_ignores_diacritics_and_case() {
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Réunion");
        current(
            &store,
            m.id,
            &["Le café est fermé aujourd'hui", "Nothing to see"],
        );
        for q in ["cafe", "CAFÉ", "ferme", "fermé café", "caf"] {
            let hits = store.search(q, 10).unwrap();
            assert_eq!(hits.len(), 1, "query {q:?}");
            let marked: Vec<&str> = hits[0]
                .snippet
                .iter()
                .filter(|p| p.hit)
                .map(|p| p.text.as_str())
                .collect();
            assert!(!marked.is_empty(), "no hit parts for {q:?}");
            let joined: String = hits[0].snippet.iter().map(|p| p.text.as_str()).collect();
            assert_eq!(joined, "Le café est fermé aujourd'hui");
        }
        assert!(store.search("\"", 10).unwrap().is_empty());
        assert!(store.search("cafe zzz", 10).unwrap().is_empty());
        // A quote inside a term cannot break the query syntax.
        assert!(store.search("caf\"e", 10).unwrap().is_empty());
    }

    #[test]
    fn delete_leaves_no_fts_orphans_and_removes_audio() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("diarist.db")).unwrap();
        let a = meeting(&store, "A");
        let b = meeting(&store, "B");
        let run_a = current(&store, a.id, &["alpha one", "alpha two"]);
        let run_b = current(&store, b.id, &["beta one"]);
        // A second, non-current run on B.
        let run2 = store
            .create_run(b.id, RunKind::Rediarize, serde_json::json!({}))
            .unwrap();
        store
            .insert_transcript(run2.id, &transcript(&["beta two", "beta three"]))
            .unwrap();
        let audio = store.audio_dir(&a.uid).unwrap();
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::write(audio.join("source.wav"), b"x").unwrap();
        assert_eq!(fts_rows(&store), (5, 5));
        // Corrections, and a person of each meeting.
        for (m, run) in [(&a, run_a), (&b, run_b), (&b, run2.id)] {
            move_first_line(&store, run);
            let conn = store.lock().unwrap();
            conn.execute(
                "INSERT INTO run_base (run_id, data) VALUES (?1, '{}')",
                [run.0],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO speaker_identities (meeting_id, origin, created_at)
                 VALUES (?1, 'engine', 0)",
                [m.id.0],
            )
            .unwrap();
            conn.execute(
                "UPDATE speakers SET identity_id = last_insert_rowid() WHERE run_id = ?1",
                [run.0],
            )
            .unwrap();
        }

        store.delete_meeting(a.id).unwrap();
        assert!(!audio.exists());
        assert_eq!(fts_rows(&store), (3, 3));
        integrity_ok(&store);
        assert!(store.search("alpha", 10).unwrap().is_empty());

        store.delete_run(run2.id).unwrap();
        assert_eq!(fts_rows(&store), (1, 1));
        store.delete_meeting(b.id).unwrap();
        assert_eq!(fts_rows(&store), (0, 0));
        integrity_ok(&store);
        let conn = store.lock().unwrap();
        for table in [
            "words",
            "speakers",
            "transcript_runs",
            "edits",
            "edit_runs",
            "run_base",
            "speaker_identities",
        ] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} not empty");
        }
    }

    /// The trigger refuses a run exactly when the store's own rule does, for
    /// each of the ten ways an edit and its row can be.
    #[test]
    fn the_trigger_and_the_store_ask_the_same_of_a_run() {
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Rule").id;
        let edit = move_first_line(&store, current(&store, m, &["one two"]));
        let info = serde_json::json!({});
        let next = store.create_run(m, RunKind::PostPass, info).unwrap().id;
        let conn = store.lock().unwrap();
        let states = EditState::ALL.iter().copied().map(Some);
        for state in states.chain([None]) {
            for active in [true, false] {
                conn.execute(
                    "UPDATE edits SET undone_at = ?1, closed_by = ?2",
                    params![(!active).then_some(1), (!active).then_some("undo")],
                )
                .unwrap();
                conn.execute("DELETE FROM edit_runs WHERE run_id = ?1", [next.0])
                    .unwrap();
                if let Some(state) = state {
                    one_row(
                        &conn,
                        "INSERT INTO edit_runs (edit_id, run_id, meeting_id, state)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![edit, next.0, m.0, state.as_str()],
                    );
                }
                conn.execute("UPDATE meetings SET current_run_id = NULL", [])
                    .unwrap();
                let trigger = conn
                    .execute("UPDATE meetings SET current_run_id = ?1", [next.0])
                    .is_ok();
                let rows = corrections::edit_runs(&conn, next).unwrap();
                let edits = corrections::edit_marks(&conn, m).unwrap();
                let fits = match state {
                    None => false,
                    Some(EditState::Undone) => !active,
                    Some(_) => active,
                };
                assert_eq!(
                    (trigger, check_accounts(&edits, &rows, next).is_ok()),
                    (fits, fits),
                    "active: {active}, row: {state:?}"
                );
            }
        }
    }

    /// Rows that no longer fit their edit, because it was undone or came to
    /// count again while another run was shown.
    #[test]
    fn a_switch_repairs_outdated_rows() {
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Repair").id;
        let first = current(&store, m, &["one two"]);
        let edits = [(); 3].map(|()| move_first_line(&store, first));
        let row = |edit: i64, state, reason: Option<&str>| EditRun {
            edit_id: edit,
            run_id: first,
            state,
            reason: reason.map(str::to_owned),
            place: None,
        };
        // The moves are part of the transcript, on a rebuild as well.
        let repaired = [
            row(edits[0], EditState::Undone, None),
            row(edits[1], EditState::Unplaced, Some("legacy")),
            row(edits[2], EditState::Unplaced, Some("legacy")),
        ];
        for by_compare in [false, true] {
            let info = serde_json::json!({});
            let second = store.create_run(m, RunKind::PostPass, info).unwrap().id;
            store
                .set_run_origin(second, Operation::Punctuate, Some(first))
                .unwrap();
            store
                .insert_transcript(second, &transcript(&["one two"]))
                .unwrap();
            store.set_current_run(m, second).unwrap();
            {
                let conn = store.lock().unwrap();
                conn.execute(
                    "UPDATE edits SET undone_at = 1, closed_by = 'undo' WHERE id = ?1",
                    [edits[0]],
                )
                .unwrap();
                for (edit, state) in [(edits[0], "check"), (edits[1], "undone")] {
                    one_row(
                        &conn,
                        r#"UPDATE edit_runs SET state = ?3, reason = NULL,
                              place = '{"words":[0]}'
                           WHERE edit_id = ?1 AND run_id = ?2"#,
                        params![edit, first.0, state],
                    );
                }
            }
            if by_compare {
                assert!(switch_if(&store, m, second, first).unwrap());
            } else {
                store.set_current_run(m, first).unwrap();
            }
            assert_eq!(store.edit_runs(first).unwrap(), repaired);
        }
    }

    #[test]
    fn only_moves_that_count_are_made_again() {
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Undone").id;
        let run = current(&store, m, &["one two", "three four"]);
        let [undone, kept] = [(); 2].map(|()| move_first_line(&store, run));
        store
            .lock()
            .unwrap()
            .execute(
                "UPDATE edits SET undone_at = 1, closed_by = 'undo' WHERE id = ?1",
                [undone],
            )
            .unwrap();
        let next = current(&store, m, &["one two", "three four"]);
        let rows = store.edit_runs(next).unwrap().into_iter();
        let rows: Vec<_> = rows.map(|r| (r.edit_id, r.state, r.reason)).collect();
        assert_eq!(
            rows,
            [
                (undone, EditState::Undone, None),
                (kept, EditState::Applied, None)
            ]
        );
    }

    /// A move or a switch that fails half-way leaves nothing behind.
    #[test]
    fn a_failed_move_or_switch_leaves_nothing() {
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Failure").id;
        let mut t = transcript(&["one two"]);
        t.speakers.push(NewSpeaker {
            engine_label: "spk_1".into(),
            ..t.speakers[0].clone()
        });
        let [first, second] = [(); 2].map(|()| {
            let info = serde_json::json!({});
            let run = store.create_run(m, RunKind::File, info).unwrap().id;
            store.insert_transcript(run, &t).unwrap();
            run
        });
        store.set_current_run(m, first).unwrap();
        let line = store.run_segments(first).unwrap()[0].id;
        let speakers = store.run_speakers(first).unwrap();
        store.reassign_segment(line, speakers[1].id).unwrap();
        let sql = |sql: &str| store.lock().unwrap().execute_batch(sql).unwrap();

        // The switch itself is refused after the rows were added.
        sql(
            "CREATE TEMP TRIGGER refuse BEFORE UPDATE OF current_run_id ON meetings
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        );
        assert!(store.set_current_run(m, second).is_err());
        assert!(switch_if(&store, m, first, second).is_err());
        assert_eq!(store.edit_runs(second).unwrap(), []);
        let shown = store.get_meeting(m).unwrap().meeting.current_run_id;
        assert_eq!(shown, Some(first));

        // The rows of a move are refused after the edit and the line.
        sql("DROP TRIGGER refuse;
             CREATE TEMP TRIGGER refuse BEFORE INSERT ON edit_runs
             BEGIN SELECT RAISE(ABORT, 'refused'); END;");
        let state = || {
            (
                store.run_segments(first).unwrap(),
                store.transact(|b| b.edits(m)).unwrap(),
            )
        };
        let before = state();
        let to = speakers[0].id;
        assert!(store.reassign_segment(line, to).is_err());
        assert_eq!(state(), before);
        sql("DROP TRIGGER refuse;");
        store.reassign_segment(line, to).unwrap();
        store.set_current_run(m, second).unwrap();
        assert_eq!(store.edit_runs(second).unwrap().len(), 2);
    }

    #[test]
    fn split_reindexes_fts() {
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Split");
        current(&store, m.id, &["red green blue"]);
        let seg = store.get_segments(m.id, 0, 10).unwrap()[0].id;
        let words = store.get_words(m.id, 0, 100_000).unwrap();
        store.split_segment(seg, words[2].id).unwrap();
        let hits = store.search("blue", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_ne!(hits[0].segment_id, seg);
        assert_eq!(store.search("red", 10).unwrap()[0].segment_id, seg);
        integrity_ok(&store);
    }

    #[test]
    fn backup_writes_a_readable_copy() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("a.db")).unwrap();
        let m = meeting(&store, "Backed up");
        current(&store, m.id, &["hello world"]);
        let dest = dir.path().join("backup.db");
        store.backup(&dest).unwrap();
        let copy = SqliteStore::open(&dest).unwrap();
        assert_eq!(copy.list_meetings().unwrap()[0].title, "Backed up");
        assert_eq!(copy.search("hello", 5).unwrap().len(), 1);
    }

    #[test]
    fn ids_of_a_deleted_newest_meeting_or_run_are_not_reused() {
        let store = SqliteStore::open_in_memory().unwrap();
        let a = meeting(&store, "A");
        let b = meeting(&store, "B");
        store.delete_meeting(b.id).unwrap();
        let c = meeting(&store, "C");
        assert!(c.id.0 > b.id.0, "{:?} reused {:?}", c.id, b.id);
        let info = serde_json::json!({});
        let r1 = store.create_run(a.id, RunKind::File, info.clone()).unwrap();
        let r2 = store
            .create_run(a.id, RunKind::PostPass, info.clone())
            .unwrap();
        store.delete_run(r2.id).unwrap();
        let r3 = store.create_run(a.id, RunKind::PostPass, info).unwrap();
        assert!(
            r1.id.0 < r2.id.0 && r2.id.0 < r3.id.0,
            "{r1:?} {r2:?} {r3:?}"
        );
    }

    #[test]
    fn migration_from_0001_keeps_rows_continues_ids_and_backs_up_first() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        // A new database has nothing to back up.
        let new = SqliteStore::open(dir.path().join("new.db")).unwrap();
        assert_eq!(new.migration_backup(), None);
        drop(new);
        // Schema 0001 as 0.1.0-beta.1 left it (no counters table).
        let (a, b) = (MeetingId(1), MeetingId(2));
        {
            let conn = database_at(&db, 1);
            old_import(&conn, a.0, "First", "kept words");
            old_meeting(&conn, b.0, "file", "Second");
        }
        let older = dir.path().join("diarist.db.bak-0");
        std::fs::write(&older, b"an older copy").unwrap();

        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len() as u32);
        let mut ids: Vec<i64> = store
            .list_meetings()
            .unwrap()
            .iter()
            .map(|m| m.id.0)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![a.0, b.0]);
        assert_eq!(store.search("kept", 5).unwrap().len(), 1);
        // Ids continue after the newest row, and a deleted newest one is
        // not handed out again.
        let c = meeting(&store, "Third");
        assert_eq!(c.id.0, b.0 + 1);
        store.delete_meeting(c.id).unwrap();
        assert_eq!(meeting(&store, "Fourth").id.0, c.id.0 + 1);

        // The copy made before migrating: schema 1 with both meetings; the
        // older copy is gone.
        let bak = dir.path().join("diarist.db.bak-1");
        assert_eq!(store.migration_backup(), Some(bak.as_path()));
        assert!(!older.exists());
        assert!(!dir.path().join("diarist.db.bak-1.tmp").exists());
        let copy = Connection::open(&bak).unwrap();
        let version: u32 = copy
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let rows: i64 = copy
            .query_row("SELECT COUNT(*) FROM meetings", [], |r| r.get(0))
            .unwrap();
        assert_eq!((version, rows), (1, 2));
        drop(store);
        // Up to date: the next open makes no copy.
        assert_eq!(SqliteStore::open(&db).unwrap().migration_backup(), None);
    }

    /// The upgrade from 0.1.0-beta.4: schema 3 to today's in one open, one
    /// copy (`bak-3`, the database beta.4 opens), older copies gone.
    #[test]
    fn migration_0004_from_beta4_adds_raw_text_after_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        // Schema 3, as 0.1.0-beta.4 left it, with the copy its own upgrade
        // from beta.3 made.
        let a = MeetingId(1);
        {
            let conn = database_at(&db, 3);
            old_import(&conn, a.0, "Beta 4", "kept words");
            old_counters(&conn, 2, 2);
        }
        let bak2 = dir.path().join("diarist.db.bak-2");
        std::fs::write(&bak2, b"the database beta.3 opens").unwrap();
        assert_eq!((RELEASED_SCHEMA, MIGRATIONS.len()), (6, 6));
        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), 6);
        let bak = dir.path().join("diarist.db.bak-3");
        assert_eq!(store.migration_backup(), Some(bak.as_path()));
        // One copy for all the migrations, and the older one goes.
        assert!(!bak2.exists());
        assert!(!dir.path().join("diarist.db.bak-4").exists());
        assert!(!dir.path().join("diarist.db.bak-5").exists());
        // The copy is the beta.4 database: schema 3, no raw_text.
        let copy = Connection::open(&bak).unwrap();
        let version: u32 = copy
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 3);
        assert!(copy.prepare("SELECT raw_text FROM words").is_err());
        drop(copy);
        // Old words read back with raw_text NULL; new ones keep theirs.
        let words = store.get_words(a, i64::MIN, i64::MAX).unwrap();
        assert_eq!(
            words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(),
            ["kept", "words"]
        );
        assert!(words.iter().all(|w| w.raw_text.is_none()));
        let m = meeting(&store, "Beta 5");
        let run = store
            .create_run(m.id, RunKind::File, serde_json::json!({}))
            .unwrap();
        let mut t = NewTranscript::default();
        t.speakers.push(NewSpeaker {
            channel: Channel::Source,
            engine_label: "spk_0".into(),
            display_name: None,
            color: None,
            needs_review: false,
        });
        t.segments.push(NewSegment {
            speaker: 0,
            channel: None,
            start_ms: 0,
            end_ms: 900,
            text: "Hello there.".into(),
        });
        for (i, (text, raw)) in [("Hello", Some("hello")), ("there.", Some("there"))]
            .into_iter()
            .enumerate()
        {
            t.words.push(NewWord {
                segment: 0,
                start_ms: i as i64 * 500,
                end_ms: i as i64 * 500 + 400,
                text: text.into(),
                confidence: None,
                raw_label: Some("spk_0".into()),
                margin: None,
                overlap: false,
                raw_text: raw.map(str::to_owned),
            });
        }
        store.insert_transcript(run.id, &t).unwrap();
        store.set_current_run(m.id, run.id).unwrap();
        let words = store.get_words(m.id, i64::MIN, i64::MAX).unwrap();
        assert_eq!(words[1].raw_text.as_deref(), Some("there"));
        assert_eq!(words[1].asr_text(), "there");
        drop(store);
        assert_eq!(SqliteStore::open(&db).unwrap().migration_backup(), None);
        assert!(bak.is_file());
    }

    #[test]
    fn migration_0005_after_0004_keeps_the_released_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        let (a, track) = (MeetingId(1), TrackId(1));
        // Schema 4, as a development build with 0004 and without 0005 left
        // it (no release has schema 4). `bak-6` stands in for the copy of
        // the released schema that later builds keep whatever they migrate
        // one step at a time (6 to 7 to 8 leaves `bak-6` and `bak-7`);
        // `bak-3` and `bak-2` are copies of no released schema any more.
        {
            let conn = database_at(&db, 4);
            old_meeting(&conn, a.0, "live", "Beta 5 build");
            old_counters(&conn, 2, 1);
            one_row(
                &conn,
                "INSERT INTO audio_tracks (id, meeting_id, channel, path, format, sample_rate,
                    channels, duration_ms, size_bytes)
                 SELECT ?1, id, 'playback', 'audio/' || uid || '/playback.flac', 'flac', 16000,
                    2, 6000, 50000
                 FROM meetings WHERE id = ?2",
                [track.0, a.0],
            );
        }
        assert_eq!(RELEASED_SCHEMA, 6);
        let bak6 = dir.path().join("diarist.db.bak-6");
        std::fs::write(&bak6, b"the database beta.8 opens").unwrap();
        let bak3 = dir.path().join("diarist.db.bak-3");
        std::fs::write(&bak3, b"older").unwrap();
        let bak2 = dir.path().join("diarist.db.bak-2");
        std::fs::write(&bak2, b"older still").unwrap();

        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), 6);
        let bak4 = dir.path().join("diarist.db.bak-4");
        assert_eq!(store.migration_backup(), Some(bak4.as_path()));
        // The released schema's copy stays; the older ones go.
        assert_eq!(std::fs::read(&bak6).unwrap(), b"the database beta.8 opens");
        assert!(!bak3.exists() && !bak2.exists());
        // bak-4 is the schema 4 database, without the column.
        let copy = Connection::open(&bak4).unwrap();
        let version: u32 = copy
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 4);
        assert!(copy
            .prepare("SELECT channel_frames FROM audio_tracks")
            .is_err());
        drop(copy);
        // The existing row reads without channel lengths; new rows keep them.
        let tracks = store.list_audio_tracks(a).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, track);
        assert_eq!(tracks[0].channel_frames, None);
        assert_eq!(tracks[0].size_bytes, Some(50_000));
        let t = store
            .add_audio_track(NewAudioTrack {
                meeting_id: a,
                channel: TrackChannel::Mic,
                path: "audio/x/mic.wav".into(),
                format: AudioFormat::Wav,
                sample_rate: 16_000,
                channels: 1,
                duration_ms: Some(6_000),
                size_bytes: None,
                channel_frames: Some(vec![96_000]),
            })
            .unwrap();
        assert_eq!(t.channel_frames, Some(vec![96_000]));
        drop(store);
        // Up to date: no copy, and both copies stay.
        assert_eq!(SqliteStore::open(&db).unwrap().migration_backup(), None);
        assert!(bak6.is_file() && bak4.is_file());
    }

    /// The upgrade every user of 0.1.0-beta.5 to beta.7 gets: the meetings
    /// read as before, a copy at schema 5 is kept, and the corrections go on.
    #[test]
    fn migration_0006_keeps_the_schema_5_meetings() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        let before = {
            let conn = database_at(&db, 5);
            schema_5_meetings(&conn);
            assert_sound(&conn);
            every_row(&conn)
        };
        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), 6);
        assert_schema_5_meetings(&store);
        assert_sound(&store.lock().unwrap());

        // The copy has every row, and is a database schema 5 can go on with:
        // the old move writes its edit there.
        let bak = dir.path().join("diarist.db.bak-5");
        assert_eq!(store.migration_backup(), Some(bak.as_path()));
        let copy = Connection::open(&bak).unwrap();
        assert_eq!(
            (user_version(&copy).unwrap(), every_row(&copy)),
            (5, before)
        );
        old_move(&copy, 13, 6);
        assert_sound(&copy);
        drop(copy);

        // Lines 10 and 14 were recorded on the mic, and so say all their
        // moves; the second one of line 14 said loopback. Line 22 has the
        // times of a mic line of the deleted run and was never moved.
        //
        // Known limits, where a line's channel is a guess: it was moved to
        // the other channel and then split; it was moved on one run and again
        // on a copy of it (the line on the first run); an unmoved line like
        // 22, if the move went to a speaker with the same label as its own.
        let recorded = recorded_channels(&store.lock().unwrap());
        assert_eq!(recorded, [(10, "mic".into()), (14, "mic".into())]);
        let mic = |lines: Vec<(i64, Channel)>| -> Vec<i64> {
            let mic = lines.into_iter().filter(|(_, c)| *c == Channel::Mic);
            mic.map(|(id, _)| id).collect()
        };
        let shown = store.get_segments(MeetingId(1), 0, 100).unwrap();
        let shown = shown.iter().map(|l| (l.id.0, l.channel)).collect();
        assert_eq!(mic(shown), [10, 13, 14]);
        let on_4 = store.run_segments(RunId(4)).unwrap();
        let on_4 = on_4.iter().map(|l| (l.id.0, l.channel)).collect();
        assert_eq!(mic(on_4), [21, 23]);
        let edits = |m| old_moves(&store, MeetingId(m));
        for e in edits(1).iter().chain(&edits(2)) {
            assert_eq!((e.channel, e.action_id), (Channel::Mic, e.id));
        }

        // What an old move became is only said for the run shown.
        let on = |run: i64| -> Vec<(i64, EditState, Option<String>)> {
            let rows = store.edit_runs(RunId(run)).unwrap();
            rows.into_iter()
                .map(|r| (r.edit_id, r.state, r.reason))
                .collect()
        };
        let legacy = |id: i64| (id, EditState::Unplaced, Some("legacy".to_owned()));
        assert_eq!(on(2), [1, 2, 3].map(legacy));
        assert_eq!((on(1), on(4)), (vec![], vec![]));
        // Every run can be shown, and the lines are read in their order.
        store.set_current_run(MeetingId(2), RunId(4)).unwrap();
        // The run its move was made on is gone: nothing says what it was about.
        let listed = (4, EditState::Unplaced, Some("words".to_owned()));
        assert_eq!(on(4), [listed]);
        // The live run is another transcription: there the moves are
        // corrections. The third one replaced the second.
        for (from, to) in [(2, 1), (1, 2)] {
            let (from, to) = (RunId(from), RunId(to));
            assert!(switch_if(&store, MeetingId(1), from, to).unwrap());
            let applied = |id: i64| (id, EditState::Applied, None);
            let undone = (2, EditState::Undone, None);
            assert_eq!(on(to.0), [applied(1), undone, applied(3)]);
        }
        assert_schema_5_shown(&store);
        for l in store.run_segments(RunId(2)).unwrap() {
            let words = store.line_words(l.run_id, l.seq, l.seq + 1).unwrap();
            let words: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(words.join(" "), l.text);
        }

        // A line from before that moves now keeps its channel too, also in
        // both halves of a split.
        store.reassign_segment(SegmentId(13), SpeakerId(6)).unwrap();
        let words = store.line_words(RunId(2), 5, 6).unwrap();
        let half = store.split_segment(SegmentId(13), words[3].id).unwrap();
        let shown = store.get_segments(MeetingId(1), 0, 100).unwrap();
        let shown = shown.iter().map(|l| (l.id.0, l.channel)).collect();
        assert_eq!(mic(shown), [10, 13, half.0, 14]);
        assert_eq!(on(2).len(), 5);
        // No id is handed out twice, that of the deleted run neither.
        let next = meeting(&store, "Next");
        assert_eq!(next.id, MeetingId(3));
        assert_eq!(current(&store, next.id, &["more words"]), RunId(6));
        assert_sound(&store.lock().unwrap());
    }

    /// The words of an older line have no numbers. They are in order of time,
    /// and those that begin together stay as they were written.
    #[test]
    fn the_words_of_a_schema_5_line_are_in_order_of_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        {
            let conn = database_at(&db, 5);
            old_import(&conn, 1, "Other", "not of this run");
            old_meeting(&conn, 2, "file", "Order");
            old_run(&conn, 2, 2, "file");
            old_speaker(&conn, 2, 2, "source", "spk_0", None);
            for (seq, text) in [
                (3, "ten"),
                (2, "seven eight nine"),
                (1, "five six"),
                (0, "one two three four"),
            ] {
                old_line(&conn, 20 - seq, 2, seq, seq * 10_000, text);
            }
            old_show(&conn, 2, 2);
            conn.execute_batch(
                "UPDATE words SET start_ms = 100 WHERE text = 'four';
                 UPDATE words SET start_ms = 500 WHERE text IN ('two', 'three');
                 UPDATE words SET start_ms = 20000 WHERE text IN ('eight', 'nine');
                 DELETE FROM words WHERE text IN ('five', 'six');",
            )
            .unwrap();
        }
        let store = SqliteStore::open(&db).unwrap();
        let texts = |from: i64, to: i64| -> String {
            let words = store.line_words(RunId(2), from, to).unwrap();
            let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
            texts.join(" ")
        };
        let all = "one four two three seven eight nine ten";
        assert_eq!(texts(i64::MIN, i64::MAX), all);
        assert_eq!(texts(0, 4), all);
        assert_eq!(texts(1, 3), "seven eight nine");
        assert_eq!(texts(3, 9), "ten");
        for (from, to) in [(1, 2), (2, 2), (3, 1), (4, 9)] {
            assert_eq!(texts(from, to), "", "{from}..{to}");
        }
    }

    /// A meeting of schema 5 is punctuated again. Every word is still with the
    /// one it was given to, and recorded where it was, so that a correction of
    /// it finds it on the next run.
    #[test]
    fn a_rebuild_of_a_schema_5_meeting_keeps_the_moves_to_the_other_channel() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        schema_5_meetings(&database_at(&db, 5));
        let store = SqliteStore::open(&db).unwrap();
        let said = |m: i64| -> Vec<(i64, String, Channel, String)> {
            let lines = store.get_segments(MeetingId(m), 0, 100).unwrap();
            let words = store.get_words(MeetingId(m), 0, i64::MAX).unwrap();
            let said = words.iter().map(|w| {
                let l = lines.iter().find(|l| l.id == w.segment_id).unwrap();
                let word = match w.edited {
                    true => w.text.clone(),
                    false => w.asr_text().to_lowercase(),
                };
                (w.start_ms, word, l.channel, l.speaker_name.clone())
            });
            said.collect()
        };
        let model = PunctSource::factory(|| {
            FixturePunctuator::per_word(|_| WordLabel::post(crate::punct::Mark::Period))
        });
        let rebuild = |m: i64, why| {
            let done = rebuild_run(&store, &model, MeetingId(m), why, &|| false).unwrap();
            let review = store.review(MeetingId(m)).unwrap();
            // The run the second meeting's move was made on is gone.
            let waits: &[i64] = if m == 2 { &[4] } else { &[] };
            let items: Vec<i64> = review.items.iter().map(|i| i.edit).collect();
            assert_eq!((review.run_id, &items[..]), (done.run, waits));
            assert!(review.names.is_empty());
            assert!(done.run.is_some());
        };

        // The run the second meeting showed is gone.
        store.set_current_run(MeetingId(2), RunId(4)).unwrap();
        let before = [1, 2].map(said);
        // Two lines from the mic are with Bob.
        let bob =
            |w: &&(i64, String, Channel, String)| (w.2, w.3.as_str()) == (Channel::Mic, "Bob");
        assert_eq!(before[0].iter().filter(bob).count(), 11);
        for (m, why) in [
            (1, RebuildWhy::Remove),
            (1, RebuildWhy::Add),
            (2, RebuildWhy::Add),
            (2, RebuildWhy::Remove),
        ] {
            rebuild(m, why);
            assert_eq!(said(m), before[m as usize - 1], "{why:?}");
        }

        // One of them is corrected.
        let page = store.transcript_page(MeetingId(1), 0, 100).unwrap();
        let line = page.lines.iter().find(|l| l.start_ms == 12_000).unwrap();
        let change = Correction::EditText {
            line: line.id,
            text: line.text.replace("Costs.", "EXPENSES"),
        };
        let at = ShownAt {
            meeting_id: MeetingId(1),
            run_id: page.run_id.unwrap(),
            rev: page.rev,
            undo_since: page.rev,
        };
        let done = store.correct(&at, &change).unwrap();
        assert!(matches!(done, Corrected::Applied(_)), "{done:?}");
        let mut after = before[0].clone();
        after[10].1 = "EXPENSES".into();
        assert_eq!(said(1), after);
        for why in [RebuildWhy::Remove, RebuildWhy::Add] {
            rebuild(1, why);
            assert_eq!(said(1), after, "{why:?}");
        }
        assert_sound(&store.lock().unwrap());
    }

    /// There is no room for a rebuild, then for a part of it, and so on: as
    /// long as it fails, nothing is left of it.
    #[test]
    fn a_rebuild_on_a_full_disk_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("diarist.db")).unwrap();
        let m = meeting(&store, "Long").id;
        let line = "one two three four five six seven eight nine ten";
        current(&store, m, &[line; 300]);
        let pages = |pragma: &str| -> i64 {
            let conn = store.lock().unwrap();
            conn.query_row(pragma, [], |r| r.get(0)).unwrap()
        };
        // Without the ids handed out and the search index.
        let rows = || {
            let mut rows = every_row(&store.lock().unwrap());
            rows.retain(|r| !r.starts_with("counters") && !r.contains("_fts"));
            rows
        };
        let model = PunctSource::factory(|| {
            FixturePunctuator::per_word(|_| WordLabel::post(crate::punct::Mark::Period))
        });
        let (size, before) = (pages("PRAGMA page_count"), rows());
        let mut failed = 0;
        let run = loop {
            pages(&format!("PRAGMA max_page_count = {}", size + 7 * failed));
            match rebuild_run(&store, &model, m, RebuildWhy::Add, &|| false) {
                Ok(done) => break done.run,
                Err(e) => assert!(e.to_string().contains("full"), "{e}"),
            }
            assert!(rows() == before, "{failed}");
            failed += 1;
        };
        assert!(failed > 5, "{failed}");
        assert!(run.is_some());
        assert_eq!(store.get_meeting(m).unwrap().meeting.current_run_id, run);
        assert_eq!(store.search("seven", 1_000).unwrap().len(), 300);
        assert_sound(&store.lock().unwrap());
    }

    /// A finished transcription is kept when there is no room to show it. The
    /// one that waited before it goes: there is room for that, too.
    #[test]
    fn a_finished_run_waits_while_the_disk_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("diarist.db")).unwrap();
        let m = meeting(&store, "Long").id;
        let line = "one two three four five six seven eight nine ten";
        let shown = current(&store, m, &[line; 300]);
        let page = store.transcript_page(m, 0, 1).unwrap();
        let at = ShownAt {
            meeting_id: m,
            run_id: shown,
            rev: page.rev,
            undo_since: 0,
        };
        let edit = Correction::EditText {
            line: page.lines[0].id,
            text: "typed".into(),
        };
        let done = store.correct(&at, &edit).unwrap();
        assert!(matches!(done, Corrected::Applied(_)));
        let pages = |pragma: &str| -> i64 {
            let conn = store.lock().unwrap();
            conn.query_row(pragma, [], |r| r.get(0)).unwrap()
        };
        let said = transcript(&[line; 300]);
        let mut waited = Vec::new();
        for room in [0, 1, 3, 10, 20, 30, 45, 60, 5_000] {
            let run = store.create_run(m, RunKind::PostPass, serde_json::json!({}));
            let run = run.unwrap().id;
            store.insert_transcript(run, &said).unwrap();
            // Every page there is, and so many more.
            store.execute("VACUUM");
            let size = pages("PRAGMA page_count");
            pages(&format!("PRAGMA max_page_count = {}", size + room));
            let done = store.complete_run(m, run, Expect::Anything);
            pages("PRAGMA max_page_count = 4294967294");
            match done {
                Ok(Completion::Shown(_)) => break,
                Ok(Completion::Pending(NotShown::Failed(why))) => {
                    assert!(why.contains("full"), "{room}: {why}");
                }
                other => panic!("{room}: {other:?}"),
            }
            assert_eq!(store.get_run(run).unwrap().status, RunStatus::Done);
            assert_eq!(store.pending_run(m).unwrap(), Some(run));
            let detail = store.get_meeting(m).unwrap();
            assert_eq!(detail.meeting.current_run_id, Some(shown), "{room}");
            waited.push(run);
        }
        assert!(waited.len() > 4, "{waited:?}");
        let runs = store.list_runs(m).unwrap();
        assert!(waited.iter().all(|w| runs.iter().all(|r| r.id != *w)));
        assert_eq!(store.pending_run(m).unwrap(), None);
        assert_eq!(store.search("typed", 9).unwrap().len(), 1);
        assert_sound(&store.lock().unwrap());
    }

    /// Without a copy there is no upgrade: the file stays what it was, and
    /// the next start tries again.
    #[test]
    fn a_failed_backup_leaves_the_database_at_schema_5() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        let before = {
            let conn = database_at(&db, 5);
            schema_5_meetings(&conn);
            every_row(&conn)
        };
        // A folder where the copy is written first.
        let blocked = dir.path().join("diarist.db.bak-5.tmp");
        std::fs::create_dir(&blocked).unwrap();
        let refused = SqliteStore::open(&db).map(|_| ());
        assert!(
            matches!(&refused, Err(StoreError::Backend(e)) if e.contains("cannot back up")),
            "{refused:?}"
        );
        let conn = Connection::open(&db).unwrap();
        assert_eq!(
            (user_version(&conn).unwrap(), every_row(&conn)),
            (5, before)
        );
        assert_sound(&conn);
        drop(conn);
        assert!(!dir.path().join("diarist.db.bak-5").exists());

        std::fs::remove_dir(&blocked).unwrap();
        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), 6);
        assert_schema_5_meetings(&store);
        assert!(dir.path().join("diarist.db.bak-5").is_file());
    }

    /// A migration that fails at its last statement: the file stays what it
    /// was, and the next start tries again.
    #[test]
    fn a_failed_migration_leaves_the_database_at_schema_5() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        let before = {
            let conn = database_at(&db, 5);
            schema_5_meetings(&conn);
            // The name of the last thing migration 0006 creates.
            conn.execute_batch(
                "CREATE TRIGGER meetings_current_run AFTER DELETE ON settings
                 BEGIN SELECT 1; END;",
            )
            .unwrap();
            every_row(&conn)
        };
        let refused = SqliteStore::open(&db).map(|_| ());
        assert!(
            matches!(&refused, Err(StoreError::Backend(e))
                if e.contains("0006_corrections") && e.contains("already exists")),
            "{refused:?}"
        );
        let conn = Connection::open(&db).unwrap();
        assert_eq!(
            (user_version(&conn).unwrap(), every_row(&conn)),
            (5, before)
        );
        assert_sound(&conn);
        conn.execute_batch("DROP TRIGGER meetings_current_run")
            .unwrap();
        drop(conn);

        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), 6);
        assert_schema_5_meetings(&store);
        assert_sound(&store.lock().unwrap());
    }

    /// Where an old move does not surely say which channel a line was
    /// recorded on, the line is left without one, and nothing in the old
    /// rows stops the upgrade.
    #[test]
    fn migration_0006_fills_in_a_channel_only_when_it_is_sure() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        {
            let conn = database_at(&db, 5);
            schema_5_meetings(&conn);
            // Line 10 is no longer the only one with its times.
            old_line(&conn, 28, 7, 9, 12_000, "yes they are much too low");
            // The last move of line 14 cannot be read.
            one_row(&conn, "UPDATE edits SET payload = '{\"to' WHERE id = 3", []);
            // Line 13 goes to a label that is merged into Anna: the move has
            // Anna's label, the line keeps the other one.
            old_move(&conn, 13, 9);
            // An edit of a meeting that is gone.
            conn.pragma_update(None, "foreign_keys", false).unwrap();
            one_row(
                &conn,
                "INSERT INTO edits (id, meeting_id, kind, channel, start_ms, end_ms, payload,
                    created_at)
                 VALUES (6, 99, 'reassign', 'mic', 0, 900, '{}', 0)",
                [],
            );
        }
        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), 6);
        let conn = store.lock().unwrap();
        assert_sound(&conn);
        assert_eq!(recorded_channels(&conn), [(13, "mic".into())]);
        let mut stmt = conn
            .prepare("SELECT id, channel FROM edits ORDER BY id")
            .unwrap();
        let edits: Vec<(i64, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let of = [
            (1, "mic"),
            (2, "mic"),
            (3, "loopback"),
            (4, "mic"),
            (5, "mic"),
        ];
        assert_eq!(edits, of.map(|(id, channel)| (id, channel.to_owned())));
    }

    /// Two programs that open an older file at the same time: one upgrades
    /// it, the other waits and finds it done.
    #[test]
    fn two_programs_upgrade_a_file_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        schema_5_meetings(&database_at(&db, 5));
        // Neither can begin before both have seen schema 5.
        let gate = Connection::open(&db).unwrap();
        gate.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let upgrades = [(); 2].map(|()| {
                let (ready, db) = (ready.clone(), &db);
                s.spawn(move || {
                    let mut conn = Connection::open(db).unwrap();
                    conn.busy_timeout(Duration::from_secs(5)).unwrap();
                    conn.pragma_update(None, "foreign_keys", true).unwrap();
                    assert_eq!(user_version(&conn).unwrap(), 5);
                    ready.send(()).unwrap();
                    migrate(&mut conn)
                })
            });
            drop(ready);
            for _ in &upgrades {
                started.recv().unwrap();
            }
            std::thread::sleep(Duration::from_millis(100));
            gate.execute_batch("COMMIT").unwrap();
            for upgrade in upgrades {
                assert_eq!(upgrade.join().unwrap(), Ok(6));
            }
        });
        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.migration_backup(), None);
        assert_schema_5_meetings(&store);
        assert_sound(&store.lock().unwrap());
    }

    /// Another program upgrades the file after this one read its version:
    /// the copy would be one the older build cannot open.
    #[test]
    fn a_copy_is_never_newer_than_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        let mut conn = database_at(&db, 5);
        let bak = dir.path().join("diarist.db.bak-5");
        std::fs::write(&bak, b"the database the last release opens").unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(copy_at_version(&conn, &db, 5).unwrap(), None);
        assert_eq!(
            std::fs::read(&bak).unwrap(),
            b"the database the last release opens"
        );
        assert!(!dir.path().join("diarist.db.bak-5.tmp").exists());
        assert_eq!(backup_before_migration(&conn, &db).unwrap(), None);
        // The copy of what it is now has every row.
        let made = copy_at_version(&conn, &db, 6).unwrap().unwrap();
        assert_eq!(made, dir.path().join("diarist.db.bak-6"));
        let copy = Connection::open(&made).unwrap();
        assert_eq!(every_row(&copy), every_row(&conn));
        // That is the one of the newest release now, so the older one goes.
        assert!(!bak.exists());
    }

    /// A switch by compare begins with the write lock, so what it compares
    /// with is what another program has just shown.
    #[test]
    fn a_switch_compares_after_another_program_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        let ours = SqliteStore::open(&db).unwrap();
        let m = meeting(&ours, "Two programs").id;
        let first = current(&ours, m, &["one two"]);
        move_first_line(&ours, first);
        let [second, third] = [(); 2].map(|()| {
            let info = serde_json::json!({});
            let run = ours.create_run(m, RunKind::File, info).unwrap().id;
            ours.insert_transcript(run, &transcript(&["one two"]))
                .unwrap();
            run
        });
        let theirs = SqliteStore::open(&db).unwrap();
        let mut conn = theirs.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        std::thread::scope(|s| {
            let switch = s.spawn(|| switch_if(&ours, m, first, second));
            std::thread::sleep(Duration::from_millis(100));
            let theirs = &mut corrections::TxBackend(&tx);
            switch::activate(theirs, m, third, Expect::Anything).unwrap();
            tx.commit().unwrap();
            assert_eq!(switch.join().unwrap(), Ok(false));
        });
        let shown = || ours.get_meeting(m).unwrap().meeting.current_run_id;
        assert_eq!(shown(), Some(third));
        assert_eq!(ours.edit_runs(second).unwrap(), []);
        assert_eq!(ours.edit_runs(third).unwrap().len(), 1);
        assert_eq!(switch_if(&ours, m, third, second), Ok(true));
        assert_eq!(shown(), Some(second));
    }

    /// Add punctuation after lines were moved to the other channel: the new
    /// run has a row for every move, and the lines keep the channel they were
    /// recorded on.
    #[test]
    fn a_rebuilt_run_accounts_for_every_move() {
        use crate::punct::{fixture::FixturePunctuator, Mark, PunctSource, RebuildWhy};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        schema_5_meetings(&database_at(&db, 5));
        let store = SqliteStore::open(&db).unwrap();
        let m = MeetingId(1);
        // The two moved lines, by their start.
        let moved = || -> Vec<(i64, Channel, String)> {
            let lines = store.get_segments(m, 0, 100).unwrap().into_iter();
            lines
                .filter(|l| [12_000, 50_000].contains(&l.start_ms))
                .map(|l| (l.start_ms, l.channel, l.speaker_name))
                .collect()
        };
        let of = |channel| [12_000, 50_000].map(|start| (start, channel, "Bob".to_owned()));
        assert_eq!(moved(), of(Channel::Mic));

        let source = PunctSource::factory(|| FixturePunctuator::marks(&[("low", Mark::Question)]));
        let r = crate::punct::rebuild_run(&store, &source, m, RebuildWhy::Add, &|| false).unwrap();
        let run = r.run.unwrap();
        assert_eq!(store.get_meeting(m).unwrap().meeting.current_run_id, r.run);
        assert_eq!(store.search("low", 5).unwrap().len(), 1);
        let rows = store.edit_runs(run).unwrap();
        let edits: Vec<i64> = rows.iter().map(|row| row.edit_id).collect();
        assert_eq!(edits, [1, 2, 3]);
        assert!(
            rows.iter()
                .all(|row| row.state == EditState::Unplaced
                    && row.reason.as_deref() == Some("legacy"))
        );
        assert_eq!(moved(), of(Channel::Mic));
        assert_sound(&store.lock().unwrap());
    }

    #[test]
    fn runs_anchors_and_edits_helpers() {
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Helpers");
        let run = current(&store, m.id, &["a b c"]);
        assert_eq!(store.list_runs(m.id).unwrap().len(), 1);
        assert_eq!(store.get_run(run).unwrap().kind, RunKind::File);
        assert_eq!(store.meeting_id_by_uid(&m.uid).unwrap(), Some(m.id));
        assert_eq!(store.meeting_id_by_uid("nope").unwrap(), None);
        store
            .add_clock_anchors(&[
                ClockAnchor {
                    meeting_id: m.id,
                    channel: Channel::Mic,
                    sample_index: 16_000,
                    qpc_100ns: 2,
                },
                ClockAnchor {
                    meeting_id: m.id,
                    channel: Channel::Mic,
                    sample_index: 0,
                    qpc_100ns: 1,
                },
            ])
            .unwrap();
        let anchors = store.clock_anchors(m.id, Channel::Mic).unwrap();
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[0].sample_index, 0);
        let speakers = store.run_speakers(run).unwrap();
        let seg = store.get_segments(m.id, 0, 1).unwrap()[0].id;
        // It is theirs already.
        store.reassign_segment(seg, speakers[0].id).unwrap();
        assert_eq!(store.edit_runs(run).unwrap(), []);
        let words = store.line_words(run, 0, 1).unwrap();
        store.split_segment(seg, words[1].id).unwrap();
        let edits = store.edit_runs(run).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].state, EditState::Applied);
    }

    /// A cross-meeting identity (`global_id`) is copied by a rebuild like
    /// the other speaker fields (the store API cannot set one yet, so the
    /// conformance suite only sees `None`).
    #[test]
    fn a_rebuild_keeps_a_speakers_global_id() {
        use crate::punct::{fixture::FixturePunctuator, Mark, PunctSource, RebuildWhy, WordLabel};
        let store = SqliteStore::open_in_memory().unwrap();
        let m = meeting(&store, "Global");
        let run = current(&store, m.id, &["bonjour tout le monde"]);
        store.finish_run(run, RunStatus::Done).unwrap();
        let spk = store.run_speakers(run).unwrap()[0].id;
        {
            let conn = store.lock().unwrap();
            conn.execute(
                "INSERT INTO global_speakers (id, name, created_at) VALUES (7, 'Alice', 0)",
                [],
            )
            .unwrap();
            conn.execute("UPDATE speakers SET global_id = 7 WHERE id = ?1", [spk.0])
                .unwrap();
        }
        let source =
            PunctSource::factory(|| FixturePunctuator::per_word(|_| WordLabel::post(Mark::Period)));
        let r =
            crate::punct::rebuild_run(&store, &source, m.id, RebuildWhy::Add, &|| false).unwrap();
        let new = store.run_speakers(r.run.unwrap()).unwrap();
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].global_id, Some(7));
    }
}
