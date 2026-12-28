// `bun test` (apps/desktop): whether a command still means what the user saw when he gave it.
import { describe, expect, test } from "bun:test";
import type { ReviewList } from "../src/lib/generated/ReviewList";
import { isSameJoin, isStillSo, planJoin, type JoinedLines } from "../src/lib/turn";
import { REV, RUN, line, shown } from "./transcriptFixtures";

describe("still so", () => {
  const seen = line(2, 1);

  test("a line that reads the same, whoever said it by now", () => {
    expect(isStillSo({ line: seen }, shown())).toBe(true);
    const moved = [line(1, 0), line(2, 1, { speaker_id: 3, end_ms: 40_000 })];
    expect(isStillSo({ line: seen }, shown({ rev: REV + 1, lines: moved }))).toBe(true);
  });

  test("not one with other words, nor one that is gone", () => {
    const joined = shown({ lines: [line(2, 0, { text: "text of 2 text of 3" })] });
    expect(isStillSo({ line: seen }, joined)).toBe(false);
    expect(isStillSo({ line: seen }, shown({ lines: [line(1, 0)] }))).toBe(false);
  });

  test("Review: a list of just these lines", () => {
    const list: ReviewList = { run_id: RUN, rev: REV, items: [], names: [] };
    expect(isStillSo({ list }, shown())).toBe(true);
    // Also when the list is the newer one.
    for (const rev of [REV - 1, REV + 1]) expect(isStillSo({ list: { ...list, rev } }, shown())).toBe(false);
    expect(isStillSo({ list }, shown({ runId: RUN + 1 }))).toBe(false);
  });
});

describe("Join", () => {
  const mic = { channel: "mic", speaker_id: 9 } as const;

  test("the next line by the same speaker: at once", () => {
    expect(planJoin(shown(), 2)).toMatchObject({ kind: "plain", line: { id: 2 }, next: { id: 3 }, between: [] });
  });

  test("over a line of the other channel, or to somebody else: the user sees it first", () => {
    const over = shown({ lines: [line(1, 0), line(2, 1, mic), line(3, 2)] });
    expect(planJoin(over, 1)).toMatchObject({ kind: "ask", next: { id: 3 }, between: [{ id: 2 }] });
    const other = shown({ lines: [line(1, 0), line(2, 1, { speaker_id: 3 })] });
    expect(planJoin(other, 1)).toMatchObject({ kind: "ask", next: { id: 2 }, between: [] });
  });

  test("no later line on its channel, unless the rest is still on its way", () => {
    expect(planJoin(shown(), 4).kind).toBe("none");
    expect(planJoin(shown({ complete: false }), 4).kind).toBe("loading");
    expect(planJoin(shown(), 77).kind).toBe("gone");
    expect(planJoin(null, 1).kind).toBe("gone");
  });

  test("a yes counts for the lines in the question", () => {
    const start = shown({ lines: [line(1, 0), line(2, 1, mic), line(3, 2)] });
    const asked = planJoin(start, 1) as { kind: "ask" } & JoinedLines;
    const now = (over: Partial<ReturnType<typeof line>>, id: number) =>
      planJoin({ ...start, lines: start.lines.map((l) => (l.id === id ? { ...l, ...over } : l)) }, 1);
    expect(isSameJoin(asked, now({}, 3))).toBe(true);
    // Only the line in between: it stays where it is.
    expect(isSameJoin(asked, now({ text: "hm" }, 2))).toBe(true);
    expect(isSameJoin(asked, now({ text: "other words" }, 3))).toBe(false);
    expect(isSameJoin(asked, now({ speaker_id: 4 }, 1))).toBe(false);
    expect(isSameJoin(asked, planJoin({ ...start, lines: [line(1, 0), line(3, 1)] }, 1))).toBe(false);
    expect(isSameJoin(asked, planJoin(null, 1))).toBe(false);
  });
});
