// Changes wait for each other (corrector.ts), so the lines can be others when
// the turn of one comes. Here is what is asked then: is it still what the user
// saw when he gave the command? If not, nothing is sent; the store could not
// tell, because the command would name the state of now. Join is planned anew
// instead: pressed twice, it joins the next line and then the one after. Free
// of Svelte and Tauri so `bun test` can run it (tests/turn.test.ts).
import type { ReviewList } from "./generated/ReviewList";
import type { SegmentId } from "./generated/SegmentId";
import { joinsWith } from "./lineCursor";
import type { Line, Shown } from "./transcript";

/** What a command was given on. */
export interface Seen {
  /** The line it is about. */
  line?: Line;
  /** The list in Review it decides something of. */
  list?: ReviewList;
}

/** Another speaker or other times do not matter: a line counts as its words. */
export function isStillSo(seen: Seen, now: Shown): boolean {
  const { line, list } = seen;
  if (line && now.lines.find((l) => l.id === line.id)?.text !== line.text) return false;
  return !list || (list.run_id === now.runId && list.rev === now.rev);
}

export interface JoinedLines {
  line: Line;
  next: Line;
  /** Of the other channel; they stay, after the joined line. */
  between: readonly Line[];
}

export type JoinPlan =
  /** The line is gone, or the last of its channel; `loading`: of those that are here. */
  | { kind: "gone" | "none" | "loading" }
  /** `ask`: it skips lines or changes who said something, so the user sees it first. */
  | ({ kind: "plain" | "ask" } & JoinedLines);

export function planJoin(now: Shown | null, id: SegmentId): JoinPlan {
  const lines = now?.lines ?? [];
  const n = lines.findIndex((l) => l.id === id);
  const line = lines[n];
  if (!line) return { kind: "gone" };
  const m = joinsWith(lines, n);
  const next = lines[m];
  if (!next) return { kind: now?.complete ? "none" : "loading" };
  const between = lines.slice(n + 1, m);
  const isPlain = between.length === 0 && next.speaker_id === line.speaker_id;
  return { kind: isPlain ? "plain" : "ask", line, next, between };
}

/** The last line of the whole transcript. An import has one channel, so there only this one has none after it. */
export function isLastLine(now: Shown | null, id: SegmentId): boolean {
  return !!now?.complete && now.lines.at(-1)?.id === id;
}

/** Whether a plan is still the one the user said yes to. */
export function isSameJoin(asked: JoinedLines, now: JoinPlan): boolean {
  if (!("next" in now)) return false;
  const isSame = (a: Line, b: Line) => a.id === b.id && a.text === b.text && a.speaker_id === b.speaker_id;
  return isSame(asked.line, now.line) && isSame(asked.next, now.next) && asked.between.length === now.between.length;
}
