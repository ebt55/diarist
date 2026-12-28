// `bun test` (apps/desktop): the order of what waits, which one comes next, and the marks in the transcript.
import { describe, expect, test } from "bun:test";
import type { ReviewList } from "../src/lib/generated/ReviewList";
import type { UnresolvedName } from "../src/lib/generated/UnresolvedName";
import { decisionsFor, heardAt, marksOf, stillWaiting, waitingOf } from "../src/lib/review";
import { REV, RUN, reviewItem } from "./transcriptFixtures";

const list = (over: Partial<ReviewList>): ReviewList => ({ run_id: RUN, rev: REV, items: [], names: [], ...over });
const name = (person: number, start_ms = 0) =>
  ({ person, name: "Anna", channel: "loopback", start_ms, end_ms: start_ms + 1_000 }) as const;
const edits = (...ids: number[]) => waitingOf(list({ items: ids.map((edit) => reviewItem({ edit, start_ms: edit * 1_000 })) }));

test("names first, then the corrections as they were said", () => {
  const items = [reviewItem({ edit: 1, start_ms: 9_000 }), reviewItem({ edit: 2, start_ms: 3_000 })];
  const all = waitingOf(list({ items, names: [name(7, 50_000), name(8)] }));
  // Two people with one name stay two.
  expect(all.map((w) => w.key)).toEqual(["name 7", "name 8", "edit 2", "edit 1"]);
  // A person and a correction can have the same number.
  expect(waitingOf(list({ items: [reviewItem({ edit: 7 })], names: [name(7)] })).map((w) => w.key)).toEqual(["name 7", "edit 7"]);
});

test("somebody who ended without any words is nowhere in the recording", () => {
  const silent = { ...name(9), start_ms: null, end_ms: null } as unknown as UnresolvedName;
  const all = waitingOf(list({ items: [reviewItem({ edit: 1, start_ms: 0, end_ms: 500 })], names: [silent, name(8)] }));
  expect(all.map((w) => w.key)).toEqual(["name 9", "name 8", "edit 1"]);
  // 0:00 is a time.
  expect(all.map((w) => heardAt(w)?.start_ms ?? null)).toEqual([null, 0, 0]);
});

describe("which one is shown after a change", () => {
  const before = edits(1, 2, 3, 4);

  test("the same one while it waits, wherever it is now", () => {
    expect(stillWaiting(before, edits(2, 3), "edit 3")).toBe("edit 3");
    expect(stillWaiting(before, edits(0, 1, 2, 3, 4), "edit 2")).toBe("edit 2");
  });

  test("the next, also when others went with it", () => {
    expect(stillWaiting(before, edits(1, 3, 4), "edit 2")).toBe("edit 3");
    expect(stillWaiting(before, edits(1, 4), "edit 2")).toBe("edit 4");
  });

  test("after the last one the one before it, and none at the end", () => {
    expect(stillWaiting(before, edits(1, 2, 3), "edit 4")).toBe("edit 3");
    expect(stillWaiting(before, edits(1), "edit 4")).toBe("edit 1");
    expect(stillWaiting(before, [], "edit 4")).toBeNull();
  });

  test("the first when there was none, or all are others", () => {
    expect(stillWaiting([], before, null)).toBe("edit 1");
    expect(stillWaiting(before, edits(8, 9), "edit 2")).toBe("edit 8");
  });
});

test("only corrections to check mark their line, the first of two on it", () => {
  const items = [
    reviewItem({ edit: 1, state: "check", line: 5, start_ms: 2_000 }),
    reviewItem({ edit: 2, state: "check", line: 5, start_ms: 1_000 }),
    reviewItem({ edit: 3, state: "unplaced", line: null }),
    reviewItem({ edit: 4, state: "check", line: null }),
    reviewItem({ edit: 5, state: "applied", line: 6 }),
  ];
  expect([...marksOf(waitingOf(list({ items, names: [name(1)] })))]).toEqual([[5, "edit 2"]]);
});

test("each state has the decisions the store takes", () => {
  expect(decisionsFor(reviewItem({ state: "check" }))).toEqual(["keep_mine", "use_model"]);
  expect(decisionsFor(reviewItem({ state: "unplaced" }))).toEqual(["place_here", "discard"]);
  expect(decisionsFor(reviewItem({ state: "applied" }))).toEqual(["use_model"]);
  expect(decisionsFor(reviewItem({ state: "undone" }))).toEqual([]);
});
