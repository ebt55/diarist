// `bun test` (apps/desktop): the answer to a correction goes into the lines on screen.
import { describe, expect, test } from "bun:test";
import type { SegmentView } from "../src/lib/generated/SegmentView";
import type { SeqShift } from "../src/lib/generated/SeqShift";
import { show, shownAt, takeAnswer, withWords, type Line, type Shown } from "../src/lib/transcript";
import { MEETING, REV, RUN, applied, at, line, lines, shown, speaker, word } from "./transcriptFixtures";

const ids = (s: Shown): number[] => s.lines.map((l) => l.id);

describe("an answer that follows", () => {
  test("a changed line is replaced, the others stay the same objects", () => {
    const before = shown();
    const edited = line(2, 1, { text: "we meet on Monday" });
    const { shown: after, load } = takeAnswer(before, at(before), applied({ lines: [edited] }));
    expect(load).toBe(false);
    expect(after.rev).toBe(REV + 1);
    expect(after.lines[1]).toBe(edited);
    for (const n of [0, 2, 3]) expect(after.lines[n]).toBe(before.lines[n]!);
    expect(ids(before)).toEqual([1, 2, 3, 4]);
    expect(before.lines[1]!.text).toBe("text of 2");
  });

  test("a join takes a line away, also over one of the other channel", () => {
    // 1 and 3 become one; 2 was said meanwhile, 4 moves up.
    const before = shown();
    const joined = line(1, 0, { end_ms: 28_000, text: "text of 1 text of 3" });
    const answer = applied({ lines: [joined], removed: [3], shifted: [{ from: 3, to: 4, by: -1 }], undo: "Undo join" });
    const { shown: after, load } = takeAnswer(before, at(before), answer);
    expect(load).toBe(false);
    expect(ids(after)).toEqual([1, 2, 4]);
    expect(after.lines[2]).toBe(before.lines[3]!);
    expect(after.undo).toEqual({ since: REV, label: "Undo join", rev: REV + 1 });
  });

  test("a split adds a line", () => {
    const before = shown();
    const parts = [line(2, 1, { end_ms: 13_000 }), line(9, 2, { start_ms: 13_000, end_ms: 18_000 })];
    const answer = applied({ lines: parts, shifted: [{ from: 2, to: 4, by: 1 }] });
    const { shown: after } = takeAnswer(before, at(before), answer);
    expect(ids(after)).toEqual([1, 2, 9, 3, 4]);
    expect(after.lines[4]).toBe(before.lines[3]!);
  });

  test("two answers one after the other, with the numbers the first one moved", () => {
    const before = shown();
    const first = takeAnswer(
      before,
      at(before),
      applied({ lines: [line(1, 0)], removed: [2], shifted: [{ from: 2, to: 4, by: -1 }] }),
    ).shown;
    // Line 4 is number 2 now, though its object still says 3.
    const answer = applied({ rev: REV + 2, lines: [line(3, 1), line(9, 2)], shifted: [{ from: 2, to: 3, by: 1 }] });
    const second = takeAnswer(first, at(first), answer);
    expect(second.load).toBe(false);
    expect(ids(second.shown)).toEqual([1, 3, 9, 4]);
    expect(second.shown.lines[3]).toBe(before.lines[3]!);
  });

  test("words of the touched lines only", () => {
    const kept = [word(1, 1, "hello")];
    const before = shown({
      words: new Map([
        [1, kept],
        [2, [word(2, 2, "we"), word(3, 2, "met")]],
        [3, [word(4, 3, "today")]],
      ]),
    });
    const answer = applied({
      lines: [line(2, 1)],
      removed: [3],
      shifted: [{ from: 3, to: 4, by: -1 }],
      words: [word(20, 2, "we"), word(21, 2, "meet"), word(22, 2, "today")],
    });
    const { words } = takeAnswer(before, at(before), answer).shown;
    expect(words.get(1)).toBe(kept);
    expect(words.get(2)?.map((w) => w.text)).toEqual(["we", "meet", "today"]);
    expect(words.has(3)).toBe(false);
    expect(before.words.get(2)).toHaveLength(2);
  });

  test("speakers, Undo and Review come with it", () => {
    const before = shown();
    const speakers = [speaker(1, "Speaker 1"), speaker(2, "Dana")];
    const answer = applied({ speakers, undo: null, undo_since: REV + 1, review: 2 });
    const { shown: after } = takeAnswer(before, at(before), answer);
    expect(after.speakers).toBe(speakers);
    expect(after.review).toBe(2);
    expect(after.undo.label).toBeNull();
    expect(at(after)).toEqual({ meeting_id: MEETING, run_id: RUN, rev: REV + 1, undo_since: REV + 1 });
  });

  test("one command can raise the revision by more than one", () => {
    const before = shown();
    const { shown: after, load } = takeAnswer(before, at(before), applied({ rev: REV + 3 }));
    expect([after.rev, load]).toEqual([REV + 3, false]);
  });

  test("random changes give the list the store has", () => {
    let seed = 7;
    const roll = (n: number) => {
      seed = (seed * 1_103_515_245 + 12_345) % 2_147_483_648;
      return Math.floor((seed / 2_147_483_648) * n);
    };
    for (let round = 0; round < 300; round++) {
      const before = lines(...Array.from({ length: 1 + roll(12) }, (_, n) => n + 1));
      const after: { line: SegmentView; was: number | null }[] = [];
      const removed: number[] = [];
      before.forEach((l, n) => {
        const what = roll(8);
        if (what === 0) removed.push(l.id);
        else after.push({ line: what > 2 ? l : line(l.id, 0, { text: "changed" }), was: what > 2 ? n : null });
        if (what === 1) after.push({ line: line(100 + n, 0), was: null });
      });
      const written: SegmentView[] = [];
      const shifted: SeqShift[] = [];
      const wanted: Line[] = after.map(({ line: l, was }, n) => {
        if (was === null) {
          written.push({ ...l, seq: n });
          return written[written.length - 1]!;
        }
        const last = shifted[shifted.length - 1];
        if (last && last.by === n - was && last.to === was) last.to++;
        else if (n !== was) shifted.push({ from: was, to: was + 1, by: n - was });
        return l;
      });
      const start = shown({ lines: before });
      const taken = takeAnswer(start, at(start), applied({ removed, shifted, lines: written }));
      expect(taken.load).toBe(false);
      expect(taken.shown.lines).toHaveLength(wanted.length);
      taken.shown.lines.forEach((l, n) => expect(l).toBe(wanted[n]!));
    }
  });
});

describe("an answer that does not follow", () => {
  test("to an older screen, or on another run: load again", () => {
    const asked = at(shown());
    const newer = shown({ rev: REV + 1 });
    const late = takeAnswer(newer, asked, applied({ rev: REV + 2 }));
    expect(late.load).toBe(true);
    expect(late.shown.lines).toBe(newer.lines);
    expect(late.shown.rev).toBe(REV + 1);

    const other = shown({ runId: RUN + 1 });
    const switched = takeAnswer(other, asked, applied());
    expect(switched.load).toBe(true);
    expect(switched.shown.lines).toBe(other.lines);
  });

  test("two answers in the wrong order", () => {
    const start = shown();
    const second = applied({ rev: REV + 2, lines: [line(3, 2, { text: "second" })], undo: "Undo move" });
    const first = applied({ lines: [line(2, 1, { text: "first" })], undo: "Undo edit" });
    // The second one, given on the screen the first one made, is here first.
    const early = takeAnswer(start, { ...at(start), rev: REV + 1 }, second);
    expect(early.load).toBe(true);
    expect(early.shown.lines).toBe(start.lines);
    expect(early.shown.undo.label).toBe("Undo move");
    // Read again, everything is there; the first answer has nothing to add.
    const read = { run_id: RUN, rev: REV + 2, lines: lines(1, 2, 3, 4), complete: true };
    const now = show(early.shown, MEETING, read, start.speakers);
    const late = takeAnswer(now, at(start), first);
    expect(late).toEqual({ shown: now, load: false });
    expect(late.shown.undo.label).toBe("Undo move");
  });

  test("read again before the answer came: only what the lines do not say", () => {
    const asked = at(shown());
    const again = shown({ rev: REV + 1, review: 3 });
    const { shown: after, load } = takeAnswer(again, asked, applied({ undo: "Undo join", review: 2 }));
    expect(load).toBe(false);
    expect(after.lines).toBe(again.lines);
    expect([after.undo.label, after.review]).toEqual(["Undo join", 2]);
  });

  test("before all pages are in", () => {
    const start = shown({ complete: false });
    const { shown: after, load } = takeAnswer(start, at(start), applied({ lines: [line(2, 1)] }));
    expect(load).toBe(true);
    expect(after.lines).toBe(start.lines);
    // Undo counts for what was just made, whenever its line is shown.
    expect(after.undo.label).toBe("Undo edit");
  });

  test("lines that do not fit together", () => {
    const start = shown();
    const odd = [
      applied({ removed: [2] }),
      applied({ lines: [line(9, 1)] }),
      applied({ lines: [line(9, 7)] }),
      applied({ shifted: [{ from: 0, to: 4, by: -1 }] }),
    ];
    for (const answer of odd) {
      const taken = takeAnswer(start, at(start), answer);
      expect(taken.load).toBe(true);
      expect(taken.shown.lines).toBe(start.lines);
    }
  });

  test("stale: load again, unless that was done since", () => {
    const start = shown();
    const stale = { answer: "stale", run_id: RUN, rev: REV + 1 } as const;
    expect(takeAnswer(start, at(start), stale)).toEqual({ shown: start, load: true });
    expect(takeAnswer(shown({ rev: REV + 1 }), at(start), stale).load).toBe(false);
    expect(takeAnswer(shown({ rev: REV + 1, runId: RUN + 1 }), at(start), stale).load).toBe(true);
  });

  test("a question instead of a change: nothing changes, unless the screen is behind", () => {
    const start = shown();
    const asks = { answer: "also_restores", run_id: RUN, rev: REV, lines: [3] } as const;
    expect(takeAnswer(start, at(start), { ...asks, lines: [3] })).toEqual({ shown: start, load: false });
    expect(takeAnswer(start, at(start), { ...asks, lines: [3], rev: REV + 1 }).load).toBe(true);
  });

  test("refused: nothing changes; a line that is not there means the screen is behind", () => {
    const start = shown();
    expect(takeAnswer(start, at(start), { answer: "refused", why: "blank" })).toEqual({ shown: start, load: false });
    expect(takeAnswer(start, at(start), { answer: "refused", why: "not_there" }).load).toBe(true);
  });
});

describe("words that were read", () => {
  const read = (over = {}) => ({
    run_id: RUN,
    rev: REV,
    words: [word(5, 2, "we"), word(4, 2, "met"), word(6, 3, "today")],
    ...over,
  });

  test("go to their lines, in the order they stand in", () => {
    const start = shown();
    const after = withWords(start, 1, 4, read());
    expect(after.words.get(2)?.map((w) => w.text)).toEqual(["we", "met"]);
    expect(after.words.get(3)?.map((w) => w.text)).toEqual(["today"]);
    // Asked for and without any: known, so it is not asked for again.
    expect(after.words.get(4)).toEqual([]);
    expect(after.words.has(1)).toBe(false);
    expect(after.lines).toBe(start.lines);
    expect(start.words.size).toBe(0);
  });

  test("words that are here stay the same objects", () => {
    const kept = [word(5, 2, "we"), word(4, 2, "met")];
    const start = shown({ words: new Map([[2, kept]]) });
    const after = withWords(start, 1, 3, read());
    expect(after.words.get(2)).toBe(kept);
    expect(kept).toHaveLength(2);
    expect(after.words.get(3)).toHaveLength(1);
  });

  test("of another state: nothing", () => {
    const start = shown();
    for (const over of [{ rev: REV + 1 }, { rev: REV - 1 }, { run_id: RUN + 1 }, { run_id: null }]) {
      expect(withWords(start, 1, 4, read(over))).toBe(start);
    }
  });
});

describe("a transcript that was read", () => {
  const read = (rev: number, over = {}) => ({ run_id: RUN, rev, lines: lines(1, 2), complete: true, ...over });

  test("opened: Undo counts from here", () => {
    const first = show(null, MEETING, read(8), []);
    expect(first.undo).toEqual({ since: 8, label: null, rev: 8 });
    expect(shownAt(first)).toEqual({ meeting_id: MEETING, run_id: RUN, rev: 8, undo_since: 8 });
  });

  test("read again: Undo stays, also on another run; words and Review do not", () => {
    const undo = { since: 5, label: "Undo split", rev: 7 };
    const before = shown({ rev: 7, undo, review: 1, words: new Map([[1, [word(1, 1, "hello")]]]) });
    const again = show(before, MEETING, read(8), []);
    expect([again.undo, again.review, again.words.size]).toEqual([undo, 1, 0]);
    const other = show(before, MEETING, read(7, { run_id: RUN + 1 }), []);
    expect([other.undo, other.review]).toEqual([undo, null]);
  });

  test("the rest of the pages keeps the words that are here", () => {
    const first = lines(1, 2);
    const words = new Map([[1, [word(1, 1, "hello")]]]);
    const before = shown({ lines: first, complete: false, words });
    const all = show(before, MEETING, read(REV, { lines: [...first, line(3, 2)] }), []);
    expect(all.words).toBe(words);
    expect(all.complete).toBe(true);
  });

  test("read before a correction whose answer is in already: dropped", () => {
    const start = shown();
    const corrected = takeAnswer(start, at(start), applied({ lines: [line(2, 1, { text: "typed" })] })).shown;
    expect(show(corrected, MEETING, read(REV), [])).toBe(corrected);
  });

  test("a meeting without a transcript takes no command", () => {
    const none = show(null, MEETING, { run_id: null, rev: 0, lines: [], complete: true }, []);
    expect(shownAt(none)).toBeNull();
  });
});
