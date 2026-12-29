// What waits for the user in a meeting (docs/plans/22, section 7), as one row
// of things that are shown one after the other: names nobody in the new
// transcript has, corrections that have no place in it, and corrections that
// count but should be looked at. What the panel says about them is in
// reviewText.ts, where a waiting one goes in placing.ts. Free of Svelte
// and Tauri so `bun test` can run it (tests/review.test.ts).
import type { Channel } from "./generated/Channel";
import type { ReviewItem } from "./generated/ReviewItem";
import type { ReviewList } from "./generated/ReviewList";
import type { SegmentId } from "./generated/SegmentId";
import type { UnresolvedName } from "./generated/UnresolvedName";

export type Waiting = { key: string } & ({ name: UnresolvedName; item: null } | { name: null; item: ReviewItem });

/**
 * Names first: with their person back, moved lines can find their place by
 * themselves. Then the corrections, as they were said.
 */
export function waitingOf(list: ReviewList): Waiting[] {
  const names = list.names.map((name): Waiting => ({ key: `name ${name.person}`, name, item: null }));
  const items = list.items.map((item): Waiting => ({ key: `edit ${item.edit}`, name: null, item }));
  items.sort((a, b) => (a.item?.start_ms ?? 0) - (b.item?.start_ms ?? 0));
  return [...names, ...items];
}

/** Where it is in the recording; null: a name of somebody who ended without any words. */
export function heardAt(w: Waiting): { start_ms: number; end_ms: number; channel: Channel } | null {
  const { start_ms, end_ms, channel } = w.name ? w.name : w.item;
  return start_ms === null || end_ms === null ? null : { start_ms, end_ms, channel };
}

/**
 * Which one is shown once the list was read again: the same if it still
 * waits, else the next one that does, else the last before it. null: none
 * waits any more.
 */
export function stillWaiting(before: readonly Waiting[], after: readonly Waiting[], key: string | null): string | null {
  const keys = new Set(after.map((w) => w.key));
  const n = Math.max(0, before.findIndex((w) => w.key === key));
  const isLeft = (w: Waiting) => keys.has(w.key);
  const next = before.slice(n).find(isLeft) ?? before.slice(0, n).reverse().find(isLeft) ?? after[0];
  return next?.key ?? null;
}

/** The lines on screen with a correction to look at, and its key. */
export function marksOf(waiting: readonly Waiting[]): Map<SegmentId, string> {
  const marks = new Map<SegmentId, string>();
  for (const { key, item } of waiting) {
    if (item?.state === "check" && item.line !== null && !marks.has(item.line)) marks.set(item.line, key);
  }
  return marks;
}

export type Decision = "keep_mine" | "use_model" | "place_here" | "discard";

/** What the store takes for an answer; anything else is refused. */
export function decisionsFor(item: ReviewItem): Decision[] {
  switch (item.state) {
    case "check":
      return ["keep_mine", "use_model"];
    case "unplaced":
      return ["place_here", "discard"];
    // A deletion that left its channel without a line to restore it from.
    case "applied":
      return ["use_model"];
    case "undone":
      return [];
  }
}
