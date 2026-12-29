//! Transcript export: Markdown, plain text, JSON, SRT, WebVTT and RTTM.
//!
//! [`ExportDoc::from_store`] reads what a meeting shows now, all of one state
//! (speakers resolved through merges, corrections as on screen); [`render`]
//! turns it into one of the [`ExportFormat`]s. RTTM is for the eval harness:
//! one line per segment with a label for the speaker (no spaces), times in
//! seconds. [`file_name`] and [`ExportFormat::filter_name`] serve the desktop
//! save dialog; the format crosses the Tauri boundary as its extension
//! (`"md"`, `"txt"`, ...).
//!
//! JSON says more than the screen. These fields are only there when there is
//! something to say (docs/02-data-model.md, "JSON export"):
//!
//! - a word: `edited`, the user typed it;
//! - a segment: `corrected`, its text was corrected by hand, and what the
//!   model heard there as `original_text` and `original_words`;
//! - a speaker: `needs_review`, the screen asks to check who this is.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::corrections::BaseWord;
use crate::error::{CoreError, Result};
use crate::store::{RunStore, StoreError};
use crate::transcript::{join_line, join_text};
use crate::types::{Meeting, MeetingId, SegmentId, SpeakerId, Word};
use crate::views::{SegmentView, SpeakerView};

/// Output formats of [`render`]. Serialized as the file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExportFormat {
    #[serde(rename = "md", alias = "markdown")]
    Markdown,
    #[serde(rename = "txt", alias = "text")]
    Text,
    #[serde(rename = "json")]
    Json,
    #[serde(rename = "srt")]
    Srt,
    #[serde(rename = "vtt")]
    Vtt,
    #[serde(rename = "rttm")]
    Rttm,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 6] = [
        ExportFormat::Markdown,
        ExportFormat::Text,
        ExportFormat::Json,
        ExportFormat::Srt,
        ExportFormat::Vtt,
        ExportFormat::Rttm,
    ];

    /// File extension without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Markdown => "md",
            ExportFormat::Text => "txt",
            ExportFormat::Json => "json",
            ExportFormat::Srt => "srt",
            ExportFormat::Vtt => "vtt",
            ExportFormat::Rttm => "rttm",
        }
    }

    /// Name of the save dialog's file-type filter.
    pub fn filter_name(self) -> &'static str {
        match self {
            ExportFormat::Markdown => "Markdown",
            ExportFormat::Text => "Plain text",
            ExportFormat::Json => "JSON",
            ExportFormat::Srt => "SubRip subtitles",
            ExportFormat::Vtt => "WebVTT subtitles",
            ExportFormat::Rttm => "RTTM",
        }
    }
}

/// A file name for the save dialog: the meeting title without characters
/// Windows rejects, plus the format's extension.
pub fn file_name(title: &str, format: ExportFormat) -> String {
    let clean: String = title
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let clean = clean.trim().trim_end_matches('.');
    let stem = if clean.is_empty() { "meeting" } else { clean };
    format!("{stem}.{}", format.extension())
}

impl FromStr for ExportFormat {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "md" | "markdown" => ExportFormat::Markdown,
            "txt" | "text" => ExportFormat::Text,
            "json" => ExportFormat::Json,
            "srt" => ExportFormat::Srt,
            "vtt" | "webvtt" => ExportFormat::Vtt,
            "rttm" => ExportFormat::Rttm,
            _ => {
                return Err(CoreError::InvalidEnum {
                    kind: "export format",
                    value: s.to_owned(),
                })
            }
        })
    }
}

/// Everything an export needs: the meeting, its current run's speakers,
/// segments (in `seq` order) and words.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportDoc {
    pub meeting: Meeting,
    pub speakers: Vec<SpeakerView>,
    pub segments: Vec<SegmentView>,
    /// Line by line, in the order they stand in.
    pub words: Vec<Word>,
    /// The model's words for each corrected line, by its `seq`
    /// ([`RunStore::original_words`]).
    pub originals: BTreeMap<i64, Vec<BaseWord>>,
}

/// So often a transcript is read that changes while it is read.
const TRIES: usize = 5;

impl ExportDoc {
    /// Reads the meeting's current run (empty when it has none). All parts are
    /// of one run and revision: when a correction, a name or another run comes
    /// between two reads, it starts again.
    pub fn from_store(store: &dyn RunStore, id: MeetingId) -> Result<Self> {
        for _ in 0..TRIES {
            if let Some(doc) = Self::read_once(store, id)? {
                return Ok(doc);
            }
        }
        let why = "the transcript changed while it was read, again and again; try once more";
        Err(StoreError::Conflict(why.into()).into())
    }

    /// `None`: something changed meanwhile.
    fn read_once(store: &dyn RunStore, id: MeetingId) -> Result<Option<Self>> {
        let shown = store.transcript_page(id, 0, u32::MAX)?;
        let state = (shown.run_id, shown.rev);
        let segments = shown.lines;
        let detail = store.get_meeting(id)?;
        let mut originals = BTreeMap::new();
        if segments.iter().any(|s| s.corrected) {
            originals = match store.original_words(id) {
                Ok(o) => o.lines,
                // What is on screen can still be exported.
                Err(StoreError::Unreadable(_)) => BTreeMap::new(),
                Err(e) => return Err(e.into()),
            };
        }
        let words = store.transcript_words(id, 0, i64::MAX)?;
        // Every change of what a meeting shows raises its revision, and none
        // takes it back: what was read between the first and the last is of
        // the same one if they are.
        if (words.run_id, words.rev) != state {
            return Ok(None);
        }
        Ok(Some(Self {
            meeting: detail.meeting,
            speakers: detail.speakers,
            segments,
            words: words.words,
            originals,
        }))
    }

    /// Who speaks, for whoever goes by the label alone: the one of the
    /// speaker's row, and with the channel where somebody on the other one has
    /// the same.
    fn labels(&self) -> HashMap<SpeakerId, String> {
        let heard: HashSet<SpeakerId> = self.segments.iter().map(|s| s.speaker_id).collect();
        let speakers = || self.speakers.iter().filter(|s| heard.contains(&s.id));
        let mut count: HashMap<&str, usize> = HashMap::new();
        for s in speakers() {
            *count.entry(&s.engine_label).or_default() += 1;
        }
        let label = |s: &SpeakerView| match count[&*s.engine_label] {
            1 => s.engine_label.clone(),
            _ => format!("{}_{}", s.engine_label, s.channel.as_str()),
        };
        speakers().map(|s| (s.id, label(s))).collect()
    }

    /// Distinct resolved speaker names in order of first appearance.
    fn speaker_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for s in &self.segments {
            if !names.contains(&s.speaker_name.as_str()) {
                names.push(&s.speaker_name);
            }
        }
        names
    }
}

/// Renders `doc` as `format`.
pub fn render(doc: &ExportDoc, format: ExportFormat) -> String {
    match format {
        ExportFormat::Markdown => to_markdown(doc),
        ExportFormat::Text => to_text(doc),
        ExportFormat::Json => to_json(doc),
        ExportFormat::Srt => to_srt(doc),
        ExportFormat::Vtt => to_vtt(doc),
        ExportFormat::Rttm => to_rttm(doc),
    }
}

/// `h:mm:ss` for durations, `hh:mm:ss` for positions.
fn hms(ms: i64, pad_hours: bool) -> String {
    let s = ms.max(0) / 1_000;
    let (h, m, s) = (s / 3_600, (s / 60) % 60, s % 60);
    if pad_hours {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h}:{m:02}:{s:02}")
    }
}

fn cue_time(ms: i64, sep: char) -> String {
    let ms = ms.max(0);
    format!(
        "{:02}:{:02}:{:02}{sep}{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1_000) % 60,
        ms % 1_000
    )
}

/// `YYYY-MM-DD HH:MM UTC` for unix milliseconds (proleptic Gregorian).
pub fn utc_datetime(ms: i64) -> String {
    let secs = ms.div_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3_600,
        (rem / 60) % 60
    )
}

/// What was typed or pasted can have line breaks. In a format that goes by
/// lines each would start something new, so they become spaces.
fn one_line(s: &str) -> Cow<'_, str> {
    let is_break = |c: char| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}');
    if s.contains(is_break) {
        Cow::Owned(join_text(s.split(is_break)))
    } else {
        Cow::Borrowed(s)
    }
}

/// Text that Markdown shows as it is. What it would take as HTML, emphasis,
/// code or a link is escaped, and nothing else: the file is read as it is, too.
fn md_escape(s: &str) -> String {
    let s = one_line(s);
    let has_links = s.contains("](") || s.contains("]:");
    let mut out = String::with_capacity(s.len());
    let mut before = None;
    for (i, c) in s.char_indices() {
        let rest = &s[i + c.len_utf8()..];
        let next = rest.chars().next();
        let both = |is: fn(char) -> bool| before.is_some_and(is) && next.is_some_and(is);
        let is_syntax = match c {
            '`' => true,
            '[' => has_links,
            '*' => !both(char::is_whitespace),
            '_' => !both(char::is_whitespace) && !both(char::is_alphanumeric),
            // One that could end what an earlier one begins: some viewers
            // strike out between two single ones, too.
            '~' => s[..i].contains('~') && before.is_some_and(|c| !c.is_whitespace()),
            '\\' => next.is_none_or(|c| c.is_ascii_punctuation()),
            _ => false,
        };
        if is_syntax {
            out.push('\\');
        }
        match c {
            '&' if is_entity(rest) => out.push_str("&amp;"),
            '<' if next.is_some_and(|c| c.is_ascii_alphabetic() || "/!?".contains(c)) => {
                out.push_str("&lt;")
            }
            c => out.push(c),
        }
        before = Some(c);
    }
    out
}

/// `amp;`, `#38;` or `#x26;`, right after a `&`.
fn is_entity(rest: &str) -> bool {
    let name = rest.strip_prefix('#').unwrap_or(rest);
    let end = name.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
    end.len() < name.len() && end.starts_with(';')
}

/// [`md_escape`] for a paragraph, which could also start a heading, a quote or
/// a list, or be a rule.
fn md_line(s: &str) -> String {
    let mut out = md_escape(s);
    let ends = |rest: &str| rest.is_empty() || rest.starts_with(char::is_whitespace);
    let without = |marker: fn(char) -> bool| {
        let rest = out.trim_start_matches(marker);
        (out.len() - rest.len(), rest)
    };
    let (hashes, heading) = without(|c| c == '#');
    let (digits, number) = without(|c| c.is_ascii_digit());
    let is_heading = (1..=6).contains(&hashes) && ends(heading);
    let is_bullet = out.strip_prefix(['-', '+']).is_some_and(ends);
    let is_rule = out.starts_with('-') && out.chars().all(|c| c == '-' || c.is_whitespace());
    let is_number = (1..=9).contains(&digits) && number.strip_prefix(['.', ')']).is_some_and(ends);
    if is_heading || is_bullet || is_rule || out.starts_with('>') {
        out.insert(0, '\\');
    } else if is_number {
        out.insert(digits, '\\');
    }
    out
}

/// [`md_escape`] for a heading: `#`s at its end are not shown.
fn md_heading(s: &str) -> String {
    let mut out = md_escape(s);
    let text = out.trim_end_matches('#');
    if text.len() < out.len() && (text.is_empty() || text.ends_with(char::is_whitespace)) {
        out.insert(out.len() - 1, '\\');
    }
    out
}

/// Markdown: title, a facts list, then the transcript with a speaker heading
/// at every change of speaker. Text, names and the title are escaped so
/// transcript content never renders as HTML or as formatting.
pub fn to_markdown(doc: &ExportDoc) -> String {
    let m = &doc.meeting;
    let mut out = String::new();
    let title = if m.title.trim().is_empty() {
        "Untitled meeting"
    } else {
        m.title.trim()
    };
    let _ = writeln!(out, "# {}\n", md_heading(title));
    let _ = writeln!(out, "- Date: {}", utc_datetime(m.started_at));
    if let Some(d) = m.duration_ms {
        let _ = writeln!(out, "- Duration: {}", hms(d, false));
    }
    let names = doc.speaker_names();
    if !names.is_empty() {
        let names: Vec<String> = names.iter().map(|n| md_escape(n)).collect();
        let _ = writeln!(out, "- Speakers: {}", names.join(", "));
    }
    let _ = writeln!(out, "- Language: {}", m.language);
    let mut last: Option<crate::types::SpeakerId> = None;
    for s in &doc.segments {
        if last != Some(s.speaker_id) {
            let _ = write!(
                out,
                "\n**{}** [{}]\n\n",
                md_escape(&s.speaker_name),
                hms(s.start_ms, true)
            );
            last = Some(s.speaker_id);
        } else {
            out.push('\n');
        }
        let _ = writeln!(out, "{}", md_line(&s.text));
    }
    out
}

/// One line per segment: `[hh:mm:ss] Name: text`.
pub fn to_text(doc: &ExportDoc) -> String {
    let mut out = String::new();
    for s in &doc.segments {
        let _ = writeln!(
            out,
            "[{}] {}: {}",
            hms(s.start_ms, true),
            one_line(&s.speaker_name),
            one_line(&s.text)
        );
    }
    out
}

#[derive(Serialize)]
struct JsonDoc<'a> {
    meeting: JsonMeeting<'a>,
    speakers: Vec<JsonSpeaker<'a>>,
    segments: Vec<JsonSegment<'a>>,
}

#[derive(Serialize)]
struct JsonMeeting<'a> {
    uid: &'a str,
    title: &'a str,
    source: &'a str,
    source_path: Option<&'a str>,
    language: &'a str,
    started_at: i64,
    duration_ms: Option<i64>,
}

#[derive(Serialize)]
struct JsonSpeaker<'a> {
    id: i64,
    label: &'a str,
    name: &'a str,
    color: &'a str,
    channel: &'a str,
    merged_into: Option<i64>,
    talk_ms: i64,
    segment_count: u32,
    /// The screen asks to check who this is.
    #[serde(skip_serializing_if = "is_false")]
    needs_review: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

#[derive(Serialize)]
struct JsonSegment<'a> {
    seq: i64,
    start_ms: i64,
    end_ms: i64,
    speaker_id: i64,
    speaker: &'a str,
    text: &'a str,
    /// The text was corrected by hand.
    #[serde(skip_serializing_if = "is_false")]
    corrected: bool,
    /// What the model heard in a corrected line. Where what was typed reaches
    /// over several lines each word of the model is in one of them only, so
    /// this can be empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    original_text: Option<String>,
    words: Vec<JsonWord<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_words: Option<Vec<JsonWord<'a>>>,
}

#[derive(Serialize)]
struct JsonWord<'a> {
    start_ms: i64,
    end_ms: i64,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_label: Option<&'a str>,
    /// The ASR's text where `text` was punctuated (additive, plan 16).
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_text: Option<&'a str>,
    /// The user typed it.
    #[serde(skip_serializing_if = "is_false")]
    edited: bool,
}

impl<'a> JsonWord<'a> {
    fn shown(w: &'a Word) -> Self {
        JsonWord {
            start_ms: w.start_ms,
            end_ms: w.end_ms,
            text: &w.text,
            raw_label: w.raw_label.as_deref(),
            raw_text: w.raw_text.as_deref(),
            edited: w.edited,
        }
    }

    fn original(w: &'a BaseWord) -> Self {
        JsonWord {
            start_ms: w.start_ms,
            end_ms: w.end_ms,
            text: &w.text,
            raw_label: w.raw_label.as_deref(),
            raw_text: w.raw_text.as_deref(),
            edited: false,
        }
    }
}

/// Pretty JSON with meeting facts, speakers, and segments with their words.
pub fn to_json(doc: &ExportDoc) -> String {
    let m = &doc.meeting;
    let mut words_by_seg: HashMap<SegmentId, Vec<&Word>> = HashMap::new();
    for w in &doc.words {
        words_by_seg.entry(w.segment_id).or_default().push(w);
    }
    let value = JsonDoc {
        meeting: JsonMeeting {
            uid: &m.uid,
            title: &m.title,
            source: m.source.as_str(),
            source_path: m.source_path.as_deref(),
            language: &m.language,
            started_at: m.started_at,
            duration_ms: m.duration_ms,
        },
        speakers: doc
            .speakers
            .iter()
            .map(|s| JsonSpeaker {
                id: s.id.0,
                label: &s.engine_label,
                name: &s.name,
                color: &s.color,
                channel: s.channel.as_str(),
                merged_into: s.merged_into.map(|m| m.0),
                talk_ms: s.talk_ms,
                segment_count: s.segment_count,
                needs_review: s.needs_review && s.merged_into.is_none(),
            })
            .collect(),
        segments: doc
            .segments
            .iter()
            .map(|s| {
                let words = words_by_seg.get(&s.id).into_iter().flatten();
                let original = doc.originals.get(&s.seq);
                JsonSegment {
                    seq: s.seq,
                    start_ms: s.start_ms,
                    end_ms: s.end_ms,
                    speaker_id: s.speaker_id.0,
                    speaker: &s.speaker_name,
                    text: &s.text,
                    corrected: s.corrected,
                    original_text: original
                        .map(|ws| join_line(ws.iter().map(|w| (&*w.text, w.sep.as_deref())))),
                    words: words.map(|w| JsonWord::shown(w)).collect(),
                    original_words: original.map(|ws| ws.iter().map(JsonWord::original).collect()),
                }
            })
            .collect(),
    };
    let mut s = serde_json::to_string_pretty(&value).unwrap_or_default();
    s.push('\n');
    s
}

/// How long a line without a duration is shown: words typed between two that
/// touch have no time of their own.
const SHORT_CUE_MS: i64 = 500;

/// The lines in the order of their starts, and from when to when each is
/// shown. On screen the second half of an old split follows the first, also if
/// somebody on the other channel began before it. VTT allows no step back in
/// time, and most programs sort the cues anyway.
fn cues(doc: &ExportDoc) -> impl Iterator<Item = (&SegmentView, i64, i64)> {
    let mut lines: Vec<&SegmentView> = doc.segments.iter().collect();
    lines.sort_by_key(|s| s.start_ms);
    lines.into_iter().map(|s| {
        let to = if s.end_ms > s.start_ms {
            s.end_ms
        } else {
            s.start_ms + SHORT_CUE_MS
        };
        (s, s.start_ms, to)
    })
}

/// SubRip: one cue per segment, `Name: text`.
pub fn to_srt(doc: &ExportDoc) -> String {
    let mut out = String::new();
    for (i, (s, from, to)) in cues(doc).enumerate() {
        let _ = write!(
            out,
            "{}\n{} --> {}\n{}: {}\n\n",
            i + 1,
            cue_time(from, ','),
            cue_time(to, ','),
            one_line(&s.speaker_name),
            one_line(&s.text)
        );
    }
    out
}

fn vtt_escape(s: &str) -> String {
    one_line(s)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// WebVTT: one cue per segment with a `<v Name>` voice span.
pub fn to_vtt(doc: &ExportDoc) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for (i, (s, from, to)) in cues(doc).enumerate() {
        let _ = write!(
            out,
            "{}\n{} --> {}\n<v {}>{}\n\n",
            i + 1,
            cue_time(from, '.'),
            cue_time(to, '.'),
            vtt_escape(&s.speaker_name),
            vtt_escape(&s.text)
        );
    }
    out
}

/// RTTM (NIST): `SPEAKER <uid> 1 <start> <dur> <NA> <NA> <label> <NA> <NA>`.
pub fn to_rttm(doc: &ExportDoc) -> String {
    let labels = doc.labels();
    let mut out = String::new();
    for s in &doc.segments {
        let dur = (s.end_ms - s.start_ms).max(0);
        let _ = writeln!(
            out,
            "SPEAKER {} 1 {:.3} {:.3} <NA> <NA> {} <NA> <NA>",
            doc.meeting.uid,
            s.start_ms as f64 / 1_000.0,
            dur as f64 / 1_000.0,
            labels.get(&s.speaker_id).map_or("spk_unknown", |l| l)
        );
    }
    out
}

#[cfg(test)]
mod corrected_tests;
mod file;
pub use file::write_file;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Channel, MeetingStatus, RunId, Source, SpeakerId, WordId};

    /// A fixed document (no random uids or clocks) for golden files.
    fn doc() -> ExportDoc {
        let meeting = Meeting {
            id: MeetingId(1),
            uid: "01JA0000000000000000000000".into(),
            title: "Budget review".into(),
            source: Source::File,
            source_path: Some("C:/rec/budget.m4a".into()),
            language: "en".into(),
            diarize_mic: false,
            started_at: 1_792_054_800_000,
            ended_at: Some(1_792_054_865_000),
            duration_ms: Some(65_000),
            status: MeetingStatus::Done,
            current_run_id: Some(RunId(2)),
            audio_keep: false,
            created_at: 0,
            updated_at: 0,
        };
        let sv = |id: i64, label: &str, name: &str, color: &str| SpeakerView {
            id: SpeakerId(id),
            channel: Channel::Source,
            engine_label: label.into(),
            display_name: None,
            name: name.into(),
            color: color.into(),
            merged_into: None,
            needs_review: false,
            segment_count: 0,
            talk_ms: 0,
        };
        let speakers = vec![
            sv(10, "spk_0", "Priya", "#4e79a7"),
            sv(11, "spk_1", "Speaker 2", "#f28e2b"),
        ];
        let seg = |id: i64, seq: i64, start: i64, end: i64, spk: i64, name: &str, text: &str| {
            SegmentView {
                id: SegmentId(id),
                seq,
                start_ms: start,
                end_ms: end,
                text: text.into(),
                speaker_id: SpeakerId(spk),
                speaker_name: name.into(),
                speaker_color: String::new(),
                channel: Channel::Source,
                needs_review: false,
                corrected: false,
            }
        };
        let segments = vec![
            seg(100, 0, 1_200, 3_400, 10, "Priya", "Hello budget team."),
            seg(101, 1, 3_900, 4_500, 10, "Priya", "Shall we start?"),
            seg(
                102,
                2,
                5_000,
                9_250,
                11,
                "Speaker 2",
                "Yes <finally> & fast",
            ),
            seg(103, 3, 3_725_000, 3_726_500, 10, "Priya", "Thanks"),
        ];
        let words = [
            (100, 1_200, 1_700, "Hello"),
            (100, 1_800, 2_400, "budget"),
            (100, 2_500, 3_400, "team."),
            (101, 3_900, 4_100, "Shall"),
            (101, 4_100, 4_300, "we"),
            (101, 4_300, 4_500, "start?"),
            (102, 5_000, 5_400, "Yes"),
            (102, 5_500, 6_000, "<finally>"),
            (102, 6_100, 6_200, "&"),
            (102, 8_000, 9_250, "fast"),
            (103, 3_725_000, 3_726_500, "Thanks"),
        ]
        .iter()
        .enumerate()
        .map(|(i, &(seg, s, e, t))| Word {
            id: WordId(1_000 + i as i64),
            segment_id: SegmentId(seg),
            meeting_id: MeetingId(1),
            start_ms: s,
            end_ms: e,
            text: t.into(),
            confidence: None,
            raw_label: Some(if seg == 102 { "spk_1" } else { "spk_0" }.into()),
            margin: None,
            overlap: false,
            // Punctuated words keep the ASR's text (plan 16 section 3.5).
            raw_text: match t {
                "Hello" => Some("hello".into()),
                "team." => Some("team".into()),
                "start?" => Some("start".into()),
                _ => None,
            },
            edited: false,
            sep: None,
        })
        .collect();
        ExportDoc {
            meeting,
            speakers,
            segments,
            words,
            originals: BTreeMap::new(),
        }
    }

    fn golden(format: ExportFormat) {
        let path = format!(
            "{}/tests/golden/export.{}",
            env!("CARGO_MANIFEST_DIR"),
            format.extension()
        );
        let got = render(&doc(), format);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, &got).unwrap();
        }
        let want = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{path}: {e} (run with UPDATE_GOLDEN=1)"))
            .replace("\r\n", "\n");
        assert_eq!(got, want, "{format:?} differs from {path}");
    }

    #[test]
    fn golden_markdown() {
        golden(ExportFormat::Markdown);
    }

    #[test]
    fn golden_text() {
        golden(ExportFormat::Text);
    }

    #[test]
    fn golden_json() {
        golden(ExportFormat::Json);
    }

    #[test]
    fn golden_srt() {
        golden(ExportFormat::Srt);
    }

    #[test]
    fn golden_vtt() {
        golden(ExportFormat::Vtt);
    }

    #[test]
    fn golden_rttm() {
        golden(ExportFormat::Rttm);
    }

    #[test]
    fn formats_parse_and_dates_render() {
        assert_eq!(
            "MD".parse::<ExportFormat>().unwrap(),
            ExportFormat::Markdown
        );
        assert_eq!("webvtt".parse::<ExportFormat>().unwrap(), ExportFormat::Vtt);
        assert!("docx".parse::<ExportFormat>().is_err());
        assert_eq!(utc_datetime(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_datetime(951_782_400_000), "2000-02-29 00:00 UTC");
        assert_eq!(utc_datetime(1_792_054_800_000), "2026-10-15 09:00 UTC");
        assert_eq!(hms(3_725_000, true), "01:02:05");
        assert_eq!(cue_time(3_725_042, ','), "01:02:05,042");
        assert_eq!(
            serde_json::from_str::<ExportFormat>("\"md\"").unwrap(),
            ExportFormat::Markdown
        );
        assert_eq!(
            serde_json::to_string(&ExportFormat::Text).unwrap(),
            "\"txt\""
        );
        assert_eq!(ExportFormat::Vtt.filter_name(), "WebVTT subtitles");
    }

    #[test]
    fn file_names_and_markdown_escaping() {
        assert_eq!(
            file_name("Design review: onboarding", ExportFormat::Srt),
            "Design review- onboarding.srt"
        );
        assert_eq!(file_name("  ", ExportFormat::Markdown), "meeting.md");
        assert_eq!(file_name("a/b.", ExportFormat::Json), "a-b.json");
        let md = to_markdown(&doc());
        assert!(md.contains("Yes &lt;finally> & fast"), "{md}");
        assert!(!md.contains("<finally>"));
    }

    /// The screen asks about the speakers it lists, not about a voice that was
    /// merged into one.
    #[test]
    fn json_marks_no_merged_speaker() {
        let mut doc = doc();
        doc.speakers[1].needs_review = true;
        assert!(to_json(&doc).contains("\"needs_review\": true"));
        doc.speakers[1].merged_into = Some(doc.speakers[0].id);
        assert!(!to_json(&doc).contains("needs_review"));
    }

    #[test]
    fn from_store_reads_the_current_run() {
        use crate::store::{
            MemoryStore, NewMeeting, NewSegment, NewSpeaker, NewTranscript, NewWord, Store,
        };
        use crate::types::RunKind;
        let store = MemoryStore::new();
        let m = store
            .create_meeting(NewMeeting {
                title: "T".into(),
                source: Source::File,
                source_path: None,
                language: "en".into(),
                diarize_mic: false,
                started_at: 0,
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
                end_ms: 500,
                text: "hi there".into(),
            }],
            words: vec![NewWord {
                segment: 0,
                start_ms: 0,
                end_ms: 200,
                text: "hi".into(),
                confidence: None,
                raw_label: None,
                margin: None,
                overlap: false,
                raw_text: None,
            }],
        };
        store.insert_transcript(run.id, &t).unwrap();
        store.set_current_run(m.id, run.id).unwrap();
        let doc = ExportDoc::from_store(&store, m.id).unwrap();
        assert_eq!(doc.segments.len(), 1);
        assert_eq!(doc.words.len(), 1);
        assert_eq!(to_text(&doc), "[00:00:00] Speaker 1: hi there\n");
        assert!(to_rttm(&doc).contains(" spk_0 "));
    }
}
