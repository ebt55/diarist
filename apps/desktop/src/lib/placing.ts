// Where a waiting correction goes (docs/plans/22, section 7, "Place here"):
// the user chooses it in the transcript, with the mouse or the keyboard. A
// text goes over some words of a line or between two of them, a split before
// a word, a move or a join takes a line. Free of Svelte and Tauri so `bun
// test` can run it (tests/placing.test.ts).
import type { ReviewItem } from "./generated/ReviewItem";
import type { SegmentId } from "./generated/SegmentId";
import type { Spot } from "./generated/Spot";
import type { Word } from "./generated/Word";

export interface PlaceMode {
  what: "words" | "cut" | "line";
  /** A spot between two words will do: there is text to put there. */
  gaps: boolean;
}

export function placeMode(item: ReviewItem): PlaceMode {
  if (item.mine !== null) return { what: "words", gaps: item.mine !== "" };
  return { what: item.kind === "split" ? "cut" : "line", gaps: false };
}

/** Words number `from` up to, not including, `to` of a line; the same number twice: the spot before that word. */
export interface Target {
  line: SegmentId;
  from: number;
  to: number;
  /** The word a selection began with. The other end moves. */
  anchor: number;
}

const at = (line: SegmentId, from: number, to = from + 1): Target => ({ line, from, to, anchor: from });

/** What is chosen first in a line whose words were not looked at. */
export function lineTarget(line: SegmentId): Target {
  return at(line, 0);
}

/** The words, or the spot, at the time the correction was made on. */
export function guessTarget(mode: PlaceMode, line: SegmentId, words: readonly Word[], item: ReviewItem): Target {
  // One that begins before the time and one that begins at it: the second.
  const isPast = (w: Word) => (w.start_ms + w.end_ms) / 2 < item.start_ms;
  const past = words.filter(isPast).length;
  const from = Math.min(past, Math.max(0, words.length - 1));
  if (mode.what !== "words") return at(line, mode.what === "cut" ? from : 0);
  // Words that were added replace none.
  if (item.old === "" && mode.gaps) return at(line, past, past);
  const said = words.filter((w) => !isPast(w) && w.start_ms < item.end_ms).length;
  return at(line, from, from + Math.max(1, said));
}

/** A drag from word `from` to word `to`, or a click on one. */
export function wordsTarget(line: SegmentId, from: number, to: number): Target {
  return { line, from: Math.min(from, to), to: Math.max(from, to) + 1, anchor: from };
}

export function gapTarget(line: SegmentId, n: number): Target {
  return at(line, n, n);
}

/**
 * A key that chooses within a line of `count` words; null: it does not. Left
 * and Right go from a word to the spot beside it to the next word, with Shift
 * they take more or fewer words.
 */
export function keyTarget(t: Target, key: string, shift: boolean, count: number, mode: PlaceMode): Target | null {
  const dir = { ArrowLeft: -1, ArrowRight: 1, Home: -1, End: 1 }[key];
  if (dir === undefined || mode.what === "line" || count === 0) return null;
  const isFar = key === "Home" || key === "End";
  const last = count - 1;
  const word = (n: number) => Math.max(0, Math.min(last, n));
  const isGap = t.from === t.to;
  if (mode.what === "cut") return at(t.line, isFar ? word(dir * count) : word(t.from + dir));
  if (shift) {
    // The first word beside a spot, else the end that is not the anchor.
    const anchor = isGap ? word(dir > 0 ? t.from : t.from - 1) : t.anchor;
    const end = t.from === t.anchor ? t.to - 1 : t.from;
    const head = isFar ? word(dir * count) : isGap ? anchor : word(end + dir);
    return wordsTarget(t.line, anchor, head);
  }
  if (isFar) return mode.gaps ? gapTarget(t.line, dir > 0 ? count : 0) : at(t.line, word(dir * count));
  if (isGap) return (dir > 0 ? t.from > last : t.from === 0) ? t : at(t.line, dir > 0 ? t.from : t.from - 1);
  if (mode.gaps) return gapTarget(t.line, dir > 0 ? t.to : t.from);
  return at(t.line, word(dir > 0 ? t.to : t.from - 1));
}

/** For the command. null: the words of the line are not here, or are others by now. */
export function spotOf(t: Target, words: readonly Word[] | undefined, mode: PlaceMode): Spot | null {
  // A line is taken whole, whatever the spot.
  if (mode.what === "line") return { after: null };
  if (!words?.length || t.to > words.length) return null;
  if (t.from === t.to) return { after: words[t.from - 1]?.id ?? null };
  return { words: { from: words[t.from]!.id, to: words[t.to - 1]!.id } };
}

/** How the line reads with `mine` there. */
export function readsThen(t: Target, words: readonly Word[], mine: string): { before: string; after: string } {
  const text = (part: readonly Word[]) => part.map((w, n) => (n > 0 ? (w.sep ?? " ") : "") + w.text).join("");
  const [before, after] = [text(words.slice(0, t.from)), text(words.slice(t.to))];
  return { before: before && mine ? `${before} ` : before, after: after && (mine || before) ? ` ${after}` : after };
}
