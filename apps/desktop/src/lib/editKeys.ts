// What a key does for corrections by hand (docs/plans/22, section 8): E edits
// the selected line, S splits it, Shift+J joins it with the next one, Ctrl+Z
// takes the last correction back, and in the edit box Enter saves and Esc
// leaves. F8 plays or pauses, also while typing. Every other key is not
// decided here (null) and means what it always did; from the edit box that is
// only Ctrl+., which stops a recording. Ask this first: with Caps Lock on,
// Shift+J arrives as "j", which is "next line" to the list. Free of Svelte and
// Tauri so `bun test` can run it (tests/editKeys.test.ts).

export type EditKeyAction =
  | "edit"
  | "split"
  | "join"
  | "undo"
  | "save"
  | "leave"
  | "play"
  /** The edit box's own: keep it from the app's handlers, leave its default. */
  | "text"
  /** Nobody's: keep it from the app's handlers and prevent its default. */
  | "block";

export type KeyFocus =
  /** The list of lines. */
  | "transcript"
  /** The edit box of a line. */
  | "editor"
  /** Any other text field (`isTyping`). */
  | "field"
  /** Something else in the meeting view, the hits of a search, or nothing at all. */
  | "meeting"
  /** The meeting list, Settings, ... */
  | "elsewhere";

export interface KeyContext {
  focus: KeyFocus;
  /** A menu or dialog is open, or a speaker is being renamed: the keys are theirs. */
  overlay: boolean;
  /** This meeting is recording: its lines are not finished. */
  recording: boolean;
  /**
   * The cursor is on a line. Also while the meeting is finalized: the key then
   * gets an answer that says why not, instead of doing nothing.
   */
  line: boolean;
  /** The edit box just opened and no new key was pressed in it: the one that opened it may still be down. */
  opening: boolean;
}

type KeyEvent = Pick<
  KeyboardEvent,
  "key" | "code" | "keyCode" | "ctrlKey" | "shiftKey" | "altKey" | "metaKey" | "repeat" | "isComposing"
>;

/**
 * The letter of a chord with Ctrl. A keyboard for another alphabet types "с"
 * with the C key, and Ctrl with it copies all the same. Not `code` for all of
 * them: on a French or German keyboard it names another key's letter.
 */
function chordLetter(e: KeyEvent): string {
  const isForeign = /^[^\x00-\x7f]$/u.test(e.key) && !/^\p{Script=Latin}$/u.test(e.key);
  const latin = isForeign ? /^Key([A-Z])$/.exec(e.code)?.[1] : undefined;
  return (latin ?? e.key).toLowerCase();
}

/** What reloads the page in the WebView. Not with Alt: Ctrl with Alt is AltGr, which types a character. */
export function isReloadKey(e: KeyEvent): boolean {
  return e.key === "F5" || ((e.ctrlKey || e.metaKey) && !e.altKey && chordLetter(e) === "r");
}

/** A letter without Ctrl or Alt: while a place is chosen in the transcript none of them is a shortcut. */
export function isPlainLetter(e: Pick<KeyEvent, "key" | "ctrlKey" | "altKey" | "metaKey">): boolean {
  return /^\p{L}$/u.test(e.key) && !e.ctrlKey && !e.altKey && !e.metaKey;
}

export function editKey(e: KeyEvent, ctx: KeyContext): EditKeyAction | null {
  if (ctx.overlay) return null;
  // Enter and Esc of an input method choose or drop its suggestion.
  const composing = e.isComposing || e.keyCode === 229;
  if (ctx.focus === "editor") return composing ? "text" : editorKey(e, ctx.opening);
  if (composing || ctx.recording) return null;
  const action = lineKey(e, ctx);
  // Not null: a held Shift+J must not go on as "next line".
  return action !== null && e.repeat ? "block" : action;
}

function lineKey(e: KeyEvent, ctx: KeyContext): EditKeyAction | null {
  if (e.key === "F8" && !e.ctrlKey && !e.altKey && !e.metaKey) return "play";
  if (ctx.focus === "field" || ctx.focus === "elsewhere" || e.altKey || e.metaKey) return null;
  // Also with nothing to undo: then that is said.
  if (e.ctrlKey) return chordLetter(e) === "z" && !e.shiftKey ? "undo" : null;
  if (ctx.focus !== "transcript" || !ctx.line) return null;
  const key = e.key.toLowerCase();
  if (key === "e") return "edit";
  if (key === "s") return "split";
  return key === "j" && e.shiftKey ? "join" : null;
}

/** Find next, reload and caret browsing: the WebView's, and a reload would lose the text. */
const WEBVIEW_KEYS = ["F3", "F5", "F7"];

function editorKey(e: KeyEvent, opening: boolean): EditKeyAction | null {
  if (e.repeat && opening) return "block";
  if (e.key === "Enter") return e.repeat ? "block" : "save";
  if (e.key === "Escape") return e.repeat ? "block" : "leave";
  if (e.key === "F8") return e.repeat ? "block" : "play";
  if (WEBVIEW_KEYS.includes(e.key)) return "block";
  // Ctrl with a character is the app's or the WebView's, but for select all,
  // the clipboard, undo and redo. Ctrl with Alt is AltGr, which types one.
  const chord = (e.ctrlKey || e.metaKey) && !e.altKey && e.key.length === 1;
  if (!chord || "acvxyz".includes(chordLetter(e))) return "text";
  return e.key === "." && !e.shiftKey ? null : "block";
}
