// The texts typed into lines and not saved yet (docs/plans/22, section 8).
// The app keeps them by meeting, outside the list, each with the run, the
// revision and the line it belongs to: scrolling, a finished job, a refused
// save or another meeting on screen cannot lose one. One is in the edit box
// at most; the others were left with Esc, and E on their line brings them
// back. Esc closes the box and nothing else: a text Enter was pressed on is
// saved all the same, and if that does not work it counts as not saved until
// the user has seen it again. Whenever the lines on screen change,
// `followDrafts` takes them along.
// Free of Svelte and Tauri so `bun test` can run it (tests/lineDraft.test.ts).
import type { Channel } from "./generated/Channel";
import type { Corrected } from "./generated/Corrected";
import type { Correction } from "./generated/Correction";
import type { MeetingId } from "./generated/MeetingId";
import type { RunId } from "./generated/RunId";
import type { SegmentId } from "./generated/SegmentId";
import type { ShownAt } from "./generated/ShownAt";
import { lineNear, sharedMs } from "./lineCursor";
import type { Line, Shown } from "./transcript";

export type SaveStep =
  /** Enter was pressed, and what was given before it is still under way. */
  | "waiting"
  /** Under way. */
  | "sent"
  /** Stale: the transcript is being read again. */
  | "stale"
  /** It was read, and the line reads as it did: `enterDraft` sends it once more, without a key. */
  | "due"
  /** Under way for the second time. Stale again, it is up to the user. */
  | "resent";

/** A save that is not done yet. */
export interface Save {
  step: SaveStep;
  /** What was on screen when it was sent, or Enter pressed. */
  at: ShownAt;
}

export interface Draft {
  /** Its own, whatever becomes of its line. Not made from the line: the store gives the id of one that is gone again. */
  key: number;
  meetingId: MeetingId;
  runId: RunId;
  rev: number;
  /** null: no line has its place any more, there is only the text. */
  line: SegmentId | null;
  /** Where the line is, to find it when it has another id. */
  channel: Channel;
  start_ms: number;
  end_ms: number;
  /** What the line read when the user began. */
  original: string;
  /** What it reads now, if that is something else; to be shown beside the typed text. */
  now: string | null;
  /** What is in the edit box. */
  text: string;
  /** In the edit box; false: left with Esc. */
  open: boolean;
  /** It was left with Esc before, and E brought it back. */
  back: boolean;
  /** While there is one, the edit box is read-only. */
  save: Save | null;
  /** Enter was pressed and it could not be saved. */
  failed: boolean;
}

/** The drafts of one meeting, the last one left at the end. */
export type Drafts = readonly Draft[];

let lastKey = 0;

/** null: the meeting has no transcript. */
export function openDraft(shown: Shown, line: Line): Draft | null {
  if (shown.runId === null) return null;
  const { id, channel, start_ms, end_ms, text } = line;
  const at = { key: ++lastKey, meetingId: shown.meetingId, runId: shown.runId, rev: shown.rev };
  const state = { now: null, open: true, back: false, save: null, failed: false };
  return { ...at, line: id, channel, start_ms, end_ms, original: text, text, ...state };
}

/** The draft in the edit box. */
export function openIn(drafts: Drafts): Draft | null {
  return drafts.find((d) => d.open) ?? null;
}

/** Puts `draft` in the place of the one in the edit box; null: the box closes and its text goes. */
export function setOpen(drafts: Drafts, draft: Draft | null): Drafts {
  const left = drafts.filter((d) => !d.open);
  return draft ? [...left, draft] : left;
}

/** With the edit box closed for another text; null: it holds one that is neither saved nor on its way. */
function freeBox(drafts: Drafts): Drafts | null {
  const open = openIn(drafts);
  return hasUnsaved(open) && !open?.save ? null : leaveDraft(drafts);
}

/**
 * E on `line`: with the text that was left there, if any. null: the edit box
 * is open on another line with a text that is not saved, and the user goes
 * back to that one first.
 */
export function editLine(drafts: Drafts, shown: Shown, line: Line): Drafts | null {
  if (openIn(drafts)?.line === line.id) return drafts;
  const free = freeBox(drafts);
  const left = free?.filter((d) => d.line === line.id).pop();
  return left ? broughtBack(free!, left) : free && setOpen(free, openDraft(shown, line));
}

function broughtBack(drafts: Drafts, left: Draft): Drafts {
  return setOpen(
    drafts.filter((d) => d !== left),
    { ...left, open: true, back: true },
  );
}

/** "Open it", on a text that could not be saved. null: as with `editLine`. */
export function reopen(drafts: Drafts, key: number): Drafts | null {
  const draft = drafts.find((d) => d.key === key);
  if (!draft || draft.open) return drafts;
  const free = freeBox(drafts);
  return free && broughtBack(free, draft);
}

/**
 * The lines whose words were replaced, those together that are one line now: a
 * line that was split inside a typed text is whole again without it. One after
 * the other, each part would go over the one before.
 */
export function sharing(shown: Shown, was: readonly Line[]): Line[][] {
  const at = was.map((l) => lineAt(shown, l)?.id ?? null);
  const isThere = (id: SegmentId | null) => id !== null;
  const parts = new Map<SegmentId | null, Line[]>();
  for (const [n, l] of was.entries()) {
    // Words typed at the end of a line have no time of their own: their line goes with the one before it, or after it.
    const id = at[n] ?? at.slice(0, n).reverse().find(isThere) ?? at.find(isThere) ?? null;
    parts.set(id, [...(parts.get(id) ?? []), l]);
  }
  return [...parts.values()];
}

/**
 * "Edit my text again", after the words of `was`, at least one line, were
 * replaced: the edit box with all of them, on the line that has their place
 * now. null: as with `editLine`.
 */
export function typeAgain(drafts: Drafts, shown: Shown, was: readonly Line[]): Drafts | null {
  const free = freeBox(drafts);
  if (!free) return null;
  const line = was.map((l) => lineAt(shown, l)).find((l) => l !== null);
  const draft = openDraft(shown, line ?? was[0]!);
  // One that was left there goes, unless it still counts.
  const others = free.filter((d) => d.line !== line?.id || d.save || d.failed);
  // Without a line there is nothing it could be the same as.
  const at = { line: line?.id ?? null, original: line?.text ?? "" };
  return setOpen(others, draft && { ...draft, ...at, text: was.map((l) => l.text).join(" "), back: true });
}

/** The edit box closes for something the user came for, and its text counts as not saved until he has seen it again. */
export function setAside(drafts: Drafts): Drafts {
  const open = openIn(drafts);
  if (!open || !hasUnsaved(open)) return drafts;
  // What becomes of one that is on its way is still to be said.
  return [...setOpen(drafts, null), { ...open, open: false, failed: open.save === null }];
}

/** Esc in the edit box: it closes, and what was typed is kept for the next E on this line. */
export function leaveDraft(drafts: Drafts): Drafts {
  const open = openIn(drafts);
  // Without a line there is nothing to press E on. What becomes of a save is still to be said.
  if (!open || !hasUnsaved(open) || (open.line === null && !open.save)) return setOpen(drafts, null);
  // The user has seen that it was not saved.
  return [...setOpen(drafts, null), { ...open, open: false, failed: false }];
}

/** Whether one of these lines is in the edit box: it is not split, joined, moved or restored until that is closed. */
export function isEdited(drafts: Drafts, ...lines: SegmentId[]): boolean {
  const line = openIn(drafts)?.line ?? null;
  return line !== null && lines.includes(line);
}

export interface DraftText {
  /** What would be saved. */
  text: string;
  changed: boolean;
  blank: boolean;
}

/**
 * What the edit box holds. Blanks at either end do not count, as in the
 * store. A pasted line break becomes a space: a line has none, and subtitles
 * would break at it.
 */
export function readDraft(draft: Draft): DraftText {
  const text = cleaned(draft.text);
  return { text, changed: text !== cleaned(draft.now ?? draft.original), blank: text === "" };
}

/** `White_Space` is what the store takes for a blank; `trim` and `\s` differ from it. */
function cleaned(text: string): string {
  return text
    .replace(/\p{White_Space}*[\n\v\f\r\u0085\u2028\u2029]\p{White_Space}*/gu, " ")
    .replace(/^\p{White_Space}+|\p{White_Space}+$/gu, "");
}

/** Whether something typed would be lost with it. */
export function hasUnsaved(draft: Draft | null): boolean {
  if (!draft) return false;
  const { changed, blank } = readDraft(draft);
  return changed && !blank;
}

/** The texts of all meetings that closing the app would lose. Those left with Esc do not count, unless Enter came first. */
export function unsavedDrafts(meetings: Iterable<Drafts>): Draft[] {
  return [...meetings].flatMap((drafts) => drafts.filter((d) => (d.open || d.save || d.failed) && hasUnsaved(d)));
}

export type EnterStep =
  /** A save is not answered yet. */
  | { kind: "wait" }
  /** Nothing to save: the edit box closes. */
  | { kind: "close" }
  /** Not sent, and the edit box stays: `refusalText("blank", "edit_text")`. */
  | { kind: "blank" }
  /** Not sent, and the edit box stays: `draftNote` says why. */
  | { kind: "gone" | "differs" }
  | { kind: "save"; draft: Draft; at: ShownAt; change: Correction };

/** Enter in the edit box, or a save whose turn has come, the first time or again. */
export function enterDraft(draft: Draft, undoSince: number): EnterStep {
  const isDue = draft.save?.step === "due";
  if (draft.save && !isDue && draft.save.step !== "waiting") return { kind: "wait" };
  const { text, changed, blank } = readDraft(draft);
  if (!changed) return { kind: "close" };
  if (blank) return { kind: "blank" };
  if (draft.line === null) return { kind: "gone" };
  if (draft.now !== null) return { kind: "differs" };
  // Of the state the text was typed on, not of what is on screen by now.
  const at = { meeting_id: draft.meetingId, run_id: draft.runId, rev: draft.rev, undo_since: undoSince };
  return {
    kind: "save",
    draft: { ...draft, save: { step: isDue ? "resent" : "sent", at }, failed: false },
    at,
    change: { type: "edit_text", line: draft.line, text },
  };
}

/** The button that puts the typed text over a line that reads otherwise now. */
export function saveOver(draft: Draft, undoSince: number): EnterStep {
  return enterDraft({ ...draft, original: draft.now ?? draft.original, now: null }, undoSince);
}

/** The button that begins again with the line as it is, for a text that came back. */
export function startOver(draft: Draft): Draft {
  const text = draft.now ?? draft.original;
  return { ...draft, original: text, now: null, text, back: false };
}

/**
 * The drafts once a save was answered. `answer` null: the command failed, or
 * after a stale answer the transcript could not be read. Saved, it is done
 * and the edit box closes; else the text stays.
 */
export function answerDrafts(drafts: Drafts, answer: Corrected | null): Drafts {
  const isDone = answer?.answer === "applied" || (answer?.answer === "refused" && answer.why === "no_change");
  // One that waits for its turn was not sent.
  const isMeant = (d: Draft) => d.save !== null && d.save.step !== "waiting";
  const answered = (d: Draft): Draft => {
    // Not a second time.
    const isAgain = answer?.answer === "stale" && d.save?.step === "sent";
    return isAgain && d.save ? settled({ ...d, save: { ...d.save, step: "stale" } }) : notSaved(d);
  };
  return drafts.filter((d) => !isMeant(d) || !isDone).map((d) => (isMeant(d) ? answered(d) : d));
}

/** In the user's hands again. */
export function notSaved(draft: Draft): Draft {
  return { ...draft, save: null, failed: true };
}

/** What becomes of a stale save, once the draft is on another state than the one it was sent on. */
function settled(draft: Draft): Draft {
  const { save, runId, rev, line, now } = draft;
  if (save?.step !== "stale" && save?.step !== "due") return draft;
  if (save.at.run_id === runId && save.at.rev === rev) return draft;
  return line !== null && now === null ? { ...draft, save: { ...save, step: "due" } } : notSaved(draft);
}

/**
 * The drafts on the lines that are on screen now: after an answer, a finished
 * job, or when the meeting is opened again. The same line, or the one that has
 * its place in time, gets the draft; if it reads otherwise, `now` says how.
 */
export function followDrafts(drafts: Drafts, shown: Shown): Drafts {
  // Later pages may have the line.
  if (!shown.complete) return drafts;
  return drafts.map((d) => followed(d, shown)).filter((d) => d !== null);
}

/** null: nothing is lost with it. */
function followed(draft: Draft, shown: Shown): Draft | null {
  // An older state is an answer that came late: the text is ahead of it.
  if (draft.runId === shown.runId && shown.rev <= draft.rev) return draft;
  const line = draftLine(draft, shown);
  // The box opens again on the new text, so the next keys do not reach the
  // list as commands. Not while saving: the line may read as typed already,
  // and the answer still comes.
  if (!draft.save && !readDraft(draft).changed) {
    const again = draft.open && line ? openDraft(shown, line) : null;
    return again && { ...again, key: draft.key };
  }
  const at = { runId: shown.runId ?? draft.runId, rev: shown.rev };
  const isKept = draft.open || draft.save || draft.failed;
  if (!line) return isKept ? settled({ ...draft, ...at, line: null, now: null }) : null;
  const { id, start_ms, end_ms, text } = line;
  const now = text === draft.original ? null : text;
  return settled({ ...draft, ...at, line: id, start_ms, end_ms, now });
}

function draftLine(draft: Draft, shown: Shown): Line | null {
  return lineAt(shown, { ...draft, id: draft.line });
}

/** The same line, or the one that has its place in time. */
export function lineAt(
  shown: Shown,
  at: { id: SegmentId | null; channel: Channel; start_ms: number; end_ms: number },
): Line | null {
  const same = shown.lines.find((l) => l.id === at.id);
  // The id of a line that is gone can come back for another one.
  if (same && same.channel === at.channel && sharedMs(same, at) >= 0) return same;
  const near = lineNear(shown.lines, at);
  // Beside it is not enough: the text must not go over other words.
  return near && near.channel === at.channel && sharedMs(near, at) > 0 ? near : null;
}
