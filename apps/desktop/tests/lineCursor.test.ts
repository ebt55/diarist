// `bun test` (apps/desktop): the cursor stays on its line, whatever happens to the lines.
import { describe, expect, test } from "bun:test";
import { cursorAfter, joinsWith, lineNear, playingLine } from "../src/lib/lineCursor";
import { takeAnswer } from "../src/lib/transcript";
import { applied, at, line, lines, shown } from "./transcriptFixtures";

describe("the cursor", () => {
  const before = lines(1, 2, 3, 4);

  test("stays on a line that was changed", () => {
    expect(cursorAfter(before, [before[0]!, line(2, 1, { text: "typed" })], 2)).toBe(2);
  });

  test("a join above it: another number, the same line", () => {
    const start = shown();
    const answer = applied({ lines: [line(1, 0, { end_ms: 18_000 })], removed: [2], shifted: [{ from: 2, to: 4, by: -1 }] });
    const { shown: after } = takeAnswer(start, at(start), answer);
    expect(cursorAfter(start.lines, after.lines, 4)).toBe(4);
    expect(after.lines.findIndex((l) => l.id === 4)).toBe(2);
    // Line 2 is in line 1 now.
    expect(cursorAfter(start.lines, after.lines, 2)).toBe(1);
  });

  test("lines added above it", () => {
    expect(cursorAfter(before, [line(8, 0), line(9, 1), ...before], 3)).toBe(3);
  });

  test("its line was joined into another: that one", () => {
    const joined = line(1, 0, { end_ms: 28_000 });
    const other = line(2, 1, { channel: "mic" });
    const was = [before[0]!, other, before[2]!, before[3]!];
    // Line 2 stands between them, but was recorded on the other channel.
    expect(cursorAfter(was, [joined, other, before[3]!], 3)).toBe(1);
  });

  test("its line was removed: the nearest one", () => {
    // Line 3 ran from 20 to 28 s. Line 2 ends 2 s before it, line 4 starts 2 s after: the later one.
    expect(cursorAfter(before, [before[0]!, before[1]!, before[3]!], 3)).toBe(4);
    expect(cursorAfter(before, before.slice(0, 2), 4)).toBe(2);
    expect(cursorAfter(before, [], 4)).toBeNull();
  });

  test("what the other channel recorded at the same time is not it", () => {
    const meanwhile = line(7, 2, { channel: "mic" });
    expect(cursorAfter(before, [before[0]!, meanwhile, before[3]!], 3)).toBe(4);
  });

  test("another transcript, with other ids and other cuts", () => {
    const after = [
      line(21, 0, { start_ms: 200, end_ms: 9_500 }),
      line(22, 1, { start_ms: 9_900, end_ms: 21_000 }),
      line(23, 2, { start_ms: 21_100, end_ms: 40_000 }),
    ];
    expect(cursorAfter(before, after, 1)).toBe(21);
    expect(cursorAfter(before, after, 2)).toBe(22);
    // One second of it is in line 22, the rest in line 23.
    expect(cursorAfter(before, after, 3)).toBe(23);
  });

  test("a line nobody knows", () => {
    expect(cursorAfter(before, before, 99)).toBeNull();
  });
});

describe("the line at a time", () => {
  test("a search hit whose line is gone: the line that has its time, on either channel", () => {
    const after = [line(1, 0, { end_ms: 28_000 }), line(2, 1, { channel: "mic" }), line(4, 3)];
    const hit = (ms: number) => lineNear(after, { start_ms: ms, end_ms: ms, channel: null })?.id;
    expect([hit(3_000), hit(12_000), hit(20_000), hit(29_500), hit(99_000)]).toEqual([1, 2, 1, 4, 4]);
  });

  test("of two that touch, the one that starts there", () => {
    const after = [line(1, 0, { end_ms: 10_000 }), line(2, 1)];
    expect(lineNear(after, { start_ms: 10_000, end_ms: 10_000, channel: null })?.id).toBe(2);
  });

  test("any channel, if its own has no line", () => {
    expect(lineNear(lines(1, 2), { start_ms: 12_000, end_ms: 13_000, channel: "mic" })?.id).toBe(2);
    expect(lineNear([], { start_ms: 0, end_ms: 0, channel: "mic" })).toBeNull();
  });
});

describe("the line that plays", () => {
  test("lines one after the other, and the pause between them", () => {
    const l = lines(1, 2, 3);
    // Each is said for 8 s and starts 10 s after the one before.
    expect([0, 7_999, 10_000, 28_100].map((ms) => playingLine(l, ms))).toEqual([0, 0, 1, 2]);
    expect([8_299, 8_300, 9_999].map((ms) => playingLine(l, ms))).toEqual([0, -1, -1]);
    expect(playingLine([line(1, 1)], 500)).toBe(-1);
    expect(playingLine([], 0)).toBe(-1);
  });

  test("a joined line goes on after the ones inside it", () => {
    const l = [line(1, 0, { end_ms: 28_000 }), line(2, 1, { channel: "mic", end_ms: 12_000 }), line(4, 3)];
    expect([5_000, 11_000, 12_100, 27_000, 28_100, 31_000].map((ms) => playingLine(l, ms))).toEqual([0, 1, 0, 0, -1, 2]);
  });
});

describe("the line Join takes", () => {
  test("the next one on the same channel, over the others", () => {
    const l = [line(1, 0), line(2, 1, { channel: "mic" }), line(3, 2), line(4, 3, { channel: "mic" })];
    expect([0, 1, 2, 3].map((n) => joinsWith(l, n))).toEqual([2, 3, -1, -1]);
  });
});
