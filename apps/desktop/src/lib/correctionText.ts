// What the app says about corrections by hand (docs/plans/22, sections 7 and
// 8): why one was refused or is not saved, and what became of the text in an
// edit box. Each says what happened and what to do now, in the user's words: a
// transcript, a line, a speaker. Review has its own in reviewText.ts. Free of
// Svelte and Tauri so `bun test` can run it (tests/correctionText.test.ts).
import { formatClock } from "./format";
import type { Correction } from "./generated/Correction";
import type { Refusal } from "./generated/Refusal";
import { readDraft, type Draft } from "./lineDraft";
import type { Line } from "./transcript";

export type CorrectionType = Correction["type"];

/** As on the buttons, for "Move failed". */
const NAMES: Record<CorrectionType, string> = {
  edit_text: "Edit",
  move: "Move",
  split: "Split",
  join: "Join",
  undo: "Undo",
  restore: "Restore original text",
  keep_mine: "Keep mine",
  use_model: "Use the new text",
  place_here: "Put it here",
  discard: "Discard",
};

/** Nothing was changed, and why (`Corrected`, refused). `isLast`: for `no_next_line`, the transcript ends with the line. */
export function refusalText(why: Refusal, type: CorrectionType, isLast = false): string {
  const placing = type === "place_here";
  switch (why) {
    case "busy":
      // It is recorded, waits to be finished, or is finalized.
      return (
        "The final transcript is not ready yet. You can correct it when it is." +
        (type === "edit_text" ? " Your text stays here until then." : "")
      );
    case "nothing_to_undo":
      return (
        "There is nothing to undo: Undo takes back the last correction since you opened this meeting. " +
        "For an older one, use Restore original text on its line."
      );
    case "no_change":
      if (type === "restore") return "This line has its original text already.";
      return placing
        ? "That would change nothing there. Select the words this correction is about."
        : "Nothing changed: it was like this already.";
    case "blank":
      return placing
        ? "That would leave the line blank, and a line cannot be blank. Select fewer words."
        : "A line cannot be left blank. Type what was said, or press Esc to keep the line as it was.";
    case "same_person":
      return type === "split"
        ? "Both parts would belong to the same speaker. Choose another one for the second part, or split only."
        : "The line belongs to this speaker already. Choose another one.";
    case "edge":
      return "A line is split between two of its words. Choose a word after the first one.";
    case "no_next_line":
      if (isLast) {
        return (
          "This is the last line, so there is no next line to join. " +
          "To join two lines, select the first one and press Shift+J."
        );
      }
      return (
        "No later line comes from the same channel (microphone or system audio), so there is nothing to join. " +
        "To join this line with the one before, select that one and press Shift+J."
      );
    case "not_waiting":
      return "This correction is settled already, so nothing was changed.";
    case "other_channel":
      return "This correction was made on the other channel (microphone or system audio). Choose a line from that one.";
    case "not_there":
      return staleText(type);
  }
}

/** Nothing was changed: the screen was behind (`Corrected`, stale). Said once it was read again. */
export function staleText(type: CorrectionType): string {
  return type === "edit_text"
    ? "The transcript changed while you were typing, so your text is not saved yet. Press Enter to save it."
    : "The transcript had changed, so nothing was done. It is up to date now; try again.";
}

/** The command did not work (`error`: what it said). */
export function failedText(type: CorrectionType, error: string): string {
  return type === "edit_text"
    ? `Could not save your text (${error}); it is still here, press Enter to try again, or restart Diarist if it keeps failing`
    : `${NAMES[type]} failed (${error}); nothing was changed, try again, or restart Diarist if it keeps failing`;
}

/** Why a text is not saved: refused, given on an older state of its line, or what the command said. */
export type NotSaved = Refusal | "stale" | { error: string };

/** A text Enter was pressed on is not saved, and its edit box is closed or in a meeting that was left. */
export function notSavedText(draft: Draft, why: NotSaved): string {
  const what = `Your text for the line at ${formatClock(draft.start_ms)} is not saved`;
  if (draft.line === null) return `${what}: there is no line any more where you typed it.`;
  if (draft.now !== null) return `${what}: the line reads differently now.`;
  if (typeof why === "object") return `${what} (${why.error}).`;
  if (why === "busy") return `${what}: the final transcript is not ready yet.`;
  return `${what}: the transcript changed meanwhile.`;
}
/** The button after it, which opens the edit box with the text. */
export const OPEN_TEXT = "Open it";

/** The mark at a meeting with such a text; a click on it opens the text. */
export const UNSAVED_MARK = "unsaved text";
/** The same in the menu of the meeting. */
export const OPEN_UNSAVED = "Open unsaved text";

/** One message instead of one for each of these texts. */
export function manyNotSavedText(texts: number): string {
  return `${texts} texts you typed are not saved. The mark “${UNSAVED_MARK}” in the list shows where they are.`;
}
/** The button after it. */
export const OPEN_FIRST = "Open the first one";

/** After the user's words on lines were replaced: on the one from `startMs`, and in `more` others. */
export type ReplacedText = (startMs: number | null, more: number) => string;
const at = (startMs: number | null, more: number) => {
  if (startMs === null) return "";
  return ` at ${formatClock(startMs)}${more > 0 ? ` and in ${more} more line${more > 1 ? "s" : ""}` : ""}`;
};
export const restoredText: ReplacedText = (startMs, more) => `Original text restored${at(startMs, more)}.`;
export const usedNewText: ReplacedText = (startMs, more) => `The new text is used${at(startMs, more)}.`;
/** The button after it, which opens the edit box of that line with the user's words, and then that of the next one. */
export const TYPE_AGAIN = "Edit my text again";

/** The end of a long transcript is not on screen yet. */
export const STILL_LOADING = "The rest of the transcript is still loading";

/** The button beside the edit box for `saveOver`. Enter does not do this. */
export const SAVE_OVER = "Use my text";
/** The button beside the edit box for `startOver`. */
export const START_OVER = "Start over";

/** The button beside a text that has no line any more. */
export const CLOSE_TEXT = "Close";

/** Said at the edit box when it does not hold just what the user typed into the line on screen; null: it does. */
export function draftNote(draft: Draft): string | null {
  if (draft.line === null) {
    return `There is no line any more where you typed this. Copy your text if you need it, then choose ${CLOSE_TEXT}.`;
  }
  if (draft.now !== null && readDraft(draft).changed) {
    return (
      `This line reads differently now, so Enter does not save your text. ` +
      `Choose ${SAVE_OVER} to put it in the line, or press Esc to keep the line as it is.`
    );
  }
  if (!draft.back) return null;
  return `This is what you typed here before. Press Enter to save it, or choose ${START_OVER} to begin with the line as it is.`;
}

/** E on another line while one with unsaved text is open. */
export function otherDraftText(startMs: number): string {
  return `Your text for the line at ${formatClock(startMs)} is not saved yet. Press Enter there to save it, or Esc to leave it.`;
}

/** Split, Join, Move or Restore original text on a line that is in the edit box (`isEdited`), or on one that needs it. */
export function editedText(startMs: number): string {
  return (
    `The line at ${formatClock(startMs)} is being edited. ` +
    `Press Enter there to save your text, or Esc to leave it, then try again.`
  );
}

/** The answer to "check who this is": the name is right, or the speaker keeps the one without a person. */
export function checkedText(sp: { name: string; display_name: string | null }): string {
  return sp.display_name ? "The name is right" : `Leave as ${sp.name}`;
}

/** A speaker who is merged into `root`. If both have the same name, how long he talks tells which one is meant. */
export function mergedText(sp: { name: string; talk_ms: number }, root: string): string {
  const isOther = sp.name.toLowerCase() !== root.toLowerCase();
  return isOther ? sp.name : `another voice of ${root} (${formatClock(sp.talk_ms)})`;
}

const clip = (text: string) => (text.length > 120 ? `${text.slice(0, 120).trimEnd()}…` : text);

/** The question before a join that skips lines or changes who said something. */
export function joinDialog(
  line: Line,
  next: Line,
  between: readonly Line[],
): { title: string; message: string; confirmLabel: string } {
  const its = (l: Line) => `${l.speaker_name}'s line at ${formatClock(l.start_ms)}`;
  let message = `${its(next)}, “${clip(next.text)}”, becomes part of ${its(line)}.`;
  if (next.speaker_id !== line.speaker_id) message += ` Its words then count as said by ${line.speaker_name}.`;
  if (between.length === 1) message += ` ${its(between[0]!)} stays, after the joined one.`;
  if (between.length > 1) message += ` The ${between.length} lines between them stay, after the joined one.`;
  return { title: "Join these lines?", message, confirmLabel: "Join" };
}

/** The question before Restore original text changes `also` as well, because what was typed reaches into them. */
export function restoreDialog(line: Line, also: readonly Line[]): { title: string; message: string; confirmLabel: string } {
  const lines = also.map((l) => `${formatClock(l.start_ms)} ${l.speaker_name}: “${clip(l.text)}”`);
  const [these, all] = also.length === 1 ? ["this line", "Both"] : [`these ${also.length} lines`, `All ${also.length + 1}`];
  return {
    title: "Restore original text?",
    message:
      `What you typed at ${formatClock(line.start_ms)} reaches into ${these}, too:\n${lines.join("\n")}\n` +
      `${all} go back to the original text together. If they were one line before, they are one again. ` +
      `Afterwards, “${TYPE_AGAIN}” opens your words.`,
    confirmLabel: "Restore original text",
  };
}

/** A text that is not saved (`unsavedDrafts`). `hasLine` false: it is there, but no line to save it in. */
export interface UnsavedText {
  title: string;
  startMs: number;
  hasLine: boolean;
}

const placesOf = (texts: readonly UnsavedText[]) =>
  texts.map((t) => `"${titleOf(t.title)}" at ${formatClock(t.startMs)}`).join(", ");

const titleOf = (title: string) => title || "Untitled meeting";

/** A message about a meeting that is not on screen any more. */
export function inMeeting(title: string, text: string): string {
  return `"${titleOf(title)}": ${text}`;
}

/** Why an update or a move of the data folder waits: these texts, at least one, are not saved. */
export function unsavedText(texts: readonly UnsavedText[], then: "update" | "move"): string {
  const [what, are, it] = texts.length === 1 ? ["The text", "is", "it"] : ["The texts", "are", "them"];
  const how = texts.some((t) => t.hasLine)
    ? `Press Enter in the line to save ${it}, or Esc to leave ${it}`
    : `Copy ${it} if you need ${it}, then close ${it}`;
  const next = then === "update" ? "Then update." : "Then move the data folder.";
  return `${what} you typed in ${placesOf(texts)} ${are} not saved yet. ${how}. ${next}`;
}

/** The question before Diarist closes with these texts unsaved, at least one. `recording`: the title of the one that runs. */
export function closeDialog(
  texts: readonly UnsavedText[],
  recording: string | null = null,
): { title: string; message: string; confirmLabel: string } {
  const what = texts.length === 1 ? "The text you typed in" : "The texts you typed in";
  const lost = texts.length === 1 ? "is not saved yet and will be lost" : "are not saved yet and will be lost";
  const orphans = texts.filter((t) => !t.hasLine).length;
  let how = "To save, choose Cancel, then press Enter in the line.";
  if (orphans === texts.length) how = `To keep ${orphans === 1 ? "it" : "them"}, choose Cancel, then copy the text.`;
  else if (orphans > 0) how += " Where the line is gone, copy the text.";
  const ends =
    recording === null ? "" : `The recording "${titleOf(recording)}" ends, too; Diarist finishes it at its next start. `;
  return {
    title: "Close without saving?",
    message: `${what} ${placesOf(texts)} ${lost}. ${ends}${how}`,
    confirmLabel: "Close Diarist",
  };
}

/** The question when Diarist is quit while the data folder is being moved. */
export const QUIT_MOVE = {
  title: "Stop moving the data folder?",
  message:
    "The move is not finished. If you quit now, your data stays as it is in the old folder, and Diarist goes on using " +
    "it. The new folder keeps what was copied so far: for the next move, empty it or choose another empty one.",
  cancelLabel: "Keep moving",
  confirmLabel: "Quit",
};
