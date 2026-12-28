// The transcript the meeting view holds, and what the answer to a correction
// does to it (docs/plans/22, sections 5 and 7). The backend answers with the
// lines a correction touched. They go into the list as it is, so the other
// lines stay the objects they were and the virtual list does not draw them
// again. An answer that does not fit what is on screen is not put in; the
// transcript is then read again (transcriptPages.ts). Free of Svelte and
// Tauri so `bun test` can run it (tests/transcript.test.ts).
import type { AppliedCorrection } from "./generated/AppliedCorrection";
import type { Corrected } from "./generated/Corrected";
import type { MeetingId } from "./generated/MeetingId";
import type { RunId } from "./generated/RunId";
import type { SegmentId } from "./generated/SegmentId";
import type { SegmentView } from "./generated/SegmentView";
import type { ShownAt } from "./generated/ShownAt";
import type { SpeakerView } from "./generated/SpeakerView";
import type { TranscriptWords } from "./generated/TranscriptWords";
import type { Word } from "./generated/Word";

/**
 * A line on screen. Its number (`seq`) is its place in the list: a line that
 * only moved up or down stays the same object, so the number in it is old.
 */
export type Line = Omit<SegmentView, "seq">;

/** What Undo takes back. */
export interface UndoState {
  /** What was corrected after this revision (`ShownAt.undo_since`). */
  since: number;
  /** "Undo join"; null: nothing to undo. */
  label: string | null;
  /** The revision of the answer that said so; an older one does not count. */
  rev: number;
}

/** Everything is of one state of the meeting: this run at this revision. */
export interface Shown {
  meetingId: MeetingId;
  /** null: the meeting has no transcript yet. */
  runId: RunId | null;
  rev: number;
  lines: readonly Line[];
  /** False while only the first page is here. */
  complete: boolean;
  /** Of the lines whose words were loaded; each has all of its words, in order. */
  words: ReadonlyMap<SegmentId, readonly Word[]>;
  speakers: SpeakerView[];
  undo: UndoState;
  /** Corrections that wait in Review; null: not asked yet. */
  review: number | null;
}

/** What was read of a transcript, all of one state. */
export interface ReadLines {
  run_id: RunId | null;
  rev: number;
  lines: readonly Line[];
  complete: boolean;
}

/**
 * The transcript as it was just read. `before` is what the view held, null
 * when the meeting is opened: what can be undone counts from there, and
 * neither names nor another run change it.
 */
export function show(
  before: Shown | null,
  meetingId: MeetingId,
  read: ReadLines,
  speakers: SpeakerView[],
): Shown {
  // Read before a correction whose answer was faster.
  if (before && read.rev < before.rev) return before;
  // The rest of the pages came in: the first lines are the same objects.
  const goesOn = before !== null && read.lines[0] === before.lines[0];
  return {
    meetingId,
    runId: read.run_id,
    rev: read.rev,
    lines: read.lines,
    complete: read.complete,
    words: goesOn ? before.words : new Map(),
    speakers,
    undo: before?.undo ?? { since: read.rev, label: null, rev: read.rev },
    review: before?.runId === read.run_id ? before.review : null,
  };
}

/**
 * With the words of the lines `from` up to, not including, `to`. The same
 * object when they are not of what is shown: numbers of lines and ids of
 * words mean something else in another state.
 */
export function withWords(shown: Shown, from: number, to: number, read: TranscriptWords): Shown {
  if (read.run_id !== shown.runId || read.rev !== shown.rev) return shown;
  const words = new Map(shown.words);
  // Words that are here already stay the objects they are.
  const missing = shown.lines.slice(from, to).filter((line) => !words.has(line.id));
  for (const [id, own] of byLine(missing, read.words)) words.set(id, own);
  return { ...shown, words };
}

/** Each of these lines with its words, in their order. */
function byLine(lines: readonly Line[], words: readonly Word[]): Map<SegmentId, Word[]> {
  const own = new Map<SegmentId, Word[]>(lines.map((line) => [line.id, []]));
  for (const w of words) own.get(w.segment_id)?.push(w);
  return own;
}

/** What the next command says it was given on; null: there is no transcript. */
export function shownAt(s: Shown): ShownAt | null {
  if (s.runId === null) return null;
  return { meeting_id: s.meetingId, run_id: s.runId, rev: s.rev, undo_since: s.undo.since };
}

export interface Taken {
  shown: Shown;
  /** The screen is behind: read the transcript again. */
  load: boolean;
}

/**
 * Puts the answer to a command given `at` into what is shown by now. That it
 * follows directly is told by `at`, not by counting: one command can raise the
 * revision by more than one (Place here makes the splits inside again).
 */
export function takeAnswer(shown: Shown, at: ShownAt, answer: Corrected): Taken {
  switch (answer.answer) {
    case "applied": {
      // It is of the run that `at` names.
      const follows = shown.complete && answer.run_id === shown.runId && at.rev === shown.rev;
      const next = follows ? withAnswer(shown, answer) : null;
      if (next) return { shown: next, load: false };
      // The screen may have been read since, with the correction in it.
      const isIn = answer.run_id === shown.runId && answer.rev <= shown.rev;
      // It was made in any case, and nothing else says what Undo takes back now.
      const isNews = answer.rev > shown.undo.rev;
      const review = isIn ? answer.review : shown.review;
      return { shown: isNews ? { ...shown, undo: undoState(answer), review } : shown, load: !isIn };
    }
    case "also_restores":
    case "stale":
      // It may have been read again since the command was given.
      return { shown, load: answer.run_id !== shown.runId || answer.rev !== shown.rev };
    case "refused":
      return { shown, load: answer.why === "not_there" };
  }
}

function undoState(a: AppliedCorrection): UndoState {
  return { since: a.undo_since, label: a.undo, rev: a.rev };
}

/** null: the lines do not fit together. */
function withAnswer(shown: Shown, a: AppliedCorrection): Shown | null {
  const replaced = new Set<SegmentId>(a.removed);
  for (const line of a.lines) replaced.add(line.id);

  const lines: Line[] = [];
  let count = 0;
  let free = true;
  const put = (n: number, line: Line) => {
    if (lines[n]) free = false;
    lines[n] = line;
    count++;
  };
  shown.lines.forEach((line, n) => {
    if (replaced.has(line.id)) return;
    const shift = a.shifted.find((s) => s.from <= n && n < s.to);
    put(n + (shift?.by ?? 0), line);
  });
  for (const line of a.lines) put(line.seq, line);
  // Each number from 0 on was given once.
  if (!free || lines.length !== count) return null;

  const words = new Map(shown.words);
  for (const id of replaced) words.delete(id);
  for (const [id, own] of byLine(a.lines, a.words)) words.set(id, own);

  return { ...shown, rev: a.rev, lines, words, speakers: a.speakers, undo: undoState(a), review: a.review };
}
