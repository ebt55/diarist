//! The base, the rows and the places as compact JSON (`run_base.data`,
//! `edits.payload`, `edits.kept_over`, `edit_runs.place`).
//!
//! Every object says its [`VERSION`]. Words and lines are lists, not objects:
//! an hour of speech has ten thousand of them. The errors name a position,
//! never what stands there.

use std::collections::HashMap;

use serde::de::{DeserializeOwned, Error as _};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::model::{
    AroundWord, Base, BaseChannel, BaseLine, BaseWord, Change, Name, Place, Reading, SpeakerKey,
};
use crate::types::Channel;

/// The format written here, and the only one read.
pub const VERSION: u32 = 1;

/// The `v` of what is read: [`VERSION`], or it is an error.
struct ThisVersion;

impl<'de> Deserialize<'de> for ThisVersion {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match u32::deserialize(d)? {
            VERSION => Ok(ThisVersion),
            _ => Err(D::Error::custom("another version")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FormatError {
    /// Not JSON, or not of this form.
    #[error("cannot be read, column {column}")]
    Json { column: usize },
    /// Written by another version of the app.
    #[error("format {0} is not known")]
    Version(u32),
    /// From before there were versions: a move with its times and the
    /// speaker's label only.
    #[error("has no format version")]
    NoVersion,
    /// Its parts do not fit each other.
    #[error("is damaged")]
    Damaged,
}

impl From<serde_json::Error> for FormatError {
    fn from(e: serde_json::Error) -> Self {
        // Its own text can quote a word.
        FormatError::Json { column: e.column() }
    }
}

/// `edits.payload`: what the row does, and the place it was made at.
pub fn payload_to_json(change: &Change, made: &Place) -> String {
    #[derive(Serialize)]
    struct Payload<'a> {
        v: u32,
        change: &'a Change,
        made: &'a Place,
    }
    write(&Payload {
        v: VERSION,
        change,
        made,
    })
}

pub fn payload_from_json(json: &str) -> Result<(Change, Place), FormatError> {
    #[derive(Deserialize)]
    struct Payload {
        #[serde(rename = "v")]
        _v: ThisVersion,
        change: Change,
        made: Place,
    }
    let Payload { change, made, .. } = read(json)?;
    let fits = made.is_sound()
        && matches!(
            (&change, &made),
            (Change::Text(_), Place::Text(_))
                | (Change::Move(_), Place::Move(_))
                | (Change::Split(_) | Change::Join(_), Place::Cut(_))
        );
    if fits {
        Ok((change, made))
    } else {
        Err(FormatError::Damaged)
    }
}

/// `edit_runs.place`.
pub fn place_to_json(place: &Place) -> String {
    #[derive(Serialize)]
    struct Versioned<'a> {
        v: u32,
        place: &'a Place,
    }
    write(&Versioned { v: VERSION, place })
}

pub fn place_from_json(json: &str) -> Result<Place, FormatError> {
    #[derive(Deserialize)]
    struct Versioned {
        #[serde(rename = "v")]
        _v: ThisVersion,
        place: Place,
    }
    let Versioned { place, .. } = read(json)?;
    if place.is_sound() {
        Ok(place)
    } else {
        Err(FormatError::Damaged)
    }
}

/// `edits.kept_over`: a plain list, without a version. `None`: empty.
pub fn kept_over_to_json(readings: &[Reading]) -> Option<String> {
    (!readings.is_empty()).then(|| write(&readings))
}

pub fn kept_over_from_json(json: Option<&str>) -> Result<Vec<Reading>, FormatError> {
    json.map_or(Ok(Vec::new()), |json| Ok(serde_json::from_str(json)?))
}

/// `run_base.data`.
pub fn base_to_json(base: &Base) -> String {
    #[derive(Serialize)]
    struct Out<'a> {
        v: u32,
        speakers: Vec<(Channel, &'a str)>,
        /// The labels the words refer to by number.
        labels: Vec<&'a str>,
        channels: Vec<ChannelOut<'a>>,
    }
    #[derive(Serialize)]
    struct ChannelOut<'a> {
        channel: Channel,
        words: Vec<WordOut<'a>>,
        lines: Vec<LineJson>,
    }
    let mut labels: Vec<&str> = Vec::new();
    let mut numbers: HashMap<&str, usize> = HashMap::new();
    let mut channels = Vec::with_capacity(base.channels.len());
    for c in &base.channels {
        let mut words = Vec::with_capacity(c.words.len());
        for word in &c.words {
            let label = word.raw_label.as_deref().map(|l| {
                *numbers.entry(l).or_insert_with(|| {
                    labels.push(l);
                    labels.len() - 1
                })
            });
            words.push(WordOut { word, label });
        }
        channels.push(ChannelOut {
            channel: c.channel,
            words,
            lines: c.lines.iter().map(LineJson::of).collect(),
        });
    }
    let speakers = base.speakers.iter();
    write(&Out {
        v: VERSION,
        speakers: speakers.map(|s| (s.channel, s.label.as_str())).collect(),
        labels,
        channels,
    })
}

pub fn base_from_json(json: &str) -> Result<Base, FormatError> {
    #[derive(Deserialize)]
    struct In {
        #[serde(rename = "v")]
        _v: ThisVersion,
        speakers: Vec<(Channel, String)>,
        labels: Vec<String>,
        channels: Vec<ChannelIn>,
    }
    #[derive(Deserialize)]
    struct ChannelIn {
        channel: Channel,
        words: Vec<WordIn>,
        lines: Vec<LineJson>,
    }
    let json: In = read(json)?;
    let mut channels = Vec::with_capacity(json.channels.len());
    for c in json.channels {
        let words = c.words.into_iter().map(|w| w.into_word(&json.labels));
        channels.push(BaseChannel {
            channel: c.channel,
            words: words.collect::<Option<_>>().ok_or(FormatError::Damaged)?,
            lines: c.lines.into_iter().map(LineJson::into_line).collect(),
        });
    }
    let speakers = json.speakers.into_iter();
    let base = Base {
        speakers: speakers
            .map(|(channel, label)| SpeakerKey { channel, label })
            .collect(),
        channels,
    };
    if base.is_sound() {
        Ok(base)
    } else {
        Err(FormatError::Damaged)
    }
}

// ---- the parts ---------------------------------------------------------

fn write<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("no map with keys that are not text")
}

/// `T` has a [`ThisVersion`], so one pass is enough: a long base is megabytes.
/// Only if that fails, the version says why: with another one, anything may
/// follow.
fn read<T: DeserializeOwned>(json: &str) -> Result<T, FormatError> {
    #[derive(Deserialize)]
    struct Version {
        v: Option<u32>,
    }
    let failed = match serde_json::from_str(json) {
        Ok(read) => return Ok(read),
        Err(e) => e,
    };
    match serde_json::from_str::<Version>(json)?.v {
        Some(VERSION) => Err(failed.into()),
        Some(v) => Err(FormatError::Version(v)),
        None => Err(FormatError::NoVersion),
    }
}

/// `[text, start, end, raw text, confidence, label, margin, overlap,
/// separator]`, cut off after the last one that says something.
struct WordOut<'a> {
    word: &'a BaseWord,
    label: Option<usize>,
}

impl Serialize for WordOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let w = self.word;
        let said = [
            w.raw_text.is_some(),
            w.confidence.is_some(),
            self.label.is_some(),
            w.margin.is_some(),
            w.overlap,
            w.sep.is_some(),
        ];
        let n = said.iter().rposition(|said| *said).map_or(0, |i| i + 1);
        let mut out = s.serialize_seq(Some(3 + n))?;
        out.serialize_element(&w.text)?;
        out.serialize_element(&w.start_ms)?;
        out.serialize_element(&w.end_ms)?;
        for i in 0..n {
            match i {
                0 => out.serialize_element(&w.raw_text)?,
                1 => out.serialize_element(&w.confidence)?,
                2 => out.serialize_element(&self.label)?,
                3 => out.serialize_element(&w.margin)?,
                4 => out.serialize_element(&w.overlap)?,
                _ => out.serialize_element(&w.sep)?,
            }
        }
        out.end()
    }
}

#[derive(Deserialize)]
struct WordIn(
    String,
    i64,
    i64,
    #[serde(default)] Option<String>,
    #[serde(default)] Option<f32>,
    #[serde(default)] Option<usize>,
    #[serde(default)] Option<f32>,
    #[serde(default)] bool,
    #[serde(default)] Option<String>,
);

impl WordIn {
    /// `None`: there is no such label.
    fn into_word(self, labels: &[String]) -> Option<BaseWord> {
        let WordIn(text, start_ms, end_ms, raw_text, confidence, label, margin, overlap, sep) =
            self;
        let raw_label = match label {
            Some(n) => Some(labels.get(n)?.clone()),
            None => None,
        };
        Some(BaseWord {
            text,
            start_ms,
            end_ms,
            raw_text,
            confidence,
            raw_label,
            margin,
            overlap,
            sep,
        })
    }
}

/// `[first word, one after the last, speaker, start, end, seq]`
#[derive(Serialize, Deserialize)]
struct LineJson(usize, usize, usize, i64, i64, usize);

impl LineJson {
    fn of(l: &BaseLine) -> Self {
        LineJson(
            l.words.start,
            l.words.end,
            l.speaker,
            l.start_ms,
            l.end_ms,
            l.seq,
        )
    }

    fn into_line(self) -> BaseLine {
        BaseLine {
            words: self.0..self.1,
            speaker: self.2,
            start_ms: self.3,
            end_ms: self.4,
            seq: self.5,
        }
    }
}

/// As its text: `"b7"`, `"t3.0"`.
impl Serialize for Name {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(D::Error::custom)
    }
}

/// `[text, start, end]`, and the model's own text if it is another one.
impl Serialize for AroundWord {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.own == self.text {
            (&self.text, self.start_ms, self.end_ms).serialize(s)
        } else {
            (&self.text, self.start_ms, self.end_ms, &self.own).serialize(s)
        }
    }
}

impl<'de> Deserialize<'de> for AroundWord {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct In(String, i64, i64, #[serde(default)] Option<String>);
        let In(text, start_ms, end_ms, own) = In::deserialize(d)?;
        Ok(AroundWord {
            own: own.unwrap_or_else(|| text.clone()),
            text,
            start_ms,
            end_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{Move, MovePlace, Person};
    use super::*;
    use crate::types::RunId;

    fn word(text: &str, start_ms: i64) -> BaseWord {
        BaseWord {
            text: text.into(),
            start_ms,
            end_ms: start_ms + 200,
            ..BaseWord::default()
        }
    }

    fn base() -> Base {
        let words = vec![
            word("so", 0),
            BaseWord {
                raw_text: Some("we".into()),
                confidence: Some(0.93),
                raw_label: Some("speaker_1".into()),
                margin: Some(0.2),
                overlap: true,
                ..word("We", 300)
            },
            BaseWord {
                sep: Some("  ".into()),
                ..word("go", 600)
            },
        ];
        let line = |words, speaker, start_ms, end_ms, seq| BaseLine {
            words,
            speaker,
            start_ms,
            end_ms,
            seq,
        };
        let speaker = |label: &str| SpeakerKey {
            channel: Channel::Mic,
            label: label.into(),
        };
        Base {
            speakers: vec![speaker("speaker_0"), speaker("speaker_1")],
            channels: vec![BaseChannel {
                channel: Channel::Mic,
                words,
                lines: vec![line(0..1, 0, 0, 200, 0), line(1..3, 1, 300, 800, 1)],
            }],
        }
    }

    #[test]
    fn a_base_is_written_in_lists_and_read_back() {
        let json = base_to_json(&base());
        assert_eq!(
            json,
            concat!(
                r#"{"v":1,"speakers":[["mic","speaker_0"],["mic","speaker_1"]],"#,
                r#""labels":["speaker_1"],"channels":[{"channel":"mic","words":["#,
                r#"["so",0,200],["We",300,500,"we",0.93,0,0.2,true],"#,
                r#"["go",600,800,null,null,null,null,false,"  "]],"#,
                r#""lines":[[0,1,0,0,200,0],[1,3,1,300,800,1]]}]}"#,
            )
        );
        assert_eq!(base_from_json(&json), Ok(base()));
    }

    #[test]
    fn a_base_that_does_not_fit_together_is_refused() {
        for (good, bad) in [
            // A gap between the lines, a speaker, a word and a label there
            // is not.
            ("[1,3,1,300,800,1]", "[2,3,1,300,800,1]"),
            ("[1,3,1,300,800,1]", "[1,3,2,300,800,1]"),
            ("[1,3,1,300,800,1]", "[1,2,1,300,800,1]"),
            ("0.93,0,0.2", "0.93,1,0.2"),
        ] {
            let json = base_to_json(&base()).replace(good, bad);
            assert_eq!(base_from_json(&json), Err(FormatError::Damaged), "{bad}");
        }
    }

    #[test]
    fn a_channel_is_there_once() {
        let mut twice = base();
        twice.channels.push(twice.channels[0].clone());
        let json = base_to_json(&twice);
        assert_eq!(base_from_json(&json), Err(FormatError::Damaged));
    }

    #[test]
    fn a_place_that_does_not_fit_together_is_refused() {
        let text = |lo, hi, more: &str| {
            format!(
                r#"{{"text":{{"run":4,"lo":{lo},"hi":{hi},{more}"lead":"b2","around":{{"left":[],"words":[],"right":[]}}}}}}"#
            )
        };
        let moved = |lo, hi| format!(r#"{{"move":{{"run":4,"lo":{lo},"hi":{hi}}}}}"#);
        let last = |place: &str| format!(r#"{{"none":{{"reason":"words","last":{place}}}}}"#);
        let read = |place: &str| place_from_json(&format!(r#"{{"v":1,"place":{place}}}"#)).is_ok();
        for good in [
            text(2, 3, ""),
            text(2, 2, r#""side":"left","#),
            text(2, 3, r#""kept":[[0,2]],"#),
            moved(2, 3),
            moved(0, 0),
        ] {
            assert!(read(&good) && read(&last(&good)), "{good}");
        }
        for bad in [
            text(3, 2, ""),
            text(2, 2, ""),
            // A kept word outside it.
            text(2, 3, r#""kept":[[0,3]],"#),
            moved(3, 2),
        ] {
            assert!(!read(&bad) && !read(&last(&bad)), "{bad}");
        }
    }

    #[test]
    fn another_version_is_named_and_an_older_move_has_none() {
        let place = |json| place_from_json(json).unwrap_err();
        assert_eq!(place(r#"{"v":2,"anything":[]}"#), FormatError::Version(2));
        assert_eq!(
            place(r#"{"to_engine_label":"speaker_1"}"#),
            FormatError::NoVersion
        );
        let secret = place(r#"{"v":1,"place":"secret"}"#);
        assert!(matches!(secret, FormatError::Json { .. }));
        assert!(!secret.to_string().contains("secret"));
    }

    #[test]
    fn the_version_counts_wherever_it_stands() {
        const PLACE: &str = r#""place":{"move":{"run":4,"lo":2,"hi":3}}"#;
        let read = |json: String| place_from_json(&json);
        let place = read(format!(r#"{{"v":1,{PLACE}}}"#)).unwrap();
        for json in [
            format!(r#"{{"v": 1,{PLACE}}}"#),
            format!(r#" {{ "v" : 1 , {PLACE} }} "#),
            format!(r#"{{{PLACE},"v":1}}"#),
            format!(r#"{{"other":[2],"v":1,{PLACE}}}"#),
        ] {
            assert_eq!(read(json.clone()).as_ref(), Ok(&place), "{json}");
        }
        for (v, why) in [
            ("2", FormatError::Version(2)),
            ("10", FormatError::Version(10)),
            ("0", FormatError::Version(0)),
            ("null", FormatError::NoVersion),
            (r#""1""#, FormatError::Json { column: 8 }),
            ("1.0", FormatError::Json { column: 8 }),
            ("-1", FormatError::Json { column: 7 }),
            ("01", FormatError::Json { column: 7 }),
            (r#"1,"v":1"#, FormatError::Json { column: 10 }),
            (r#"1,"v":2"#, FormatError::Json { column: 10 }),
        ] {
            let json = format!(r#"{{"v":{v},{PLACE}}}"#);
            assert_eq!(read(json.clone()), Err(why), "{json}");
        }
        let last = read(format!(r#"{{{PLACE},"v":2}}"#));
        assert_eq!(last, Err(FormatError::Version(2)));
        for (json, column) in [
            (r#"{"v":1}"#.to_owned(), 7),
            (format!(r#"{{"v":1,{PLACE}"#), 47),
            (format!(r#"{{"v":1,{PLACE}}}]"#), 49),
        ] {
            let why = FormatError::Json { column };
            assert_eq!(read(json.clone()), Err(why), "{json}");
        }
    }

    /// Also when all the rest of it can be read.
    #[test]
    fn a_base_of_another_version_is_refused() {
        let json = base_to_json(&base());
        let first = r#"{"v":1,"#;
        assert!(json.starts_with(first));
        let with = |start: &str| base_from_json(&json.replacen(first, start, 1));
        assert_eq!(with(r#"{"v": 1,"#), Ok(base()));
        assert_eq!(with(r#"{"v":2,"#), Err(FormatError::Version(2)));
        assert_eq!(with(r#"{"v":10,"#), Err(FormatError::Version(10)));
        assert_eq!(with("{"), Err(FormatError::NoVersion));
        let last = json.replacen(first, "{", 1);
        let last = |v: u32| format!(r#"{},"v":{v}}}"#, &last[..last.len() - 1]);
        assert_eq!(base_from_json(&last(1)), Ok(base()));
        assert_eq!(base_from_json(&last(2)), Err(FormatError::Version(2)));
    }

    #[test]
    fn a_payload_needs_the_place_of_its_kind() {
        let run = RunId(4);
        let change = Change::Move(Move {
            typed: vec![Name::Typed { row: 3, k: 0 }],
            from: Person(1),
            to: Person(2),
            who: vec![],
        });
        let made = Place::Move(MovePlace::without_words(run));
        let json = payload_to_json(&change, &made);
        assert_eq!(
            json,
            concat!(
                r#"{"v":1,"change":{"move":{"typed":["t3.0"],"from":1,"to":2,"who":[]}},"#,
                r#""made":{"move":{"run":4,"lo":0,"hi":0}}}"#,
            )
        );
        assert_eq!(payload_from_json(&json), Ok((change, made)));
        let other = json.replace(
            r#"{"move":{"run":4,"lo":0,"hi":0}}"#,
            r#"{"none":{"reason":"words"}}"#,
        );
        assert_eq!(payload_from_json(&other), Err(FormatError::Damaged));
    }

    #[test]
    fn no_kept_reading_is_no_value() {
        assert_eq!(kept_over_to_json(&[]), None);
        let readings = vec![vec!["so".to_owned(), "far".to_owned()], vec![]];
        let json = kept_over_to_json(&readings);
        assert_eq!(json.as_deref(), Some(r#"[["so","far"],[]]"#));
        assert_eq!(kept_over_from_json(json.as_deref()), Ok(readings));
        assert_eq!(kept_over_from_json(None), Ok(vec![]));
    }
}
