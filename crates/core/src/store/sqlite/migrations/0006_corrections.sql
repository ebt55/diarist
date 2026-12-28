-- 0006: corrections by hand (docs/plans/22). The user's corrections are kept
-- apart from what the models wrote: `run_base` holds a run's transcript as the
-- pipeline made it, `edits` what the user did, `edit_runs` where each change
-- sits on each run. The rows in `segments`, `words` and `speakers` are the
-- result of putting the second on top of the first, so undo and restore are
-- exact and a rebuilt or re-transcribed run gets every correction again.

-- Parent key of the composite foreign keys below (a row of one meeting can
-- never point at a run of another).
CREATE UNIQUE INDEX runs_id_meeting ON transcript_runs(id, meeting_id);

-- Goes up by one with every change by hand (text, moves, splits, joins,
-- names, colours, merges, "reviewed", undo, review decisions). A correction
-- from a screen that read an older value is refused; the screen reads again.
ALTER TABLE meetings ADD COLUMN correction_rev INTEGER NOT NULL DEFAULT 0;

-- Where a run came from. `operation` says what made it ('import', 'record',
-- 'post_pass', 'process_again', 'promote_live', 'punctuate', 'unpunctuate',
-- 'echo_restore'); NULL on runs from before this migration. `workflow_hash`
-- is reserved for grouping runs made with the same settings. `pending` = 1:
-- a finished transcription waiting to become the run shown (never deleted as
-- unfinished); at most one per meeting, a newer one replaces it.
ALTER TABLE transcript_runs ADD COLUMN parent_run_id INTEGER REFERENCES transcript_runs(id) ON DELETE SET NULL;
ALTER TABLE transcript_runs ADD COLUMN operation TEXT;
ALTER TABLE transcript_runs ADD COLUMN workflow_hash TEXT;
ALTER TABLE transcript_runs ADD COLUMN pending INTEGER NOT NULL DEFAULT 0 CHECK (pending IN (0, 1));
CREATE UNIQUE INDEX runs_one_pending ON transcript_runs(meeting_id) WHERE pending = 1;

-- The run's transcript as the pipeline made it, as JSON: written with the
-- first correction of a run, in the same transaction, and never changed
-- after. No row: `segments` and `words` are it. The format carries a version.
CREATE TABLE run_base (
  run_id INTEGER PRIMARY KEY REFERENCES transcript_runs(id) ON DELETE CASCADE,
  data   TEXT NOT NULL
);

-- One person of a meeting, whatever run they appear in. `speakers` rows of
-- different runs that are the same person share one. The name lives here, so a
-- cleared name is remembered as cleared, and two people may have one name.
-- `same_as`: this is that person (one without `same_as` when it was written).
-- `same_as_guess` = 1: a new transcript was shown, and the name was put where
-- this person probably talks now. It is taken back when the user gives that
-- speaker another name.
-- `dismissed_at`: the user does not want to be asked where this name belongs.
CREATE TABLE speaker_identities (
  id          INTEGER PRIMARY KEY,
  meeting_id  INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  origin      TEXT NOT NULL CHECK (origin IN ('engine', 'user')),
  name        TEXT,
  name_state  TEXT NOT NULL DEFAULT 'none' CHECK (name_state IN ('none', 'set', 'cleared')),
  color       TEXT,
  same_as     INTEGER,
  same_as_guess INTEGER NOT NULL DEFAULT 0 CHECK (same_as_guess IN (0, 1)),
  dismissed_at INTEGER,
  created_at  INTEGER NOT NULL,
  CHECK ((name_state = 'set') = (name IS NOT NULL)),
  CHECK (same_as IS NOT id),
  CHECK (same_as_guess = 0 OR same_as IS NOT NULL),
  UNIQUE (id, meeting_id),
  FOREIGN KEY (same_as, meeting_id) REFERENCES speaker_identities(id, meeting_id)
);
CREATE INDEX identities_meeting ON speaker_identities(meeting_id);

-- NULL: not needed yet (runs from before this migration); given at the first
-- change or carry-over that needs it.
ALTER TABLE speakers ADD COLUMN identity_id INTEGER REFERENCES speaker_identities(id) ON DELETE SET NULL;
CREATE UNIQUE INDEX speakers_run_identity ON speakers(run_id, identity_id) WHERE identity_id IS NOT NULL;
CREATE INDEX speakers_identity ON speakers(identity_id);

-- The channel the words were recorded on. A line moved to a speaker of the
-- other channel keeps it. NULL (older rows): the speaker's channel, but where
-- an older move says the line came from the other channel, that one: the
-- channel of the line's first move. Only if its last move went to the speaker
-- the line has now, and no other line of the run has its times.
ALTER TABLE segments ADD COLUMN channel TEXT CHECK (channel IN ('mic', 'loopback', 'source'));
UPDATE segments SET channel = (
  SELECT e.channel FROM edits e
  WHERE e.meeting_id = segments.meeting_id AND e.kind = 'reassign'
    AND e.start_ms = segments.start_ms AND e.end_ms = segments.end_ms
  ORDER BY e.id LIMIT 1)
WHERE id IN (
  SELECT s.id FROM edits e
  JOIN segments s ON s.meeting_id = e.meeting_id AND s.start_ms = e.start_ms AND s.end_ms = e.end_ms
  JOIN speakers sp ON sp.id = s.speaker_id
  WHERE e.kind = 'reassign' AND e.channel <> sp.channel
    AND EXISTS (SELECT 1 FROM edits l WHERE l.id = (SELECT MAX(x.id) FROM edits x
                  WHERE x.meeting_id = s.meeting_id AND x.kind = 'reassign'
                    AND x.start_ms = s.start_ms AND x.end_ms = s.end_ms)
                AND CASE WHEN json_valid(l.payload) THEN json_extract(l.payload, '$.to_engine_label') END IN
                  (sp.engine_label, (SELECT engine_label FROM speakers WHERE id = sp.merged_into)))
    AND NOT EXISTS (SELECT 1 FROM segments o WHERE o.meeting_id = s.meeting_id AND o.run_id = s.run_id AND o.id <> s.id
                    AND o.start_ms = s.start_ms AND o.end_ms = s.end_ms));

-- 1: the user's text counts in this line, so "Restore original text" does
-- something there. Written with the line, so that reading lines stays cheap.
ALTER TABLE segments ADD COLUMN corrected INTEGER NOT NULL DEFAULT 0 CHECK (corrected IN (0, 1));

ALTER TABLE words ADD COLUMN edited INTEGER NOT NULL DEFAULT 0;  -- 1: typed by the user
ALTER TABLE words ADD COLUMN ord    INTEGER NOT NULL DEFAULT 0;  -- order within the line; words may share a start time
ALTER TABLE words ADD COLUMN sep    TEXT;                        -- what stands before the word; NULL: one space

-- What the user did. SQLite cannot widen a CHECK, so the table is copied; no
-- other table refers to it yet.
CREATE TABLE edits_new (
  id            INTEGER PRIMARY KEY,
  meeting_id    INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
  action_id     INTEGER NOT NULL,             -- the changes of one command share it (the id of the first)
  seq           INTEGER NOT NULL DEFAULT 0,   -- order within the action
  kind          TEXT NOT NULL CHECK (kind IN ('reassign', 'text', 'split', 'join')),
  channel       TEXT NOT NULL,                -- the recorded channel
  start_ms      INTEGER NOT NULL,             -- on the clock of source_run_id
  end_ms        INTEGER NOT NULL,
  source_run_id INTEGER REFERENCES transcript_runs(id) ON DELETE SET NULL,  -- NULL: unknown or gone
  payload       TEXT NOT NULL,                -- JSON by kind, with the place it was made at
  kept_over     TEXT,                         -- JSON list: the model readings the user chose their text over
  rev           INTEGER NOT NULL DEFAULT 0,   -- order: correction_rev when it was made; 0: before this migration
  created_at    INTEGER NOT NULL,
  undone_at     INTEGER,
  closed_by     TEXT CHECK (closed_by IN ('undo', 'restore', 'use_model', 'discard', 'placed')),
  CHECK ((undone_at IS NULL) = (closed_by IS NULL)),
  UNIQUE (id, meeting_id),
  UNIQUE (action_id, seq)
);
-- (A row whose meeting is gone would stop the upgrade; Diarist leaves none.)
INSERT INTO edits_new (id, meeting_id, action_id, kind, channel, start_ms, end_ms, payload, created_at)
  SELECT id, meeting_id, id, kind, channel, start_ms, end_ms, payload, created_at FROM edits
  WHERE meeting_id IN (SELECT id FROM meetings);
DROP TABLE edits;
ALTER TABLE edits_new RENAME TO edits;
CREATE INDEX edits_meeting ON edits(meeting_id);

-- An older move stored the channel of the speaker the line had. For a line
-- moved before, that is not always the recorded one; `segments` knows it now.
UPDATE edits SET channel = (
  SELECT s.channel FROM segments s
  WHERE s.meeting_id = edits.meeting_id AND s.channel IS NOT NULL
    AND s.start_ms = edits.start_ms AND s.end_ms = edits.end_ms LIMIT 1)
WHERE EXISTS (
  SELECT 1 FROM segments s
  WHERE s.meeting_id = edits.meeting_id AND s.channel <> edits.channel
    AND s.start_ms = edits.start_ms AND s.end_ms = edits.end_ms);

-- What became of each edit on each run. `place` (JSON) names the words of
-- that run's base it sits on, and the words around it; on an edit that found
-- no place it is the last place that was sure, so a later run can still find
-- it.
CREATE TABLE edit_runs (
  edit_id    INTEGER NOT NULL,
  run_id     INTEGER NOT NULL,
  meeting_id INTEGER NOT NULL,
  state      TEXT NOT NULL CHECK (state IN ('applied', 'check', 'unplaced', 'undone')),
  reason     TEXT,       -- why 'check' or 'unplaced'; 'legacy': from before this migration, never verified
  place      TEXT,
  PRIMARY KEY (edit_id, run_id),
  FOREIGN KEY (edit_id, meeting_id) REFERENCES edits(id, meeting_id) ON DELETE CASCADE,
  FOREIGN KEY (run_id, meeting_id) REFERENCES transcript_runs(id, meeting_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX edit_runs_run ON edit_runs(run_id, meeting_id);

-- Older edits: whether one took effect on the run shown was never recorded,
-- so none is called applied. What the user sees does not change.
INSERT INTO edit_runs (edit_id, run_id, meeting_id, state, reason)
  SELECT e.id, m.current_run_id, e.meeting_id, 'unplaced', 'legacy'
  FROM edits e
  JOIN meetings m ON m.id = e.meeting_id
  JOIN transcript_runs r ON r.id = m.current_run_id AND r.meeting_id = m.id;

-- Pointers that are not part of a composite key stay within their meeting.
CREATE TRIGGER edits_source_ins BEFORE INSERT ON edits WHEN NEW.source_run_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM transcript_runs WHERE id = NEW.source_run_id AND meeting_id = NEW.meeting_id)
BEGIN SELECT RAISE(ABORT, 'edits.source_run_id: run of another meeting'); END;
CREATE TRIGGER edits_source_upd BEFORE UPDATE OF source_run_id, meeting_id ON edits WHEN NEW.source_run_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM transcript_runs WHERE id = NEW.source_run_id AND meeting_id = NEW.meeting_id)
BEGIN SELECT RAISE(ABORT, 'edits.source_run_id: run of another meeting'); END;
CREATE TRIGGER runs_parent_ins BEFORE INSERT ON transcript_runs WHEN NEW.parent_run_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM transcript_runs WHERE id = NEW.parent_run_id AND meeting_id = NEW.meeting_id)
BEGIN SELECT RAISE(ABORT, 'transcript_runs.parent_run_id: run of another meeting'); END;
CREATE TRIGGER runs_parent_upd BEFORE UPDATE OF parent_run_id, meeting_id ON transcript_runs WHEN NEW.parent_run_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM transcript_runs WHERE id = NEW.parent_run_id AND meeting_id = NEW.meeting_id)
BEGIN SELECT RAISE(ABORT, 'transcript_runs.parent_run_id: run of another meeting'); END;
CREATE TRIGGER speakers_identity_ins BEFORE INSERT ON speakers WHEN NEW.identity_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM speaker_identities WHERE id = NEW.identity_id AND meeting_id = NEW.meeting_id)
BEGIN SELECT RAISE(ABORT, 'speakers.identity_id: person of another meeting'); END;
CREATE TRIGGER speakers_identity_upd BEFORE UPDATE OF identity_id, meeting_id ON speakers WHEN NEW.identity_id IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM speaker_identities WHERE id = NEW.identity_id AND meeting_id = NEW.meeting_id)
BEGIN SELECT RAISE(ABORT, 'speakers.identity_id: person of another meeting'); END;

-- The last line of defence of the switch rule (plan 22, section 5): the run
-- shown belongs to the meeting and accounts for every correction. The store
-- checks the same and more before it gets here.
CREATE TRIGGER meetings_current_run BEFORE UPDATE OF current_run_id ON meetings
WHEN NEW.current_run_id IS NOT NULL AND NEW.current_run_id IS NOT OLD.current_run_id
BEGIN
  SELECT RAISE(ABORT, 'meetings.current_run_id: run of another meeting')
  WHERE NOT EXISTS (SELECT 1 FROM transcript_runs WHERE id = NEW.current_run_id AND meeting_id = NEW.id);
  SELECT RAISE(ABORT, 'meetings.current_run_id: the run does not account for every correction')
  WHERE EXISTS (
    SELECT 1 FROM edits e
    LEFT JOIN edit_runs r ON r.edit_id = e.id AND r.run_id = NEW.current_run_id
    WHERE e.meeting_id = NEW.id AND (
      r.edit_id IS NULL
      OR (e.undone_at IS NULL AND r.state NOT IN ('applied', 'check', 'unplaced'))
      OR (e.undone_at IS NOT NULL AND r.state IS NOT 'undone')
    )
  );
END;
