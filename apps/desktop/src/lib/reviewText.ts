// What Review says (docs/plans/22, section 7): what the user did, why it is
// listed, what the transcripts have there, and what each decision does. As in
// correctionText.ts: plain words, no names of our own things. Free of Svelte
// and Tauri so `bun test` can run it (tests/reviewText.test.ts).
import { formatClock } from "./format";
import type { Channel } from "./generated/Channel";
import type { EditKind } from "./generated/EditKind";
import type { Reason } from "./generated/Reason";
import type { ReviewItem } from "./generated/ReviewItem";
import type { UnresolvedName } from "./generated/UnresolvedName";
import type { Word } from "./generated/Word";
import type { PlaceMode, Target } from "./placing";
import { heardAt, type Decision, type Waiting } from "./review";

const NOT_FOUND = "Diarist is not sure where this belongs in the new transcript.";

/** `ReviewItem.reason`. */
const REASONS: Record<Reason, string> = {
  neighbours: NOT_FOUND,
  time: NOT_FOUND,
  context: NOT_FOUND,
  place: NOT_FOUND,
  legacy: NOT_FOUND,
  words: "The words you corrected are not in the new transcript.",
  ends: "The start and the end of this line are not in the new transcript.",
  second: "More than one place in the new transcript fits.",
  repeats: "A repeated word or phrase is there more often or less often than before.",
  speaker: "The new transcript has another speaker there.",
  none_there: "The new transcript has no words there.",
  new_speech: "The new transcript has more words there than the ones you corrected.",
  other_words: "The new transcript has a word there that you did not delete.",
  covered: "A newer correction of yours is at the same place.",
  text: "It is inside text you typed, and that text waits too.",
  speakers: "The two lines belong to different speakers there.",
  action: "Another part of the same correction waits.",
  wording: "The new transcript says something else here.",
  others: "Some words of this line now belong to other speakers.",
  lost: "Most words of this line are not in the new transcript.",
  gained: "The new transcript has several new words in this line.",
};

const CHANNELS: Record<Channel, string> = { mic: "the microphone", loopback: "the system audio", source: "the recording" };

/** Why it is listed. */
export function whyText(item: ReviewItem): string {
  if (item.state === "applied") {
    return `You deleted every word of ${CHANNELS[item.channel]}, so there is no line left to bring them back from.`;
  }
  return item.reason === null ? NOT_FOUND : REASONS[item.reason];
}

/** What the user did. */
export function didText(item: ReviewItem): string {
  const to = item.to ?? "another speaker";
  switch (item.kind) {
    case "text":
      if (item.mine === "") return "You deleted words";
      return item.old === "" ? "You added words" : "You changed the text";
    case "reassign":
      return `You moved this line to ${to}`;
    case "split":
      return item.to === null ? "You split this line" : `You split this line and moved the second part to ${to}`;
    case "join":
      return "You joined this line with the next one";
  }
}

/** What stands somewhere, with the words around it. */
export interface Reading {
  label: string;
  before: string;
  /** null: a cut, or where two lines were joined. */
  text: string | null;
  after: string;
}

/** The texts to compare, the user's first. */
export function readingsOf(item: ReviewItem): Reading[] {
  const { before, after, old, mine } = item;
  const now = item.new;
  if (item.state === "applied") return [{ label: "Deleted", before: "", text: old, after: "" }];
  if (mine !== null) {
    const all: Reading[] = [{ label: "Your text", before, text: mine, after }];
    if (now !== null) all.push({ label: "New transcript", before, text: now, after });
    // For one that waits it is what to look for.
    if (now === null) all.push({ label: "Earlier transcript", before, text: old, after });
    else if (old !== now) all.push({ label: "Earlier transcript", before: "", text: old, after: "" });
    return all;
  }
  if (old === "") return [{ label: item.kind === "join" ? "Joined" : "Cut", before, text: null, after }];
  const line: Reading = { label: "The line", before, text: now ?? old, after };
  return now === null || now === old ? [line] : [line, { label: "Earlier transcript", before: "", text: old, after: "" }];
}

/** The button of a decision. */
export function decisionText(decision: Decision, item: ReviewItem): string {
  switch (decision) {
    case "keep_mine":
      return "Keep mine";
    case "use_model":
      if (item.state === "applied") return "Bring the words back";
      return item.mine === null ? "Use the new speaker" : "Use the new text";
    case "place_here":
      return "Choose its place…";
    case "discard":
      return "Discard…";
  }
}

const COUNTED: Record<EditKind, [one: string, more: string]> = {
  split: ["a split", "splits"],
  join: ["a join", "joins"],
  text: ["a text", "texts"],
  reassign: ["a move", "moves"],
};

/** What is closed with it (`ReviewItem.closes`); null: nothing. `waits`: it waits, and so do they. */
function alsoText(closes: readonly EditKind[], waits: boolean): string | null {
  const kinds = [...new Set(closes)].map((kind) => {
    const n = closes.filter((k) => k === kind).length;
    return n === 1 ? COUNTED[kind][0] : `${n} ${COUNTED[kind][1]}`;
  });
  if (kinds.length === 0) return null;
  const all = kinds.join(" and ");
  const [wait, go] = closes.length === 1 ? ["waits", "goes"] : ["wait", "go"];
  return `${all.charAt(0).toUpperCase()}${all.slice(1)} of yours ${waits ? `${wait} inside it and ` : ""}${go} with it.`;
}

interface Question {
  title: string;
  message: string;
  confirmLabel: string;
  danger: boolean;
}

const clip = (text: string) => (text.length > 80 ? `${text.slice(0, 80).trimEnd()}…` : text);

/** The question before a decision; null: it is made at once. */
export function decisionDialog(decision: Decision, item: ReviewItem): Question | null {
  const also = alsoText(item.closes, decision === "discard");
  if (decision === "discard") {
    const what = item.mine ? `Your text “${clip(item.mine)}”` : "Your correction";
    const left = `${what} at ${formatClock(item.start_ms)} is not used, and Diarist does not ask about it again.`;
    return {
      title: "Discard this correction?",
      message: also ? `${left} ${also}` : left,
      confirmLabel: "Discard",
      danger: true,
    };
  }
  if (decision !== "use_model" || !also) return null;
  return {
    title: `${decisionText(decision, item)}?`,
    message: `Your text at ${formatClock(item.start_ms)} is taken out of the line. ${also}`,
    confirmLabel: decisionText(decision, item),
    danger: true,
  };
}

/** What to choose for one that waits. */
export function placeText(item: ReviewItem, mode: PlaceMode): string {
  if (mode.what === "cut") return "Choose the word the second part begins with.";
  if (item.kind === "join") return "Choose the first of the two lines. The next one is joined to it.";
  if (mode.what === "line") return `Choose the line that belongs to ${item.to ?? "the other speaker"}.`;
  return mode.gaps
    ? "Select the words that your text replaces, or a spot between two words to add it there."
    : "Select the words to delete.";
}

export const PLACE_KEYS: Record<PlaceMode["what"], string> = {
  words: "Drag over the words, or: ↑ ↓ line, ← → word, Shift ← → more words. Enter puts it there, Esc goes back.",
  cut: "Click a word, or: ↑ ↓ line, ← → word. Enter puts it there, Esc goes back.",
  line: "Click a line, or: ↑ ↓. Enter puts it there, Esc goes back.",
};

/** What is chosen now, for a screen reader: the marked words do not say it. */
export function chosenText(t: Target, words: readonly Word[]): string {
  const said = words.slice(t.from, t.to).map((w) => w.text);
  if (said.length > 0) return said.join(" ");
  const [before, after] = [words[t.from - 1], words[t.from]];
  if (before && after) return `Between “${before.text}” and “${after.text}”`;
  return before ? `After “${before.text}”` : after ? `Before “${after.text}”` : "";
}

/** There is no line it could go to. */
export function noPlaceText(item: ReviewItem): string {
  return `The new transcript has no line from ${CHANNELS[item.channel]}, so there is no place to choose. You can only discard this one.`;
}

export const PLACE_CHANGED = "The transcript changed while you were choosing. Choose the place again.";

// ---- names -----------------------------------------------------------------

export function nameText(n: UnresolvedName): { did: string; why: string } {
  const why = `Nobody in the new transcript is clearly ${n.name}`;
  return {
    did: `You named a speaker ${n.name}`,
    why:
      n.start_ms === null
        ? `${why}, and in the one before no words are left from ${n.name}, so there is nothing to play.`
        : `${why}. In the one before, ${n.name} spoke here.`,
  };
}

/** The button that takes the name off the list, also for later transcripts. */
export function dismissText(name: string): string {
  return `Do not ask about ${name} again`;
}

/** The question before a speaker who has a name gets another one. */
export function giveDialog(name: string, speaker: string): Question {
  return {
    title: `Is ${speaker} ${name}?`,
    message: `${speaker} has a name already. All of these lines will say ${name} instead.`,
    confirmLabel: `Yes, this is ${name}`,
    danger: false,
  };
}

// ---- around the panel --------------------------------------------------------

/** One of the list, to jump to. */
export function waitingText(w: Waiting): string {
  if (w.name) {
    const at = heardAt(w);
    return `${at ? `${formatClock(at.start_ms)} ` : ""}Who is ${w.name.name}?`;
  }
  const { mine, old, start_ms } = w.item;
  const text = clip(mine || old);
  return `${formatClock(start_ms)} ${didText(w.item)}${text ? `: “${text}”` : ""}`;
}

/** The end of "Exported to …". */
export function exportText(waiting: number): string {
  if (waiting === 0) return "";
  const what = waiting === 1 ? "1 thing is" : `${waiting} things are`;
  return `. ${what} still to review; the file shows what the screen shows`;
}
