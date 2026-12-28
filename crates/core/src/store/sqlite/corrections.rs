//! [`CorrectionBackend`] over one SQLite transaction. What both stores share
//! is in `store::corrections`, `store::commands` and `store::switch`.

use rusqlite::types::Type;
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};

use super::{
    delete_run, get_speaker, line_views, line_words, now_ms, parse_enum, parse_json, run_speakers,
    speaker_views, SqliteStore,
};
use crate::corrections::ClosedBy;
use crate::store::corrections::{
    check_accounts, CorrectionBackend, EditMark, EditRow, GivenName, Head, Identity, LineRow,
    NewLine, RunRow, SpeakerRow,
};
use crate::store::{Operation, StoreError, StoreResult};
use crate::types::{EditRun, MeetingId, RunId, RunKind, SegmentId, Speaker, SpeakerId, Word};
use crate::views::{SegmentView, SeqShift, SpeakerView};

/// The rows of `run`, by edit id.
pub(super) fn edit_runs(conn: &Connection, run: RunId) -> StoreResult<Vec<EditRun>> {
    let mut stmt = conn.prepare(
        "SELECT edit_id, run_id, state, reason, place
         FROM edit_runs WHERE run_id = ?1 ORDER BY edit_id",
    )?;
    let rows = stmt
        .query_map([run.0], |r| {
            Ok(EditRun {
                edit_id: r.get(0)?,
                run_id: RunId(r.get(1)?),
                state: parse_enum(r, 2)?,
                reason: r.get(3)?,
                place: r.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every edit of `meeting`, of any kind.
pub(super) fn edit_marks(conn: &Connection, meeting: MeetingId) -> StoreResult<Vec<EditMark>> {
    let mut stmt =
        conn.prepare("SELECT id, undone_at IS NULL FROM edits WHERE meeting_id = ?1 ORDER BY id")?;
    let marks = stmt
        .query_map([meeting.0], |r| {
            Ok(EditMark {
                id: r.get(0)?,
                active: r.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(marks)
}

impl SqliteStore {
    /// Runs `f` in one transaction. An error takes back all it wrote. The
    /// write lock is taken first, so what `f` reads cannot be changed by
    /// another connection before it writes.
    pub(in crate::store) fn transact<T>(
        &self,
        f: impl FnOnce(&mut dyn CorrectionBackend) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&mut TxBackend(&tx))?;
        tx.commit()?;
        Ok(out)
    }

    /// Runs `f`, which writes nothing, on one state of the database.
    pub(in crate::store) fn read<T>(
        &self,
        f: impl FnOnce(&mut dyn CorrectionBackend) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        f(&mut TxBackend(&tx))
    }
}

/// The caller's transaction.
pub(super) struct TxBackend<'a>(pub &'a Connection);

/// A column whose text is none of those the schema allows.
fn unknown(column: usize, what: &'static str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, what.into())
}

const LINE_COLS: &str =
    "s.id, s.speaker_id, COALESCE(s.channel, sp.channel), s.start_ms, s.end_ms, s.seq, s.text";
const LINE_TABLES: &str = "FROM segments s JOIN speakers sp ON sp.id = s.speaker_id";

fn line_from_row(r: &Row<'_>) -> rusqlite::Result<LineRow> {
    Ok(LineRow {
        id: SegmentId(r.get(0)?),
        speaker: SpeakerId(r.get(1)?),
        channel: parse_enum(r, 2)?,
        start_ms: r.get(3)?,
        end_ms: r.get(4)?,
        seq: r.get(5)?,
        text: r.get(6)?,
    })
}

const RUN_COLS: &str = "id, meeting_id, engine_info, operation, parent_run_id, pending, kind";

fn run_from_row(r: &Row<'_>) -> rusqlite::Result<RunRow> {
    let operation: Option<String> = r.get(3)?;
    let operation = operation
        .map(|s| Operation::parse(&s).ok_or_else(|| unknown(3, "transcript_runs.operation")));
    Ok(RunRow {
        id: RunId(r.get(0)?),
        meeting: MeetingId(r.get(1)?),
        engine_info: parse_json(r, 2)?,
        operation: operation.transpose()?,
        parent: r.get::<_, Option<i64>>(4)?.map(RunId),
        pending: r.get(5)?,
        is_live: parse_enum::<RunKind>(r, 6)? == RunKind::Live,
    })
}

fn identity_from_row(r: &Row<'_>) -> rusqlite::Result<Identity> {
    let state: String = r.get(4)?;
    Ok(Identity {
        id: r.get(0)?,
        meeting: MeetingId(r.get(1)?),
        by_user: r.get::<_, String>(2)? == "user",
        name: match (state.as_str(), r.get(3)?) {
            ("set", Some(name)) => GivenName::Set(name),
            ("cleared", None) => GivenName::Cleared,
            ("none", None) => GivenName::None,
            _ => return Err(unknown(4, "speaker_identities.name_state")),
        },
        color: r.get(5)?,
        same_as: r.get(6)?,
        is_guess: r.get(7)?,
        dismissed_at: r.get(8)?,
        created_at: r.get(9)?,
    })
}

fn edit_from_row(r: &Row<'_>) -> rusqlite::Result<EditRow> {
    let closed_by: Option<String> = r.get(14)?;
    let closed_by =
        closed_by.map(|s| ClosedBy::parse(&s).ok_or_else(|| unknown(14, "edits.closed_by")));
    Ok(EditRow {
        id: r.get(0)?,
        meeting_id: MeetingId(r.get(1)?),
        action_id: r.get(2)?,
        seq: r.get(3)?,
        kind: parse_enum(r, 4)?,
        channel: parse_enum(r, 5)?,
        start_ms: r.get(6)?,
        end_ms: r.get(7)?,
        source_run: r.get::<_, Option<i64>>(8)?.map(RunId),
        payload: r.get(9)?,
        kept_over: r.get(10)?,
        rev: r.get(11)?,
        created_at: r.get(12)?,
        undone_at: r.get(13)?,
        closed_by: closed_by.transpose()?,
    })
}

impl TxBackend<'_> {
    fn persons(&self, speakers: Vec<Speaker>) -> StoreResult<Vec<SpeakerRow>> {
        let mut stmt = self
            .0
            .prepare_cached("SELECT identity_id FROM speakers WHERE id = ?1")?;
        speakers
            .into_iter()
            .map(|speaker| {
                let person = stmt.query_row([speaker.id.0], |r| r.get(0))?;
                Ok(SpeakerRow { speaker, person })
            })
            .collect()
    }
}

impl CorrectionBackend for TxBackend<'_> {
    fn head(&mut self, meeting: MeetingId) -> StoreResult<Head> {
        self.0
            .query_row(
                "SELECT status, current_run_id, correction_rev FROM meetings WHERE id = ?1",
                [meeting.0],
                |r| {
                    Ok(Head {
                        status: parse_enum(r, 0)?,
                        run: r.get::<_, Option<i64>>(1)?.map(RunId),
                        rev: r.get(2)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| StoreError::not_found("meeting", meeting))
    }

    fn run(&mut self, id: RunId) -> StoreResult<RunRow> {
        let sql = format!("SELECT {RUN_COLS} FROM transcript_runs WHERE id = ?1");
        let row = self.0.query_row(&sql, [id.0], run_from_row).optional()?;
        row.ok_or_else(|| StoreError::not_found("run", id))
    }

    fn runs(&mut self, meeting: MeetingId) -> StoreResult<Vec<RunRow>> {
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT {RUN_COLS} FROM transcript_runs WHERE meeting_id = ?1 ORDER BY id"
        ))?;
        let rows = stmt
            .query_map([meeting.0], run_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn speaker(&mut self, id: SpeakerId) -> StoreResult<SpeakerRow> {
        let speaker = get_speaker(self.0, id)?;
        Ok(self.persons(vec![speaker])?.remove(0))
    }

    fn speakers(&mut self, run: RunId) -> StoreResult<Vec<SpeakerRow>> {
        self.persons(run_speakers(self.0, run)?)
    }

    fn speaker_views(&mut self, run: RunId) -> StoreResult<Vec<SpeakerView>> {
        speaker_views(self.0, run)
    }

    fn identities(&mut self, meeting: MeetingId) -> StoreResult<Vec<Identity>> {
        let mut stmt = self.0.prepare_cached(
            "SELECT id, meeting_id, origin, name, name_state, color, same_as, same_as_guess,
                    dismissed_at, created_at
             FROM speaker_identities WHERE meeting_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map([meeting.0], identity_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn base(&mut self, run: RunId) -> StoreResult<Option<String>> {
        let data = "SELECT data FROM run_base WHERE run_id = ?1";
        Ok(self.0.query_row(data, [run.0], |r| r.get(0)).optional()?)
    }

    fn edits(&mut self, meeting: MeetingId) -> StoreResult<Vec<EditRow>> {
        let mut stmt = self.0.prepare_cached(
            "SELECT id, meeting_id, action_id, seq, kind, channel, start_ms, end_ms,
                    source_run_id, payload, kept_over, rev, created_at, undone_at, closed_by
             FROM edits WHERE meeting_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map([meeting.0], edit_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn edit_runs(&mut self, run: RunId) -> StoreResult<Vec<EditRun>> {
        edit_runs(self.0, run)
    }

    fn line(&mut self, id: SegmentId) -> StoreResult<(MeetingId, LineRow)> {
        self.0
            .query_row(
                &format!("SELECT {LINE_COLS}, s.meeting_id {LINE_TABLES} WHERE s.id = ?1"),
                [id.0],
                |r| Ok((MeetingId(r.get(7)?), line_from_row(r)?)),
            )
            .optional()?
            .ok_or_else(|| StoreError::not_found("segment", id))
    }

    fn lines(&mut self, run: RunId) -> StoreResult<Vec<LineRow>> {
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT {LINE_COLS} {LINE_TABLES} WHERE s.run_id = ?1 ORDER BY s.seq, s.id"
        ))?;
        let rows = stmt
            .query_map([run.0], line_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn line_count(&mut self, run: RunId) -> StoreResult<u32> {
        let count = "SELECT COUNT(*) FROM segments WHERE run_id = ?1";
        Ok(self.0.query_row(count, [run.0], |r| r.get(0))?)
    }

    fn line_views(&mut self, run: RunId, from: i64, to: i64) -> StoreResult<Vec<SegmentView>> {
        line_views(self.0, run, from, to)
    }

    fn line_words(&mut self, run: RunId, from: i64, to: i64) -> StoreResult<Vec<Word>> {
        line_words(self.0, run, from, to)
    }

    fn next_id(&mut self) -> StoreResult<i64> {
        Ok(self.0.query_row(
            "SELECT 1 + MAX((SELECT COALESCE(MAX(id), 0) FROM edits),
                            (SELECT COALESCE(MAX(id), 0) FROM speaker_identities))",
            [],
            |r| r.get(0),
        )?)
    }

    fn set_rev(&mut self, meeting: MeetingId, rev: i64) -> StoreResult<()> {
        self.0.execute(
            "UPDATE meetings SET correction_rev = ?2 WHERE id = ?1",
            params![meeting.0, rev],
        )?;
        Ok(())
    }

    fn put_base(&mut self, run: RunId, data: &str) -> StoreResult<()> {
        self.0.execute(
            "INSERT INTO run_base (run_id, data) VALUES (?1, ?2)",
            params![run.0, data],
        )?;
        Ok(())
    }

    fn put_identity(&mut self, person: &Identity) -> StoreResult<()> {
        let (state, name) = match &person.name {
            GivenName::None => ("none", None),
            GivenName::Set(name) => ("set", Some(name)),
            GivenName::Cleared => ("cleared", None),
        };
        self.0
            .prepare_cached(
                "INSERT INTO speaker_identities (id, meeting_id, origin, name, name_state, color,
                    same_as, same_as_guess, dismissed_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (id) DO UPDATE SET name = excluded.name,
                    name_state = excluded.name_state, color = excluded.color,
                    same_as = excluded.same_as, same_as_guess = excluded.same_as_guess,
                    dismissed_at = excluded.dismissed_at",
            )?
            .execute(params![
                person.id,
                person.meeting.0,
                if person.by_user { "user" } else { "engine" },
                name,
                state,
                person.color,
                person.same_as,
                person.is_guess,
                person.dismissed_at,
                person.created_at
            ])?;
        Ok(())
    }

    fn put_edit(&mut self, e: &EditRow) -> StoreResult<()> {
        self.0
            .prepare_cached(
                "INSERT INTO edits (id, meeting_id, action_id, seq, kind, channel, start_ms, end_ms,
                    source_run_id, payload, kept_over, rev, created_at, undone_at, closed_by)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT (id) DO UPDATE SET start_ms = excluded.start_ms,
                    end_ms = excluded.end_ms, source_run_id = excluded.source_run_id,
                    payload = excluded.payload, kept_over = excluded.kept_over,
                    rev = excluded.rev, undone_at = excluded.undone_at,
                    closed_by = excluded.closed_by",
            )?
            .execute(params![
                e.id,
                e.meeting_id.0,
                e.action_id,
                e.seq,
                e.kind.as_str(),
                e.channel.as_str(),
                e.start_ms,
                e.end_ms,
                e.source_run.map(|r| r.0),
                e.payload,
                e.kept_over,
                e.rev,
                e.created_at,
                e.undone_at,
                e.closed_by.map(ClosedBy::as_str)
            ])?;
        Ok(())
    }

    fn put_edit_run(&mut self, meeting: MeetingId, r: &EditRun) -> StoreResult<()> {
        self.0
            .prepare_cached(
                "INSERT INTO edit_runs (edit_id, run_id, meeting_id, state, reason, place)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (edit_id, run_id) DO UPDATE SET state = excluded.state,
                    reason = excluded.reason, place = excluded.place",
            )?
            .execute(params![
                r.edit_id,
                r.run_id.0,
                meeting.0,
                r.state.as_str(),
                r.reason,
                r.place
            ])?;
        Ok(())
    }

    fn insert_speaker(&mut self, row: &SpeakerRow) -> StoreResult<SpeakerId> {
        let s = &row.speaker;
        self.0.execute(
            "INSERT INTO speakers (run_id, meeting_id, channel, engine_label)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                s.run_id.0,
                s.meeting_id.0,
                s.channel.as_str(),
                s.engine_label
            ],
        )?;
        let id = SpeakerId(self.0.last_insert_rowid());
        let mut row = row.clone();
        row.speaker.id = id;
        self.write_speaker(&row)?;
        Ok(id)
    }

    fn write_speaker(&mut self, row: &SpeakerRow) -> StoreResult<()> {
        let s = &row.speaker;
        self.0.execute(
            "UPDATE speakers SET display_name = ?2, color = ?3, global_id = ?4, merged_into = ?5,
                needs_review = ?6, name_anchor_start_ms = ?7, name_anchor_end_ms = ?8,
                identity_id = ?9
             WHERE id = ?1",
            params![
                s.id.0,
                s.display_name,
                s.color,
                s.global_id,
                s.merged_into.map(|r| r.0),
                s.needs_review,
                s.name_anchor_start_ms,
                s.name_anchor_end_ms,
                row.person
            ],
        )?;
        Ok(())
    }

    fn remove_line(&mut self, id: SegmentId) -> StoreResult<()> {
        // Its words go with it.
        self.0
            .execute("DELETE FROM segments WHERE id = ?1", [id.0])?;
        Ok(())
    }

    fn shift_lines(&mut self, run: RunId, shifts: &[SeqShift]) -> StoreResult<()> {
        // Where a line goes can still be the number of one that has to move:
        // with several ranges all go below zero first.
        let away = "UPDATE segments SET seq = -1 - (seq + ?4)
                    WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3";
        let at_once = "UPDATE segments SET seq = seq + ?4
                       WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3";
        let several = shifts.len() > 1;
        for s in shifts {
            self.0.execute(
                if several { away } else { at_once },
                params![run.0, s.from, s.to, s.by],
            )?;
        }
        if several {
            self.0.execute(
                "UPDATE segments SET seq = -1 - seq WHERE run_id = ?1 AND seq < 0",
                [run.0],
            )?;
        }
        Ok(())
    }

    fn write_line(&mut self, line: &NewLine) -> StoreResult<SegmentId> {
        let id = match line.id {
            Some(id) => {
                self.0.execute(
                    "UPDATE segments SET speaker_id = ?2, start_ms = ?3, end_ms = ?4, seq = ?5,
                        channel = ?6, corrected = ?7
                     WHERE id = ?1",
                    params![
                        id.0,
                        line.speaker.0,
                        line.start_ms,
                        line.end_ms,
                        line.seq,
                        line.channel.as_str(),
                        line.corrected
                    ],
                )?;
                // Naming `text` in an UPDATE writes the line into the search
                // index again, also with the same text.
                self.0.execute(
                    "UPDATE segments SET text = ?2 WHERE id = ?1 AND text <> ?2",
                    params![id.0, line.text],
                )?;
                self.0
                    .execute("DELETE FROM words WHERE segment_id = ?1", [id.0])?;
                id
            }
            None => {
                self.0.execute(
                    "INSERT INTO segments (run_id, meeting_id, speaker_id, start_ms, end_ms, text,
                        seq, channel, corrected)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        line.run.0,
                        line.meeting.0,
                        line.speaker.0,
                        line.start_ms,
                        line.end_ms,
                        line.text,
                        line.seq,
                        line.channel.as_str(),
                        line.corrected
                    ],
                )?;
                SegmentId(self.0.last_insert_rowid())
            }
        };
        let mut insert = self.0.prepare_cached(
            "INSERT INTO words (segment_id, meeting_id, start_ms, end_ms, text, confidence,
                raw_label, margin, overlap, raw_text, edited, ord, sep)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?;
        for ((w, edited), ord) in line.words.iter().zip(0i64..) {
            insert.execute(params![
                id.0,
                line.meeting.0,
                w.start_ms,
                w.end_ms,
                w.text,
                w.confidence.map(f64::from),
                w.raw_label,
                w.margin.map(f64::from),
                w.overlap,
                w.raw_text,
                edited,
                ord,
                w.sep
            ])?;
        }
        Ok(id)
    }

    fn show_run(&mut self, meeting: MeetingId, run: RunId) -> StoreResult<()> {
        // The trigger asks the same.
        check_accounts(&edit_marks(self.0, meeting)?, &edit_runs(self.0, run)?, run)?;
        self.0.execute(
            "UPDATE meetings SET current_run_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![meeting.0, run.0, now_ms()],
        )?;
        Ok(())
    }

    fn finish_run(&mut self, run: RunId) -> StoreResult<()> {
        self.0.execute(
            "UPDATE transcript_runs SET status = 'done', finished_at = ?2 WHERE id = ?1",
            params![run.0, now_ms()],
        )?;
        Ok(())
    }

    fn set_pending(&mut self, run: RunId, pending: bool) -> StoreResult<()> {
        self.0.execute(
            "UPDATE transcript_runs SET pending = ?2 WHERE id = ?1",
            params![run.0, pending],
        )?;
        Ok(())
    }

    fn delete_run(&mut self, run: RunId) -> StoreResult<()> {
        delete_run(self.0, run)
    }

    fn savepoint(&mut self, _: MeetingId) -> StoreResult<()> {
        Ok(self.0.execute_batch("SAVEPOINT part")?)
    }

    fn keep(&mut self) -> StoreResult<()> {
        Ok(self.0.execute_batch("RELEASE part")?)
    }

    fn take_back(&mut self) -> StoreResult<()> {
        Ok(self.0.execute_batch("ROLLBACK TO part; RELEASE part")?)
    }
}
