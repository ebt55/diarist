// `bun test` (apps/desktop): the list and the cursor when the same search is asked again.
import { describe, expect, test } from "bun:test";
import type { SearchHit } from "../src/lib/generated/SearchHit";
import { inOldOrder, sameHit } from "../src/lib/searchHits";

const hit = (meeting_id: number, segment_id: number, start_ms = segment_id * 1_000): SearchHit => ({
  meeting_id,
  meeting_title: "Standup",
  meeting_started_at: 0,
  segment_id,
  start_ms,
  speaker_name: "Dana",
  snippet: [],
});

describe("sameHit", () => {
  const was = [hit(1, 10), hit(1, 11), hit(2, 20), hit(3, 30)];

  test("the same line, wherever it is now", () => {
    expect(sameHit(was, 2, was)).toBe(2);
    expect(sameHit(was, 2, [hit(2, 20)])).toBe(0);
    expect(sameHit(was, 1, [hit(3, 30), hit(2, 20), hit(1, 11, 99_000)])).toBe(2);
  });

  test("another transcript of the meeting: the line at the same time", () => {
    expect(sameHit(was, 2, [hit(1, 10), hit(3, 41, 20_000), hit(2, 42, 20_000)])).toBe(2);
    // The number of the line is another one's now, in another meeting.
    expect(sameHit(was, 2, [hit(1, 20), hit(2, 42, 20_000)])).toBe(1);
  });

  test("it is gone: the place in the list, or the last one", () => {
    expect(sameHit(was, 1, [hit(1, 10), hit(2, 20), hit(3, 30)])).toBe(1);
    expect(sameHit(was, 3, [hit(1, 10), hit(1, 11)])).toBe(1);
    expect(sameHit(was, 3, [])).toBe(0);
    expect(sameHit([], 0, was)).toBe(0);
  });
});

describe("inOldOrder", () => {
  const was = [hit(1, 10), hit(1, 11), hit(2, 20), hit(3, 30)];

  test("a line that ranks differently now stays where it was", () => {
    expect(inOldOrder(was, [was[2]!, was[0]!, was[3]!, was[1]!])).toEqual(was);
    // The hits are the new ones, with what they say now.
    const now = [hit(3, 30, 31_000), hit(1, 10)];
    expect(inOldOrder(was, now)).toEqual([now[1]!, now[0]!]);
  });

  test("new ones come after them, in the order they were found", () => {
    const [a, b] = [hit(4, 41), hit(4, 40)];
    expect(inOldOrder(was, [a, was[3]!, b, was[0]!])).toEqual([was[0]!, was[3]!, a, b]);
    expect(inOldOrder([], [a, b])).toEqual([a, b]);
    expect(inOldOrder(was, [])).toEqual([]);
  });

  test("another transcript of the meeting: the lines at the same time", () => {
    const now = [hit(2, 42, 20_000), hit(1, 51, 11_000), hit(1, 50, 10_000)];
    expect(inOldOrder(was, now)).toEqual([now[2]!, now[1]!, now[0]!]);
    // The same time or the same number in another meeting is not the same line.
    expect(inOldOrder(was, [hit(5, 10, 10_000), hit(3, 30)]).map((h) => h.meeting_id)).toEqual([3, 5]);
  });

  test("two hits at one time (both channels) are both kept", () => {
    const now = [hit(1, 60, 10_000), hit(1, 61, 10_000), hit(2, 20)];
    expect(inOldOrder(was, now)).toEqual(now);
  });
});
