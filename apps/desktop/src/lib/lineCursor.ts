// Where the cursor is after the lines changed (docs/plans/22, section 8). It
// is kept as the id of a line, not as its number: a line joined or split above
// it does not move it to another line. When its line is gone, it goes to the
// line that has its place in time, on the same recorded channel. Also which
// line plays, and which one Join takes. Free of Svelte and Tauri so `bun test`
// can run it (tests/lineCursor.test.ts).
import type { Channel } from "./generated/Channel";
import type { SegmentId } from "./generated/SegmentId";

interface Span {
  start_ms: number;
  end_ms: number;
}

interface CursorLine extends Span {
  id: SegmentId;
  channel: Channel;
}

/** The time two stretches share; below 0: how far apart they are. */
export function sharedMs(a: Span, b: Span): number {
  return Math.min(a.end_ms, b.end_ms) - Math.max(a.start_ms, b.start_ms);
}

/**
 * The line that shares the most time with `at`, else the nearest one: of its
 * channel, or of any if that has no line (or is null: a search hit). Of equal
 * ones the later, so a moment where one line ends and the next starts is the
 * next one's.
 */
export function lineNear<L extends CursorLine>(
  lines: readonly L[],
  at: Span & { channel: Channel | null },
): L | null {
  const own = lines.filter((l) => l.channel === at.channel);
  let best: L | null = null;
  let most = -Infinity;
  for (const line of own.length > 0 ? own : lines) {
    const shared = sharedMs(line, at);
    if (shared >= most) [best, most] = [line, shared];
  }
  return best;
}

/**
 * The number of the line that plays at `ms`, -1 for none: of those that are
 * not over yet the last one that started. A joined line goes on while others
 * come and go inside it. In a pause the last line stays for a moment.
 */
export function playingLine(lines: readonly Span[], ms: number): number {
  let last = -1;
  let lo = 0;
  let hi = lines.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (lines[mid]!.start_ms <= ms) {
      last = mid;
      lo = mid + 1;
    } else hi = mid - 1;
  }
  for (let i = last; i >= 0; i--) if (ms < lines[i]!.end_ms) return i;
  return last >= 0 && ms < lines[last]!.end_ms + 300 ? last : -1;
}

/** The number of the line that Join puts to line `n`: the next one on its recorded channel; -1: none. */
export function joinsWith(lines: readonly CursorLine[], n: number): number {
  const channel = lines[n]?.channel;
  return lines.findIndex((l, i) => i > n && l.channel === channel);
}

/** The line of the cursor once `before` became `after`; null: there is none. */
export function cursorAfter(
  before: readonly CursorLine[],
  after: readonly CursorLine[],
  cursor: SegmentId,
): SegmentId | null {
  if (after.some((l) => l.id === cursor)) return cursor;
  const was = before.find((l) => l.id === cursor);
  return (was && lineNear(after, was)?.id) ?? null;
}
