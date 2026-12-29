//! [`CorrectionBackend`] over the state of a [`MemoryStore`]; what is written
//! is decided in `store::commands` and `store::switch`.

use std::sync::MutexGuard;

use super::{now_ms, MemoryStore, SegRow, State, Words};
use crate::corrections::BaseWord;
use crate::store::corrections::{
    check_accounts, CorrectionBackend, EditMark, EditRow, Head, Identity, LineRow, NewLine, RunRow,
    SpeakerRow,
};
use crate::store::{StoreError, StoreResult};
use crate::types::{
    EditRun, MeetingId, RunId, RunKind, RunStatus, Segment, SegmentId, SpeakerId, Word, WordId,
};
use crate::views::{SegmentView, SeqShift, SpeakerView};

impl MemoryStore {
    /// Runs `f` under the store's lock. An error, or a panic, takes back all
    /// it wrote: the rows of `meeting` are put back (ids handed out are not).
    pub(in crate::store) fn transact<T>(
        &self,
        meeting: MeetingId,
        f: impl FnOnce(&mut dyn CorrectionBackend) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let st = self.lock()?;
        let mut open = Open {
            before: Some((meeting, st.copy_of(meeting))),
            st,
        };
        let out = f(&mut *open.st)?;
        open.before = None;
        Ok(out)
    }

    /// [`MemoryStore::transact`] on the meeting of a speaker.
    pub(super) fn for_speaker<T>(
        &self,
        id: SpeakerId,
        f: impl FnOnce(&mut dyn CorrectionBackend) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let meeting = self.lock()?.speaker(id)?.meeting_id;
        self.transact(meeting, f)
    }
}

/// The store while it is written to.
struct Open<'a> {
    st: MutexGuard<'a, State>,
    /// What to put back, unless it goes well.
    before: Option<(MeetingId, State)>,
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.st.saved.clear();
        if let Some((meeting, before)) = self.before.take() {
            self.st.put_back(meeting, before);
        }
    }
}

impl State {
    /// The rows of `meeting` that the backend can write.
    fn copy_of(&self, meeting: MeetingId) -> State {
        let runs = self.runs.values().filter(|r| r.meeting_id == meeting);
        let runs: Vec<RunId> = runs.map(|r| r.id).collect();
        let mut copy = State::default();
        let row = self.meetings.get(&meeting);
        copy.meetings.extend(row.map(|m| (meeting, m.clone())));
        for run in runs {
            copy.runs
                .extend(self.runs.get(&run).map(|r| (run, r.clone())));
            copy.origins
                .extend(self.origins.get(&run).map(|o| (run, *o)));
            copy.pending.extend(self.pending.get(&run));
            let live = self.live.iter().filter(|u| u.run_id == run);
            copy.live.extend(live.cloned());
            let echo = self.echo_dropped.get(&run);
            copy.echo_dropped.extend(echo.map(|e| (run, e.clone())));
            if let Some(lines) = self.run_segments.get(&run) {
                let rows = lines.iter().filter_map(|id| self.segments.get(id));
                copy.segments.extend(rows.map(|r| (r.seg.id, r.clone())));
                copy.run_segments.insert(run, lines.clone());
            }
            let base = self.bases.get(&run);
            copy.bases.extend(base.map(|b| (run, b.clone())));
            let rows = self.edit_runs.range((run, i64::MIN)..=(run, i64::MAX));
            copy.edit_runs.extend(rows.map(|(k, r)| (*k, r.clone())));
        }
        let speakers = self
            .speakers
            .iter()
            .filter(|(_, s)| s.meeting_id == meeting);
        copy.speakers
            .extend(speakers.map(|(id, s)| (*id, s.clone())));
        let persons = self.persons.iter();
        let persons = persons.filter(|(s, _)| copy.speakers.contains_key(s));
        copy.persons.extend(persons.map(|(s, p)| (*s, *p)));
        let people = self.identities.iter().filter(|(_, p)| p.meeting == meeting);
        copy.identities
            .extend(people.map(|(id, p)| (*id, p.clone())));
        let edits = self.edits.iter().filter(|e| e.meeting_id == meeting);
        copy.edits.extend(edits.cloned());
        copy.revs
            .extend(self.revs.get(&meeting).map(|r| (meeting, *r)));
        copy
    }

    /// Puts the rows of [`State::copy_of`] in place of those of `meeting`.
    fn put_back(&mut self, meeting: MeetingId, copy: State) {
        let runs = self.runs.values().filter(|r| r.meeting_id == meeting);
        let runs: Vec<RunId> = runs.map(|r| r.id).collect();
        for run in runs {
            self.remove_run(run);
        }
        self.identities.retain(|_, p| p.meeting != meeting);
        self.edits.retain(|e| e.meeting_id != meeting);
        self.revs.remove(&meeting);
        self.meetings.extend(copy.meetings);
        self.runs.extend(copy.runs);
        self.origins.extend(copy.origins);
        self.pending.extend(copy.pending);
        self.live.extend(copy.live);
        self.live.sort_by_key(|u| u.id);
        self.echo_dropped.extend(copy.echo_dropped);
        self.segments.extend(copy.segments);
        self.run_segments.extend(copy.run_segments);
        self.bases.extend(copy.bases);
        self.edit_runs.extend(copy.edit_runs);
        self.speakers.extend(copy.speakers);
        self.persons.extend(copy.persons);
        self.identities.extend(copy.identities);
        self.edits.extend(copy.edits);
        self.edits.sort_by_key(|e| e.id);
        self.revs.extend(copy.revs);
    }

    fn run_row(&self, id: RunId) -> StoreResult<RunRow> {
        let run = State::run(self, id)?;
        let origin = self.origins.get(&id);
        Ok(RunRow {
            id,
            meeting: run.meeting_id,
            engine_info: run.engine_info.clone(),
            operation: origin.map(|o| o.0),
            parent: origin.and_then(|o| o.1),
            is_live: run.kind == RunKind::Live,
            pending: self.pending.contains(&id),
        })
    }

    fn row_of(&self, id: SpeakerId) -> StoreResult<SpeakerRow> {
        Ok(SpeakerRow {
            speaker: self.speaker(id)?.clone(),
            person: self.persons.get(&id).copied(),
        })
    }

    /// Ids of `edits` and `speaker_identities` are given by the caller.
    fn taken(&mut self, id: i64) {
        self.next_id = self.next_id.max(id);
    }
}

fn line_row(seg: &Segment) -> LineRow {
    LineRow {
        id: seg.id,
        speaker: seg.speaker_id,
        channel: seg.channel,
        start_ms: seg.start_ms,
        end_ms: seg.end_ms,
        seq: seg.seq,
        text: seg.text.clone(),
    }
}

impl CorrectionBackend for State {
    fn head(&mut self, meeting: MeetingId) -> StoreResult<Head> {
        let m = self.meeting(meeting)?;
        Ok(Head {
            status: m.status,
            run: m.current_run_id,
            rev: self.revs.get(&meeting).copied().unwrap_or(0),
        })
    }

    fn run(&mut self, id: RunId) -> StoreResult<RunRow> {
        self.run_row(id)
    }

    fn runs(&mut self, meeting: MeetingId) -> StoreResult<Vec<RunRow>> {
        let runs = self.runs.values().filter(|r| r.meeting_id == meeting);
        runs.map(|r| self.run_row(r.id)).collect()
    }

    fn speaker(&mut self, id: SpeakerId) -> StoreResult<SpeakerRow> {
        self.row_of(id)
    }

    fn speakers(&mut self, run: RunId) -> StoreResult<Vec<SpeakerRow>> {
        let of_run = self.speakers.values().filter(|s| s.run_id == run);
        of_run.map(|s| self.row_of(s.id)).collect()
    }

    fn speaker_views(&mut self, run: RunId) -> StoreResult<Vec<SpeakerView>> {
        Ok(State::speaker_views(self, run))
    }

    fn identities(&mut self, meeting: MeetingId) -> StoreResult<Vec<Identity>> {
        let people = self.identities.values().filter(|p| p.meeting == meeting);
        Ok(people.cloned().collect())
    }

    fn base(&mut self, run: RunId) -> StoreResult<Option<String>> {
        Ok(self.bases.get(&run).cloned())
    }

    fn edits(&mut self, meeting: MeetingId) -> StoreResult<Vec<EditRow>> {
        let edits = self.edits.iter().filter(|e| e.meeting_id == meeting);
        Ok(edits.cloned().collect())
    }

    fn edit_runs(&mut self, run: RunId) -> StoreResult<Vec<EditRun>> {
        Ok(self.rows_of(run))
    }

    fn line(&mut self, id: SegmentId) -> StoreResult<(MeetingId, LineRow)> {
        let seg = &self.segment(id)?.seg;
        Ok((seg.meeting_id, line_row(seg)))
    }

    fn lines(&mut self, run: RunId) -> StoreResult<Vec<LineRow>> {
        let lines = self.lines_between(run, i64::MIN, i64::MAX);
        Ok(lines.map(|r| line_row(&r.seg)).collect())
    }

    fn line_count(&mut self, run: RunId) -> StoreResult<u32> {
        Ok(self.run_segments.get(&run).map_or(0, Vec::len) as u32)
    }

    fn line_views(&mut self, run: RunId, from: i64, to: i64) -> StoreResult<Vec<SegmentView>> {
        let lines = self.lines_between(run, from, to);
        Ok(lines.map(|r| self.segment_view(r)).collect())
    }

    fn line_words(&mut self, run: RunId, from: i64, to: i64) -> StoreResult<Vec<Word>> {
        Ok(State::line_words(self, run, from, to))
    }

    fn next_id(&mut self) -> StoreResult<i64> {
        Ok(self.next_id + 1)
    }

    fn set_rev(&mut self, meeting: MeetingId, rev: i64) -> StoreResult<()> {
        self.revs.insert(meeting, rev);
        Ok(())
    }

    fn put_base(&mut self, run: RunId, data: &str) -> StoreResult<()> {
        if self.bases.contains_key(&run) {
            return Err(StoreError::Conflict(format!("run {run} has a base")));
        }
        self.bases.insert(run, data.to_owned());
        Ok(())
    }

    fn put_identity(&mut self, person: &Identity) -> StoreResult<()> {
        self.taken(person.id);
        self.identities.insert(person.id, person.clone());
        Ok(())
    }

    fn put_edit(&mut self, edit: &EditRow) -> StoreResult<()> {
        self.taken(edit.id);
        match self.edits.binary_search_by_key(&edit.id, |e| e.id) {
            Ok(n) => self.edits[n] = edit.clone(),
            Err(n) => self.edits.insert(n, edit.clone()),
        }
        Ok(())
    }

    fn put_edit_run(&mut self, _: MeetingId, row: &EditRun) -> StoreResult<()> {
        let key = (row.run_id, row.edit_id);
        self.edit_runs.insert(key, row.clone());
        Ok(())
    }

    fn insert_speaker(&mut self, row: &SpeakerRow) -> StoreResult<SpeakerId> {
        let id = SpeakerId(self.alloc());
        let mut row = row.clone();
        row.speaker.id = id;
        self.write_speaker(&row)?;
        Ok(id)
    }

    fn write_speaker(&mut self, row: &SpeakerRow) -> StoreResult<()> {
        let id = row.speaker.id;
        self.speakers.insert(id, row.speaker.clone());
        match row.person {
            Some(person) => self.persons.insert(id, person),
            None => self.persons.remove(&id),
        };
        Ok(())
    }

    fn remove_line(&mut self, id: SegmentId) -> StoreResult<()> {
        if let Some(row) = self.segments.remove(&id) {
            let lines = self.run_segments.entry(row.seg.run_id).or_default();
            lines.retain(|l| *l != id);
        }
        Ok(())
    }

    fn shift_lines(&mut self, run: RunId, shifts: &[SeqShift]) -> StoreResult<()> {
        for id in self.run_segments.get(&run).into_iter().flatten() {
            let Some(row) = self.segments.get_mut(id) else {
                continue;
            };
            let seq = row.seg.seq;
            if let Some(s) = shifts.iter().find(|s| (s.from..s.to).contains(&seq)) {
                row.seg.seq += s.by;
            }
        }
        Ok(())
    }

    fn write_line(&mut self, line: &NewLine) -> StoreResult<SegmentId> {
        let id = line.id.unwrap_or_else(|| SegmentId(self.alloc()));
        let words = line.words.iter().map(|(w, edited)| {
            let w: BaseWord = w.clone();
            Word {
                id: WordId(self.alloc()),
                segment_id: id,
                meeting_id: line.meeting,
                start_ms: w.start_ms,
                end_ms: w.end_ms,
                text: w.text,
                confidence: w.confidence,
                raw_label: w.raw_label,
                margin: w.margin,
                overlap: w.overlap,
                raw_text: w.raw_text,
                edited: *edited,
                sep: w.sep,
            }
        });
        let words = Words::Stored(words.collect());
        let seg = Segment {
            id,
            run_id: line.run,
            meeting_id: line.meeting,
            speaker_id: line.speaker,
            start_ms: line.start_ms,
            end_ms: line.end_ms,
            text: line.text.clone(),
            seq: line.seq,
            channel: line.channel,
        };
        let corrected = line.corrected;
        let row = SegRow {
            seg,
            words,
            corrected,
        };
        self.segments.insert(id, row);
        let lines = self.run_segments.entry(line.run).or_default();
        if line.id.is_none() {
            lines.push(id);
        }
        // Until the last line is written two can have one number.
        lines.sort_by_key(|l| self.segments.get(l).map(|r| r.seg.seq));
        Ok(id)
    }

    fn show_run(&mut self, meeting: MeetingId, run: RunId) -> StoreResult<()> {
        let edits = self.edits.iter().filter(|e| e.meeting_id == meeting);
        let marks = edits.map(|e| EditMark {
            id: e.id,
            active: e.undone_at.is_none(),
        });
        check_accounts(&marks.collect::<Vec<_>>(), &self.rows_of(run), run)?;
        let m = self.meeting_mut(meeting)?;
        m.current_run_id = Some(run);
        m.updated_at = now_ms();
        Ok(())
    }

    fn finish_run(&mut self, run: RunId) -> StoreResult<()> {
        if let Some(r) = self.runs.get_mut(&run) {
            r.status = RunStatus::Done;
            r.finished_at = Some(now_ms());
        }
        Ok(())
    }

    fn set_pending(&mut self, run: RunId, pending: bool) -> StoreResult<()> {
        if pending {
            self.pending.insert(run);
        } else {
            self.pending.remove(&run);
        }
        Ok(())
    }

    fn delete_run(&mut self, run: RunId) -> StoreResult<()> {
        self.remove_run(run);
        Ok(())
    }

    fn savepoint(&mut self, meeting: MeetingId) -> StoreResult<()> {
        let copy = self.copy_of(meeting);
        self.saved.push((meeting, copy));
        Ok(())
    }

    fn keep(&mut self) -> StoreResult<()> {
        self.saved.pop();
        Ok(())
    }

    fn take_back(&mut self) -> StoreResult<()> {
        if let Some((meeting, copy)) = self.saved.pop() {
            self.put_back(meeting, copy);
        }
        Ok(())
    }
}
