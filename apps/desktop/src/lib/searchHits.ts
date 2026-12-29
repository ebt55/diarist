// An open search is asked again whenever its hits can have changed
// (Library.svelte), and the user is left where he is. Free of Svelte and Tauri
// so `bun test` can run it (tests/searchHits.test.ts).
import type { SearchHit } from "./generated/SearchHit";

/** Where the line of a hit is in another answer; in another transcript of the meeting, the one at the same time. -1: gone. */
function find(hit: SearchHit | undefined, list: readonly SearchHit[]): number {
  const own = (is: (h: SearchHit) => boolean) => list.findIndex((h) => h.meeting_id === hit?.meeting_id && is(h));
  const line = own((h) => h.segment_id === hit?.segment_id);
  return line >= 0 ? line : own((h) => h.start_ms === hit?.start_ms);
}

/** Where the cursor goes that was on hit `at`. If that line is gone, it keeps its place in the list. */
export function sameHit(before: readonly SearchHit[], at: number, now: readonly SearchHit[]): number {
  const i = find(before[at], now);
  return i >= 0 ? i : Math.max(0, Math.min(at, now.length - 1));
}

/**
 * The hits of `now`, but those that were there in the order they had. A
 * corrected line ranks differently, and who goes through the hits one by one
 * would miss some. New ones come last.
 */
export function inOldOrder(before: readonly SearchHit[], now: readonly SearchHit[]): SearchHit[] {
  return now
    .map((hit) => {
      const n = find(hit, before);
      return { hit, place: n < 0 ? before.length : n };
    })
    .sort((a, b) => a.place - b.place)
    .map((h) => h.hit);
}
