//! In-memory [`Store`] and [`RunStore`]: the UI mock (`--demo`) and a
//! reference implementation for the conformance suite. Not persistent; one
//! mutex around all state.

mod corrections;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use super::commands::{self, Anchor};
use super::corrections::{EditRow, Identity};
use super::live::{latest_revisions, live_row, transcript_from_live};
use super::{
    is_hex_color, names, pick_playback_track, switch, Activation, CarryOverReport, Completion,
    Expect, NewAudioTrack, NewMeeting, NewTranscript, Operation, OriginalWords, RunStore,
    ScannedModelFile, Store, StoreError, StoreResult,
};
use crate::corrections::Base;
use crate::protocol::EngineWord;
use crate::transcript::SegmentOptions;
use crate::types::{
    new_id, AudioTrack, Channel, ClockAnchor, EchoDroppedWord, EditRun, LiveUtterance, Meeting,
    MeetingId, MeetingStatus, ModelFile, ModelFileId, RunId, RunKind, RunStatus, Segment,
    SegmentId, Speaker, SpeakerId, TrackId, TranscriptRun, Word, WordId,
};
use crate::views::{
    default_speaker_color, default_speaker_name, Corrected, Correction, MeetingDetail,
    MeetingSummary, ReviewList, SearchHit, SegmentView, Settings, ShownAt, SnippetPart,
    SpeakerView, TranscriptPage, TranscriptWords,
};

/// Characters of transcript text in [`MeetingSummary::preview`].
const PREVIEW_CHARS: usize = 200;
/// Characters of context before and after the first match in a snippet.
const SNIPPET_BEFORE: usize = 60;
const SNIPPET_AFTER: usize = 100;

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// In-memory implementation of [`Store`]. See [`MemoryStore::demo`] for the
/// seeded UI mock.
#[derive(Default)]
pub struct MemoryStore {
    pub(super) state: Mutex<State>,
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn lock(&self) -> StoreResult<MutexGuard<'_, State>> {
        // After a panic the store goes on, like `SqliteStore`.
        Ok(self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Words of a segment: stored, or synthesized from the text (seeded data, so
/// a 500-meeting mock does not hold half a million word rows).
#[derive(Clone)]
pub(super) enum Words {
    Stored(Vec<Word>),
    /// One word per whitespace-separated token, ids `first_id..`, times spread
    /// evenly over the segment.
    Synthetic {
        first_id: i64,
    },
}

#[derive(Clone)]
pub(super) struct SegRow {
    pub seg: Segment,
    pub words: Words,
    /// `segments.corrected`.
    pub corrected: bool,
}

#[derive(Default)]
pub(super) struct State {
    next_id: i64,
    pub meetings: BTreeMap<MeetingId, Meeting>,
    pub runs: BTreeMap<RunId, TranscriptRun>,
    pub tracks: BTreeMap<TrackId, AudioTrack>,
    pub speakers: BTreeMap<SpeakerId, Speaker>,
    pub segments: HashMap<SegmentId, SegRow>,
    /// Segment ids of each run in `seq` order; `seq` always equals the index.
    pub run_segments: HashMap<RunId, Vec<SegmentId>>,
    /// By id.
    pub edits: Vec<EditRow>,
    /// What became of each edit on each run.
    pub edit_runs: BTreeMap<(RunId, i64), EditRun>,
    /// `run_base.data`.
    pub bases: HashMap<RunId, String>,
    /// `speaker_identities`, and `speakers.identity_id`.
    pub identities: BTreeMap<i64, Identity>,
    pub persons: HashMap<SpeakerId, i64>,
    /// `meetings.correction_rev`; no entry: 0.
    pub revs: HashMap<MeetingId, i64>,
    pub settings: BTreeMap<String, String>,
    pub model_files: BTreeMap<ModelFileId, ModelFile>,
    /// Live utterance revisions in insertion order.
    pub live: Vec<LiveUtterance>,
    /// `(meeting, channel, sample_index) -> qpc_100ns`.
    pub anchors: BTreeMap<(MeetingId, Channel, i64), i64>,
    /// Words the echo gate removed, per run (`transcript_runs.echo_dropped`).
    pub echo_dropped: HashMap<RunId, Vec<EchoDroppedWord>>,
    /// `transcript_runs.operation` and `parent_run_id`, and `pending`.
    pub origins: HashMap<RunId, (Operation, Option<RunId>)>,
    pub pending: BTreeSet<RunId>,
    /// The savepoints of the transaction that runs now.
    saved: Vec<(MeetingId, State)>,
}

impl State {
    /// Next id; one counter for all tables keeps ids unique across kinds.
    pub fn alloc(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    /// Reserves `n` consecutive ids and returns the first.
    pub fn alloc_range(&mut self, n: usize) -> i64 {
        let first = self.next_id + 1;
        self.next_id += n as i64;
        first
    }

    fn meeting(&self, id: MeetingId) -> StoreResult<&Meeting> {
        self.meetings
            .get(&id)
            .ok_or_else(|| StoreError::not_found("meeting", id))
    }

    fn meeting_mut(&mut self, id: MeetingId) -> StoreResult<&mut Meeting> {
        self.meetings
            .get_mut(&id)
            .ok_or_else(|| StoreError::not_found("meeting", id))
    }

    fn run(&self, id: RunId) -> StoreResult<&TranscriptRun> {
        self.runs
            .get(&id)
            .ok_or_else(|| StoreError::not_found("run", id))
    }

    fn speaker(&self, id: SpeakerId) -> StoreResult<&Speaker> {
        self.speakers
            .get(&id)
            .ok_or_else(|| StoreError::not_found("speaker", id))
    }

    fn segment(&self, id: SegmentId) -> StoreResult<&SegRow> {
        self.segments
            .get(&id)
            .ok_or_else(|| StoreError::not_found("segment", id))
    }

    fn root(&self, id: SpeakerId) -> SpeakerId {
        self.speakers
            .get(&id)
            .and_then(|s| s.merged_into)
            .unwrap_or(id)
    }

    fn current_segments(&self, meeting: &Meeting) -> &[SegmentId] {
        meeting
            .current_run_id
            .and_then(|r| self.run_segments.get(&r))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn words_of(&self, row: &SegRow) -> Vec<Word> {
        match &row.words {
            Words::Stored(words) => words.clone(),
            Words::Synthetic { first_id } => synthesize_words(&row.seg, *first_id),
        }
    }

    /// The lines `from..to` (`seq`) of a run.
    fn lines_between(&self, run: RunId, from: i64, to: i64) -> impl Iterator<Item = &SegRow> {
        let lines = self.run_segments.get(&run).into_iter().flatten();
        lines
            .filter_map(|sid| self.segments.get(sid))
            .filter(move |row| from <= row.seg.seq && row.seg.seq < to)
    }

    /// Their words, line by line.
    fn line_words(&self, run: RunId, from: i64, to: i64) -> Vec<Word> {
        self.lines_between(run, from, to)
            .flat_map(|row| self.words_of(row))
            .collect()
    }

    fn segment_view(&self, row: &SegRow) -> SegmentView {
        let seg = &row.seg;
        let root = self.root(seg.speaker_id);
        let (name, color, needs_review) = match self.speakers.get(&root) {
            Some(s) => (display_name(s), display_color(s), s.needs_review),
            None => (
                "Unknown speaker".to_owned(),
                default_speaker_color("").into(),
                false,
            ),
        };
        SegmentView {
            id: seg.id,
            seq: seg.seq,
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
            text: seg.text.clone(),
            speaker_id: root,
            speaker_name: name,
            speaker_color: color,
            channel: seg.channel,
            needs_review,
            corrected: row.corrected,
        }
    }

    fn summary(&self, m: &Meeting) -> MeetingSummary {
        let segs = self.current_segments(m);
        let mut speakers = HashSet::new();
        let mut preview = String::new();
        let mut preview_chars = 0;
        for sid in segs {
            let Some(row) = self.segments.get(sid) else {
                continue;
            };
            speakers.insert(self.root(row.seg.speaker_id));
            if preview_chars < PREVIEW_CHARS {
                if !preview.is_empty() {
                    preview.push(' ');
                    preview_chars += 1;
                }
                for c in row.seg.text.chars() {
                    if preview_chars >= PREVIEW_CHARS {
                        break;
                    }
                    preview.push(c);
                    preview_chars += 1;
                }
            }
        }
        MeetingSummary {
            id: m.id,
            uid: m.uid.clone(),
            title: m.title.clone(),
            source: m.source,
            status: m.status,
            started_at: m.started_at,
            duration_ms: m.duration_ms,
            speaker_count: speakers.len() as u32,
            preview,
            audio_keep: m.audio_keep,
            created_at: m.created_at,
        }
    }

    fn speaker_views(&self, run: RunId) -> Vec<SpeakerView> {
        let mut own: HashMap<SpeakerId, (u32, i64)> = HashMap::new();
        for sid in self
            .run_segments
            .get(&run)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            if let Some(row) = self.segments.get(sid) {
                let e = own.entry(row.seg.speaker_id).or_default();
                e.0 += 1;
                e.1 += row.seg.end_ms - row.seg.start_ms;
            }
        }
        let run_speakers: Vec<&Speaker> =
            self.speakers.values().filter(|s| s.run_id == run).collect();
        let mut views: Vec<SpeakerView> = run_speakers
            .iter()
            .map(|s| {
                let (mut count, mut talk) = own.get(&s.id).copied().unwrap_or_default();
                if s.merged_into.is_none() {
                    for child in run_speakers.iter().filter(|c| c.merged_into == Some(s.id)) {
                        let (c, t) = own.get(&child.id).copied().unwrap_or_default();
                        count += c;
                        talk += t;
                    }
                }
                SpeakerView {
                    id: s.id,
                    channel: s.channel,
                    engine_label: s.engine_label.clone(),
                    display_name: s.display_name.clone(),
                    name: display_name(s),
                    color: display_color(s),
                    merged_into: s.merged_into,
                    needs_review: s.needs_review,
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
        views
    }

    fn sorted_model_files(&self) -> Vec<ModelFile> {
        let mut files: Vec<ModelFile> = self.model_files.values().cloned().collect();
        files.sort_by(|a, b| (a.role, &a.display_name, a.id).cmp(&(b.role, &b.display_name, b.id)));
        files
    }

    /// Inserts or updates one scanned file.
    pub fn upsert_model_file(&mut self, f: &ScannedModelFile, now_ms: i64) {
        let existing = self
            .model_files
            .values()
            .find(|m| m.path == f.path)
            .map(|m| (m.id, m.first_seen_at));
        let (id, first_seen_at) = match existing {
            Some(e) => e,
            None => (ModelFileId(self.alloc()), now_ms),
        };
        self.model_files.insert(
            id,
            ModelFile {
                id,
                path: f.path.clone(),
                role: f.role,
                architecture: f.architecture.clone(),
                display_name: f.display_name.clone(),
                quant: f.quant.clone(),
                size_bytes: f.size_bytes,
                sha256: f.sha256.clone(),
                source: f.source,
                capabilities: f.capabilities.clone(),
                manifest_name: f.manifest_name.clone(),
                first_seen_at,
                last_seen_at: now_ms,
                missing: false,
            },
        );
    }

    /// Removes a run and everything hanging off it; clears `current_run_id`
    /// where it pointed there.
    fn remove_run(&mut self, run: RunId) {
        self.runs.remove(&run);
        self.origins.remove(&run);
        for (_, parent) in self.origins.values_mut() {
            *parent = parent.filter(|p| *p != run);
        }
        self.pending.remove(&run);
        for e in &mut self.edits {
            e.source_run = e.source_run.filter(|r| *r != run);
        }
        self.echo_dropped.remove(&run);
        for sid in self.run_segments.remove(&run).unwrap_or_default() {
            self.segments.remove(&sid);
        }
        self.speakers.retain(|_, s| s.run_id != run);
        self.persons.retain(|s, _| self.speakers.contains_key(s));
        self.live.retain(|u| u.run_id != run);
        self.edit_runs.retain(|(r, _), _| *r != run);
        self.bases.remove(&run);
        for m in self.meetings.values_mut() {
            if m.current_run_id == Some(run) {
                m.current_run_id = None;
            }
        }
    }

    /// The rows of `run` in `edit_runs`, by edit id.
    fn rows_of(&self, run: RunId) -> Vec<EditRun> {
        let rows = self.edit_runs.range((run, i64::MIN)..=(run, i64::MAX));
        rows.map(|(_, r)| r.clone()).collect()
    }
}

fn display_name(s: &Speaker) -> String {
    s.display_name
        .clone()
        .unwrap_or_else(|| default_speaker_name(&s.engine_label))
}

fn display_color(s: &Speaker) -> String {
    s.color
        .clone()
        .unwrap_or_else(|| default_speaker_color(&s.engine_label).to_owned())
}

pub(super) fn synthesize_words(seg: &Segment, first_id: i64) -> Vec<Word> {
    let tokens: Vec<&str> = seg.text.split_whitespace().collect();
    let n = tokens.len().max(1) as i64;
    let span = (seg.end_ms - seg.start_ms).max(n);
    tokens
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let i = i as i64;
            Word {
                id: WordId(first_id + i),
                segment_id: seg.id,
                meeting_id: seg.meeting_id,
                start_ms: seg.start_ms + span * i / n,
                end_ms: seg.start_ms + span * (i + 1) / n,
                text: (*text).to_owned(),
                confidence: None,
                raw_label: None,
                margin: None,
                overlap: false,
                raw_text: None,
                edited: false,
                sep: None,
            }
        })
        .collect()
}

/// Byte ranges of case-insensitive matches of `needle` (already lowercased
/// chars) in `hay`.
fn find_matches(hay: &[(usize, char)], hay_len: usize, needle: &[char]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if needle.is_empty() || needle.len() > hay.len() {
        return out;
    }
    for start in 0..=hay.len() - needle.len() {
        if hay[start..start + needle.len()]
            .iter()
            .zip(needle)
            .all(|((_, c), n)| c == n)
        {
            let end_idx = start + needle.len();
            let end = hay.get(end_idx).map(|(b, _)| *b).unwrap_or(hay_len);
            out.push((hay[start].0, end));
        }
    }
    out
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Returns snippet parts if every term matches `text`.
fn match_and_snippet(text: &str, terms: &[Vec<char>]) -> Option<Vec<SnippetPart>> {
    let hay: Vec<(usize, char)> = text.char_indices().map(|(b, c)| (b, lower(c))).collect();
    let mut ranges = Vec::new();
    for term in terms {
        let found = find_matches(&hay, text.len(), term);
        if found.is_empty() {
            return None;
        }
        ranges.extend(found);
    }
    ranges.sort_unstable();
    // Merge overlapping or touching ranges.
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    // Window around the first match, on char boundaries.
    let first = merged[0];
    let char_starts: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    let first_char = char_starts.partition_point(|&b| b < first.0);
    let last_char = char_starts.partition_point(|&b| b < first.1);
    let win_start_char = first_char.saturating_sub(SNIPPET_BEFORE);
    let win_end_char = (last_char + SNIPPET_AFTER).min(char_starts.len());
    let win_start = char_starts[win_start_char];
    let win_end = char_starts.get(win_end_char).copied().unwrap_or(text.len());

    let mut parts = Vec::new();
    let mut push = |s: &str, hit: bool| {
        if !s.is_empty() {
            parts.push(SnippetPart {
                text: s.to_owned(),
                hit,
            });
        }
    };
    if win_start > 0 {
        push("…", false);
    }
    let mut cursor = win_start;
    for (s, e) in merged {
        if e <= win_start || s >= win_end {
            continue;
        }
        let (s, e) = (s.max(win_start), e.min(win_end));
        push(&text[cursor..s], false);
        push(&text[s..e], true);
        cursor = e;
    }
    push(&text[cursor..win_end], false);
    if win_end < text.len() {
        push("…", false);
    }
    Some(parts)
}

impl MemoryStore {
    /// Writes a transcript into `run`. With `reuse_speakers` (live
    /// materialisation) the run may already hold speaker rows from
    /// `live_speaker`; they are reused, and only segments make it a conflict.
    fn write_transcript(
        &self,
        run: RunId,
        t: &NewTranscript,
        reuse_speakers: bool,
    ) -> StoreResult<()> {
        let mut st = self.lock()?;
        let meeting_id = st.run(run)?.meeting_id;
        let has_rows = st.run_segments.get(&run).is_some_and(|v| !v.is_empty())
            || (!reuse_speakers && st.speakers.values().any(|s| s.run_id == run));
        if has_rows {
            return Err(StoreError::Conflict(format!(
                "run {run} already has a transcript"
            )));
        }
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

        let t = &*t.without_empty_lines();
        let existing: HashMap<(Channel, String), SpeakerId> = if reuse_speakers {
            st.speakers
                .values()
                .filter(|s| s.run_id == run)
                .map(|s| ((s.channel, s.engine_label.clone()), s.id))
                .collect()
        } else {
            HashMap::new()
        };
        let speaker_ids: Vec<SpeakerId> = t
            .speakers
            .iter()
            .map(|s| {
                if let Some(id) = existing.get(&(s.channel, s.engine_label.clone())) {
                    return *id;
                }
                let id = SpeakerId(st.alloc());
                st.speakers.insert(
                    id,
                    Speaker {
                        id,
                        run_id: run,
                        meeting_id,
                        channel: s.channel,
                        engine_label: s.engine_label.clone(),
                        display_name: s.display_name.clone(),
                        color: s.color.clone(),
                        global_id: None,
                        merged_into: None,
                        needs_review: s.needs_review,
                        name_anchor_start_ms: None,
                        name_anchor_end_ms: None,
                    },
                );
                id
            })
            .collect();
        let segment_ids: Vec<SegmentId> =
            t.segments.iter().map(|_| SegmentId(st.alloc())).collect();
        let mut words_by_segment: Vec<Vec<Word>> = vec![Vec::new(); t.segments.len()];
        for w in &t.words {
            let id = WordId(st.alloc());
            words_by_segment[w.segment].push(Word {
                id,
                segment_id: segment_ids[w.segment],
                meeting_id,
                start_ms: w.start_ms,
                end_ms: w.end_ms,
                text: w.text.clone(),
                confidence: w.confidence,
                raw_label: w.raw_label.clone(),
                margin: w.margin,
                overlap: w.overlap,
                raw_text: w.raw_text.clone(),
                edited: false,
                sep: None,
            });
        }
        for ((i, seg), words) in t.segments.iter().enumerate().zip(words_by_segment) {
            let id = segment_ids[i];
            st.segments.insert(
                id,
                SegRow {
                    seg: Segment {
                        id,
                        run_id: run,
                        meeting_id,
                        speaker_id: speaker_ids[seg.speaker],
                        start_ms: seg.start_ms,
                        end_ms: seg.end_ms,
                        text: seg.text.clone(),
                        seq: i as i64,
                        channel: seg.channel.unwrap_or(t.speakers[seg.speaker].channel),
                    },
                    words: Words::Stored(words),
                    corrected: false,
                },
            );
        }
        st.run_segments.insert(run, segment_ids);
        Ok(())
    }
}

impl Store for MemoryStore {
    fn list_meetings(&self) -> StoreResult<Vec<MeetingSummary>> {
        let st = self.lock()?;
        let mut meetings: Vec<&Meeting> = st.meetings.values().collect();
        meetings.sort_by_key(|m| (std::cmp::Reverse(m.started_at), std::cmp::Reverse(m.id)));
        Ok(meetings.into_iter().map(|m| st.summary(m)).collect())
    }

    fn get_meeting(&self, id: MeetingId) -> StoreResult<MeetingDetail> {
        let st = self.lock()?;
        let meeting = st.meeting(id)?.clone();
        let current_run = meeting
            .current_run_id
            .and_then(|r| st.runs.get(&r).cloned());
        let speakers = meeting
            .current_run_id
            .map(|r| commands::listed(st.speaker_views(r)))
            .unwrap_or_default();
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
        let st = self.lock()?;
        let meeting = st.meeting(id)?;
        Ok(st
            .current_segments(meeting)
            .iter()
            .skip(offset as usize)
            .take(limit as usize)
            .filter_map(|sid| st.segments.get(sid))
            .map(|row| st.segment_view(row))
            .collect())
    }

    fn get_words(&self, id: MeetingId, from_ms: i64, to_ms: i64) -> StoreResult<Vec<Word>> {
        let st = self.lock()?;
        let meeting = st.meeting(id)?;
        let mut words: Vec<Word> = st
            .current_segments(meeting)
            .iter()
            .filter_map(|sid| st.segments.get(sid))
            .filter(|row| row.seg.end_ms > from_ms && row.seg.start_ms < to_ms)
            .flat_map(|row| st.words_of(row))
            .filter(|w| w.end_ms > from_ms && w.start_ms < to_ms)
            .collect();
        words.sort_by_key(|w| (w.start_ms, w.id));
        Ok(words)
    }

    fn search(&self, query: &str, limit: u32) -> StoreResult<Vec<SearchHit>> {
        let terms: Vec<Vec<char>> = query
            .split_whitespace()
            .map(|t| t.chars().map(lower).collect())
            .collect();
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let st = self.lock()?;
        let mut meetings: Vec<&Meeting> = st.meetings.values().collect();
        meetings.sort_by_key(|m| (std::cmp::Reverse(m.started_at), std::cmp::Reverse(m.id)));
        let mut hits = Vec::new();
        for m in meetings {
            for sid in st.current_segments(m) {
                let Some(row) = st.segments.get(sid) else {
                    continue;
                };
                if let Some(snippet) = match_and_snippet(&row.seg.text, &terms) {
                    let root = st.root(row.seg.speaker_id);
                    hits.push(SearchHit {
                        meeting_id: m.id,
                        meeting_title: m.title.clone(),
                        meeting_started_at: m.started_at,
                        segment_id: row.seg.id,
                        start_ms: row.seg.start_ms,
                        speaker_name: st.speakers.get(&root).map(display_name).unwrap_or_default(),
                        snippet,
                    });
                    if hits.len() >= limit as usize {
                        return Ok(hits);
                    }
                }
            }
        }
        Ok(hits)
    }

    fn list_audio_tracks(&self, id: MeetingId) -> StoreResult<Vec<AudioTrack>> {
        let st = self.lock()?;
        st.meeting(id)?;
        Ok(st
            .tracks
            .values()
            .filter(|t| t.meeting_id == id)
            .cloned()
            .collect())
    }

    fn playback_track(&self, id: MeetingId) -> StoreResult<Option<AudioTrack>> {
        let source = self.lock()?.meeting(id)?.source;
        Ok(pick_playback_track(source, &self.list_audio_tracks(id)?))
    }

    fn rename_speaker(
        &self,
        id: SpeakerId,
        name: &str,
        anchor_segment: Option<SegmentId>,
    ) -> StoreResult<()> {
        self.for_speaker(id, |b| {
            commands::rename(b, id, name, Anchor::from(anchor_segment))
        })
    }

    fn rename_speaker_at(
        &self,
        id: SpeakerId,
        name: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> StoreResult<()> {
        self.for_speaker(id, |b| {
            commands::rename(b, id, name, Anchor::Time(start_ms, end_ms))
        })
    }

    fn set_speaker_color(&self, id: SpeakerId, color: &str) -> StoreResult<()> {
        self.for_speaker(id, |b| commands::recolour(b, id, color))
    }

    fn merge_speakers(&self, from: SpeakerId, into: SpeakerId) -> StoreResult<()> {
        self.for_speaker(from, |b| commands::merge(b, from, into))
    }

    fn unmerge_speaker(&self, id: SpeakerId) -> StoreResult<()> {
        self.for_speaker(id, |b| commands::unmerge(b, id))
    }

    fn mark_reviewed(&self, id: SpeakerId) -> StoreResult<()> {
        self.for_speaker(id, |b| commands::reviewed(b, id))
    }

    fn reassign_segment(&self, segment: SegmentId, to: SpeakerId) -> StoreResult<()> {
        let meeting = self.lock()?.segment(segment)?.seg.meeting_id;
        self.transact(meeting, |b| commands::reassign(b, segment, to))
    }

    fn split_segment(&self, segment: SegmentId, at_word: WordId) -> StoreResult<SegmentId> {
        let meeting = self.lock()?.segment(segment)?.seg.meeting_id;
        self.transact(meeting, |b| commands::split(b, segment, at_word))
    }

    fn set_meeting_title(&self, id: MeetingId, title: &str) -> StoreResult<()> {
        let mut st = self.lock()?;
        let m = st.meeting_mut(id)?;
        m.title = title.trim().to_owned();
        m.updated_at = now_ms();
        Ok(())
    }

    fn set_audio_keep(&self, id: MeetingId, keep: bool) -> StoreResult<()> {
        let mut st = self.lock()?;
        let m = st.meeting_mut(id)?;
        m.audio_keep = keep;
        m.updated_at = now_ms();
        Ok(())
    }

    fn delete_meeting(&self, id: MeetingId) -> StoreResult<()> {
        let mut st = self.lock()?;
        st.meetings
            .remove(&id)
            .ok_or_else(|| StoreError::not_found("meeting", id))?;
        let runs: Vec<RunId> = st
            .runs
            .values()
            .filter(|r| r.meeting_id == id)
            .map(|r| r.id)
            .collect();
        for run in runs {
            st.remove_run(run);
        }
        st.speakers.retain(|_, s| s.meeting_id != id);
        st.tracks.retain(|_, t| t.meeting_id != id);
        st.edits.retain(|e| e.meeting_id != id);
        st.identities.retain(|_, p| p.meeting != id);
        st.revs.remove(&id);
        st.anchors.retain(|(m, _, _), _| *m != id);
        Ok(())
    }

    fn get_settings(&self) -> StoreResult<Settings> {
        Ok(Settings(self.lock()?.settings.clone()))
    }

    fn set_setting(&self, key: &str, value: &str) -> StoreResult<()> {
        if key.trim().is_empty() {
            return Err(StoreError::Invalid("setting key must not be empty".into()));
        }
        self.lock()?
            .settings
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn remove_setting(&self, key: &str) -> StoreResult<()> {
        if key.trim().is_empty() {
            return Err(StoreError::Invalid("setting key must not be empty".into()));
        }
        self.lock()?.settings.remove(key);
        Ok(())
    }

    fn list_model_files(&self) -> StoreResult<Vec<ModelFile>> {
        Ok(self.lock()?.sorted_model_files())
    }

    fn sync_model_files(
        &self,
        found: &[ScannedModelFile],
        now_ms: i64,
    ) -> StoreResult<Vec<ModelFile>> {
        let mut st = self.lock()?;
        let seen: HashSet<&str> = found.iter().map(|f| f.path.as_str()).collect();
        if seen.len() != found.len() {
            return Err(StoreError::Invalid("duplicate path in scan".into()));
        }
        for f in found {
            st.upsert_model_file(f, now_ms);
        }
        for m in st.model_files.values_mut() {
            if !seen.contains(m.path.as_str()) {
                m.missing = true;
            }
        }
        Ok(st.sorted_model_files())
    }

    fn create_meeting(&self, new: NewMeeting) -> StoreResult<Meeting> {
        let mut st = self.lock()?;
        let now = now_ms();
        let meeting = Meeting {
            id: MeetingId(st.alloc()),
            uid: new_id(),
            title: new.title,
            source: new.source,
            source_path: new.source_path,
            language: new.language,
            diarize_mic: new.diarize_mic,
            started_at: new.started_at,
            ended_at: None,
            duration_ms: None,
            status: new.status,
            current_run_id: None,
            audio_keep: false,
            created_at: now,
            updated_at: now,
        };
        st.meetings.insert(meeting.id, meeting.clone());
        Ok(meeting)
    }

    fn set_meeting_status(&self, id: MeetingId, status: MeetingStatus) -> StoreResult<()> {
        let mut st = self.lock()?;
        let m = st.meeting_mut(id)?;
        m.status = status;
        m.updated_at = now_ms();
        Ok(())
    }

    fn finish_meeting(&self, id: MeetingId, ended_at: i64, duration_ms: i64) -> StoreResult<()> {
        let mut st = self.lock()?;
        let m = st.meeting_mut(id)?;
        m.ended_at = Some(ended_at);
        m.duration_ms = Some(duration_ms);
        m.updated_at = now_ms();
        Ok(())
    }

    fn add_audio_track(&self, track: NewAudioTrack) -> StoreResult<AudioTrack> {
        let mut st = self.lock()?;
        st.meeting(track.meeting_id)?;
        let row = AudioTrack {
            id: TrackId(st.alloc()),
            meeting_id: track.meeting_id,
            channel: track.channel,
            path: track.path,
            format: track.format,
            sample_rate: track.sample_rate,
            channels: track.channels,
            duration_ms: track.duration_ms,
            size_bytes: track.size_bytes,
            channel_frames: track.channel_frames,
        };
        st.tracks.insert(row.id, row.clone());
        Ok(row)
    }

    fn create_run(
        &self,
        meeting: MeetingId,
        kind: RunKind,
        engine_info: serde_json::Value,
    ) -> StoreResult<TranscriptRun> {
        let mut st = self.lock()?;
        st.meeting(meeting)?;
        let run = TranscriptRun {
            id: RunId(st.alloc()),
            meeting_id: meeting,
            kind,
            engine_info,
            started_at: now_ms(),
            finished_at: None,
            status: RunStatus::Running,
        };
        st.runs.insert(run.id, run.clone());
        Ok(run)
    }

    fn insert_transcript(&self, run: RunId, t: &NewTranscript) -> StoreResult<()> {
        self.write_transcript(run, t, false)
    }

    fn finish_run(&self, run: RunId, status: RunStatus) -> StoreResult<()> {
        let mut st = self.lock()?;
        let r = st
            .runs
            .get_mut(&run)
            .ok_or_else(|| StoreError::not_found("run", run))?;
        r.status = status;
        r.finished_at = Some(now_ms());
        Ok(())
    }

    fn set_current_run(&self, meeting: MeetingId, run: RunId) -> StoreResult<()> {
        self.activate(meeting, run, Expect::Anything).map(|_| ())
    }
}

impl RunStore for MemoryStore {
    fn get_run(&self, run: RunId) -> StoreResult<TranscriptRun> {
        self.lock()?.run(run).cloned()
    }

    fn list_runs(&self, meeting: MeetingId) -> StoreResult<Vec<TranscriptRun>> {
        let st = self.lock()?;
        st.meeting(meeting)?;
        Ok(st
            .runs
            .values()
            .filter(|r| r.meeting_id == meeting)
            .cloned()
            .collect())
    }

    fn delete_run(&self, run: RunId) -> StoreResult<()> {
        let mut st = self.lock()?;
        st.run(run)?;
        st.remove_run(run);
        Ok(())
    }

    fn run_speakers(&self, run: RunId) -> StoreResult<Vec<Speaker>> {
        let st = self.lock()?;
        st.run(run)?;
        let of_run = st.speakers.values().filter(|s| s.run_id == run);
        Ok(of_run.cloned().collect())
    }

    fn heard(&self, run: RunId) -> StoreResult<Base> {
        commands::heard(&mut *self.lock()?, run)
    }

    fn carry_over(&self, from_run: RunId, to_run: RunId) -> StoreResult<CarryOverReport> {
        let meeting = self.get_run(to_run)?.meeting_id;
        self.transact(meeting, |b| switch::rehearse(b, from_run, to_run))
    }

    fn carry_over_identity(&self, from_run: RunId, to_run: RunId) -> StoreResult<CarryOverReport> {
        self.carry_over(from_run, to_run)
    }

    fn activate(&self, meeting: MeetingId, run: RunId, expect: Expect) -> StoreResult<Activation> {
        self.transact(meeting, |b| switch::activate(b, meeting, run, expect))
    }

    fn complete_run(
        &self,
        meeting: MeetingId,
        run: RunId,
        expect: Expect,
    ) -> StoreResult<Completion> {
        let done = self.transact(meeting, |b| switch::complete_run(b, meeting, run, expect));
        done.or_else(|first| {
            let kept = self.transact(meeting, |b| switch::keep_finished(b, meeting, run, &first));
            kept.map_err(|_| first)
        })
    }

    fn pending_run(&self, meeting: MeetingId) -> StoreResult<Option<RunId>> {
        let st = self.lock()?;
        let runs = st.runs.values().filter(|r| r.meeting_id == meeting);
        Ok(runs.map(|r| r.id).find(|r| st.pending.contains(r)))
    }

    fn set_run_origin(
        &self,
        run: RunId,
        operation: Operation,
        parent: Option<RunId>,
    ) -> StoreResult<()> {
        let mut st = self.lock()?;
        let meeting = st.run(run)?.meeting_id;
        if let Some(parent) = parent {
            if st.run(parent)?.meeting_id != meeting {
                return Err(StoreError::Invalid(format!(
                    "run {parent} does not belong to meeting {meeting}"
                )));
            }
        }
        st.origins.insert(run, (operation, parent));
        Ok(())
    }

    fn needed_as_evidence(&self, run: RunId) -> StoreResult<bool> {
        names::needed_as_evidence(&mut *self.lock()?, run)
    }

    fn give_person(&self, meeting: MeetingId, person: i64, to: SpeakerId) -> StoreResult<()> {
        self.transact(meeting, |b| names::give(b, meeting, person, to))
    }

    fn dismiss_person(&self, meeting: MeetingId, person: i64) -> StoreResult<()> {
        self.transact(meeting, |b| names::dismiss(b, meeting, person))
    }

    fn run_segments(&self, run: RunId) -> StoreResult<Vec<Segment>> {
        let st = self.lock()?;
        st.run(run)?;
        Ok(st
            .run_segments
            .get(&run)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|sid| st.segments.get(sid))
            .map(|row| row.seg.clone())
            .collect())
    }

    fn run_words(&self, run: RunId) -> StoreResult<Vec<Word>> {
        let st = self.lock()?;
        st.run(run)?;
        let mut words: Vec<Word> = st
            .run_segments
            .get(&run)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|sid| st.segments.get(sid))
            .flat_map(|row| st.words_of(row))
            .collect();
        words.sort_by_key(|w| (w.start_ms, w.id));
        Ok(words)
    }

    fn edit_runs(&self, run: RunId) -> StoreResult<Vec<EditRun>> {
        let st = self.lock()?;
        st.run(run)?;
        Ok(st.rows_of(run))
    }

    fn line_words(&self, run: RunId, from_seq: i64, to_seq: i64) -> StoreResult<Vec<Word>> {
        let st = self.lock()?;
        st.run(run)?;
        Ok(st.line_words(run, from_seq, to_seq))
    }

    fn transcript_page(
        &self,
        meeting: MeetingId,
        offset: u32,
        limit: u32,
    ) -> StoreResult<TranscriptPage> {
        commands::transcript_page(&mut *self.lock()?, meeting, offset, limit)
    }

    fn transcript_words(
        &self,
        meeting: MeetingId,
        from_seq: i64,
        to_seq: i64,
    ) -> StoreResult<TranscriptWords> {
        commands::transcript_words(&mut *self.lock()?, meeting, from_seq, to_seq)
    }

    fn all_speakers(&self, meeting: MeetingId) -> StoreResult<Vec<SpeakerView>> {
        commands::all_speakers(&mut *self.lock()?, meeting)
    }

    fn correct(&self, at: &ShownAt, change: &Correction) -> StoreResult<Corrected> {
        self.transact(at.meeting_id, |b| commands::correct(b, at, change))
    }

    fn original_words(&self, meeting: MeetingId) -> StoreResult<OriginalWords> {
        commands::original_words(&mut *self.lock()?, meeting)
    }

    fn review(&self, meeting: MeetingId) -> StoreResult<ReviewList> {
        commands::review(&mut *self.lock()?, meeting)
    }

    fn append_live_utterance(
        &self,
        run: RunId,
        channel: Channel,
        utt: u32,
        rev: u32,
        words: &[EngineWord],
    ) -> StoreResult<i64> {
        let row = live_row(words);
        let mut st = self.lock()?;
        st.run(run)?;
        if st
            .live
            .iter()
            .any(|u| u.run_id == run && u.channel == channel && u.utt == utt && u.rev == rev)
        {
            return Err(StoreError::Conflict(format!(
                "utterance {utt} rev {rev} on {channel} already stored for run {run}"
            )));
        }
        let id = st.alloc();
        st.live.push(LiveUtterance {
            id,
            run_id: run,
            channel,
            utt,
            rev,
            start_ms: row.start_ms,
            end_ms: row.end_ms,
            raw_label: row.raw_label,
            words: row.words.iter().map(|w| w.to_engine()).collect(),
        });
        Ok(id)
    }

    fn list_live_utterances(&self, run: RunId) -> StoreResult<Vec<LiveUtterance>> {
        let st = self.lock()?;
        st.run(run)?;
        Ok(st
            .live
            .iter()
            .filter(|u| u.run_id == run)
            .cloned()
            .collect())
    }

    fn materialise_live_run_except(
        &self,
        run: RunId,
        opts: &SegmentOptions,
        skip: &dyn Fn(&LiveUtterance, usize) -> bool,
    ) -> StoreResult<()> {
        let transcript = {
            let st = self.lock()?;
            st.run(run)?;
            let rows: Vec<LiveUtterance> = st
                .live
                .iter()
                .filter(|u| u.run_id == run)
                .cloned()
                .collect();
            transcript_from_live(&latest_revisions(&rows), opts, skip)
        };
        // Conflict (segments already there) and validation as for any insert;
        // speaker rows from `live_speaker` are kept.
        self.write_transcript(run, &transcript, true)
    }

    fn live_speaker(
        &self,
        run: RunId,
        channel: Channel,
        engine_label: &str,
    ) -> StoreResult<Speaker> {
        let mut st = self.lock()?;
        let r = st.run(run)?;
        if r.kind != RunKind::Live {
            return Err(StoreError::Invalid(format!("run {run} is not a live run")));
        }
        let meeting_id = r.meeting_id;
        if st.run_segments.get(&run).is_some_and(|v| !v.is_empty()) {
            return Err(StoreError::Conflict(format!(
                "run {run} is already materialised"
            )));
        }
        if let Some(s) = st
            .speakers
            .values()
            .find(|s| s.run_id == run && s.channel == channel && s.engine_label == engine_label)
        {
            return Ok(s.clone());
        }
        let id = SpeakerId(st.alloc());
        let row = Speaker {
            id,
            run_id: run,
            meeting_id,
            channel,
            engine_label: engine_label.to_owned(),
            display_name: None,
            color: None,
            global_id: None,
            merged_into: None,
            needs_review: false,
            name_anchor_start_ms: None,
            name_anchor_end_ms: None,
        };
        st.speakers.insert(id, row.clone());
        Ok(row)
    }

    fn delete_audio_track(&self, track: TrackId) -> StoreResult<()> {
        self.lock()?
            .tracks
            .remove(&track)
            .map(|_| ())
            .ok_or_else(|| StoreError::not_found("audio track", track))
    }

    fn set_run_engine_info(&self, run: RunId, engine_info: serde_json::Value) -> StoreResult<()> {
        self.lock()?
            .runs
            .get_mut(&run)
            .ok_or_else(|| StoreError::not_found("run", run))?
            .engine_info = engine_info;
        Ok(())
    }

    fn echo_dropped(&self, run: RunId) -> StoreResult<Option<Vec<EchoDroppedWord>>> {
        let st = self.lock()?;
        st.run(run)?;
        Ok(st.echo_dropped.get(&run).cloned())
    }

    fn set_echo_dropped(&self, run: RunId, words: &[EchoDroppedWord]) -> StoreResult<()> {
        let mut st = self.lock()?;
        st.run(run)?;
        st.echo_dropped.insert(run, words.to_vec());
        Ok(())
    }

    fn add_clock_anchors(&self, anchors: &[ClockAnchor]) -> StoreResult<()> {
        let mut st = self.lock()?;
        for a in anchors {
            st.meeting(a.meeting_id)?;
        }
        for a in anchors {
            st.anchors
                .insert((a.meeting_id, a.channel, a.sample_index), a.qpc_100ns);
        }
        Ok(())
    }

    fn clock_anchors(&self, meeting: MeetingId, channel: Channel) -> StoreResult<Vec<ClockAnchor>> {
        let st = self.lock()?;
        st.meeting(meeting)?;
        Ok(st
            .anchors
            .range((meeting, channel, i64::MIN)..=(meeting, channel, i64::MAX))
            .map(
                |(&(meeting_id, channel, sample_index), &qpc_100ns)| ClockAnchor {
                    meeting_id,
                    channel,
                    sample_index,
                    qpc_100ns,
                },
            )
            .collect())
    }

    fn meeting_id_by_uid(&self, uid: &str) -> StoreResult<Option<MeetingId>> {
        Ok(self
            .lock()?
            .meetings
            .values()
            .find(|m| m.uid == uid)
            .map(|m| m.id))
    }

    fn backup(&self, _dest: &Path) -> StoreResult<()> {
        Err(StoreError::Invalid(
            "an in-memory store has nothing to back up".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::commands_tests::old_move;
    use crate::store::Operation;
    use crate::types::EditState;

    #[test]
    fn snippet_marks_all_terms_case_insensitively() {
        let terms = vec!["budget".chars().collect(), "q3".chars().collect()];
        let parts = match_and_snippet("The Q3 budget is fine, budget again", &terms).unwrap();
        let hits: Vec<&str> = parts
            .iter()
            .filter(|p| p.hit)
            .map(|p| p.text.as_str())
            .collect();
        assert_eq!(hits, ["Q3", "budget", "budget"]);
        let joined: String = parts.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(joined, "The Q3 budget is fine, budget again");
        assert!(match_and_snippet("nothing here", &terms).is_none());
    }

    #[test]
    fn snippet_windows_long_text_on_char_boundaries() {
        let text = format!("{}needle{}", "é".repeat(200), "ü".repeat(200));
        let terms = vec!["NEEDLE".to_lowercase().chars().collect()];
        let parts = match_and_snippet(&text, &terms).unwrap();
        assert_eq!(parts.first().unwrap().text, "…");
        assert_eq!(parts.last().unwrap().text, "…");
        assert!(parts.iter().any(|p| p.hit && p.text == "needle"));
    }

    #[test]
    fn synthetic_words_cover_the_segment() {
        let seg = Segment {
            id: SegmentId(1),
            run_id: RunId(1),
            meeting_id: MeetingId(1),
            speaker_id: SpeakerId(1),
            start_ms: 1_000,
            end_ms: 2_000,
            text: "one two three four".into(),
            seq: 0,
            channel: Channel::Mic,
        };
        let words = synthesize_words(&seg, 100);
        assert_eq!(words.len(), 4);
        assert_eq!(words[0].start_ms, 1_000);
        assert_eq!(words[3].end_ms, 2_000);
        assert_eq!(words[2].id, WordId(102));
    }

    /// Moves that were undone or count again since a run was shown, as in
    /// `SqliteStore`, whose tests have `a_switch_repairs_outdated_rows`.
    #[test]
    fn undone_and_placed_edits() {
        let store = MemoryStore::demo();
        let m = store.list_meetings().unwrap()[0].id;
        let first = store.get_meeting(m).unwrap().meeting.current_run_id;
        let first = first.unwrap();
        let info = serde_json::json!({});
        let second = store.create_run(m, RunKind::PostPass, info).unwrap().id;
        store
            .set_run_origin(second, Operation::Punctuate, Some(first))
            .unwrap();
        let line = store.get_segments(m, 0, 1).unwrap()[0].id;
        let to = store.run_speakers(first).unwrap()[0].id;
        let ids = [(); 3].map(|()| store.transact(m, |b| old_move(b, line, to)).unwrap());
        store.set_current_run(m, second).unwrap();
        {
            let mut st = store.lock().unwrap();
            // Undone since the first run was shown, the row there not yet.
            st.edits[0].undone_at = Some(1);
            // Undone there, and counting again.
            let row = st.edit_runs.get_mut(&(first, ids[1])).unwrap();
            row.state = EditState::Undone;
        }

        let rows = || -> Vec<(EditState, Option<String>)> {
            let rows = store.edit_runs(first).unwrap();
            assert_eq!(rows.iter().map(|r| r.edit_id).collect::<Vec<_>>(), ids);
            rows.into_iter().map(|r| (r.state, r.reason)).collect()
        };
        let repaired = [
            (EditState::Undone, None),
            (EditState::Unplaced, Some("legacy".into())),
            (EditState::Unplaced, Some("legacy".into())),
        ];
        assert_ne!(rows(), repaired);
        store.set_current_run(m, first).unwrap();
        assert_eq!(rows(), repaired);

        store.delete_meeting(m).unwrap();
        let st = store.lock().unwrap();
        assert!(st.edits.is_empty() && st.edit_runs.is_empty());
    }

    /// A cross-meeting identity (`global_id`) is copied by a rebuild like
    /// the other speaker fields (the store API cannot set one yet).
    #[test]
    fn a_rebuild_keeps_a_speakers_global_id() {
        use crate::punct::{fixture::FixturePunctuator, Mark, PunctSource, RebuildWhy, WordLabel};
        use crate::store::{NewSegment, NewSpeaker, NewWord};
        use crate::types::Source;
        let store = MemoryStore::new();
        let m = store
            .create_meeting(NewMeeting {
                title: "Global".into(),
                source: Source::File,
                source_path: None,
                language: "en".into(),
                diarize_mic: false,
                started_at: 1,
                status: MeetingStatus::Done,
            })
            .unwrap();
        let run = store
            .create_run(m.id, RunKind::File, serde_json::json!({}))
            .unwrap();
        let t = NewTranscript {
            speakers: vec![NewSpeaker {
                channel: Channel::Source,
                engine_label: "spk_0".into(),
                display_name: None,
                color: None,
                needs_review: false,
            }],
            segments: vec![NewSegment {
                speaker: 0,
                channel: None,
                start_ms: 0,
                end_ms: 700,
                text: "hi there".into(),
            }],
            words: ["hi", "there"]
                .iter()
                .enumerate()
                .map(|(i, w)| NewWord {
                    segment: 0,
                    start_ms: i as i64 * 400,
                    end_ms: i as i64 * 400 + 300,
                    text: (*w).into(),
                    confidence: None,
                    raw_label: Some("spk_0".into()),
                    margin: None,
                    overlap: false,
                    raw_text: None,
                })
                .collect(),
        };
        store.insert_transcript(run.id, &t).unwrap();
        store.finish_run(run.id, RunStatus::Done).unwrap();
        store.set_current_run(m.id, run.id).unwrap();
        let spk = store.run_speakers(run.id).unwrap()[0].id;
        store
            .lock()
            .unwrap()
            .speakers
            .get_mut(&spk)
            .unwrap()
            .global_id = Some(7);
        let source =
            PunctSource::factory(|| FixturePunctuator::per_word(|_| WordLabel::post(Mark::Period)));
        let r =
            crate::punct::rebuild_run(&store, &source, m.id, RebuildWhy::Add, &|| false).unwrap();
        let new = store.run_speakers(r.run.unwrap()).unwrap();
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].global_id, Some(7));
    }
}
