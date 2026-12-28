# Data model (SQLite)

Status: v0.3, 15 Oct 2026, after the architecture review (research/05) and adjudication (research/06); v0.4, 26 Oct 2026: `words.raw_text` (migration 0004), punctuation rebuilds and the identity carry (plan 16, chunk A); 26 Oct 2026: the repeated-token loop collapse and `engine_info.loops` (plan 16, chunk K); v0.5, 24 Dec 2026: the tables for corrections by hand (migration 0006, plan 22); the store writes them for the run shown and places them on every run shown after it. One SQLite file at `<data root>\diarist.db`, WAL mode, foreign keys on. Backups via the rusqlite backup API or `VACUUM INTO` a temp file followed by flush and rename; never by copying the live file.

## Principles

- The DB is the product. Everything the UI shows is a query.
- **Runs.** A meeting can have several transcripts over time: the live preview, the canonical post-pass, a later re-diarization or a new fusion algorithm. Each is a `transcript_run`; `meetings.current_run_id` says which one the UI shows. Nothing is ever deleted to make room for a better run.
- INTEGER primary keys everywhere (rowid aliases), so FTS5 external content stays stable across VACUUM and joins stay fast at tens of millions of words. The only ULID is `meetings.uid`, used for folder names and exports.
- The segment owns the speaker. Words keep the engine's raw label and, from v1.5, the fusion margin and overlap flag, so a smoothing pass can be compared with what the engine said.
- User edits survive new runs: names and colours belong to persons, who are found again by when they talk; a correction is stored with the words it was made on, and is found again by them.
- **Corrections and runs** (migration 0006, plan 22). `edits` holds what the user did, `edit_runs` what became of each edit on each run: `applied`, `check` (it counts, and the user should look at it), `unplaced` (its place was not found or not looked for) or `undone`. The run a meeting shows has a fitting row for every edit of that meeting: `undone` for one that was taken back, any other state for one that counts. The trigger `meetings_current_run` refuses a run without them, or one of another meeting. What a run shows is made from its base (`run_base`, what the models heard, which never changes; stored with the first correction) and from the corrections with a place there: a pure function (`crate::corrections::build`), whose result is stored in `segments`, `words` and `speakers` so that lists, search and export read plain rows. Lines that are not that result, because something wrote them past the corrections, are written anew by the next command, which answers "stale"; the log says so with the run's id only. A correction whose payload cannot be read (damaged, or from a newer version) keeps its row, waits as `unplaced` and is in no view and not in Review; the log names its id. One whose place cannot be read has no place on that run, so it waits in Review. Neither keeps anything else from going on. A line without words is not stored (`NewTranscript::without_empty_lines`). Moves from before migration 0006 have only their times. They are part of the base of the runs they were made on, and of rebuilds of those: `unplaced` with the reason `legacy`, and not in Review. The first switch to another transcription makes corrections of them (see "Showing another run").
- **Recorded channel.** `segments.channel` is the channel a line's words were recorded on. A line given to a speaker of the other channel keeps it, and so do both halves when it is split; the edits of a line name this channel too. NULL on lines from before migration 0006 means the speaker's channel; the migration filled it in for lines an older move had taken across. A move keeps to the channel of its words on every run.
- Audio is disposable, transcripts are not. Per-channel 16 kHz WAVs during recording; one stereo FLAC (left mic, right loopback) after the post-pass, WAVs deleted; retention off by default since 0.1.0-beta.7 (`audio_retention_days` 0, keep forever); with a day limit, deletion only after a warning (`crates/core/src/retention.rs`), and never for a pinned meeting (`audio_keep`). Eval-set meetings are pinned by the harness. A later re-diarization or fusion re-run only reaches meetings whose audio still exists, and Settings says so. Imports keep the original file as the playback source.
- **Gain tracks.** A channel recorded with automatic gain (the loopback by default, the mic with `capture.mic_agc`) also writes `<channel>.gain` beside its WAV: the gain in dB the AGC applied to every 10 ms of the timeline, a 16-byte header (`DGTK`, version 1, 10 values per record, 16,000 Hz, 160 samples per value) and one record of ten little-endian `f32` per 100 ms frame, appended and flushed every second with the WAV. A crash leaves whole records plus at most a partial one, which the reader drops, so nothing needs repairing; 1.44 MB per hour. The post-pass echo canceller divides the loopback by it to get the reference the speakers played (`crates/core/src/audio/gain_track.rs`, `audio/aec/offline.rs`). It is not an `audio_tracks` row: it stays in the meeting folder as long as the FLAC, goes with the folder when the meeting is deleted, and audio retention deletes it with the FLAC. The post-pass's echo-cancelled mic, `mic-aec.wav`, exists only while the mic is transcribed and is deleted right after (and with the WAVs).
- Schema migrates by numbered SQL files applied at startup (`PRAGMA user_version`).
- **Ids are never reused.** A rowid table hands out `max(id) + 1`, so deleting the newest meeting gave its id to the next one and anything that remembered the old meeting by id saw the new one. Since migration 0002, meeting and transcript run ids come from the `counters` table (`next_meeting_id`, `next_run_id`, started at `max(id) + 1` of a 0.1.0-beta.1 database) and advance in the same transaction as the insert. Speakers, segments and words still take `max(id) + 1`; they belong to one run and the UI reloads them with it.
- **A copy before every upgrade.** Before pending migrations run on an existing database, the backup API copies it to `diarist.db.bak-<old schema version>` next to it; only the newest copy is kept (older ones go once it is known that it can be read to its end), and the copy of the newest release's schema (`RELEASED_SCHEMA`, raised when a release ships: 5 for 0.1.0-beta.5 to 0.1.0-beta.7, 6 for 0.1.0-beta.8), so builds after a release that migrate one step at a time (6 to 7, then 7 to 8) keep `bak-6` beside `bak-7`, and going back to that release always finds a database it opens. The open stops if the copy cannot be made. Copy diagnostics names it. The first 0.1.0-beta.5 start leaves `diarist.db.bak-3` (schema 3 to 5 in one open; that upgrade's own copy, the older `bak-2` goes); a beta.4 build refuses a newer database, so going back to beta.4 means restoring that copy. The first 0.1.0-beta.8 start leaves `diarist.db.bak-5` (schema 5 to 6), and 0.1.0-beta.7 and earlier refuse the new database. **Going back** means that `diarist.db`, `diarist.db-wal` and `diarist.db-shm` all go before the copy becomes `diarist.db`: the app ends without closing the database, so an old `-wal` is usually left, and SQLite would apply it to the copy, which is schema 6 again then (docs/INSTALL.md, section 6).
- **Display text and the ASR's text.** Punctuation (plan 16) is applied by Diarist to the finished words and never changes a word, its times or its speaker. `words.text` holds what the UI shows (punctuated, sentence-start capitals), because splitting, reassigning and edit replay rebuild `segments.text` from `words.text`; `words.raw_text` holds the speech model's text where it differs, NULL where it is the same. Every rebuild starts from `COALESCE(raw_text, text)`. What ran, or why not, is the run's `engine_info.punctuation`: `{applied, reason, model, revision, sha256, runtime: {name, version, path}, language, language_source, unit, policy, asr_marks_per_100: {<channel>: n}, channels: {<channel>: reason}, words, marks_added, case_upgrades, rejected_words, inner_marks_dropped, marks_excluded, streams_refused, wall_s, threads, rebuilt_from}`, replaced wholesale on every build; `reason` is `ok`, `off`, `no_model`, `language`, `asr_punctuates`, `runtime`, `error` (with `message`) or `invariant`. `runtime.path` is relative to the data root. `language` is the meeting's (`language_source: meeting`); for a meeting in `auto` it is the language the runtime detected most often (`detected`; the loopback's on a tie in the post-pass), which imports and the post-pass also record as the run's `engine_info.detected_language` whenever the runtime reports one (Nemotron 3.5 does, the EN model does not), so a later rebuild or Restore uses it even when no punctuation model was installed at first; else the words' script decides (`script`). A promoted live run has no detected language.
- **Repeated-token loops** (plan 16 section 12.3). The streaming decoder sometimes writes one word many times in a burst (on the same 80 ms frame or one frame apart, often several bursts a few frames apart); every build that makes words collapses each such burst to one word before punctuation and segmentation, behind `settings.transcript.collapse_loops` (default `on`; no switch in the app, see docs/DEV.md "Punctuation settings"). Over one channel's words in time order, a run of identical normalised words (the echo gate's `norm`) on one speaker label, split where two starts are more than 400 ms apart, is a loop when it has 4 or more words at a median start gap of at most 80 ms, or exactly 3 starting in one frame (the plan's rule). What goes is narrower: within a loop, each burst (a maximal sub-run whose consecutive starts are at most 80 ms apart) that meets the rule on its own, 4 or more words or exactly 3 in one frame, becomes its first word (start, speaker, `raw_label`, confidence, margin and overlap) ending where the burst ends, with the burst's last trailing ASR mark and `raw_text` NULL; the loop's words at human pace stay, so a burst followed by real repeats keeps the repeats, and a train of bursts keeps one word per burst. This never removes a word the plan's rule keeps. Pairs, repeats at human pace, words whose `norm` is empty or digits only, and Han, Kana and Thai words never collapse. This is a word-changing accuracy fix with its own setting, unlike punctuation. The removed words are not stored with the run. Where they survive depends on the path: the file engine's words JSON in the meeting folder (`<wav stem>.words.json`) for the post-pass and imports; the earlier run, which stays, for Restore and the punctuation rebuilds; the live run for a promoted live run, which is then kept (below). `echo_dropped` keeps the gate's raw words, so Restore collapses a removed loop again. Turning `collapse_loops` off later, or Remove punctuation, does not bring collapsed words back: a rebuild starts from the current run's words, which are already collapsed; only the earlier run, which stays in the database, or a new transcription (a re-run, an import again) has them. The run's `engine_info.loops` holds counts only: `{applied, runs, words_removed, per_channel: {<channel>: {runs, words_removed}}, rule: {min_run, frame_ms, split_ms}}`, replaced wholesale on every build; `runs` counts the bursts collapsed. `applied` says whether this build ran the collapse; the counts are the run's words against the engine's, so a run rebuilt from another (Restore, a punctuation rebuild) adds that run's own `engine_info.loops` counts to what it collapsed itself (its words are already collapsed). A run built before 0.1.0-beta.5 has no block. The meeting details show "Repeated words removed in N places (M words)" when `runs` is at least 1; the JSON export is unchanged (the kept word spans its burst).

## Tables

```sql
CREATE TABLE meetings (
  id              INTEGER PRIMARY KEY,
  uid             TEXT NOT NULL UNIQUE,         -- ulid for folder names and exports
  title           TEXT NOT NULL DEFAULT '',
  source          TEXT NOT NULL CHECK (source IN ('live','file')),
  source_path     TEXT,                          -- original file for 'file'
  language        TEXT NOT NULL DEFAULT 'en',    -- BCP-47 or 'auto'
  diarize_mic     INTEGER NOT NULL DEFAULT 0,    -- live: 1 when the mic hears a room with several people
  started_at      INTEGER NOT NULL,              -- unix ms
  ended_at        INTEGER,
  duration_ms     INTEGER,
  status          TEXT NOT NULL CHECK (status IN ('recording','processing','done','failed')),
  current_run_id  INTEGER REFERENCES transcript_runs(id) ON DELETE SET NULL,
  audio_keep      INTEGER NOT NULL DEFAULT 0,    -- 1 = pinned, exempt from retention
  created_at      INTEGER NOT NULL,
  updated_at      INTEGER NOT NULL,
  correction_rev  INTEGER NOT NULL DEFAULT 0     -- 0006: one higher with every change by hand; a correction from a screen that read an older value is refused
);

CREATE TABLE transcript_runs (
  id            INTEGER PRIMARY KEY,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  kind          TEXT NOT NULL CHECK (kind IN ('live','file','post_pass','rediarize','refuse')),
  engine_info   TEXT NOT NULL,                   -- JSON: runtime version, model names and hashes, presets, fusion settings
  started_at    INTEGER NOT NULL,
  finished_at   INTEGER,
  status        TEXT NOT NULL CHECK (status IN ('running','done','failed')),
  echo_dropped  TEXT,                            -- 0003, JSON [{start_ms, end_ms, text, coefficient}]: mic words the echo gate removed (NULL: the gate never ran; [] on a run built by Restore)
  parent_run_id INTEGER REFERENCES transcript_runs(id) ON DELETE SET NULL,  -- 0006: the run it was made from
  operation     TEXT,                            -- 0006: 'import', 'record', 'post_pass', 'process_again', 'promote_live', 'punctuate', 'unpunctuate', 'echo_restore'; NULL before
  workflow_hash TEXT,                            -- 0006: reserved for grouping runs made with the same settings
  pending       INTEGER NOT NULL DEFAULT 0 CHECK (pending IN (0, 1))        -- 0006: 1 = finished, waiting to become the run shown
);
CREATE INDEX runs_meeting ON transcript_runs(meeting_id);
CREATE UNIQUE INDEX runs_id_meeting ON transcript_runs(id, meeting_id);      -- parent key of edit_runs
CREATE UNIQUE INDEX runs_one_pending ON transcript_runs(meeting_id) WHERE pending = 1;

-- 0006: the transcript of a run as the pipeline made it (JSON with a format version), written
-- with the run's first correction and never changed. No row: segments and words are it.
CREATE TABLE run_base (
  run_id        INTEGER PRIMARY KEY REFERENCES transcript_runs(id) ON DELETE CASCADE,
  data          TEXT NOT NULL
);

CREATE TABLE audio_tracks (
  id            INTEGER PRIMARY KEY,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  channel       TEXT NOT NULL CHECK (channel IN ('mic','loopback','source','playback')),
  path          TEXT NOT NULL,                   -- relative to the data root, or absolute for 'original'
  format        TEXT NOT NULL CHECK (format IN ('wav','flac','original')),
  sample_rate   INTEGER NOT NULL,
  channels      INTEGER NOT NULL DEFAULT 1,
  duration_ms   INTEGER,
  size_bytes    INTEGER,
  channel_frames TEXT                            -- JSON [mic, loopback]: sample frames of each channel before the shorter was padded (0005; NULL before beta.5)
);
CREATE INDEX tracks_meeting ON audio_tracks(meeting_id);

-- Live alignment: one (sample index, QPC) anchor per channel per second.
-- Word times are mapped piecewise-linearly between anchors when channels are interleaved.
CREATE TABLE clock_anchors (
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  channel       TEXT NOT NULL,
  sample_index  INTEGER NOT NULL,
  qpc_100ns     INTEGER NOT NULL,
  PRIMARY KEY (meeting_id, channel, sample_index)
) WITHOUT ROWID;

CREATE TABLE speakers (
  id            INTEGER PRIMARY KEY,
  run_id        INTEGER NOT NULL REFERENCES transcript_runs(id) ON DELETE CASCADE,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  channel       TEXT NOT NULL CHECK (channel IN ('mic','loopback','source')),
  engine_label  TEXT NOT NULL,                   -- 'spk_0'.., 'me', 'spk_unknown'
  display_name  TEXT,                            -- NULL shows "Speaker N"
  color         TEXT,                            -- hex
  global_id     INTEGER REFERENCES global_speakers(id) ON DELETE SET NULL,
  merged_into   INTEGER REFERENCES speakers(id) ON DELETE SET NULL,  -- always points at a root; chains are flattened on merge
  needs_review  INTEGER NOT NULL DEFAULT 0,      -- 1 until the user has looked: a name found without certainty, or a new speaker
  name_anchor_start_ms INTEGER,                  -- time range of the segment the user renamed from (set on rename)
  name_anchor_end_ms   INTEGER,                  -- used by carry-over to give the name to whoever speaks there in the new run
  identity_id   INTEGER REFERENCES speaker_identities(id) ON DELETE SET NULL,  -- 0006: the person; NULL until something needs it
  UNIQUE (run_id, channel, engine_label)
);
CREATE INDEX speakers_meeting ON speakers(meeting_id);
CREATE INDEX speakers_merged ON speakers(merged_into);
CREATE UNIQUE INDEX speakers_run_identity ON speakers(run_id, identity_id) WHERE identity_id IS NOT NULL;
CREATE INDEX speakers_identity ON speakers(identity_id);

-- 0006: one person of a meeting, whatever run they appear in. Speaker rows of different runs that
-- are the same person share it; it holds the name, so a cleared one is remembered as cleared.
CREATE TABLE speaker_identities (
  id            INTEGER PRIMARY KEY,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  origin        TEXT NOT NULL CHECK (origin IN ('engine','user')),
  name          TEXT,
  name_state    TEXT NOT NULL DEFAULT 'none' CHECK (name_state IN ('none','set','cleared')),
  color         TEXT,
  same_as       INTEGER,                         -- this is that person
  same_as_guess INTEGER NOT NULL DEFAULT 0 CHECK (same_as_guess IN (0, 1)),  -- a switch says so, and the user has not looked yet
  dismissed_at  INTEGER,                         -- the user does not want to be asked where this name belongs
  created_at    INTEGER NOT NULL,
  CHECK ((name_state = 'set') = (name IS NOT NULL)),
  CHECK (same_as IS NOT id),
  CHECK (same_as_guess = 0 OR same_as IS NOT NULL),
  UNIQUE (id, meeting_id),
  FOREIGN KEY (same_as, meeting_id) REFERENCES speaker_identities(id, meeting_id)
);
CREATE INDEX identities_meeting ON speaker_identities(meeting_id);

CREATE TABLE segments (
  id            INTEGER PRIMARY KEY,
  run_id        INTEGER NOT NULL REFERENCES transcript_runs(id) ON DELETE CASCADE,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  speaker_id    INTEGER NOT NULL REFERENCES speakers(id),
  start_ms      INTEGER NOT NULL,
  end_ms        INTEGER NOT NULL,
  text          TEXT NOT NULL,
  seq           INTEGER NOT NULL,
  channel       TEXT CHECK (channel IN ('mic','loopback','source')),  -- 0006: the channel it was recorded on; NULL = the speaker's
  corrected     INTEGER NOT NULL DEFAULT 0 CHECK (corrected IN (0, 1))  -- 0006: 1 = "Restore original text" does something here
);
CREATE INDEX segments_run_seq ON segments(run_id, seq);
CREATE INDEX segments_meeting_start ON segments(meeting_id, start_ms);
CREATE INDEX segments_speaker ON segments(speaker_id);

CREATE TABLE words (
  id            INTEGER PRIMARY KEY,
  segment_id    INTEGER NOT NULL REFERENCES segments(id) ON DELETE CASCADE,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  start_ms      INTEGER NOT NULL,
  end_ms        INTEGER NOT NULL,
  text          TEXT NOT NULL,
  confidence    REAL,
  raw_label     TEXT,                            -- engine's speaker label before smoothing or edits
  margin        REAL,                            -- v1.5: top speaker score minus runner-up
  overlap       INTEGER NOT NULL DEFAULT 0,      -- v1.5: 1 when another speaker was active
  raw_text      TEXT,                            -- 0004: the ASR's text where `text` (display, punctuated) differs; NULL = same as text
  edited        INTEGER NOT NULL DEFAULT 0,      -- 0006: 1 = typed by the user
  ord           INTEGER NOT NULL DEFAULT 0,      -- 0006: order within the line (words may share a start time); 0 on all older words
  sep           TEXT                             -- 0006: what stands before the word; NULL = one space
);
CREATE INDEX words_segment ON words(segment_id);
CREATE INDEX words_meeting_start ON words(meeting_id, start_ms);

-- Live preview: append-only, one row per utterance revision. Materialised into
-- segments/words when recording stops or on crash recovery. Replaces any JSON checkpoint blob.
CREATE TABLE live_utterances (
  id            INTEGER PRIMARY KEY,
  run_id        INTEGER NOT NULL REFERENCES transcript_runs(id) ON DELETE CASCADE,
  channel       TEXT NOT NULL,
  utt           INTEGER NOT NULL,
  rev           INTEGER NOT NULL,
  start_ms      INTEGER NOT NULL,
  end_ms        INTEGER NOT NULL,
  raw_label     TEXT,
  words_json    TEXT NOT NULL,                   -- [{t0,t1,text,conf,spk}]
  UNIQUE (run_id, channel, utt, rev)
);

-- What the user did, one row per change; it must survive a new run.
CREATE TABLE edits (
  id            INTEGER PRIMARY KEY,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  action_id     INTEGER NOT NULL,                -- 0006: the changes of one command share it (the id of the first)
  seq           INTEGER NOT NULL DEFAULT 0,      -- 0006: order within the action
  kind          TEXT NOT NULL CHECK (kind IN ('reassign','text','split','join')),  -- before 0006 only 'reassign'
  channel       TEXT NOT NULL,                   -- the channel the words were recorded on
  start_ms      INTEGER NOT NULL,                -- on the clock of source_run_id
  end_ms        INTEGER NOT NULL,
  source_run_id INTEGER REFERENCES transcript_runs(id) ON DELETE SET NULL,  -- 0006: the run it was made on; NULL = unknown or gone
  payload       TEXT NOT NULL,                   -- JSON by kind; a move: {"to_display_name": "...", "to_engine_label": "..."}
  kept_over     TEXT,                            -- 0006, JSON list: the model readings the user chose their text over
  rev           INTEGER NOT NULL DEFAULT 0,      -- 0006: correction_rev when it was made; 0: before it
  created_at    INTEGER NOT NULL,
  undone_at     INTEGER,                         -- 0006
  closed_by     TEXT CHECK (closed_by IN ('undo','restore','use_model','discard','placed')),  -- 0006: set together with undone_at
  CHECK ((undone_at IS NULL) = (closed_by IS NULL)),
  UNIQUE (id, meeting_id),
  UNIQUE (action_id, seq)
);
CREATE INDEX edits_meeting ON edits(meeting_id);

-- 0006: what became of each edit on each run.
CREATE TABLE edit_runs (
  edit_id       INTEGER NOT NULL,
  run_id        INTEGER NOT NULL,
  meeting_id    INTEGER NOT NULL,
  state         TEXT NOT NULL CHECK (state IN ('applied','check','unplaced','undone')),
  reason        TEXT,                            -- why 'check' or 'unplaced': 'legacy' (it has only its times), 'speaker', 'words', ...
  place         TEXT,                            -- JSON: the words of that run it sits on, or last sat on for sure
  PRIMARY KEY (edit_id, run_id),
  FOREIGN KEY (edit_id, meeting_id) REFERENCES edits(id, meeting_id) ON DELETE CASCADE,
  FOREIGN KEY (run_id, meeting_id) REFERENCES transcript_runs(id, meeting_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX edit_runs_run ON edit_runs(run_id, meeting_id);

-- 0006, triggers (the SQL is in the migration): edits.source_run_id, transcript_runs.parent_run_id
-- and speakers.identity_id never point into another meeting; meetings_current_run refuses to show a
-- run of another meeting, or one without a fitting edit_runs row for every edit of the meeting.

-- Full-text search over segments. content_rowid is the INTEGER PRIMARY KEY, stable across VACUUM.
CREATE VIRTUAL TABLE segments_fts USING fts5(
  text, content='segments', content_rowid='id',
  tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER segments_ai AFTER INSERT ON segments BEGIN
  INSERT INTO segments_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER segments_ad AFTER DELETE ON segments BEGIN
  INSERT INTO segments_fts(segments_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER segments_au AFTER UPDATE OF text ON segments BEGIN
  INSERT INTO segments_fts(segments_fts, rowid, text) VALUES ('delete', old.id, old.text);
  INSERT INTO segments_fts(rowid, text) VALUES (new.id, new.text);
END;

CREATE TABLE global_speakers (                   -- v3: cross-meeting identity
  id            INTEGER PRIMARY KEY,
  name          TEXT NOT NULL,
  created_at    INTEGER NOT NULL
);
CREATE TABLE speaker_embeddings (                -- v3
  id            INTEGER PRIMARY KEY,
  global_id     INTEGER REFERENCES global_speakers(id) ON DELETE CASCADE,
  speaker_id    INTEGER REFERENCES speakers(id) ON DELETE CASCADE,
  model         TEXT NOT NULL,
  dim           INTEGER NOT NULL,
  vector        BLOB NOT NULL                    -- float32 LE
);

-- Everything the scanner found under models\ and engine\ (ComfyUI-style drop-in).
CREATE TABLE model_files (
  id            INTEGER PRIMARY KEY,
  path          TEXT NOT NULL UNIQUE,            -- relative to the data root
  role          TEXT NOT NULL CHECK (role IN ('asr','diarizer','embedder','punctuation','llm','engine','unknown')),
  architecture  TEXT,                            -- GGUF general.architecture, or runtime version for engines
  display_name  TEXT NOT NULL,                   -- GGUF general.name, or file stem
  quant         TEXT,                            -- e.g. Q8_0
  size_bytes    INTEGER NOT NULL,
  sha256        TEXT,                            -- computed lazily or taken from the manifest / .verified sidecar
  source        TEXT NOT NULL CHECK (source IN ('manifest','pull','user')),
  capabilities  TEXT NOT NULL,                   -- JSON: {streaming, diarize, languages[], vram_mb_measured?, vram_mb_estimate?}
  manifest_name TEXT,                            -- set when the file matches a manifests/models.json entry
  first_seen_at INTEGER NOT NULL,
  last_seen_at  INTEGER NOT NULL,
  missing       INTEGER NOT NULL DEFAULT 0       -- 1 when the file disappeared since the last scan
);
CREATE INDEX model_files_role ON model_files(role);

-- Selection per role lives in settings: selected_model.asr, selected_model.diarizer, selected_engine.

CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE counters (key TEXT PRIMARY KEY, value INTEGER NOT NULL);  -- 0002: next_meeting_id, next_run_id
```

## Run lifecycle

- **File import.** One `file` run. On success it becomes `current_run_id`. Its transcript is written in one transaction, so a run with words has all of them. From then on it is not lost and nothing is marked `failed`: if it cannot be shown, the run waits (`pending`, see below) and the meeting is `done`; if even that cannot be written (a full disk, a crash), the error says that the transcript is finished and kept. Either way the next start shows it and marks the meeting `done` (`pipeline::recover_interrupted_imports`). A `file` run counts as finished there if it is `done` (also without words: a recording in which nobody spoke) or has words. Every other import that was interrupted becomes `failed`.
- **Live.** A `live` run receives `live_utterances` while recording. On stop, the latest `rev` of each `utt` is materialised into segments and words of the live run (so a crash of the post-pass still leaves a readable transcript), then a `post_pass` run is created and, on success, becomes current. The live run is kept until the post-pass is done, then deleted unless `settings.keep_live_runs = 1`, the new run waits to be shown, `RunStore::needed_as_evidence` says that a name or a correction can only be placed with it, or the new run is a promoted live run whose loop collapse removed a word (`engine_info.promoted_live` with `loops.words_removed` above 0: the live engine writes no words JSON, so the live run is the only place those words survive, and a re-run needs it). Runs of earlier versions say with `engine_info.unplaced_names` how many names reached no speaker; above 0 the live run stays, too. Crash recovery honours all of it. A live run that is still needed when the post-pass ends is not looked at again: it stays with its meeting, also after the new run is shown or the name is given or dismissed. A `post_pass` run that has its words (they are stored in one transaction) is finished, whatever fails after that: it is never deleted or made again, the meeting never becomes `failed`, and the next start does what is left (show it, store the audio) without the engine.
- **Power cuts.** The database runs with `synchronous = NORMAL`: a commit cannot be torn, but it reaches the disk only at the next checkpoint, so after a power cut the database can be some seconds older than the files. Files are therefore deleted only after `RunStore::flush`, a passive checkpoint: before the WAVs go, the transcript and the row of `playback.flac` are on the disk. It waits for nobody; while another program reads the database, the WAVs stay beside the FLAC (no start compares them with it until then) and go at the next start. If a meeting in `recording` or `processing` has a `playback.flac` that the database does not know, and not both WAVs, recovery decodes the WAVs from it (only if it is whole: in full and to its MD5) and goes on as with the recorded ones. They are the same samples, each channel as long as the longer one. The times of the words are the same, too, if Stop had written the last clock anchors; in `recording` they are missing as after any crash, and the clock goes on at the rate it had until then. A meeting that is `done` or `failed` is left alone.
- **Process again** (plan 16 section 12.5 J): the post-pass of a live meeting runs once more, from the WAVs a failed or cancelled post-pass left or, on a finished meeting, from its registered `playback.flac`. It needs the live run (`keep_live_runs`, `needed_as_evidence`, or a promoted live run's loop collapse keeps it) and adds a `post_pass` run that is shown; every earlier run stays, from the FLAC the live run too whatever `keep_live_runs` says. From the FLAC, the job first writes `rerun-from-flac.json` beside it (flushed to the disk; the job's id, then its new run's id), decodes `mic.wav` and `loopback.wav` beside `loopback.gain` through `.part` files, each channel cut back to its length in `audio_tracks.channel_frames` (tracks from before beta.5 have none, and both channels get the FLAC's length), and when it ends, whatever happens, deletes the files it made and then the marker. It is refused while `mic.wav`, `loopback.wav` or a marker are beside the FLAC (it never writes over or deletes WAVs it did not make) and when the disk has no room for the decoded audio (about 115 MB per channel-hour, three channels with the canceller's `mic-aec.wav`, plus 64 MB). `playback.flac` is the only copy of the audio and is only read: a post-pass from the FLAC never encodes it or touches its row, and a post-pass from the WAVs encodes it only when its file is gone (`NotFound`; it then replaces the row) and fails, the WAVs kept, when the file cannot be looked at or does not hold what the WAVs hold; a decode that is short, fails a frame or the file's MD5 is refused; everything that can fail comes before the new run is made, so a run that fails or is cancelled leaves the meeting `done` with the transcript it had (any post-pass that fails deletes the run it made unless its words are stored). Crash recovery finishes a meeting with a registered FLAC or a marker (`processing`, or `done` / `failed` with such files left beside the FLAC) without touching the FLAC: `mic.wav` and `loopback.wav` go only once the FLAC has its row's `size_bytes`, decodes in full and holds what they hold; the `.part` files and `mic-aec.wav` go; a `post_pass` run that is finished is shown, one that was cut short goes, and no other run; the marker goes last. When it cannot tell (the FLAC cannot be looked at for a reason other than `NotFound`, the marker is there and the FLAC is not, the WAVs are not copies), it changes nothing but the status, `failed`, and says why. Names and corrections made on any earlier transcript are on the new one, as after every switch ("Showing another run"). A track row with `channel_frames` NULL (registered before beta.5) decodes both channels at the FLAC's length: on a recording crash recovery finished with channels of different lengths, the last word's end clamp and `engine_info.echo` (the echo scan and the canceller then see the padding) can differ from the stored run's.
- **Re-runs** (`rediarize`, `refuse`): new run, becomes current only when the user accepts it in the UI (or always, from the CLI with a flag). Old runs stay for comparison and for the eval harness.
- **Punctuation** (plan 16 section 3.2). The post-pass and imports punctuate the words after the echo gate and before segmentation, with the selected punctuation model of the caller's data paths. With `post_pass_mode = on_issues` and a clean recording, a punctuator that changes the text of at least one word turns the promotion of the live run into a `post_pass` run built from the live run's words (raw text, each word under its own speaker row, see below), punctuated, with `engine_info.promoted_live` (the live run's id), the live run's `engine_info.echo` and `echo_dropped`, and it is shown and the live run goes as after a transcribing post-pass. Without a punctuator, or when no word changed (a language the model does not cover, a failure), the live run is promoted as before.
- **Loop collapse** (plan 16 section 12.3, see Principles). The post-pass collapses both channels after the echo gate and the transfer gate (which see the raw words) and the unknown-token check, before punctuation; imports, Restore and every rebuild (Add punctuation and Remove punctuation alike) collapse at the same point, with the setting as it is then. Restore records in `engine_info.echo.restored_merged` how many of the restored words merged into a burst, and the details say so. A rebuild reads each channel's words by their start, and for equal starts in the order the build stored them in, the engine's, so it keeps the same word of a burst as the post-pass would. A promoted live run whose words hold a loop is rebuilt into the inline `post_pass` run above even without a punctuator (`engine_info.loops` says what went), and the live run stays; with neither a punctuator nor a loop it is promoted as before. Live runs are never collapsed (the post-pass replaces their words).
- **Rebuilds** ("Add punctuation", "Remove punctuation", the bulk action, `diarist-cli punctuate`): what the models heard on the current run (see "Rebuilt runs"), back to the ASR's text, punctuated (or not) and segmented with the run's own options into a new run of the same kind, with `engine_info` copied, `punctuation` replaced and `punctuation.rebuilt_from` naming the root run (followed through `rebuilt_from` and `echo.restored_from`, so Add, Remove, Add never chain copies of copies) and the current run's `echo_dropped` copied. `RunStore::complete_run` shows it, with the corrections and names as they are at that moment, if the run it was built from is still shown and the meeting is `done` or `failed`. Otherwise the new run, which nobody has seen, is deleted and made again from the run shown by then, three times in all; after that the caller gets "This meeting's transcript changed while this ran ... Try again." (`punct::rebuild::MEETING_CHANGED`). Nothing else is deleted. Restore works the same way (the removed words added on the mic as `me`, punctuated again) and still replaces an earlier restored copy of the same run, after the new run is shown and unless that copy is needed as evidence; a punctuation copy of a restored run (which inherits `echo.restored_from`) is never deleted. Removing the echo words again shows the run without them. After an error nothing is left of the new run; a run a crash left half-built (still `running`, not current, with `rebuilt_from` or `restored_from`, of a `done` or `failed` meeting) is deleted at the next launch (`punct::rebuild::sweep_interrupted_rebuilds`, run with the import recovery). Copies (`rebuilt_from` or `restored_from`) are never the live run of a re-run, crash recovery or a snapshot; a re-run of the post-pass carries names over from the current run when it is such a copy of the live run or a promoted live run of it (or a copy of one), and crash recovery keeps such a copy current while the post-pass waits.

## Showing another run

`RunStore::activate(meeting, run, expect)` is the one way to change `meetings.current_run_id` (`set_current_run` is a short form of it; `crates/core/src/store/switch.rs`, once for both stores). `expect` says what the caller believes is shown: anything, nothing, or a run on a meeting that is neither recorded nor processed. If that is not so the answer says why and nothing is written. Otherwise, in one transaction: the persons of the speakers are found, every correction gets a place on the new run or a reason why it has none, the lines, words, speakers and `edit_runs` rows are written, the run is shown, and `correction_rev` goes up by one. The answer counts the corrections that count, that the user should look at and that wait, and the names without a speaker. The run that is shown already is no switch: nothing is written, except that it does not wait any more.

`RunStore::complete_run(meeting, run, expect)` marks a run `done` and shows it. When the switch is refused or fails, only the switch is taken back. A transcription then stays with `pending = 1` until it is shown (never one that is shown already, as the live run is at Stop); a meeting has one such run at most, the newest, and an older one is deleted when another transcription is shown or takes its place. A rebuild ("Add punctuation", Restore) that is refused is deleted instead: it can be made again in seconds.

Two runs are of the same transcription when one was made from the other without a model hearing the audio again (`operation` is `promote_live`, `punctuate`, `unpunctuate` or `echo_restore`, and `parent_run_id` names the run; for runs without an `operation`, and if that run was deleted, what `engine_info` says: `punctuation.rebuilt_from`, `echo.restored_from`, `promoted_live`), over any number of steps, also if a run between them is gone. There, words are the same words and labels are the same speakers. On another transcription both are looked for.

**Corrections.** On a run of the same transcription a correction is where its words are. On another one its words are searched for near their time (`crate::corrections::place`). A place that was found once is kept for that run (`edit_runs.place`), so going back to an earlier run brings everything back exactly. `closed_by = 'placed'` marks a correction that needs no place any more: one the user placed by hand, and a move from before migration 0006 that a later one of the same words replaced.

**Moves from before migration 0006.** They are part of the base of the run shown and of every run made from it, and Review does not mention them there. On the first switch to another run, each one is looked for by its times on the run shown until then, and becomes a correction with its words, whom the model heard there (as far as the words still say it: `raw_label`) and whom it was given to. One that is not found waits in Review, and so do all of them if no run was shown. An older run of the same transcription can have a move, too: one that is found there by its times stays part of the base. One that is on neither of the two was lost before, and stays as it is until the next transcription.

**Runs as evidence.** `RunStore::needed_as_evidence(run)` says whether a run must be kept: it is shown, it is pending, or it is the only one left that shows when somebody talked whose name has no speaker or is a guess, or the last one with a merged voice whose name is a guess. A guess counts until the user has answered it: with a name, "The name is right", a merge or an unmerge. A name for somebody who has no words on any run counts, too. A run whose base cannot be read counts if somebody is missing who is on it: nobody knows what it would say.

**A base that cannot be read** (damaged, or of a later format). Corrections and Review of that run are refused with `StoreError::Unreadable`, whose text says how to get a new one: by Process again, or an import from its file. The switch to another run goes on: who talks when comes from the stored lines and is flagged, and corrections are looked for without a run they were seen on last.

## Who is who

A person (`speaker_identities`) is a speaker over all runs of a meeting; `speakers.identity_id` says who a row is, and no run has two rows of one person. Names and colours are the person's, and every row that is shown gets them from there. A person who turned out to be another one has `same_as`, and counts as that one everywhere. Rows, corrections and older persons keep the person they were made with, so `same_as` can be taken back.

**A run of the same transcription**: the row with the same `(channel, engine_label)` is the same person, however little they said, with merge, `needs_review`, `global_id` and name anchor of the run shown. A row the run shown does not have (`me`, when echo words come back) is looked up on earlier runs of the transcription, the latest first. Speakers the user made are on every one of them, also without a line.

**Another transcription** (`crate::corrections::people`), on what the models heard, whatever lines were moved to whom since:

1. The two runs are lined up per channel, because their word times need not agree: the post-pass after Stop runs the file lookahead, whose word starts come 80 to 190 ms earlier than the live run's (docs/research/12, "Word times"). Shifts within ±500 ms are tried in 10 ms steps for the one at which the words of the two overlap most (on a tie, the smallest). The shift is in the report (`SwitchReport::shift_ms`).
2. The overlap matrix between old and new speakers of a channel: the time where a speech region of the one and one of the other overlap. Regions, not words: both engines emit words as short spikes (median 80 ms, one encoder frame) and the post-pass places each word a little differently from the live run (median 160 ms earlier, 400 ms earlier to 0 at p10 / p90), so after the alignment only about half of the word time overlaps even when both runs agree on every speaker; that lost the names given during two recorded meetings. A region is built in channel order: consecutive words of one speaker at most 150 ms apart (`JOIN_GAP_MS`), ended by any word of another speaker so it never swallows a backchannel, then widened by 100 ms on both sides (`REGION_PAD_MS`) but never by more than half the gap to the nearest word of another speaker. `spk_unknown` rows bound other speakers' regions but take no part in the matching. Speakers, old or new, with under 10 s of region time are not matched, so spurious live labels cannot claim names and a tiny new label inside a long live speaker cannot take its name (region time is about 2.1 times word time on recorded speech). The constants were the smallest pair, of joins 150 / 300 / 500 ms and pads 0 / 100 / 200 ms, that matched every speaker of two replayed meetings at 75 percent or more and kept every wrong pair of 200 seeded adversarial meetings under 40 percent.
3. Greedy one-to-one matching, highest overlap first. A match is accepted when it covers at least 60 percent of the smaller speaker's region time. If it covers less than half of a named speaker's own region time, the new one gets `needs_review = 1`: the named speaker may have been two voices, and this the other one. The same if the words of the named speaker, together with those of whoever is merged into them, are less than half of what the new one says, however the name got there: the rest can be somebody the old run did not hear apart.
4. A name that was given from a line (`name_anchor_*`) goes where that line's words are: to the new speaker who says most of them (`spk_unknown` does not count). If that is not who step 3 found, both get `needs_review = 1`, and so does that speaker if step 3 found somebody else there. This handles the case where the live diarizer conflated two people and the user named one of them: the post-pass split gives the name to the person who was actually talking where the user pressed rename. It counts only for a line in which the model heard this speaker, not for one that was moved to them.
5. A name that neither step placed (somebody who said less than the minimum, or a live label the post-pass split) goes, larger old speakers first, to the new speaker with the most region overlap when that covers at least half of the old speaker's own region time; always with `needs_review = 1`. If that speaker is somebody already, they must have neither a name nor a colour the user chose, and their name must not have been taken away. A person without a name is found the same way, so that corrections in their lines have their place, but only as a speaker who is nobody yet, and is flagged only for a colour the user chose. Merged speakers come together, when the one of them who says most would, and the one the others were merged into is the first of them.
6. New speakers nobody was found for are new persons with `needs_review = 1`; the UI shows them with "check who this is". (A post-pass that splits a live label into two usually means two people were conflated.)

**Guesses.** A name that a switch gives with `needs_review = 1` is a guess: the speaker has a person of their own, who is the named one by `same_as` with `same_as_guess = 1`. The same name typed (capitals and blanks do not matter), "The name is right", a merge into a speaker with the same name, and giving that person to a speaker make it final. Another name, no name, a merge into any other speaker, or another person given to the speaker take it back (`store::commands::not_them`, the one way to do it): the guessed name goes to the list below with its colour, and lines that were moved to that person before stay theirs, on a row of their own (for merged speakers see below). No correction leaves the lines by that: in those that count on the run shown, the speaker is no surprise from then on, and neither in a text whose words were in a line that was moved to that person. Only one kind of correction can leave them: a join of two lines that are two speakers' now, because the name has said so, waits in Review. The name anchor the switch had copied to the speaker goes, too; the person who was named keeps theirs. All of these take `needs_review` away from the person's speakers on every run. A guess is about the transcription it was made on: at a switch to another one, new or shown before, every guess is taken back and names are looked for anew from what is known by then, on the last run that has words of the person. A name found for a speaker who is somebody already, but has no name, is always a guess.

What the user gives to a speaker whose name is a guess, a line or a colour, is that speaker's, whoever it turns out to be. A name or colour given to the named person on the run before, by a command that came late, goes along to the speaker they are taken for, and the guess stays one.

A mark at a name that is no guess (from an older version) goes along to the next transcription until the user has looked.

**Merged speakers** stay merged. A new transcription that hears them apart again merges their speakers again, each into the one they were merged into, with that one's name and colour; an unmerge gives each their own name and colour back, as before. If that one is not heard, the one of the others who says most is that person, and if it hears only one speaker for all of them, that one is, without anything to look at.

- Merged unseen is only who was found for certain: by overlap, with at least half of what they said on the old run, at a speaker who says mostly what the merged ones said, and without a contradiction. In any other case somebody else's words could disappear under the name. Such a voice stays a speaker of its own and has the name and the colour of the merge as a guess, with `needs_review = 1`. If the one they were merged into is the uncertain one, a certain one is that person, and the mark is at the other. "The name is right", or the same name typed, merges the two on the run shown once both are certain, and what the voice was called before is its own name again, for an unmerge. They are not merged if that would show another name than the one the user has just confirmed, because the other one was merged into somebody else since. If the merged speakers had no name there is none to guess: the voice comes back as itself, with a mark. Without a colour either, that is asked once: if nobody answers, the transcription after it has two speakers and no mark.
- When the user gives such a voice another name or none, merges it into another speaker, gives it another person, or leaves one without a name as it is, it is not the one it was merged into. It is still the voice they once merged. So the answer is true of every run: it is merged with the other one nowhere any more, has the new name on the older runs, too, and keeps the lines that were moved to it. Not so if the voice was only heard in the lines of a speaker who is somebody already, on a run that has both: then the answer is about that speaker, and the voice, its lines and the merge stay as they were.
- A merged voice that has no speaker on the new run is looked for like a name without a speaker, on the last run that has words of it, and is always a guess. So a mark nobody has looked at, or a transcription that heard the voices as one, does not end the merge. It must be the new speaker with at least half of what the voice said.
- What the user says about two speakers is written to every run that has both: a merge, except on a run that is not shown and where one of the two has a mark, and an unmerge everywhere. A run that is shown again therefore has the merges it had and those made since, and no switch undoes an unmerge. Somebody the user made has no speaker on the other runs: a merge into them makes one on every run that has the merged one, and a new transcription makes one if somebody merged into them has a line there.
- Whoever was merged into another one, on whichever run, counts as heard and shown where the other one is, for every correction, and lines that were moved to them stay with the other one, also where nobody hears them. They show no name of their own, so none is looked for there, and none is listed as missing.

For example, the model heard one woman as two speakers, and the user merged "Speaker 2" into "Ann". After Process again:

- Both are heard clearly: their lines are Ann's, and she is one speaker in the list, as before.
- "Speaker 2" talked for a minute then, and now somebody talks for 20 seconds of it: that speaker is called Ann, too, but stays a second one in the list with "check who this is". "The name is right" makes the two one. Another name leaves Ann as she is.
- Only one speaker is heard for both: that is Ann, and nothing is asked. If a later transcription hears two again, the second one comes back with the question.

**Known limits** of guesses and merges:

- Somebody without a name is looked for only on the run shown, somebody with one on the last run that has their words. If a transcription does not hear the first one at all, what was corrected in their lines waits under Review from then on, also after a transcription that hears them again.
- "Leave as Speaker 1" at a speaker who is not a merged voice is not remembered: going back and forth between two transcriptions, a name can be guessed there again, always with a mark.
- Names can change places. Bob was merged into Ann; the next transcription hears Bob well, but only part of Ann. Both show "Ann", with the mark at Ann's own lines. After an unmerge Bob's lines are called Ann and Ann's lines Bob, without a mark; renaming both puts it right. If the user types another name at the mark instead, it also goes to the lines that were given to Bob before the merge. If the user says so while the others have a mark, too, the name can be listed as one without a speaker although one of the others shows it.
- Whoever was merged into somebody the user made is that one on the next transcription, as one speaker, and cannot be taken out again there. A name the voice had before does not come back and is not listed as one without a speaker. Renaming the speaker is the way out; the lines given to the one the user made go with that name.

**Names without a speaker** (`ReviewList::names`): a person with a name whom the models heard on some run and who is not on the run shown. Without words on any run (somebody named while recording whose words went to another speaker in the end) they are listed without a time. Somebody the user made belongs here only after a name was given to them: from then on the models have heard them. Lines that were moved to them are still theirs: they get a row (`user_N`), and stay on the list. On a meeting from before migration 0006 whose run shown has `engine_info.unplaced_names`, the names of its live run that are not there become persons when the first ones of the meeting are made. Reading Review stores none: until then `UnresolvedName::person` is the number of a speaker row of theirs, below zero, because the next free number of a person can be another one's by the time the user clicks. Every later transcription looks for them again, from the last run that has their words, and flags whom it finds. The user can give the name to a speaker of the run shown (`give_person`: the two are one person on every run) or dismiss it (`dismiss_person`: it is not asked again, and not carried over).

## Rebuilt runs

A run rebuilt from another run's words (a punctuation rebuild, Restore, the promoted live run) never changes a word's speaker. The rebuild reads the base of the source run (`RunStore::heard`): the words the models heard, the speaker each was given to, and the channel it was recorded on. Nothing the user typed, moved, split or joined is in it, so typed words never get to the punctuation model, the loop rule or the echo step; the corrections are placed when the new run is shown. Moves from before migration 0006 are part of the base, and such a line keeps its recorded channel also when its speaker is one of the other channel (`NewSegment::channel`). The words are segmented again under their speaker's engine label, which is unique per channel within a run, so a new segment never spans two source speakers, and every source speaker that got no word is added (`user_N` rows, a provisional live speaker that never spoke, a speaker whose words the echo gate took). The engine's own defaults (`spk_0` for an undiarized import, `spk_unknown` for the untagged words of a diarized mic, `me` for an undiarized mic) therefore come along as stored. Margin, overlap, confidence and `raw_label` are copied from the source words. Restore's restored words go to `me` on the mic. Who the speakers are is decided when the run is shown (see "Who is who").

## Speaker rename, merge, reassign

- Rename: update `display_name` and set `name_anchor_start_ms/end_ms` to the segment the rename was invoked from (`rename_speaker` with a segment), or to an explicit time range while recording, when no segment exists yet (`rename_speaker_at` with the live utterance's range). A rename from the legend (no anchor) keeps the anchor an earlier rename set, or leaves it NULL: another name is most often a better spelling. A blank name clears name and anchor, the anchor on every run. A rename takes `needs_review` away and decides a guess (see "Who is who"). The segment is kept only if the model heard this speaker there, not if it was moved to them. Names from a line carry over even for speakers with under the 10 s region-time minimum; the minimum applies only to overlap matches. Colour: update the row.
- Merge A into B: set `A.merged_into = root(B)`, and repoint any speaker whose `merged_into = A` to `root(B)` so chains stay one level deep; reject cycles. Queries resolve `COALESCE(merged_into, id)`. The lines keep the speaker they have, also through corrections, so an unmerge is exact. Both are made on the other runs of the meeting, too (see "Merged speakers"). Only a name that was a guess does not come back with it: the merge has decided it.
- Names and colours are written to the person too (`speaker_identities`, made if the speaker has none; a name that is taken away becomes `cleared`). Every change of a speaker raises `meetings.correction_rev` and is never refused as stale: made with a speaker of a run that is not shown any more, it is made for the same person on the run shown as well.
- Corrections of the run shown (`RunStore::correct`, plan 22): the text of a line, a move, a split, a join, undo, restore and the decisions of Review. The command names the run and the revision the screen was showing (`RunStore::transcript_page` reads them with the lines, `transcript_words` with the words); another one is answered with "stale", and a meeting that is being recorded or processed with "busy". In one transaction the base of the run is stored if this is its first correction, the rows of `edits` and `edit_runs` are written, and of `segments` and `words` only the lines that are different in the new view. A line keeps its id with its first word. `segments.corrected` is written with the line, by every command and every switch: 1 where Restore has something to close, a text that counts there, also one that only took words away. A correction that waits marks no line. A text can be in several lines (it was split, or a new run has it so), and a restore closes all of it: if the text of other lines on screen changes too, the answer is `also_restores` with their ids, and nothing is changed until the same command names them in `also`. `RunStore::review` lists the corrections to look at. A speaker the user made who has no lines now is only in `RunStore::all_speakers`.
- `reassign_segment` and `split_segment` are the same move and split for a line of the run shown, without the check of the revision and also while the meeting is processed.

## JSON export

`export::to_json` writes the meeting, its speakers and its segments with their words, as the screen shows them. Times are milliseconds, `speaker_id` is the speaker shown (after merges), and the words of a segment stand in the order of its text. Some fields are only there when there is something to say:

| Where | Field | Meaning |
|---|---|---|
| a speaker | `needs_review: true` | the screen asks to check who this is: the name was found without certainty, or it is a new speaker |
| a word | `raw_text` | what the speech model wrote, where `text` was punctuated |
| a word | `raw_label` | the speaker label the model gave the word. A typed word has none |
| a word | `edited: true` | the user typed it, and it is not the same as a word it replaced |
| a segment | `corrected: true` | "Restore original text" would do something here: its text was corrected, also if words only went |
| a segment | `original_text`, `original_words` | the words of the model a restore gives back to it, as one text and one by one. Only with `corrected` |

What was typed can reach over several segments (it was split, or a new transcription has it so). Each word of the model is then in the segment it stands in, and in no other one, so `original_text` can be empty and `original_words` a list without entries: the words are at a segment before or after it. The words of a segment are those listed in it: a typed word can lie outside its times, because a line keeps the time it was split at. Whoever reads `original_words` where they are there and `words` everywhere else has all the words the model heard, once each. A segment that was only moved, split or joined has the words of the model and no mark. Words deleted on a channel that shows no line at all are at no segment, only in Review. When what the model heard is damaged, `corrected` is there without the originals.

## Queries the UI needs

- Meeting list with duration, speaker count, first 200 chars of the current run.
- Segments of the current run ordered by `seq`, with resolved speaker name and colour, paged for virtualization.
- FTS: join `segments_fts` to `segments` and `meetings`, filter `segments.run_id = meetings.current_run_id`, order by `bm25`, `snippet()`.
- Words in a time window of the current run (click-to-seek).
- Words of a line in the order they stand in: by `segments.seq`, `words.ord`, `start_ms`, `id` (`RunStore::line_words`).
- Audio for playback: the `playback` track for live meetings, the `original` for imports.
