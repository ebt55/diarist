//! `diarist-cli` on meetings the user has corrected in the app, and on a
//! database of an earlier release: what is printed is what the screen shows.

use std::path::Path;
use std::process::{Command, Output};

use diarist_core::store::{
    Expect, NewMeeting, NewSegment, NewSpeaker, NewTranscript, NewWord, RunStore, SqliteStore,
    Store,
};
use diarist_core::types::{Channel, MeetingId, MeetingStatus, RunId, RunKind, RunStatus, Source};
use diarist_core::views::{Corrected, Correction, MoveTarget, ShownAt};
use rusqlite::Connection;
use serde_json::Value;

use Channel::{Loopback, Mic};

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_diarist-cli"))
        .arg("--data-dir")
        .arg(root)
        .args(args)
        .env_remove("DIARIST_DATA_DIR")
        .output()
        .expect("run diarist-cli")
}

/// What it prints, and what it says beside that. It must succeed.
fn says(root: &Path, args: &[&str]) -> (String, String) {
    let out = cli(root, args);
    let text = |bytes| String::from_utf8(bytes).unwrap().replace("\r\n", "\n");
    let (stdout, stderr) = (text(out.stdout), text(out.stderr));
    assert!(out.status.success(), "{args:?}: {stderr}");
    (stdout, stderr)
}

/// Why it does not.
fn fails(root: &Path, args: &[&str]) -> String {
    let out = cli(root, args);
    assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    String::from_utf8(out.stderr).unwrap()
}

/// Channel, label, start and words of a line. Words with a capital or a full
/// stop were punctuated.
type Said = (Channel, &'static str, i64, &'static str);

const SAID: [Said; 4] = [
    (Loopback, "spk_0", 0, "Alpha bravo charlie delta."),
    (Mic, "me", 2_000, "Echo foxtrot golf."),
    (Loopback, "spk_1", 4_000, "Hotel india juliet kilo."),
    (Loopback, "spk_0", 6_000, "Lima mike november oscar."),
];

struct Desk {
    store: SqliteStore,
    m: MeetingId,
}

impl Desk {
    fn new(root: &Path) -> Self {
        let store = SqliteStore::open(root.join("diarist.db")).unwrap();
        let new = NewMeeting {
            title: "Corrections".into(),
            source: Source::File,
            source_path: None,
            language: "en".into(),
            diarize_mic: false,
            started_at: 1_791_000_000_000,
            status: MeetingStatus::Done,
        };
        let m = store.create_meeting(new).unwrap().id;
        let desk = Desk { store, m };
        let run = desk.add_run(&SAID);
        desk.store.set_current_run(m, run).unwrap();
        desk
    }

    fn add_run(&self, said: &[Said]) -> RunId {
        let mut t = NewTranscript::default();
        for (channel, label, start, text) in said {
            let is_them = |s: &NewSpeaker| s.engine_label == *label;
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
            for (k, text) in (0..).zip(text.split(' ')) {
                let heard = text.to_lowercase().replace('.', "");
                t.words.push(NewWord {
                    segment: t.segments.len(),
                    start_ms: start + 300 * k,
                    end_ms: start + 300 * k + 250,
                    text: text.into(),
                    confidence: None,
                    raw_label: Some((*label).into()),
                    margin: None,
                    overlap: false,
                    raw_text: (heard != text).then_some(heard),
                });
            }
            t.segments.push(NewSegment {
                speaker,
                channel: None,
                start_ms: *start,
                end_ms: t.words.last().unwrap().end_ms,
                text: (*text).into(),
            });
        }
        let info = serde_json::json!({
            "runtime": "fake",
            "punctuation": {"applied": true, "reason": "ok"},
        });
        let run = self.store.create_run(self.m, RunKind::File, info).unwrap();
        self.store.insert_transcript(run.id, &t).unwrap();
        self.store.finish_run(run.id, RunStatus::Done).unwrap();
        run.id
    }

    fn apply(&self, change: &Correction) {
        let head = self.store.transcript_page(self.m, 0, 0).unwrap();
        let at = ShownAt {
            meeting_id: self.m,
            run_id: head.run_id.unwrap(),
            rev: head.rev,
            undo_since: 0,
        };
        let answer = self.store.correct(&at, change).unwrap();
        assert!(matches!(answer, Corrected::Applied(_)), "{answer:?}");
    }

    fn line(&self, n: u32) -> diarist_core::views::SegmentView {
        let page = self.store.transcript_page(self.m, n, 1).unwrap();
        page.lines[0].clone()
    }

    fn edit(&self, line: u32, text: &str) {
        self.apply(&Correction::EditText {
            line: self.line(line).id,
            text: text.into(),
        });
    }

    fn give(&self, line: u32, name: &str) {
        self.apply(&Correction::Move {
            line: self.line(line).id,
            to: MoveTarget::New {
                name: Some(name.into()),
            },
        });
    }

    fn id(&self) -> String {
        self.m.to_string()
    }
}

/// Nothing is said while nothing waits, then how much does, in the words of
/// the app, and never in the export.
#[test]
fn export_says_what_is_still_to_review() {
    let root = tempfile::tempdir().unwrap();
    let d = Desk::new(root.path());
    let id = d.id();
    let export = ["export", &id, "--format", "json"];
    d.edit(0, "Alpha beta charlie delta.");
    d.edit(2, "Hotel indigo juliet kilo.");
    assert_eq!(says(root.path(), &export).1, "");

    // Another transcription, where nothing of this was said.
    let other = d.add_run(&[
        (Loopback, "spk_0", 0, "One two three four five six."),
        (Loopback, "spk_1", 4_000, "Seven eight nine ten eleven."),
    ]);
    let done = d.store.activate(d.m, other, Expect::Anything).unwrap();
    let list = d.store.review(d.m).unwrap();
    assert_eq!((list.items.len(), list.names.len()), (2, 0), "{done:?}");
    let two = "2 things are still to review; the file shows what the screen shows\n";
    let (stdout, stderr) = says(root.path(), &export);
    assert_eq!(stderr, two);
    let json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["segments"][0]["text"], "One two three four five six.");

    let out = root.path().join("out").join("t.txt");
    let to_file = ["export", &id, "--out", out.to_str().unwrap()];
    assert_eq!(says(root.path(), &to_file), (String::new(), two.into()));
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(!text.contains("review"), "{text}");
    assert_eq!(text.lines().count(), 2);

    d.apply(&Correction::Discard {
        edit: list.items[0].edit,
    });
    assert_eq!(
        says(root.path(), &export).1,
        "1 thing is still to review; the file shows what the screen shows\n"
    );
    d.apply(&Correction::Discard {
        edit: list.items[1].edit,
    });
    assert_eq!(says(root.path(), &export).1, "");
}

/// What was exported before is only replaced by a whole file, and an error
/// says where.
#[test]
fn an_export_that_cannot_be_written_costs_nothing() {
    let root = tempfile::tempdir().unwrap();
    let d = Desk::new(root.path());
    let dir = root.path().join("out");
    let file = dir.join("t.txt");
    let export = |to: &Path| -> Vec<String> {
        let to = to.to_str().unwrap();
        let args = ["export", &d.id(), "--format", "txt", "--out", to];
        args.map(str::to_owned).to_vec()
    };
    let run = |args: &[String]| {
        let args: Vec<&str> = args.iter().map(|a| &**a).collect();
        cli(root.path(), &args)
    };
    let names = || -> Vec<String> {
        let all = std::fs::read_dir(&dir).unwrap();
        let name = |e: std::io::Result<std::fs::DirEntry>| e.unwrap().file_name();
        all.map(|e| name(e).into_string().unwrap()).collect()
    };

    assert!(run(&export(&file)).status.success());
    let first = std::fs::read_to_string(&file).unwrap();
    d.edit(0, "Alpha beta charlie delta.");
    assert!(run(&export(&file)).status.success());
    let second = std::fs::read_to_string(&file).unwrap();
    assert_eq!(second, first.replace("bravo", "beta"));
    assert_eq!(names(), ["t.txt"]);

    let mut only_read = std::fs::metadata(&file).unwrap().permissions();
    only_read.set_readonly(true);
    std::fs::set_permissions(&file, only_read).unwrap();
    d.edit(0, "Alpha gamma charlie delta.");
    let inside = file.join("t.txt");
    for to in [&file, &dir, &inside] {
        let out = run(&export(to));
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(error.contains("t.txt") || *to == dir, "{error}");
        assert!(error.contains(dir.to_str().unwrap()), "{error}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), second);
        assert_eq!(names(), ["t.txt"]);
    }
    let mut again = std::fs::metadata(&file).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    again.set_readonly(false);
    std::fs::set_permissions(&file, again).unwrap();
}

/// A name nobody has any more waits, too.
#[test]
fn export_counts_names_without_a_speaker() {
    let root = tempfile::tempdir().unwrap();
    let d = Desk::new(root.path());
    let me = d.line(1).speaker_id;
    d.store.rename_speaker(me, "Anna", None).unwrap();
    let run = d.add_run(&SAID[2..]);
    d.store.set_current_run(d.m, run).unwrap();
    let list = d.store.review(d.m).unwrap();
    assert_eq!((list.items.len(), list.names.len()), (0, 1));
    let (_, stderr) = says(root.path(), &["export", &d.id()]);
    assert!(stderr.starts_with("1 thing is still to review"), "{stderr}");
}

/// The app says it in TypeScript. If it is changed there, it is changed here.
#[test]
fn the_words_are_those_of_the_app() {
    let app = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../apps/desktop/src/lib/reviewText.ts"
    );
    let app = std::fs::read_to_string(app).unwrap();
    for words in [
        "\"1 thing is\"",
        "`${waiting} things are`",
        "`. ${what} still to review; the file shows what the screen shows`",
    ] {
        assert!(app.contains(words), "{words}");
    }
}

#[test]
fn show_and_search_print_the_corrected_transcript() {
    let root = tempfile::tempdir().unwrap();
    let d = Desk::new(root.path());
    let id = d.id();
    d.edit(0, "Alpha beta charlie delta.");
    d.give(2, "Anna Maria");
    let (to, from) = (d.line(1).speaker_id, d.line(3).speaker_id);
    d.store.merge_speakers(from, to).unwrap();
    // Somebody who was made and has no line any more is not listed.
    d.give(1, "Nobody");
    d.apply(&Correction::Undo);

    let (show, _) = says(root.path(), &["show", &id]);
    let (speakers, lines) = show.split_once("segments:\n").unwrap();
    assert_eq!(
        lines,
        "  [0:00:00] Me: Alpha beta charlie delta.\n\
         \u{20} [0:00:02] Me: Echo foxtrot golf.\n\
         \u{20} [0:00:04] Anna Maria: Hotel india juliet kilo.\n\
         \u{20} [0:00:06] Me: Lima mike november oscar.\n"
    );
    assert!(speakers.contains("Anna Maria"), "{speakers}");
    assert!(speakers.contains(&format!("merged into {to}")));
    assert!(!speakers.contains("Nobody"), "{speakers}");

    let hit = says(root.path(), &["search", "beta"]).0;
    assert!(hit.contains("Me: Alpha [beta] charlie delta."), "{hit}");
    assert_eq!(says(root.path(), &["search", "bravo"]).0, "no matches\n");
    let hit = says(root.path(), &["search", "juliet"]).0;
    assert!(hit.contains("Anna Maria: "), "{hit}");

    let (text, _) = says(root.path(), &["export", &id, "--format", "txt"]);
    assert!(text.contains("[00:00:04] Anna Maria: Hotel india juliet kilo.\n"));
    let json = says(root.path(), &["export", &id, "--format", "json"]).0;
    let json: Value = serde_json::from_str(&json).unwrap();
    let line = &json["segments"][0];
    assert_eq!(line["original_text"], "Alpha bravo charlie delta.");
    assert_eq!(line["words"][1]["edited"], true);
}

/// Whoever was merged is not asked about any more, on screen and in the JSON.
#[test]
fn show_marks_only_the_speakers_the_screen_asks_about() {
    let root = tempfile::tempdir().unwrap();
    let d = Desk::new(root.path());
    let mut said = SAID.to_vec();
    let new = "One two three four five six seven eight nine ten eleven twelve.";
    said.push((Loopback, "spk_2", 10_000, new));
    let run = d.add_run(&said);
    d.store.set_current_run(d.m, run).unwrap();
    let show = || says(root.path(), &["show", &d.id()]).0;
    assert_eq!(show().matches("(review)").count(), 1, "{}", show());
    let of = |line| d.line(line).speaker_id;
    d.store.merge_speakers(of(4), of(0)).unwrap();
    assert!(show().contains("merged into"), "{}", show());
    assert!(!show().contains("(review)"), "{}", show());
}

/// `punctuate` makes a new run from what the model heard. What the user typed,
/// moved, split and named is on it, as it was.
#[test]
fn punctuate_keeps_the_corrections() {
    let root = tempfile::tempdir().unwrap();
    let d = Desk::new(root.path());
    let id = d.id();
    d.edit(0, "Alpha Beta charlie delta.");
    d.give(2, "Anna Maria");
    let words = d.store.transcript_words(d.m, 3, 4).unwrap().words;
    d.apply(&Correction::Split {
        line: words[0].segment_id,
        before: words[2].id,
        to: None,
    });
    d.store
        .rename_speaker(d.line(1).speaker_id, "Bob", None)
        .unwrap();

    let (stdout, _) = says(root.path(), &["punctuate", "--remove", &id]);
    assert!(stdout.contains(&format!("meeting {id}: run ")), "{stdout}");
    assert!(!stdout.contains("unchanged"), "{stdout}");
    assert_eq!(d.store.list_runs(d.m).unwrap().len(), 2);
    let (text, stderr) = says(root.path(), &["export", &id, "--format", "txt"]);
    assert_eq!(
        text,
        "[00:00:00] Speaker 1: alpha Beta charlie delta\n\
         [00:00:02] Bob: echo foxtrot golf\n\
         [00:00:04] Anna Maria: hotel india juliet kilo\n\
         [00:00:06] Speaker 1: lima mike\n\
         [00:00:06] Speaker 1: november oscar\n"
    );
    assert_eq!(stderr, "");
}

// ---- a database of an earlier release ------------------------------------------

/// The schema as 0.1.0-beta.7 left it.
const SCHEMA_5: [&str; 5] = [
    include_str!("../../core/src/store/sqlite/migrations/0001_init.sql"),
    include_str!("../../core/src/store/sqlite/migrations/0002_counters.sql"),
    include_str!("../../core/src/store/sqlite/migrations/0003_echo_dropped.sql"),
    include_str!("../../core/src/store/sqlite/migrations/0004_raw_text.sql"),
    include_str!("../../core/src/store/sqlite/migrations/0005_track_frames.sql"),
];

fn version(db: &Path) -> i64 {
    let conn = Connection::open(db).unwrap();
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

/// One meeting with one line.
fn old_database(db: &Path) {
    let conn = Connection::open(db).unwrap();
    for sql in SCHEMA_5 {
        conn.execute_batch(sql).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO meetings (id, uid, title, source, language, started_at, status, created_at,
            updated_at)
           VALUES (1, '01JA0000000000000000000000', 'Budget', 'file', 'en', 1791000000000, 'done',
            0, 0);
         INSERT INTO transcript_runs (id, meeting_id, kind, engine_info, status, started_at)
           VALUES (1, 1, 'file', '{}', 'done', 0);
         INSERT INTO speakers (id, run_id, meeting_id, channel, engine_label)
           VALUES (1, 1, 1, 'source', 'spk_0');
         INSERT INTO segments (id, run_id, meeting_id, speaker_id, start_ms, end_ms, text, seq)
           VALUES (1, 1, 1, 1, 0, 600, 'good morning', 0);
         INSERT INTO words (id, segment_id, meeting_id, start_ms, end_ms, text)
           VALUES (1, 1, 1, 0, 300, 'good'), (2, 1, 1, 300, 600, 'morning');
         UPDATE meetings SET current_run_id = 1;
         UPDATE counters SET value = 2;
         PRAGMA user_version = 5;",
    )
    .unwrap();
}

#[test]
fn an_older_database_is_copied_then_upgraded_and_the_user_is_told() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("diarist.db");
    let backup = root.path().join("diarist.db.bak-5");
    old_database(&db);

    let (stdout, stderr) = says(root.path(), &["export", "1", "--format", "txt"]);
    assert_eq!(stdout, "[00:00:00] Speaker 1: good morning\n");
    assert_eq!(
        stderr,
        format!(
            "database upgraded; the copy from before is {}\n",
            backup.display()
        )
    );
    assert_eq!(version(&backup), 5);
    assert!(version(&db) > 5);
    // Once.
    assert_eq!(says(root.path(), &["list"]).1, "");
}

/// No copy, no upgrade.
#[test]
fn an_older_database_that_cannot_be_copied_stays_as_it_is() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("diarist.db");
    old_database(&db);
    // Where the copy is written first.
    let in_the_way = root.path().join("diarist.db.bak-5.tmp");
    std::fs::create_dir_all(in_the_way.join("folder")).unwrap();
    let why = fails(root.path(), &["list"]);
    let want = format!("error: cannot open {}: ", db.display());
    assert!(why.starts_with(&want), "{why}");
    assert!(why.contains("cannot back up"), "{why}");
    assert_eq!(version(&db), 5);
}

#[test]
fn a_database_of_a_later_release_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("diarist.db");
    old_database(&db);
    let conn = Connection::open(&db).unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    drop(conn);
    let why = fails(root.path(), &["list"]);
    assert!(why.contains(&db.display().to_string()), "{why}");
    assert!(
        why.contains("version 99 is newer than this build supports"),
        "{why}"
    );
    assert_eq!(version(&db), 99);
}
