// What the dialogs of a line decide (LineDialog.svelte): where a split cuts,
// whom a number key chooses, and the correction that is sent. Free of Svelte
// and Tauri so `bun test` can run it (tests/lineDialog.test.ts).
import type { Correction } from "./generated/Correction";
import type { MoveTarget } from "./generated/MoveTarget";
import type { SpeakerId } from "./generated/SpeakerId";
import type { SpeakerView } from "./generated/SpeakerView";
import type { Word } from "./generated/Word";
import type { Line } from "./transcript";

/** The word a line can be split at when `word` was clicked: not before its first one. */
export function splitWord(words: readonly Word[] | undefined, word: Word | null): Word | null {
  return word && words?.[0]?.id !== word.id ? word : null;
}

/**
 * The number of the word the second part begins with: `at` (the playhead or a
 * click), else the middle. The first word is where a click on the time puts
 * the playhead, so it says nothing about the cut.
 */
export function cutAt(words: readonly Word[], at: Word | null): number {
  const n = at ? words.findIndex((w) => w.id === at.id) : 0;
  return n > 0 ? n : words.length >> 1;
}

/** Keys 1 to 9, as on the list: only the first `numbered` speakers have one. */
export function speakerOfKey(speakers: readonly SpeakerView[], numbered: number, key: string): SpeakerView | null {
  const n = /^[1-9]$/.test(key) ? Number(key) - 1 : -1;
  return (n < numbered ? speakers[n] : undefined) ?? null;
}

/** `before`: the word the second part begins with, for a split. */
export function lineChange(line: Line, who: SpeakerId | "new", name: string, before?: Word): Correction {
  const to: MoveTarget = who === "new" ? { new: { name: name.trim() || null } } : { speaker: who };
  if (!before) return { type: "move", line: line.id, to };
  // Both parts by the same speaker: only split, and no "Both parts would belong to the same speaker".
  return { type: "split", line: line.id, before: before.id, to: who === line.speaker_id ? null : to };
}
