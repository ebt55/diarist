//! The rules for corrections by hand (docs/plans/22, sections 3, 4 and 7)
//! against recorded cases, and what those cannot say: two channels, line ids,
//! and speed.
//!
//! `corrections/examples.json` holds stories on one recorded channel, with
//! invented words. `bases` are the runs; runs with one `transcription` came
//! from the same recognition. Each of `steps` is one command (`do`) and what
//! it must leave behind: the `run` shown, `rev`, the `rows` and `places` that
//! are new or changed (`"made"`: where the row was made), and the whole `view`
//! with all `states`, the words each row `owners` and `covered` name, and the
//! list of `review`. So every step is three tests: the command gives the rows
//! and places, those give the view, and all of it survives being written as
//! JSON. A step with `refused` changes nothing. `by_hand` was written from the
//! rules, not printed by a program.
//!
//! In a view, `"b7"` is a word as it is in the base, `"-b7"` a hidden one, and
//! a list any other word: name, text, separator, start, end, edited, hidden.
//! A line has a `1` behind its words if it can be restored.
//! `corrections/compare.json` compares typed lines. The other files hold random
//! stories in the form of `examples.json`; every file in the folder is read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

use diarist_core::corrections::*;
use diarist_core::types::{Channel, EditState, RunId};
use serde_json::Value;

// ---- reading the cases -------------------------------------------------

fn cases(file: &str) -> Vec<Value> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corrections");
    let json = std::fs::read_to_string(dir.join(file)).unwrap();
    serde_json::from_str(&json).unwrap()
}

fn list(v: &Value) -> &[Value] {
    v.as_array().unwrap()
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("{v} is no number"))
}

fn index(v: &Value) -> usize {
    usize::try_from(int(v)).unwrap()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("{v} is no text"))
}

fn opt_text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

/// The cases call people "A", "B" and so on.
fn person(v: &Value) -> Person {
    let name = text(v).as_bytes();
    assert_eq!(name.len(), 1, "{v}");
    Person(name[0].into())
}

fn letter(p: Person) -> char {
    char::from(u8::try_from(p.0).unwrap())
}

fn name(v: &Value) -> Name {
    text(v).parse().unwrap()
}

struct Recorded {
    transcription: i64,
    base: Base,
    people: Vec<Person>,
}

impl Recorded {
    fn read(v: &Value) -> Self {
        let words = list(&v["words"]).iter().map(|w| BaseWord {
            text: text(&w[0]).into(),
            raw_text: (w[1] != w[0]).then(|| text(&w[1]).into()),
            start_ms: int(&w[2]),
            end_ms: int(&w[3]),
            sep: w.get(4).and_then(opt_text),
            ..BaseWord::default()
        });
        let mut people = Vec::new();
        let mut lines = Vec::new();
        for (seq, l) in list(&v["lines"]).iter().enumerate() {
            let who = person(&l[2]);
            let speaker = people.iter().position(|p| *p == who).unwrap_or_else(|| {
                people.push(who);
                people.len() - 1
            });
            lines.push(BaseLine {
                words: index(&l[0])..index(&l[1]),
                speaker,
                start_ms: int(&l[3]),
                end_ms: int(&l[4]),
                seq,
            });
        }
        let speaker = |p: &Person| SpeakerKey {
            channel: Channel::Source,
            label: letter(*p).to_string(),
        };
        let base = Base {
            speakers: people.iter().map(speaker).collect(),
            channels: vec![BaseChannel {
                channel: Channel::Source,
                words: words.collect(),
                lines,
            }],
        };
        assert!(base.is_sound());
        Self {
            transcription: int(&v["transcription"]),
            base,
            people,
        }
    }

    fn run(&self, id: i64) -> Run<'_> {
        Run::new(RunId(id), &self.base, &self.people).unwrap()
    }
}

fn around(v: &Value) -> Option<Around> {
    let words = |v: &Value| {
        let word = |w: &Value| AroundWord {
            text: text(&w[0]).into(),
            own: text(&w[1]).into(),
            start_ms: int(&w[2]),
            end_ms: int(&w[3]),
        };
        list(v).iter().map(word).collect()
    };
    v.as_array().map(|parts| Around {
        left: words(&parts[0]),
        words: words(&parts[1]),
        right: words(&parts[2]),
    })
}

fn reason(v: &Value) -> Reason {
    Reason::parse(&text(v).replace(' ', "_")).unwrap_or_else(|| panic!("{v}"))
}

fn move_place(v: &Value) -> MovePlace {
    MovePlace {
        run: RunId(int(&v["run"])),
        lo: index(&v["lo"]),
        hi: index(&v["hi"]),
        out: list(&v["out"]).iter().map(index).collect(),
        around: around(&v["around"]),
        last: v.get("last").and_then(around),
    }
}

fn place(v: &Value) -> Place {
    if let Some(why) = v.get("none") {
        let last = Some(&v["last"]).filter(|v| !v.is_null());
        return Place::None(NoPlace {
            reason: reason(why),
            last: last.map(|v| Box::new(place(v))),
        });
    }
    if v.get("out").is_some() {
        return Place::Move(move_place(v));
    }
    let run = RunId(int(&v["run"]));
    if v.get("lead").is_none() {
        return Place::Cut(CutPlace {
            run,
            before: name(&v["before"]),
            word: name(&v["word"]),
            left: v["left"].as_i64(),
            right: v["right"].as_i64(),
            around: around(&v["around"]).unwrap(),
        });
    }
    let kept = v["kept"].as_object().unwrap().iter();
    let kept: BTreeMap<u32, usize> = kept.map(|(k, i)| (k.parse().unwrap(), index(i))).collect();
    Place::Text(TextPlace {
        run,
        lo: index(&v["lo"]),
        hi: index(&v["hi"]),
        side: match v["side"].as_str() {
            Some("after") => Some(Side::Left),
            Some("before") => Some(Side::Right),
            _ => None,
        },
        lead: name(&v["lead"]),
        kept: kept.into_iter().collect(),
        around: around(&v["around"]).unwrap(),
        last: v.get("last").and_then(around),
    })
}

fn row(v: &Value) -> Row {
    let who = || list(&v["who"]).iter().map(person).collect();
    let cut = || Cut {
        inside: v["inside"].as_bool().unwrap(),
        keeps_to: match text(&v["attach"]) {
            "left" => Side::Left,
            _ => Side::Right,
        },
        in_line: (
            v["of_line"][0].as_bool().unwrap(),
            v["of_line"][1].as_bool().unwrap(),
        ),
    };
    let ids = |v: &Value| v.as_array().into_iter().flatten().map(int).collect();
    let change = match text(&v["kind"]) {
        "text" => {
            let words = list(&v["words"]).iter().map(|w| TypedWord {
                text: text(&w[0]).into(),
                sep: opt_text(&w[1]),
                keeps: Some(&w[2]).filter(|n| !n.is_null()).map(name),
            });
            Change::Text(Text {
                replaces: ids(&v["replaces"]),
                words: words.collect(),
                unseen: ids(&v["unseen"]),
                who: who(),
            })
        }
        "move" => Change::Move(Move {
            typed: list(&v["typed"]).iter().map(name).collect(),
            from: person(&v["from"]),
            to: person(&v["to"]),
            who: who(),
        }),
        "split" => Change::Split(cut()),
        _ => Change::Join(cut()),
    };
    let reading = |r: &Value| list(r).iter().map(|w| text(w).to_owned()).collect();
    Row {
        id: int(&v["id"]),
        action: int(&v["action"]),
        seq: u32::try_from(int(&v["seq"])).unwrap(),
        rev: int(&v["rev"]),
        channel: Channel::Source,
        closed: v["closed"].as_str().map(|s| ClosedBy::parse(s).unwrap()),
        kept_over: list(&v["kept_over"]).iter().map(reading).collect(),
        change,
        made: place(&v["made"]),
    }
}

fn token(v: &Value) -> Token {
    Token {
        text: text(&v[0]).into(),
        sep: opt_text(&v[1]),
    }
}

// ---- a view, ready to compare ------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    person: Person,
    start_ms: i64,
    end_ms: i64,
    base: Option<usize>,
    words: Vec<SeenWord>,
    corrected: bool,
}

/// Name, text, separator, start, end, edited, hidden.
type SeenWord = (Name, String, Option<String>, i64, i64, bool, bool);

fn expected(view: &Value, base: &Base) -> Vec<Seen> {
    let word = |v: &Value| match v {
        Value::String(s) => {
            let (hidden, s) = s
                .strip_prefix('-')
                .map_or((false, s.as_str()), |s| (true, s));
            let name: Name = s.parse().unwrap();
            let Name::Base(i) = name else { panic!("{s}") };
            let w = &base.channels[0].words[i];
            (
                name,
                w.text.clone(),
                w.sep.clone(),
                w.start_ms,
                w.end_ms,
                false,
                hidden,
            )
        }
        v => (
            name(&v[0]),
            text(&v[1]).into(),
            opt_text(&v[2]),
            int(&v[3]),
            int(&v[4]),
            int(&v[5]) == 1,
            v.get(6).is_some(),
        ),
    };
    let line = |l: &Value| Seen {
        person: person(&l[0]),
        start_ms: int(&l[1]),
        end_ms: int(&l[2]),
        base: l[3].as_i64().map(|n| usize::try_from(n).unwrap()),
        words: list(&l[4]).iter().map(word).collect(),
        corrected: l.get(5).is_some(),
    };
    list(view).iter().map(line).collect()
}

fn line_of(c: &ChannelView, l: &ViewLine) -> Seen {
    let word = |w: &ViewWord| {
        let sep = w.sep.map(str::to_owned);
        (
            w.name,
            w.text.to_owned(),
            sep,
            w.start_ms,
            w.end_ms,
            w.edited,
            w.hidden,
        )
    };
    Seen {
        person: l.person,
        start_ms: l.start_ms,
        end_ms: l.end_ms,
        base: l.base,
        words: c.words[l.words.clone()].iter().map(word).collect(),
        corrected: l.corrected,
    }
}

fn lines_of(view: &View, channel: usize) -> Vec<Seen> {
    let c = &view.channels[channel];
    c.lines.iter().map(|l| line_of(c, l)).collect()
}

/// "A we met | B yes"
fn on_screen(view: &View) -> String {
    let line = |&at: &LineRef| {
        let words: Vec<&str> = view.shown_words(at).map(|w| w.text).collect();
        format!("{} {}", letter(view.line(at).person), words.join(" "))
    };
    let lines: Vec<String> = view.shown.iter().map(line).collect();
    lines.join(" | ")
}

/// Does what a store would do with a patch, and compares with the view it was
/// made for. Gives the id of every line, those before the change being
/// numbered from 0.
fn patched(before: &View, after: &View) -> Vec<usize> {
    let snapshot = |view: &View, at: LineRef| {
        let mut line = line_of(&view.channels[at.channel], view.line(at));
        // What a store keeps of a line: what is on screen.
        line.words.retain(|w| !w.6);
        line.base = None;
        line
    };
    let patch = diff(before, after);
    let mut lines: BTreeMap<usize, (usize, Seen)> = before
        .shown
        .iter()
        .enumerate()
        .map(|(n, &at)| (n, (n, snapshot(before, at))))
        .collect();
    let mut taken = Vec::new();
    for n in &patch.removed {
        assert!(lines.remove(n).is_some());
    }
    for s in &patch.shifted {
        assert_ne!(s.by, 0);
        for n in s.lines.clone() {
            let line = lines.remove(&n).unwrap();
            taken.push((n.checked_add_signed(s.by).unwrap(), line));
        }
    }
    let mut next = before.shown.len();
    for w in &patch.written {
        let id = w.was.map_or(next, |was| lines.remove(&was).unwrap().0);
        next += usize::from(w.was.is_none());
        taken.push((w.line, (id, snapshot(after, after.shown[w.line]))));
    }
    for (n, line) in taken {
        assert!(lines.insert(n, line).is_none(), "two lines at {n}");
    }
    let wanted = after.shown.iter().map(|&at| snapshot(after, at));
    assert!(lines.keys().copied().eq(0..after.shown.len()));
    assert!(lines.values().map(|(_, l)| l.clone()).eq(wanted));
    lines.into_values().map(|(id, _)| id).collect()
}

// ---- the recorded cases ------------------------------------------------

/// The rows, and the places on every run.
#[derive(Clone, Default)]
struct Stored {
    rows: Rows,
    places: BTreeMap<i64, Places>,
    rev: i64,
    last_action: Option<RowId>,
}

impl Stored {
    fn next_id(&self) -> RowId {
        self.rows.keys().next_back().map_or(1, |id| id + 1)
    }

    fn write(&mut self, run: i64, e: &Effects) {
        self.rev = e.rev;
        // The last command can be taken back, a decision of Review cannot.
        let placed = |(_, why): &(RowId, ClosedBy)| *why == ClosedBy::Placed;
        let new = e.rows.iter().find(|r| !self.rows.contains_key(&r.id));
        let new = new.filter(|_| !e.closed.iter().any(placed));
        self.last_action = new.map(|r| r.action);
        e.apply(&mut self.rows, self.places.entry(run).or_default());
    }

    /// The places of the rows that count.
    fn active(&self, run: i64) -> Places {
        let places = self.places.get(&run).into_iter().flatten();
        let active = places.filter(|(id, _)| self.rows[*id].closed.is_none());
        active.map(|(id, p)| (*id, p.clone())).collect()
    }
}

/// As the cases say it.
fn why(refused: Refused) -> String {
    let short = match refused {
        Refused::NoChange => "no change",
        Refused::Blank => "blank",
        Refused::SamePerson => "same person",
        Refused::Edge => "edge",
        Refused::NoNextLine => "no next line",
        Refused::NotWaiting => "not waiting",
        Refused::OtherChannel => "other channel",
        Refused::NotThere => "not there",
    };
    short.into()
}

fn command(screen: &Screen, last_action: Option<RowId>, step: &Value) -> Result<Effects, Refused> {
    let args = list(step);
    let n = || index(&args[1]);
    let row = || int(&args[1]);
    match text(&args[0]) {
        "edit" => match &args[2] {
            Value::String(line) => screen.edit(n(), line),
            words => {
                let words: Vec<Token> = list(words).iter().map(token).collect();
                screen.edit_words(n(), &words)
            }
        },
        "split" => {
            let to = args.get(3).filter(|p| !p.is_null()).map(person);
            screen.split(n(), index(&args[2]), to)
        }
        "join" => screen.join(n()),
        "move" => screen.give(n(), person(&args[2])),
        "undo" => screen.undo(last_action.ok_or(Refused::NoChange)?),
        "restore" => screen.restore(n()),
        "keep_mine" => screen.keep_mine(row()),
        "use_model" => screen.use_model(row()),
        "discard" => screen.discard(row()),
        "place_here" => screen.place_here(row(), index(&args[2]), index(&args[3])..index(&args[4])),
        other => panic!("{other}?"),
    }
}

fn replay(case: &Value) {
    let runs: BTreeMap<i64, Recorded> = case["bases"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, base)| (id.parse().unwrap(), Recorded::read(base)))
        .collect();
    let mut stored = Stored::default();
    let mut shown: Option<i64> = None;
    for (n, step) in list(&case["steps"]).iter().enumerate() {
        let at = format!("{}, step {n}: {}", text(&case["name"]), step["do"]);
        let id = int(&step["run"]);
        let run = runs[&id].run(id);

        // The command, on what the step before left.
        let before = stored.clone();
        let mut got = stored.clone();
        if let Some(old_id) = shown {
            let old = runs[&old_id].run(old_id);
            if text(&step["do"][0]) == "activate" {
                let same = runs[&old_id].transcription == runs[&id].transcription;
                let from = if same {
                    Shown::Same(old)
                } else {
                    Shown::Other(old)
                };
                let known = got.places.get(&id).cloned().unwrap_or_default();
                let places = place_all(&got.rows, &got.places[&old_id], from, &run, &known);
                got.places.insert(id, places);
            } else {
                let places = &before.places[&old_id];
                let view = build(&old, &before.rows, places);
                let screen = Screen {
                    run: old,
                    rows: &before.rows,
                    places,
                    view: &view,
                    rev: before.rev,
                    next_id: before.next_id(),
                };
                let effects = command(&screen, before.last_action, &step["do"]);
                if let Some(reason) = step.get("refused") {
                    let refused = effects.expect_err(&at);
                    assert_eq!(why(refused), text(reason), "{at}");
                    continue;
                }
                got.write(old_id, &effects.unwrap_or_else(|e| panic!("{at}: {e}")));
            }
        }

        // What it had to leave.
        for r in list(&step["rows"]).iter().map(row) {
            stored.rows.insert(r.id, r);
        }
        let here = stored.places.entry(id).or_default();
        for (row, p) in step["places"].as_object().unwrap() {
            let id: RowId = row.parse().unwrap();
            let made = p.as_str() == Some("made");
            let p = if made {
                stored.rows[&id].made.clone()
            } else {
                place(p)
            };
            here.insert(id, p);
        }
        stored.rev = int(&step["rev"]);
        stored.last_action = step["last_action"].as_i64();
        if shown.is_some() {
            assert_eq!(got.rows, stored.rows, "{at}: rows");
            for run in stored.places.keys() {
                assert_eq!(
                    got.active(*run),
                    stored.active(*run),
                    "{at}: places on run {run}"
                );
            }
            let counters = (got.rev, got.last_action);
            assert_eq!(counters, (stored.rev, stored.last_action), "{at}: counters");
        }

        // The view and the states, from the base, the rows and the places.
        let places = &stored.places[&id];
        let view = build(&run, &stored.rows, places);
        assert_eq!(
            lines_of(&view, 0),
            expected(&step["view"], &runs[&id].base),
            "{at}: view"
        );
        let state = |s: &Value| (text(&s[0]).to_owned(), s.get(1).map(reason));
        let states = by_row(&step["states"], state);
        let got_states: BTreeMap<RowId, (String, Option<Reason>)> = view
            .states
            .iter()
            .map(|(id, s)| (*id, (s.state.as_str().into(), s.reason)))
            .collect();
        assert_eq!(got_states, states, "{at}: states");
        let mut owners: BTreeMap<RowId, Vec<Name>> = BTreeMap::new();
        for w in &view.channels[0].words {
            if let Some(owner) = w.owner {
                owners.entry(owner).or_default().push(w.name);
            }
        }
        let names = |v: &Value| -> Vec<Name> { list(v).iter().map(name).collect() };
        assert_eq!(owners, by_row(&step["owners"], names), "{at}: owners");
        let covered = step.get("covered").map(|c| by_row(c, int));
        let got_covered = view.covered_by.iter().map(|(old, by)| (*old, *by));
        let got_covered: BTreeMap<RowId, RowId> = got_covered.collect();
        assert_eq!(got_covered, covered.unwrap_or_default(), "{at}: covered");
        let screen = Screen {
            run,
            rows: &stored.rows,
            places,
            view: &view,
            rev: stored.rev,
            next_id: stored.next_id(),
        };
        let review: Vec<RowId> = list(&step["review"]).iter().map(int).collect();
        assert_eq!(screen.review(), review, "{at}: review");
        for (n, &l) in view.shown.iter().enumerate() {
            let restores = screen.restore(n).is_ok();
            assert_eq!(view.line(l).corrected, restores, "{at}: line {n}");
        }
        if let Some(by_hand) = step.get("by_hand") {
            assert_eq!(on_screen(&view), text(&by_hand["text"]), "{at}: by hand");
            for (which, state) in by_hand["states"].as_object().into_iter().flatten() {
                let wanted = |id: &RowId, got: &str| {
                    if which == "all" {
                        got != EditState::Undone.as_str()
                    } else {
                        *which == format!("r{id}")
                    }
                };
                let mut found = false;
                for (id, (got, why)) in got_states.iter().filter(|(id, (s, _))| wanted(id, s)) {
                    found = true;
                    // "unplaced", or with its reason: "unplaced:words".
                    let why = why.map_or("", |r| r.as_str()).replace('_', " ");
                    let full = format!("{got}:{why}");
                    let state = text(state);
                    let same = if state.contains(':') {
                        full == state
                    } else {
                        got == state
                    };
                    assert!(same, "{at}: by hand, row {id}: {full}, not {state}");
                }
                assert!(found, "{at}: by hand, no row {which}");
            }
        }

        // A patch from the view before leads to the same lines.
        if shown == Some(id) {
            let old = build(&run, &before.rows, &before.places[&id]);
            patched(&old, &view);
        }
        round_trip(&stored, &runs[&id].base, &at);
        shown = Some(id);
    }
}

/// `{"3": ..}`: something for each row.
fn by_row<T>(v: &Value, read: impl Fn(&Value) -> T) -> BTreeMap<RowId, T> {
    let rows = v.as_object().unwrap().iter();
    rows.map(|(id, v)| (id.parse().unwrap(), read(v))).collect()
}

/// Everything a store keeps, written and read again.
fn round_trip(stored: &Stored, base: &Base, at: &str) {
    let json = format::base_to_json(base);
    assert_eq!(format::base_from_json(&json).as_ref(), Ok(base), "{at}");
    for r in stored.rows.values() {
        let json = format::payload_to_json(&r.change, &r.made);
        let read = format::payload_from_json(&json);
        assert_eq!(read, Ok((r.change.clone(), r.made.clone())), "{at}: {json}");
        let json = format::kept_over_to_json(&r.kept_over);
        let read = format::kept_over_from_json(json.as_deref());
        assert_eq!(read.as_ref(), Ok(&r.kept_over), "{at}");
    }
    for p in stored.places.values().flat_map(Places::values) {
        let json = format::place_to_json(p);
        assert_eq!(
            format::place_from_json(&json).as_ref(),
            Ok(p),
            "{at}: {json}"
        );
    }
}

#[test]
fn recorded_cases() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corrections");
    let mut files = 0;
    for file in std::fs::read_dir(dir).unwrap() {
        let file = file.unwrap().file_name().into_string().unwrap();
        if file.ends_with(".json") && file != "compare.json" {
            files += 1;
            cases(&file).iter().for_each(replay);
        }
    }
    assert!(files > 0);
}

#[test]
fn recorded_comparisons() {
    for case in cases("compare.json") {
        let read = |v: &Value| -> Vec<Token> { list(v).iter().map(token).collect() };
        let (shown, words) = (read(&case["shown"]), read(&case["words"]));
        if let Some(typed) = case["typed"].as_str() {
            assert_eq!(tokens(typed, &shown), words, "{}", case["name"]);
        }
        let new_word = |w: &Value| NewWord {
            text: text(&w[0]).into(),
            sep: opt_text(&w[1]),
            keeps: Some(&w[2]).filter(|n| !n.is_null()).map(index),
        };
        let stretch = |s: &Value| Stretch {
            from: index(&s[0]),
            to: index(&s[1]),
            new: list(&s[2]).iter().map(new_word).collect(),
        };
        let wanted: Vec<Stretch> = list(&case["stretches"]).iter().map(stretch).collect();
        assert_eq!(stretches(&shown, &words), wanted, "{}", case["name"]);
    }
}

// ---- words that are not plain ASCII ------------------------------------

/// The recorded cases are plain ASCII. Here the words decide as the echo gate
/// compares them, on another transcription.
#[test]
fn accents_marks_and_blanks_between_runs() {
    let hear = |old: &str, new: &str| {
        let line = |word: &str| format!("wir gehen ins {word} heute abend noch");
        let mut desk = Desk::new(&[(MIC, A, 0, line(old).as_str())]);
        desk.give(|s| {
            let mut words = s.text(0)?;
            words[3].text = "Bistro".into();
            s.edit_words(0, &words)
        });
        let (base, people) = base_of(&[(MIC, A, 0, line(new).as_str())]);
        let new = Run::new(RunId(2), &base, &people).unwrap();
        let from = Shown::Other(desk.run());
        let places = place_all(&desk.stored.rows, desk.places(), from, &new, &Places::new());
        let view = build(&new, &desk.stored.rows, &places);
        let see = "A wir gehen ins Bistro heute abend noch";
        assert_eq!(on_screen(&view), see, "{old:?}");
        view.states[&1].state
    };
    // The same word, in capitals and with a comma, or with a fixed blank.
    assert_eq!(hear("caf\u{e9}", "CAF\u{c9},"), EditState::Applied);
    assert_eq!(hear("10\u{a0}000", "10\u{a0}000."), EditState::Applied);
    // Another word: no accent, the accent as a mark of its own, two words.
    assert_eq!(hear("caf\u{e9}", "cafe"), EditState::Check);
    assert_eq!(hear("caf\u{e9}", "cafe\u{301}"), EditState::Check);
    assert_eq!(hear("10\u{a0}000", "10 000"), EditState::Check);
}

// ---- two channels ------------------------------------------------------

const A: Person = Person(65);
const B: Person = Person(66);
const RUN: RunId = RunId(1);

/// Lines of (channel, person, start of the first word, text), in the order of
/// the run. A word every 500 ms, 400 ms long.
fn base_of(lines: &[(Channel, Person, i64, &str)]) -> (Base, Vec<Person>) {
    let mut base = Base::default();
    let mut people = Vec::new();
    for (seq, &(channel, person, start, line)) in lines.iter().enumerate() {
        let key = SpeakerKey {
            channel,
            label: letter(person).to_string(),
        };
        let speaker = base
            .speakers
            .iter()
            .position(|s| *s == key)
            .unwrap_or_else(|| {
                base.speakers.push(key);
                people.push(person);
                people.len() - 1
            });
        let c = base.channels.iter().position(|c| c.channel == channel);
        let c = c.unwrap_or_else(|| {
            base.channels.push(BaseChannel {
                channel,
                words: Vec::new(),
                lines: Vec::new(),
            });
            base.channels.len() - 1
        });
        let c = &mut base.channels[c];
        let from = c.words.len();
        for (w, n) in line.split(' ').zip(0..) {
            let start_ms = start + 500 * n;
            c.words.push(BaseWord {
                text: w.into(),
                start_ms,
                end_ms: start_ms + 400,
                ..BaseWord::default()
            });
        }
        c.lines.push(BaseLine {
            words: from..c.words.len(),
            speaker,
            start_ms: start,
            end_ms: c.words[c.words.len() - 1].end_ms,
            seq,
        });
    }
    assert!(base.is_sound());
    (base, people)
}

/// One meeting on one run: gives commands and shows what came out.
struct Desk {
    base: Base,
    people: Vec<Person>,
    stored: Stored,
}

impl Desk {
    fn new(lines: &[(Channel, Person, i64, &str)]) -> Self {
        let (base, people) = base_of(lines);
        let mut stored = Stored::default();
        stored.places.insert(RUN.0, Places::new());
        Self {
            base,
            people,
            stored,
        }
    }

    fn run(&self) -> Run<'_> {
        Run::new(RUN, &self.base, &self.people).unwrap()
    }

    fn places(&self) -> &Places {
        &self.stored.places[&RUN.0]
    }

    fn see(&self) -> String {
        on_screen(&build(&self.run(), &self.stored.rows, self.places()))
    }

    /// The command must have an effect. Gives the ids of the lines after it,
    /// where those before were numbered from 0.
    fn give(&mut self, command: impl Fn(&Screen) -> Result<Effects, Refused>) -> Vec<usize> {
        let before = build(&self.run(), &self.stored.rows, self.places());
        let screen = Screen {
            run: self.run(),
            rows: &self.stored.rows,
            places: self.places(),
            view: &before,
            rev: self.stored.rev,
            next_id: self.stored.next_id(),
        };
        let effects = command(&screen).expect("refused");
        let mut stored = self.stored.clone();
        stored.write(RUN.0, &effects);
        let after = build(&self.run(), &stored.rows, &stored.places[&RUN.0]);
        let ids = patched(&before, &after);
        self.stored = stored;
        ids
    }
}

const MIC: Channel = Channel::Mic;
const FAR: Channel = Channel::Loopback;

#[test]
fn a_new_line_stands_among_the_other_channels_lines_by_start_time() {
    let lines = [
        (MIC, A, 0, "we met them in the end"),
        (FAR, B, 1_200, "yes yes"),
        (MIC, A, 4_000, "fine"),
    ];
    // Before the third word (1000 ms): it starts first.
    let mut desk = Desk::new(&lines);
    let ids = desk.give(|s| s.split(0, 2, None));
    assert_eq!(
        desk.see(),
        "A we met | A them in the end | B yes yes | A fine"
    );
    assert_eq!(ids, [0, 3, 1, 2]);
    // Before the fourth (1500 ms): the other channel does.
    let mut desk = Desk::new(&lines);
    let ids = desk.give(|s| s.split(0, 3, Some(B)));
    assert_eq!(
        desk.see(),
        "A we met them | B yes yes | B in the end | A fine"
    );
    assert_eq!(ids, [0, 1, 3, 2]);
}

#[test]
fn lines_of_the_base_keep_its_order_whatever_their_times() {
    // The run says so, though the second one starts first.
    let lines = [
        (MIC, A, 1_000, "so we go home"),
        (FAR, B, 200, "right"),
        (MIC, A, 3_500, "now"),
        (FAR, B, 3_400, "good"),
    ];
    let mut desk = Desk::new(&lines);
    assert_eq!(desk.see(), "A so we go home | B right | A now | B good");
    // A new line never comes after the next one of its channel, and none of
    // the base changes its place because of it.
    desk.give(|s| s.split(0, 3, None));
    assert_eq!(desk.see(), "A so we go | B right | A home | A now | B good");
    desk.give(|s| s.edit(4, "very good"));
    assert_eq!(
        desk.see(),
        "A so we go | B right | A home | A now | B very good"
    );
}

#[test]
fn a_join_takes_the_next_line_of_its_channel() {
    let mut desk = Desk::new(&[
        (MIC, A, 0, "we met"),
        (FAR, B, 600, "who"),
        (MIC, B, 1_500, "them"),
        (FAR, B, 2_500, "ah"),
    ]);
    let ids = desk.give(|s| s.join(0));
    assert_eq!(desk.see(), "A we met them | B who | B ah");
    assert_eq!(ids, [0, 1, 3]);
    // There is none after it now.
    let view = build(&desk.run(), &desk.stored.rows, desk.places());
    assert_eq!(view.shown.len(), 3);
    desk.give(|s| {
        assert_eq!(s.next_on_channel(0), None);
        assert_eq!(s.next_on_channel(1), Some(2));
        assert_eq!(s.join(0), Err(Refused::NoNextLine));
        s.undo(1)
    });
    assert_eq!(desk.see(), "A we met | B who | B them | B ah");
}

#[test]
fn channels_do_not_touch_each_other() {
    // The same words at the same times on both, as an echo has them.
    let lines = [
        (MIC, A, 0, "we meet at larch point"),
        (FAR, B, 0, "we meet at larch point"),
    ];
    let mut desk = Desk::new(&lines);
    desk.give(|s| s.edit(0, "we meet at birch point"));
    desk.give(|s| s.edit(1, "we meet at maple point"));
    let see = "A we meet at birch point | B we meet at maple point";
    assert_eq!(desk.see(), see);
    // Each finds its own passage again, and one waits if its channel is gone.
    let (base, people) = base_of(&lines);
    let new = Run::new(RunId(2), &base, &people).unwrap();
    let rows = &desk.stored.rows;
    let from = Shown::Other(desk.run());
    let places = place_all(rows, desk.places(), from, &new, &Places::new());
    assert_eq!(on_screen(&build(&new, rows, &places)), see);
    let (base, people) = base_of(&lines[..1]);
    let new = Run::new(RunId(3), &base, &people).unwrap();
    let places = place_all(rows, desk.places(), from, &new, &Places::new());
    let view = build(&new, rows, &places);
    assert_eq!(on_screen(&view), "A we meet at birch point");
    assert_eq!(view.states[&1].state, EditState::Applied);
    assert_eq!(view.states[&2].state, EditState::Unplaced);
}

#[test]
fn place_here_stays_on_its_channel() {
    let mut desk = Desk::new(&[
        (MIC, A, 0, "we met larch today"),
        (FAR, B, 500, "who is there"),
    ]);
    desk.give(|s| s.edit(0, "we met them today"));
    desk.give(|s| s.edit(1, "who was there"));
    // Neither was found.
    desk.stored.places.insert(RUN.0, Places::new());
    assert_eq!(desk.see(), "A we met larch today | B who is there");
    desk.give(|s| {
        assert_eq!(s.place_here(1, 1, 0..1), Err(Refused::OtherChannel));
        assert_eq!(s.place_here(1, 0, 4..5), Err(Refused::NotThere));
        s.place_here(1, 0, 4..4)
    });
    assert_eq!(desk.see(), "A we met larch today them | B who is there");
    let view = build(&desk.run(), &desk.stored.rows, desk.places());
    let states: Vec<EditState> = view.states.values().map(|s| s.state).collect();
    use EditState::{Applied, Undone, Unplaced};
    assert_eq!(states, [Undone, Unplaced, Applied]);
    // The other channel's correction waits too, but not on this one.
    let Change::Text(new) = &desk.stored.rows[&3].change else {
        panic!("words make a text row");
    };
    assert!(new.unseen.is_empty());
}

// ---- what a store asks for beside the commands -------------------------

/// The time of the first row a command makes.
fn time_of(s: &Screen, e: &Effects) -> Option<(i64, i64)> {
    s.time(&e.rows[0])
}

#[test]
fn a_correction_has_the_time_of_its_words() {
    let mut desk = Desk::new(&[
        (MIC, A, 1_000, "we met larch today"),
        (MIC, B, 4_000, "at noon"),
    ]);
    desk.give(|s| {
        // The words it covers.
        let e = s.edit(0, "we met them today")?;
        assert_eq!(time_of(s, &e), Some((2_000, 2_400)));
        assert_eq!(time_of(s, &s.give(0, B)?), Some((1_000, 2_900)));
        // Between two words: the end of the left one, or the start of the
        // right one if that is earlier or there is no left one.
        let e = s.edit(0, "we met a larch today")?;
        assert_eq!(time_of(s, &e), Some((1_900, 1_900)));
        assert_eq!(time_of(s, &s.split(0, 1, None)?), Some((1_400, 1_400)));
        let e = s.edit(0, "so we met larch today")?;
        assert_eq!(time_of(s, &e), Some((1_000, 1_000)));
        // Typed words, which then stand alone in a line.
        s.edit(0, "we met larch today at last")
    });
    desk.give(|s| s.split(0, 4, None));
    assert_eq!(desk.see(), "A we met larch today | A at last | B at noon");
    let view = build(&desk.run(), &desk.stored.rows, desk.places());
    let typed = view.line(view.shown[1]);
    let time = (typed.start_ms, typed.end_ms);
    assert!(
        (2_900..=4_000).contains(&time.0) && time.0 <= time.1,
        "{time:?}"
    );
    desk.give(|s| {
        let e = s.give(1, B)?;
        assert_eq!(time_of(s, &e), Some(time));
        Ok(e)
    });
}

#[test]
fn two_persons_who_are_one_now() {
    let lines = |who: Person| {
        [
            (MIC, who, 0, "we met larch today"),
            (MIC, A, 3_000, "at noon then"),
        ]
    };
    let mut desk = Desk::new(&lines(B));
    desk.give(|s| s.edit(0, "we met them today"));
    desk.give(|s| s.give(1, B));
    // The user says that B is C. The other run has C already.
    let one = |p: Person| if p == B { Person(67) } else { p };
    let (base, people) = base_of(&lines(Person(67)));
    let new = Run::new(RunId(2), &base, &people).unwrap();
    let old_people: Vec<Person> = desk.people.iter().copied().map(one).collect();
    let old = Run::new(RUN, &desk.base, &old_people).unwrap();
    let see = |rows: &Rows| {
        let places = place_all(rows, desk.places(), Shown::Other(old), &new, &Places::new());
        let view = build(&new, rows, &places);
        (on_screen(&view), view.states[&1])
    };
    let mut rows = desk.stored.rows.clone();
    // Untold, the first row waits for B, whom nobody hears.
    assert_eq!(see(&rows).1.state, EditState::Unplaced);
    translate_people(&mut rows, one);
    let (screen, state) = see(&rows);
    assert_eq!(screen, "C we met them today | C at noon then");
    assert_eq!(state.state, EditState::Applied);
    // The same run, with the rows told.
    let view = build(&old, &rows, desk.places());
    assert_eq!(on_screen(&view), "C we met them today | C at noon then");
}

#[test]
fn a_run_has_a_person_for_each_speaker() {
    let (base, people) = base_of(&[(MIC, A, 0, "we met"), (MIC, B, 1_500, "them")]);
    assert!(Run::new(RUN, &base, &people).is_some());
    assert!(Run::new(RUN, &base, &people[..1]).is_none());
}

/// Lines are kept in order by numbers with room between them. Many cuts at one
/// spot use the room up.
#[test]
fn a_hundred_cuts_at_one_spot() {
    let words: Vec<String> = (0..120).map(|n| format!("w{n}")).collect();
    let mut desk = Desk::new(&[(MIC, A, 0, &words.join(" ")), (MIC, B, 70_000, "yes")]);
    for _ in 0..100 {
        // Always the first word of what is left, behind the line before.
        let last = build(&desk.run(), &desk.stored.rows, desk.places());
        let line = last.shown.len() - 2;
        desk.give(|s| s.split(line, 1, None));
    }
    let cut: Vec<String> = words[..100].iter().map(|w| format!("A {w}")).collect();
    let rest = format!("A {}", words[100..].join(" "));
    let see = format!("{} | {rest} | B yes", cut.join(" | "));
    assert_eq!(desk.see(), see);
    // A split whose move finds none of its words is taken back with it.
    desk.give(|s| s.split(100, 10, Some(B)));
    let last = desk.stored.next_id() - 1;
    let Change::Move(m) = &mut desk.stored.rows.get_mut(&last).unwrap().change else {
        panic!("a split with a person ends in a move");
    };
    m.typed = vec![Name::Typed { row: 1, k: 7 }];
    let nothing = MovePlace {
        run: RUN,
        lo: 0,
        hi: 0,
        out: Vec::new(),
        around: None,
        last: None,
    };
    let places = desk.stored.places.get_mut(&RUN.0).unwrap();
    places.insert(last, Place::Move(nothing));
    assert_eq!(desk.see(), see);
    let view = build(&desk.run(), &desk.stored.rows, desk.places());
    assert_eq!(view.states[&(last - 1)].reason, Some(Reason::Action));
    // And cuts at the start of the line, each before the one before it.
    desk.stored = Stored::default();
    desk.stored.places.insert(RUN.0, Places::new());
    for at in (1..=100).rev() {
        desk.give(|s| s.split(0, at, None));
    }
    assert_eq!(desk.see(), see);
}

#[test]
fn damaged_places_wait_and_nothing_breaks() {
    let mut desk = Desk::new(&[(MIC, A, 0, "we met larch today"), (MIC, B, 3_000, "yes")]);
    desk.give(|s| s.edit(0, "we met them today"));
    desk.give(|s| s.give(1, A));
    desk.give(|s| s.split(0, 2, None));
    let good = desk.places().clone();
    assert_eq!(desk.see(), "A we met | A them today | A yes");
    let look = |places: &Places| {
        let view = build(&desk.run(), &desk.stored.rows, places);
        let states: Vec<bool> = view
            .states
            .values()
            .map(|s| s.state == EditState::Unplaced)
            .collect();
        (on_screen(&view), states)
    };
    // Beyond the end, of another run, of another kind, and gone.
    let beyond = |p: &mut Place| match p {
        Place::Text(p) => (p.lo, p.hi) = (90, 91),
        Place::Move(p) => (p.lo, p.hi) = (3, 91),
        Place::Cut(p) => {
            (p.before, p.word) = (Name::Base(90), Name::Base(91));
            (p.left, p.right) = (Some(90), Some(91));
        }
        Place::None(_) => {}
    };
    let mut far = good.clone();
    far.values_mut().for_each(beyond);
    let all_wait = vec![true, true, true];
    let plain = "A we met larch today | B yes".to_owned();
    assert_eq!(look(&far), (plain.clone(), all_wait.clone()));
    let mut other_run = good.clone();
    for p in other_run.values_mut() {
        match p {
            Place::Text(p) => p.run = RunId(8),
            Place::Move(p) => p.run = RunId(8),
            Place::Cut(p) => p.run = RunId(8),
            Place::None(_) => {}
        }
    }
    assert_eq!(look(&other_run), (plain.clone(), all_wait.clone()));
    let mixed = [
        (1, good[&2].clone()),
        (2, good[&3].clone()),
        (3, good[&1].clone()),
    ];
    assert_eq!(
        look(&Places::from(mixed)),
        (plain.clone(), all_wait.clone())
    );
    assert_eq!(look(&Places::new()), (plain, all_wait));
}

#[test]
fn a_patch_says_only_what_changed() {
    let mut desk = Desk::new(&[
        (MIC, A, 0, "one two three four"),
        (MIC, B, 3_000, "five six"),
        (MIC, A, 5_000, "seven"),
        (MIC, B, 6_000, "eight"),
    ]);
    let id = desk.give(|s| s.split(1, 1, None));
    assert_eq!(id, [0, 1, 4, 2, 3]);
    let (run, none) = (desk.run(), Rows::new());
    let cut = build(&run, &desk.stored.rows, desk.places());
    let whole = build(&run, &none, desk.places());
    let written = |line, was| Written { line, was };
    let patch = diff(&whole, &cut);
    assert!(patch.removed.is_empty());
    assert_eq!(patch.written, [written(1, Some(1)), written(2, None)]);
    assert_eq!(patch.shifted, [Shifted { lines: 2..4, by: 1 }]);
    // And back.
    let patch = diff(&cut, &whole);
    assert_eq!(patch.removed, [2]);
    assert_eq!(patch.written, [written(1, Some(1))]);
    assert_eq!(
        patch.shifted,
        [Shifted {
            lines: 3..5,
            by: -1
        }]
    );
    assert!(diff(&cut, &cut).is_empty());
}

// ---- speed -------------------------------------------------------------

/// Numbers that look random and are the same every time.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % sides
    }
}

/// `n` words in lines of twenty; `heard` changes or drops some of them.
fn long_run(
    n: usize,
    shift: i64,
    mut heard: impl FnMut(String) -> Option<String>,
) -> (Base, Vec<Person>) {
    let mut dice = Dice(7);
    let (mut words, mut lines) = (Vec::new(), Vec::new());
    for l in 0..n / 20 {
        let from = words.len();
        for k in 0..20 {
            let start_ms = shift + 300 * (20 * l + k) as i64;
            let text = heard(format!("w{}", dice.roll(3_000)));
            words.extend(text.map(|text| BaseWord {
                text,
                start_ms,
                end_ms: start_ms + 250,
                ..BaseWord::default()
            }));
        }
        lines.push(BaseLine {
            words: from..words.len(),
            speaker: l % 2,
            start_ms: shift + 6_000 * l as i64,
            end_ms: shift + 6_000 * (l + 1) as i64 - 50,
            seq: l,
        });
    }
    let speaker = |label: &str| SpeakerKey {
        channel: MIC,
        label: label.into(),
    };
    let base = Base {
        speakers: vec![speaker("a"), speaker("b")],
        channels: vec![BaseChannel {
            channel: MIC,
            words,
            lines,
        }],
    };
    (base, vec![A, B])
}

/// `cargo test --release --test corrections -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark, for a release build"]
fn sixty_thousand_words_and_two_hundred_corrections() {
    const WORDS: usize = 60_000;
    const ROWS: usize = 200;
    let (base, people) = long_run(WORDS, 0, Some);
    let mut desk = Desk {
        base,
        people,
        stored: Stored::default(),
    };
    desk.stored.places.insert(RUN.0, Places::new());
    let mut last = Default::default();
    for n in 0..ROWS {
        let line = n * (WORDS / 20) / ROWS;
        let start = Instant::now();
        desk.give(|s| match n % 10 {
            7 => s.split(line, 8, Some(Person(67))),
            8 => s.join(line),
            9 => s.give(line, Person(67)),
            _ => {
                let mut words = s.text(line)?;
                words[9].text = format!("typed{n}");
                s.edit_words(line, &words)
            }
        });
        last = start.elapsed();
    }
    let (run, rows) = (desk.run(), &desk.stored.rows);
    let start = Instant::now();
    let view = build(&run, rows, desk.places());
    let built = start.elapsed();

    // Another model: one word in thirty is different, one in ninety missing.
    let mut dice = Dice(11);
    let (base, people) = long_run(WORDS, 120, |w| match dice.roll(90) {
        0 => None,
        1..=3 => Some(format!("{w}x")),
        _ => Some(w),
    });
    let new = Run::new(RunId(2), &base, &people).unwrap();
    let start = Instant::now();
    let places = place_all(rows, desk.places(), Shown::Other(run), &new, &Places::new());
    let placed = start.elapsed();
    let other = build(&new, rows, &places);
    let switched = start.elapsed();
    let start = Instant::now();
    let json = format::base_to_json(&base);
    let read = format::base_from_json(&json).unwrap();
    let stored = start.elapsed();
    assert_eq!(read, base);

    let states: BTreeSet<&str> = other.states.values().map(|s| s.state.as_str()).collect();
    let applied = other
        .states
        .values()
        .filter(|s| s.state == EditState::Applied);
    println!(
        "rows {}, on the other run {states:?}, {} applied",
        rows.len(),
        applied.count()
    );
    println!("a command with two views and the patch, both checked: {last:?}");
    println!("one view of {} lines: {built:?}", view.shown.len());
    println!("placing {placed:?}, with the view {switched:?}");
    println!(
        "the base as JSON, {} bytes, both ways: {stored:?}",
        json.len()
    );
    if !cfg!(debug_assertions) {
        assert!(built.as_millis() < 100, "{built:?}");
        assert!(switched.as_millis() < 500, "{switched:?}");
    }
}

/// Lines are cut at eighty words when they are made, so only those joined by
/// hand get this long.
#[test]
#[ignore = "a benchmark, for a release build"]
fn one_line_of_two_thousand_words() {
    const WORDS: usize = 2_000;
    let mut dice = Dice(5);
    let words: Vec<String> = (0..WORDS)
        .map(|_| format!("w{}", dice.roll(3_000)))
        .collect();
    // Another model hears one word in thirty differently.
    let other: Vec<String> = words
        .iter()
        .map(|w| {
            if dice.roll(30) == 0 {
                format!("{w}x")
            } else {
                w.clone()
            }
        })
        .collect();
    let (base, people) = base_of(&[(MIC, A, 0, &other.join(" "))]);
    let new = Run::new(RunId(2), &base, &people).unwrap();

    // A word near each end; every word but the ends; the middle taken out.
    let mut ends = words.clone();
    ends[3] = "first".into();
    ends[WORDS - 3] = "last".into();
    let typed = |w: &String| format!("{w}y");
    let mut all: Vec<String> = words.iter().map(typed).collect();
    all[0].clone_from(&words[0]);
    all[WORDS - 1].clone_from(&words[WORDS - 1]);
    let gone = [&words[..500], &words[1_500..]].concat();
    for (what, line) in [
        ("two words", ends),
        ("all words", all),
        ("half deleted", gone),
    ] {
        let mut desk = Desk::new(&[(MIC, A, 0, &words.join(" "))]);
        let line = line.join(" ");
        let edited = std::cell::Cell::new(std::time::Duration::ZERO);
        desk.give(|s| {
            let start = Instant::now();
            let effects = s.edit(0, &line);
            edited.set(start.elapsed());
            effects
        });
        let start = Instant::now();
        let none = Places::new();
        let from = Shown::Other(desk.run());
        let places = place_all(&desk.stored.rows, desk.places(), from, &new, &none);
        let placed = start.elapsed();
        let view = build(&new, &desk.stored.rows, &places);
        let states: Vec<&str> = view.states.values().map(|s| s.state.as_str()).collect();
        println!(
            "{what}: edit {:?}, placed {placed:?}, {states:?}",
            edited.get()
        );
    }
}
