//! Exports of meetings the user has corrected, each from both stores.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use serde_json::Value;

use super::*;
use crate::store::watched::Watched;
use crate::store::{
    MemoryStore, NewMeeting, NewSegment, NewSpeaker, NewTranscript, NewWord, RunStore, SqliteStore,
    StoreError,
};
use crate::transcript::join_line;
use crate::types::{
    Channel, MeetingStatus, RunId, RunKind, RunStatus, SegmentId, Source, SpeakerId,
};
use crate::views::{AppliedCorrection, Corrected, Correction, MoveTarget, ShownAt};

use Channel::{Loopback, Mic};

// ---- a meeting -----------------------------------------------------------------

/// Channel, label, start and words of a line. A word takes 300 ms, and the
/// next one starts where it ends.
type Said = (Channel, &'static str, i64, &'static str);

const SAID: [Said; 6] = [
    (Loopback, "spk_0", 0, "alpha bravo charlie delta."),
    (Mic, "me", 500, "echo foxtrot golf"),
    (Loopback, "spk_1", 2_000, "hotel india juliet kilo"),
    (Mic, "me", 2_000, "lima mike november oscar"),
    (Loopback, "spk_0", 4_000, "papa quebec romeo"),
    (Loopback, "spk_1", 7_000, "sierra tango uniform victor"),
];

struct Desk {
    store: Box<dyn RunStore>,
    m: MeetingId,
}

fn transcript(said: &[Said]) -> NewTranscript {
    let mut t = NewTranscript::default();
    for (channel, label, start, text) in said {
        let is_them = |s: &NewSpeaker| (s.channel, &*s.engine_label) == (*channel, *label);
        let speaker = t.speakers.iter().position(is_them).unwrap_or_else(|| {
            t.speakers.push(NewSpeaker {
                channel: *channel,
                engine_label: (*label).into(),
                display_name: None,
                color: None,
                needs_review: false,
            });
            t.speakers.len() - 1
        });
        let words = text.split(' ').zip(0..).map(|(text, k)| NewWord {
            segment: t.segments.len(),
            start_ms: start + 300 * k,
            end_ms: start + 300 * k + 300,
            text: text.into(),
            confidence: None,
            raw_label: Some((*label).into()),
            margin: None,
            overlap: false,
            raw_text: text.strip_suffix('.').map(str::to_owned),
        });
        t.words.extend(words);
        t.segments.push(NewSegment {
            speaker,
            channel: None,
            start_ms: *start,
            end_ms: start + 300 * text.split(' ').count() as i64,
            text: (*text).into(),
        });
    }
    t
}

/// Runs `case` on a meeting with these lines in each kind of store.
fn both(said: &[Said], case: impl Fn(Desk)) {
    let stores: [(&str, Box<dyn RunStore>); 2] = [
        ("SQLite", Box::new(SqliteStore::open_in_memory().unwrap())),
        ("memory", Box::new(MemoryStore::new())),
    ];
    for (name, store) in stores {
        // Shown when the case fails.
        eprintln!("{name}");
        let new = NewMeeting {
            title: "Corrections".into(),
            source: Source::Live,
            source_path: None,
            language: "en".into(),
            diarize_mic: false,
            started_at: 0,
            status: MeetingStatus::Done,
        };
        let m = store.create_meeting(new).unwrap().id;
        let desk = Desk { store, m };
        let run = desk.add_run(said);
        desk.store.set_current_run(m, run).unwrap();
        case(desk);
    }
}

impl Desk {
    fn add_run(&self, said: &[Said]) -> RunId {
        self.add(&transcript(said))
    }

    fn add(&self, t: &NewTranscript) -> RunId {
        let info = serde_json::json!({});
        let run = self.store.create_run(self.m, RunKind::File, info).unwrap();
        self.store.insert_transcript(run.id, t).unwrap();
        self.store.finish_run(run.id, RunStatus::Done).unwrap();
        run.id
    }

    fn lines(&self) -> Vec<SegmentView> {
        let page = self.store.transcript_page(self.m, 0, u32::MAX).unwrap();
        page.lines
    }

    fn correct(&self, change: &Correction) -> Corrected {
        let head = self.store.transcript_page(self.m, 0, 0).unwrap();
        let at = ShownAt {
            meeting_id: self.m,
            run_id: head.run_id.unwrap(),
            rev: head.rev,
            undo_since: 0,
        };
        self.store.correct(&at, change).unwrap()
    }

    fn apply(&self, change: &Correction) -> AppliedCorrection {
        match self.correct(change) {
            Corrected::Applied(done) => *done,
            other => panic!("{change:?}: {other:?}"),
        }
    }

    fn edit(&self, line: usize, text: &str) {
        let line = self.lines()[line].id;
        self.apply(&Correction::EditText {
            line,
            text: text.into(),
        });
    }

    fn split_at(&self, line: usize, word: usize) -> Correction {
        let n = line as i64;
        let words = self.store.transcript_words(self.m, n, n + 1).unwrap().words;
        Correction::Split {
            line: words[0].segment_id,
            before: words[word].id,
            to: None,
        }
    }

    fn split(&self, line: usize, word: usize) {
        self.apply(&self.split_at(line, word));
    }

    fn give(&self, line: usize, name: &str) {
        self.apply(&Correction::Move {
            line: self.lines()[line].id,
            to: MoveTarget::New {
                name: Some(name.into()),
            },
        });
    }

    /// With every line it reaches into; gives those.
    fn restore(&self, line: SegmentId) -> Vec<SegmentId> {
        let ask = |also| Correction::Restore { line, also };
        let also = match self.correct(&ask(Vec::new())) {
            Corrected::AlsoRestores { lines, .. } => lines,
            Corrected::Applied(_) => return Vec::new(),
            other => panic!("{other:?}"),
        };
        self.apply(&ask(also.clone()));
        also
    }

    fn doc(&self) -> ExportDoc {
        ExportDoc::from_store(&*self.store, self.m).unwrap()
    }

    fn render(&self, format: ExportFormat) -> String {
        render(&self.doc(), format)
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.render(ExportFormat::Json)).unwrap()
    }

    fn speaker(&self, name: &str) -> SpeakerId {
        let all = self.store.all_speakers(self.m).unwrap();
        all.iter().find(|s| s.name == name).unwrap().id
    }
}

fn texts(words: &Value) -> Vec<&str> {
    let words = words.as_array().unwrap().iter();
    words.map(|w| w["text"].as_str().unwrap()).collect()
}

// ---- one state -----------------------------------------------------------------

/// Between two reads somebody types, names a speaker, or shows another run.
#[test]
fn an_export_is_of_one_state() {
    let changes: [fn(&Desk); 4] = [
        |d| d.edit(2, "hotel indigo juliet kilo"),
        |d| d.split(0, 2),
        |d| {
            let anna = d.speaker("Speaker 1");
            d.store.rename_speaker(anna, "Anna", None).unwrap();
        },
        |d| {
            let run = d.store.list_runs(d.m).unwrap()[1].id;
            d.store.set_current_run(d.m, run).unwrap();
        },
    ];
    for change in changes {
        let reads = AtomicUsize::new(usize::MAX);
        for k in 0.. {
            if k > reads.load(Relaxed) {
                break;
            }
            both(&SAID, |d| {
                d.edit(0, "alpha beta charlie delta");
                d.add_run(&SAID[1..5]);
                let n = AtomicUsize::new(0);
                let store = Watched::reads(&*d.store, |_| {
                    if n.fetch_add(1, Relaxed) == k {
                        change(&d);
                    }
                    Ok(())
                });
                let got = ExportDoc::from_store(&store, d.m).unwrap();
                // Of the one before: another state is read again.
                if n.load(Relaxed) <= k {
                    reads.store(n.load(Relaxed), Relaxed);
                }
                assert_eq!(got, d.doc(), "a change before read {k}");
            });
        }
        assert_eq!(reads.load(Relaxed), 4, "lines, speakers, originals, words");
    }
}

#[test]
fn a_transcript_that_never_stands_still_is_an_error() {
    both(&SAID, |d| {
        let n = AtomicUsize::new(0);
        let store = Watched::reads(&*d.store, |_| {
            let name = format!("Anna {}", n.fetch_add(1, Relaxed));
            d.store.rename_speaker(d.lines()[0].speaker_id, &name, None)
        });
        let e = ExportDoc::from_store(&store, d.m).unwrap_err().to_string();
        assert!(e.contains("changed while it was read"), "{e}");
        assert!(n.load(Relaxed) < 40, "{n:?} reads");
    });
}

#[test]
fn a_meeting_without_a_transcript_can_be_exported() {
    both(&SAID, |d| {
        let new = NewMeeting {
            title: "Nothing yet".into(),
            source: Source::File,
            source_path: None,
            language: "en".into(),
            diarize_mic: false,
            started_at: 0,
            status: MeetingStatus::Failed,
        };
        let m = d.store.create_meeting(new).unwrap().id;
        let doc = ExportDoc::from_store(&*d.store, m).unwrap();
        assert!(doc.segments.is_empty() && doc.words.is_empty());
        assert!(ExportDoc::from_store(&*d.store, MeetingId(99)).is_err());
    });
}

// ---- JSON ------------------------------------------------------------------------

#[test]
fn json_marks_what_was_typed_and_has_the_original() {
    both(&SAID, |d| {
        d.edit(0, "alpha bravissimo and charlie delta.");
        let json = d.json();
        let [first, rest @ ..] = json["segments"].as_array().unwrap().as_slice() else {
            panic!("{json}");
        };
        assert_eq!(first["text"], "alpha bravissimo and charlie delta.");
        assert_eq!(first["corrected"], true);
        assert_eq!(first["original_text"], "alpha bravo charlie delta.");
        let words = first["words"].as_array().unwrap();
        let edited: Vec<&Value> = words.iter().map(|w| &w["edited"]).collect();
        let no = &Value::Null;
        let yes = &Value::Bool(true);
        assert_eq!(edited, [no, yes, yes, no, no]);
        assert_eq!(
            first["original_words"],
            serde_json::json!([
                {"start_ms": 0, "end_ms": 300, "text": "alpha", "raw_label": "spk_0"},
                {"start_ms": 300, "end_ms": 600, "text": "bravo", "raw_label": "spk_0"},
                {"start_ms": 600, "end_ms": 900, "text": "charlie", "raw_label": "spk_0"},
                {"start_ms": 900, "end_ms": 1_200, "text": "delta.", "raw_label": "spk_0",
                 "raw_text": "delta"},
            ])
        );
        for line in rest {
            for field in ["corrected", "original_text", "original_words"] {
                assert_eq!(line.get(field), None, "{line}");
            }
        }
    });
}

/// Words of the model that only go have no typed word to show it.
#[test]
fn json_has_the_original_of_a_line_with_less_words() {
    both(&SAID, |d| {
        d.edit(1, "foxtrot golf");
        let line = &d.json()["segments"][1];
        assert_eq!(line["corrected"], true);
        assert_eq!(texts(&line["words"]), ["foxtrot", "golf"]);
        assert_eq!(line["original_text"], "echo foxtrot golf");
    });
}

/// A line that was moved, split or joined has the words of the model.
#[test]
fn json_has_nothing_new_where_no_text_was_corrected() {
    both(&SAID, |d| {
        let new = ["corrected", "original_", "edited", "needs_review"];
        let has = |json: &str| new.into_iter().find(|f| json.contains(f));
        assert_eq!(has(&d.render(ExportFormat::Json)), None);
        d.split(0, 2);
        d.give(1, "Anna");
        d.apply(&Correction::Join {
            line: d.lines()[2].id,
        });
        assert_eq!(has(&d.render(ExportFormat::Json)), None);
    });
}

/// What was typed as one reaches over two lines: the model's words are in the
/// first, and none is there twice.
#[test]
fn json_has_the_original_once_when_the_typed_text_was_split() {
    both(&SAID, |d| {
        d.edit(0, "one two three four five");
        d.split(0, 2);
        let json = d.json();
        // By time the line of the microphone comes between them.
        let typed: Vec<&Value> = (0..3).map(|n| &json["segments"][n]).collect();
        let of = |text: &str| typed.iter().find(|l| l["text"] == text).unwrap();
        let (first, second) = (of("one two"), of("three four five"));
        assert_eq!(first["original_text"], "alpha bravo charlie delta.");
        assert_eq!(second["corrected"], true);
        assert_eq!(second["original_text"], "");
        assert_eq!(second["original_words"], serde_json::json!([]));
    });
}

/// All words of a line went, on a run that has it as the end of another: it is
/// not on screen, and the next line of its channel has what it was.
#[test]
fn json_has_the_original_of_a_line_that_is_gone() {
    let one = [
        (Loopback, "spk_0", 0, "alpha bravo charlie delta echo"),
        (Loopback, "spk_0", 3_000, "foxtrot golf"),
    ];
    let two = [
        (Loopback, "spk_0", 0, "alpha bravo"),
        (Loopback, "spk_0", 600, "charlie delta echo"),
        (Loopback, "spk_0", 3_000, "foxtrot golf"),
    ];
    both(&one, |d| {
        d.edit(0, "alpha bravo");
        let run = d.add_run(&two);
        d.store.set_current_run(d.m, run).unwrap();
        let json = check_originals(&d);
        let lines = json["segments"].as_array().unwrap();
        assert_eq!(lines.len(), 2, "{json}");
        assert_eq!(lines[0].get("corrected"), None);
        assert_eq!(lines[1]["text"], "foxtrot golf");
        assert_eq!(lines[1]["original_text"], "charlie delta echo foxtrot golf");
    });
}

#[test]
fn json_marks_a_speaker_the_user_should_look_at() {
    const NEW: &str = "one two three four five six seven eight nine ten eleven twelve";
    both(&SAID, |d| {
        let mut said = SAID.to_vec();
        said.push((Loopback, "spk_2", 10_000, NEW));
        let run = d.add_run(&said);
        d.store.set_current_run(d.m, run).unwrap();
        let marked = || -> Vec<String> {
            let json = d.json();
            let all = json["speakers"].as_array().unwrap().iter();
            all.filter_map(|s| {
                let mark = s.get("needs_review")?;
                assert_eq!(mark, true);
                Some(s["label"].as_str().unwrap().to_owned())
            })
            .collect()
        };
        assert_eq!(marked(), ["spk_2"]);
        d.store.mark_reviewed(d.speaker("Speaker 3")).unwrap();
        assert_eq!(marked(), [""; 0]);
    });
}

/// The base of the run cannot be read: the transcript still can.
#[test]
fn an_export_without_the_originals_is_better_than_none() {
    both(&SAID, |d| {
        d.edit(1, "echo foxtrot gulf");
        let run = d.doc().meeting.current_run_id.unwrap();
        let store = Watched::reads(&*d.store, |name| match name {
            "original_words" => Err(StoreError::Unreadable(run)),
            _ => Ok(()),
        });
        let doc = ExportDoc::from_store(&store, d.m).unwrap();
        let json: Value = serde_json::from_str(&to_json(&doc)).unwrap();
        let line = &json["segments"][1];
        assert_eq!(line["corrected"], true);
        assert_eq!(line.get("original_text"), None);
        assert_eq!(line.get("original_words"), None);
    });
}

// ---- any corrections ---------------------------------------------------------------

/// A word of the model: where it was heard, and what.
type Heard = (i64, i64, String);

/// Of these words in the JSON, those of the model: a typed one has no label.
fn heard_in(words: &Value) -> Vec<Heard> {
    let words = words.as_array().unwrap().iter();
    words
        .filter(|w| w.get("raw_label").is_some())
        .map(|w| {
            let text = w["text"].as_str().unwrap().to_owned();
            let at = |field: &str| w[field].as_i64().unwrap();
            (at("start_ms"), at("end_ms"), text)
        })
        .collect()
}

/// Whoever takes the original of a line where there is one, and else its
/// words, has read every word of the model once and in order. And a line's
/// text is its words.
fn check_originals(d: &Desk) -> Value {
    let doc = d.doc();
    let base = d.store.heard(doc.meeting.current_run_id.unwrap()).unwrap();
    let json: Value = serde_json::from_str(&to_json(&doc)).unwrap();
    for c in &base.channels {
        let lines = doc
            .segments
            .iter()
            .zip(json["segments"].as_array().unwrap());
        let lines = lines.filter(|(s, _)| s.channel == c.channel);
        let got: Vec<Heard> = lines
            .flat_map(|(_, l)| heard_in(l.get("original_words").unwrap_or(&l["words"])))
            .collect();
        let want = c.words.iter();
        let want: Vec<Heard> = want
            .map(|w| (w.start_ms, w.end_ms, w.text.clone()))
            .collect();
        assert_eq!(got, want);
    }
    for (s, l) in doc
        .segments
        .iter()
        .zip(json["segments"].as_array().unwrap())
    {
        assert_eq!(
            l.get("corrected").is_some(),
            l.get("original_words").is_some()
        );
        if l.get("corrected").is_some() {
            let words = texts(&l["original_words"]);
            assert_eq!(words.join(" "), l["original_text"].as_str().unwrap());
        }
        let own = doc.words.iter().filter(|w| w.segment_id == s.id);
        let text = join_line(own.map(|w| (&*w.text, w.sep.as_deref())));
        assert_eq!(text, s.text);
    }
    check_cues(&doc);
    json
}

/// The cues are the lines in the order of their starts, each at its own time:
/// VTT allows no step back, and converters sort by time.
fn check_cues(doc: &ExportDoc) {
    let mut lines: Vec<&SegmentView> = doc.segments.iter().collect();
    lines.sort_by_key(|s| s.start_ms);
    for format in [ExportFormat::Srt, ExportFormat::Vtt] {
        let cues = cues(&render(doc, format));
        assert_eq!(cues.len(), lines.len());
        for ((from, to, text), s) in cues.iter().zip(&lines) {
            assert!(text.ends_with(&s.text), "{cues:?}");
            assert_eq!(*from, s.start_ms, "{cues:?}");
            assert!(
                from < to && (*to == s.end_ms || s.end_ms <= *from),
                "{cues:?}"
            );
        }
    }
}

/// Some correction, chosen by `next(n)`: a number below `n`.
fn any_correction(d: &Desk, next: &mut impl FnMut(usize) -> usize) {
    let lines = d.lines();
    let n = next(lines.len());
    let line = lines[n].id;
    let mut words: Vec<&str> = lines[n].text.split(' ').collect();
    let at = next(words.len());
    let change = match next(9) {
        0 => {
            words[at] = ["one", "two two", "three"][next(3)];
            Correction::EditText {
                line,
                text: words.join(" "),
            }
        }
        1 => {
            words.insert(at, "more words");
            Correction::EditText {
                line,
                text: words.join(" "),
            }
        }
        2 => Correction::EditText {
            line,
            text: words.split_off(at).join(" "),
        },
        3 => Correction::EditText {
            line,
            text: "all of it is typed".into(),
        },
        4 | 5 => {
            let w = next(words.len());
            let shown = n as i64;
            let own = d
                .store
                .transcript_words(d.m, shown, shown + 1)
                .unwrap()
                .words;
            Correction::Split {
                line,
                before: own[w.min(own.len() - 1)].id,
                to: (next(2) == 0).then_some(MoveTarget::New { name: None }),
            }
        }
        6 => Correction::Join { line },
        7 => Correction::Move {
            line,
            to: MoveTarget::Speaker(lines[next(lines.len())].speaker_id),
        },
        _ => Correction::Undo,
    };
    // Refused is fine: there are enough others.
    let _ = d.correct(&change);
}

/// Gives numbers below `n`.
fn dice(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    move |n| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    }
}

#[test]
fn json_has_every_word_of_the_model_once_and_a_restore_brings_it_back() {
    let mut restored = 0;
    for seed in 0..40_u64 {
        let restored_here = AtomicUsize::new(0);
        both(&SAID, |d| {
            let mut next = dice(seed);
            for _ in 0..10 {
                any_correction(&d, &mut next);
                check_originals(&d);
            }
            loop {
                let before = check_originals(&d);
                let lines = d.lines();
                let of = |id: SegmentId| {
                    let n = lines.iter().position(|l| l.id == id).unwrap();
                    heard_in(&before["segments"][n]["original_words"])
                };
                let Some(line) = lines.iter().find(|l| l.corrected) else {
                    break;
                };
                let also = d.restore(line.id);
                let promised = of(line.id);
                // Lines it reaches into can have other corrections as well.
                let near: BTreeSet<Heard> = also.into_iter().flat_map(of).collect();
                let shown = |json: &Value| -> BTreeSet<Heard> {
                    let lines = json["segments"].as_array().unwrap().iter();
                    lines.flat_map(|l| heard_in(&l["words"])).collect()
                };
                let (was, is) = (shown(&before), shown(&d.json()));
                assert!(promised.iter().all(|w| is.contains(w)), "seed {seed}");
                let mut back = is.difference(&was);
                assert!(
                    back.all(|w| promised.contains(w) || near.contains(w)),
                    "seed {seed}"
                );
                restored_here.fetch_add(1, Relaxed);
            }
        });
        restored += restored_here.load(Relaxed);
    }
    assert!(restored > 100, "{restored}");
}

// ---- the other formats -------------------------------------------------------------

/// The number, times and text of each cue: blocks of three lines with one
/// blank line between them, as every reader of SRT and VTT takes them.
fn cues(file: &str) -> Vec<(i64, i64, String)> {
    let ms = |t: &str| -> i64 {
        let n: Vec<i64> = t
            .split([':', ',', '.'])
            .map(|n| n.parse().unwrap())
            .collect();
        ((n[0] * 60 + n[1]) * 60 + n[2]) * 1_000 + n[3]
    };
    let body = file.strip_prefix("WEBVTT\n\n").unwrap_or(file);
    let blocks = body.trim_end().split("\n\n").enumerate();
    blocks
        .map(|(n, block)| {
            let lines: Vec<&str> = block.lines().collect();
            let [number, times, text] = lines[..] else {
                panic!("{block:?}");
            };
            assert_eq!(number, (n + 1).to_string());
            let (from, to) = times.split_once(" --> ").unwrap();
            (ms(from), ms(to), text.to_owned())
        })
        .collect()
}

#[test]
fn every_format_shows_what_the_screen_shows() {
    both(&SAID, |d| {
        d.edit(0, "alpha beta charlie delta.");
        d.apply(&Correction::Join {
            line: d.lines()[2].id,
        });
        d.split(0, 2);
        let line = d.lines().iter().position(|l| l.text == "charlie delta.");
        d.give(line.unwrap(), "Anna Maria");
        let (me, spk) = (d.speaker("Me"), d.speaker("Speaker 1"));
        d.store.merge_speakers(spk, me).unwrap();

        let screen = d.lines();
        let said = |l: &SegmentView| (l.speaker_name.clone(), l.text.clone());
        let want: Vec<(String, String)> = screen.iter().map(said).collect();
        assert!(
            want.contains(&("Me".into(), "alpha beta".into())),
            "{want:?}"
        );
        assert!(want.contains(&("Anna Maria".into(), "charlie delta.".into())));
        let two = |line: &str, between: &str| {
            let (name, text) = line.split_once(between).unwrap();
            (name.to_owned(), text.to_owned())
        };

        let txt = d.render(ExportFormat::Text);
        let txt: Vec<_> = txt.lines().map(|l| two(&l[11..], ": ")).collect();
        assert_eq!(txt, want);
        let srt = cues(&d.render(ExportFormat::Srt));
        let srt: Vec<_> = srt.iter().map(|c| two(&c.2, ": ")).collect();
        assert_eq!(srt, want);
        let vtt = cues(&d.render(ExportFormat::Vtt));
        let vtt: Vec<_> = vtt.iter().map(|c| two(&c.2["<v ".len()..], ">")).collect();
        assert_eq!(vtt, want);
        let json = d.json();
        let json = json["segments"].as_array().unwrap().iter();
        let of = |l: &Value, field: &str| l[field].as_str().unwrap().to_owned();
        let json: Vec<_> = json.map(|l| (of(l, "speaker"), of(l, "text"))).collect();
        assert_eq!(json, want);
        let md = d.render(ExportFormat::Markdown);
        let mut at = 0;
        for (_, text) in &want {
            at += md[at..].find(&format!("\n{text}\n")).expect(text) + 1;
        }
        assert!(
            md.contains("- Speakers: Me, Anna Maria, Speaker 2\n"),
            "{md}"
        );
        let rttm = d.render(ExportFormat::Rttm);
        let label = |id| {
            let all = d.store.get_meeting(d.m).unwrap().speakers;
            all.into_iter().find(|s| s.id == id).unwrap().engine_label
        };
        let want: Vec<String> = screen.iter().map(|l| label(l.speaker_id)).collect();
        let got = rttm.lines().map(|l| l.split(' ').nth(7).unwrap());
        assert_eq!(got.collect::<Vec<_>>(), want);
    });
}

/// Two lines that start together stay as they are on screen, and so do two
/// typed words without any time between them.
#[test]
fn equal_start_times_change_no_order() {
    both(&SAID, |d| {
        assert_eq!(d.lines()[2].start_ms, d.lines()[3].start_ms);
        d.edit(2, "hotel z y x india juliet kilo");
        let json = d.json();
        let words = &json["segments"][2]["words"];
        let start = |n: usize| words[n]["start_ms"].as_i64().unwrap();
        assert_eq!((start(1), start(2)), (start(2), start(3)));
        assert_eq!(
            texts(words),
            "hotel z y x india juliet kilo"
                .split(' ')
                .collect::<Vec<_>>()
        );
        let screen: Vec<String> = d.lines().into_iter().map(|l| l.text).collect();
        for format in [ExportFormat::Srt, ExportFormat::Vtt] {
            let cues = cues(&d.render(format));
            assert!(cues
                .iter()
                .zip(&screen)
                .all(|(c, text)| c.2.ends_with(text)));
        }
    });
}

/// Typed words can be later than the line they are in ends. A split before
/// one stays inside the line, so the next line does not start before it.
#[test]
fn a_cue_never_starts_before_the_one_above_it() {
    both(&[(Loopback, "spk_0", 0, "alpha bravo charlie")], |d| {
        d.edit(0, "one two three four");
        d.split(0, 2);
        d.edit(0, "one so to say two");
        d.split(0, 4);
        let lines = d.lines();
        let text: Vec<&str> = lines.iter().map(|l| &*l.text).collect();
        assert_eq!(text, ["one so to say", "two", "three four"]);
        // "two" is later than the end of the line that is cut before it, and
        // "three four" had begun there.
        let (from, to) = (lines[0].start_ms, lines[2].end_ms);
        let cut = lines[2].start_ms;
        let times: Vec<_> = lines.iter().map(|l| (l.start_ms, l.end_ms)).collect();
        assert_eq!(times, [(from, cut), (cut, cut), (cut, to)]);
        assert!(from < cut && cut < to);
        check_cues(&d.doc());
    });
    // Words typed close together, and cut anywhere.
    for seed in 0..60 {
        both(&[(Loopback, "spk_0", 0, "alpha bravo charlie")], |d| {
            let mut next = dice(seed);
            for _ in 0..12 {
                any_correction(&d, &mut next);
                check_cues(&d.doc());
                let lines = d.lines();
                let in_order = |l: &[SegmentView]| l[0].start_ms <= l[1].start_ms;
                assert!(lines.windows(2).all(in_order), "seed {seed}: {lines:?}");
            }
        });
    }
}

/// Earlier versions put the second half of a split right behind the first,
/// also when somebody on the other channel had begun before it. The lines stay
/// in that order. The file is in order of time, and no cue is moved for it.
#[test]
fn the_cues_of_an_old_split_keep_their_times() {
    let mut old = transcript(&[
        (Mic, "me", 0, "alpha bravo"),
        (Mic, "me", 0, "charlie delta"),
        (Loopback, "spk_0", 0, "echo foxtrot"),
        (Mic, "me", 0, "golf hotel"),
        (Loopback, "spk_0", 0, "india juliet"),
    ]);
    let times = [
        (461_658, 466_538),
        (466_538, 475_017),
        (461_680, 474_960),
        // These begin together and stay as they are.
        (480_000, 481_000),
        (480_000, 480_600),
    ];
    for (n, (from, to)) in times.into_iter().enumerate() {
        (old.segments[n].start_ms, old.segments[n].end_ms) = (from, to);
        let middle = (from + to) / 2;
        let words = &mut old.words[2 * n..2 * n + 2];
        (words[0].start_ms, words[0].end_ms) = (from, middle);
        (words[1].start_ms, words[1].end_ms) = (middle, to);
    }
    both(&SAID, |d| {
        let run = d.add(&old);
        d.store.set_current_run(d.m, run).unwrap();
        let lines = d.lines();
        let stored: Vec<_> = lines.iter().map(|l| (l.start_ms, l.end_ms)).collect();
        assert_eq!(stored, times);
        for (format, dot) in [(ExportFormat::Srt, ','), (ExportFormat::Vtt, '.')] {
            let file = d.render(format);
            let want = [
                (461_658, 466_538, "alpha bravo"),
                (461_680, 474_960, "echo foxtrot"),
                (466_538, 475_017, "charlie delta"),
                (480_000, 481_000, "golf hotel"),
                (480_000, 480_600, "india juliet"),
            ];
            let cues = cues(&file);
            assert_eq!(cues.len(), want.len());
            for ((from, to, text), want) in cues.iter().zip(want) {
                assert_eq!((*from, *to), (want.0, want.1), "{file}");
                assert!(text.ends_with(want.2), "{file}");
            }
            // The numbers go up with them.
            let second = format!("\n\n2\n00:07:41{dot}680 --> 00:07:54{dot}960\n");
            assert!(file.contains(&second), "{file}");
        }
        check_cues(&d.doc());

        // The same with a correction in front of it.
        d.split(0, 1);
        assert_eq!(d.lines().len(), times.len() + 1);
        check_cues(&d.doc());
    });
}

/// A line of typed words between two that touch has no time of its own: a cue
/// without a duration is never shown, and no VTT.
#[test]
fn a_line_without_a_duration_has_a_cue_that_is_shown() {
    both(&SAID, |d| {
        d.edit(2, "hotel really india juliet kilo");
        d.split(2, 2);
        d.split(2, 1);
        let line = d.lines().into_iter().find(|l| l.text == "really").unwrap();
        assert_eq!(line.start_ms, line.end_ms);
        for format in [ExportFormat::Srt, ExportFormat::Vtt] {
            let cues = cues(&d.render(format));
            assert_eq!(cues.len(), d.lines().len());
            assert!(cues.iter().all(|(from, to, _)| from < to), "{cues:?}");
            let own = cues.iter().find(|c| c.2.ends_with("really")).unwrap();
            assert_eq!((own.0, own.1), (line.start_ms, line.start_ms + 500));
        }
    });
}

#[test]
fn typed_text_and_names_cannot_break_a_format() {
    const TYPED: &str = "1\n\n2\r\n00:00:01,000 --> 00:00:02,000\n<b>no</b> &amp; {x}";
    const SHOWN: &str = "1 2 00:00:01,000 --> 00:00:02,000 <b>no</b> &amp; {x}";
    both(&SAID, |d| {
        d.edit(1, TYPED);
        let me = d.speaker("Me");
        d.store
            .rename_speaker(me, "A\n\nB --> <C>\u{2028}D", None)
            .unwrap();
        let n = d.lines().len();

        let srt = cues(&d.render(ExportFormat::Srt));
        assert_eq!(srt.len(), n);
        assert_eq!(srt[1].2, format!("A B --> <C> D: {SHOWN}"));
        let vtt = d.render(ExportFormat::Vtt);
        assert_eq!(vtt.matches("-->").count(), n, "only the times have it");
        let vtt = cues(&vtt);
        assert_eq!(vtt.len(), n);
        assert_eq!(
            vtt[1].2,
            "<v A B --&gt; &lt;C&gt; D>1 2 00:00:01,000 --&gt; 00:00:02,000 \
             &lt;b&gt;no&lt;/b&gt; &amp;amp; {x}"
        );
        let txt = d.render(ExportFormat::Text);
        assert_eq!(txt.lines().count(), n);
        let line = txt.lines().nth(1).unwrap();
        assert_eq!(line, format!("[00:00:00] A B --> <C> D: {SHOWN}"));
        let md = d.render(ExportFormat::Markdown);
        assert!(md.contains("\n**A B --> &lt;C> D** [00:00:00]\n"), "{md}");
        assert!(
            md.contains("\n1 2 00:00:01,000 --> 00:00:02,000 &lt;b>no&lt;/b> &amp;amp; {x}\n"),
            "{md}"
        );
        // JSON has it as it is.
        assert_eq!(d.json()["segments"][1]["text"], d.lines()[1].text);
        assert!(d.render(ExportFormat::Rttm).lines().count() == n);
    });
}

/// What Markdown takes as formatting, typed as the start of a line or inside.
#[test]
fn typed_text_is_no_markdown() {
    for (typed, want) in [
        ("# five", r"\# five"),
        ("#five", "#five"),
        ("###### ", r"\###### "),
        ("####### seven", "####### seven"),
        ("- item", r"\- item"),
        ("+ item", r"\+ item"),
        ("* item", r"\* item"),
        ("-5 degrees", "-5 degrees"),
        ("---", r"\---"),
        ("- - -", r"\- - -"),
        ("-- -", r"\-- -"),
        ("--- ---", r"\--- ---"),
        ("_ _ _", r"\_ _ \_"),
        ("1. first", r"1\. first"),
        ("12) twelfth", r"12\) twelfth"),
        ("1.5 percent", "1.5 percent"),
        ("2026", "2026"),
        ("> said", r"\> said"),
        ("a > b", "a > b"),
        ("```", r"\`\`\`"),
        ("run `it`", r"run \`it\`"),
        ("~~~", r"~\~\~"),
        ("~5 to ~6", "~5 to ~6"),
        ("so~ and ~that", "so~ and ~that"),
        ("a ~ b ~ c", "a ~ b ~ c"),
        ("~so~ it is", r"~so\~ it is"),
        ("~5 to 6~ish", r"~5 to 6\~ish"),
        ("about ~5% (~6%)", r"about ~5% (\~6%)"),
        ("~~gone~~", r"~\~gone\~\~"),
        ("*so* it is", r"\*so\* it is"),
        ("5 * 3 * 2", "5 * 3 * 2"),
        ("_so_ it is", r"\_so\_ it is"),
        ("snake_case_name", "snake_case_name"),
        ("![x](http://x.test/i.png)", r"!\[x](http://x.test/i.png)"),
        (r"back\slash \* \\", r"back\slash \\\* \\\\"),
        ("[x][y]", "[x][y]"),
        ("[x]: http://x.test", r"\[x]: http://x.test"),
        ("[inaudible]", "[inaudible]"),
        ("[x] done", "[x] done"),
        ("a <b> & c", "a &lt;b> & c"),
        ("a </b> <!-- c <?d", "a &lt;/b> &lt;!-- c &lt;?d"),
        ("I <3 you, a < b, a<", "I <3 you, a < b, a<"),
        ("R&D and Q&A at AT&T", "R&D and Q&A at AT&T"),
        ("Q&A; then a & b;", "Q&amp;A; then a & b;"),
        (
            "&amp; &#38; &#x26; &#; &;",
            "&amp;amp; &amp;#38; &amp;#x26; &#; &;",
        ),
        ("Yes, that is it. Really?", "Yes, that is it. Really?"),
    ] {
        assert_eq!(md_line(typed), want, "{typed}");
    }
}

/// A heading may end in `#`s that are not shown.
#[test]
fn a_title_keeps_its_last_signs() {
    for (title, want) in [
        ("Sprint #", r"# Sprint \#"),
        ("Sprint ##", r"# Sprint #\#"),
        ("#", r"# \#"),
        ("C#", "# C#"),
        ("# 5", "# # 5"),
        ("Q&A [draft]", "# Q&A [draft]"),
    ] {
        both(&SAID[..1], |d| {
            d.store.set_meeting_title(d.m, title).unwrap();
            let md = d.render(ExportFormat::Markdown);
            assert_eq!(md.lines().next(), Some(want));
        });
    }
}

/// Eval tools split at spaces and go by the label alone.
#[test]
fn rttm_labels_tell_everybody_apart() {
    let said = [
        (Mic, "spk_0", 0, "alpha bravo"),
        (Loopback, "spk_0", 1_000, "charlie delta echo"),
        (Loopback, "spk_1", 3_000, "foxtrot golf"),
        (Mic, "spk_unknown", 4_000, "hotel india"),
        (Loopback, "spk_unknown", 5_000, "juliet"),
        (Loopback, "spk_0", 6_000, "kilo lima"),
    ];
    let labels = |d: &Desk| -> Vec<String> {
        let rttm = d.render(ExportFormat::Rttm);
        rttm.lines()
            .map(|l| {
                let fields: Vec<&str> = l.split_whitespace().collect();
                assert_eq!(fields.len(), 10, "{l}");
                assert_eq!(l.split(' ').count(), 10, "{l}");
                fields[7].to_owned()
            })
            .collect()
    };
    both(&said, |d| {
        let want = [
            "spk_0_mic",
            "spk_0_loopback",
            "spk_1",
            "spk_unknown_mic",
            "spk_unknown_loopback",
            "spk_0_loopback",
        ];
        assert_eq!(labels(&d), want);
        // Two the user made, one with a name and one without, on both channels.
        d.give(0, "Anna Maria");
        d.apply(&Correction::Move {
            line: d.lines()[2].id,
            to: MoveTarget::New { name: None },
        });
        let got = labels(&d);
        let screen: Vec<SpeakerId> = d.lines().iter().map(|l| l.speaker_id).collect();
        for (a, x) in got.iter().zip(&screen) {
            for (b, y) in got.iter().zip(&screen) {
                assert_eq!(a == b, x == y, "{got:?}");
            }
        }
        assert!(got[0].starts_with("user_") && got[2].starts_with("user_"));
        // Now only one `spk_0` is left with a line.
        assert_eq!((&*got[1], &*got[5]), ("spk_0", "spk_0"));
    });
}

/// The user made a speaker and took the line back: nobody sees them any more.
#[test]
fn a_speaker_without_lines_is_in_no_export() {
    both(&SAID, |d| {
        d.give(0, "Nobody");
        d.apply(&Correction::Undo);
        let all = d.store.all_speakers(d.m).unwrap();
        assert!(all.iter().any(|s| s.name == "Nobody"));
        for format in ExportFormat::ALL {
            assert!(!d.render(format).contains("Nobody"), "{format:?}");
        }
    });
}
