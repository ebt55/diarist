// `bun test` (apps/desktop): the place the user chooses for a waiting correction, by mouse and by key.
import { describe, expect, test } from "bun:test";
import {
  gapTarget,
  guessTarget,
  keyTarget,
  lineTarget,
  placeMode,
  readsThen,
  spotOf,
  wordsTarget,
  type PlaceMode,
  type Target,
} from "../src/lib/placing";
import { reviewItem, word } from "./transcriptFixtures";

const WORDS: PlaceMode = { what: "words", gaps: true };
const DELETE: PlaceMode = { what: "words", gaps: false };
const CUT: PlaceMode = { what: "cut", gaps: false };
const LINE: PlaceMode = { what: "line", gaps: false };

/** Four words, each said for 800 ms and starting a second after the one before. */
const said = ["one", "two", "three", "four"].map((text, n) =>
  ({ ...word(11 + n, 1, text), start_ms: n * 1_000, end_ms: n * 1_000 + 800 }),
);

/** What a row of keys chooses, as [from, to]. */
function keys(start: Target, mode: PlaceMode, ...pressed: string[]): [number, number] {
  let t = start;
  for (const combo of pressed) {
    const key = combo.replace("Shift+", "");
    t = keyTarget(t, key, key !== combo, said.length, mode) ?? t;
  }
  return [t.from, t.to];
}

describe("what is chosen for which correction", () => {
  test("a text: words, or a spot if there is text to put there", () => {
    expect(placeMode(reviewItem({ mine: "typed" }))).toEqual(WORDS);
    expect(placeMode(reviewItem({ mine: "" }))).toEqual(DELETE);
  });

  test("a split: a word; a move and a join: a line", () => {
    expect(placeMode(reviewItem({ kind: "split", mine: null }))).toEqual(CUT);
    expect(placeMode(reviewItem({ kind: "reassign", mine: null }))).toEqual(LINE);
    expect(placeMode(reviewItem({ kind: "join", mine: null }))).toEqual(LINE);
  });
});

describe("the first guess, by time", () => {
  const guess = (mode: PlaceMode, start_ms: number, end_ms: number, old = "x") => {
    const t = guessTarget(mode, 1, said, reviewItem({ start_ms, end_ms, old }));
    return [t.from, t.to];
  };

  test("the words said then", () => {
    expect(guess(WORDS, 1_000, 2_800)).toEqual([1, 3]);
    // Slightly off on another clock.
    expect(guess(WORDS, 1_100, 1_900)).toEqual([1, 2]);
    expect(guess(WORDS, 950, 1_950)).toEqual([1, 2]);
    expect(guess(WORDS, 750, 1_900)).toEqual([1, 2]);
  });

  test("before or after the line: its first or last word", () => {
    expect(guess(WORDS, -5_000, -4_000)).toEqual([0, 1]);
    expect(guess(WORDS, 9_000, 9_500)).toEqual([3, 4]);
  });

  test("text that was added: the spot", () => {
    expect(guess(WORDS, 2_000, 2_000, "")).toEqual([2, 2]);
    expect(guess(WORDS, 9_000, 9_000, "")).toEqual([4, 4]);
  });

  test("a split: the word that begins then; a line has no words to choose", () => {
    expect(guess(CUT, 2_000, 2_000, "")).toEqual([2, 3]);
    expect(guess(LINE, 2_000, 2_800)).toEqual([0, 1]);
    expect(guessTarget(WORDS, 1, [], reviewItem({ start_ms: 0, end_ms: 1 }))).toEqual(lineTarget(1));
  });
});

describe("keys", () => {
  test("right and left: word, spot, word", () => {
    expect(keys(lineTarget(1), WORDS, "ArrowRight")).toEqual([1, 1]);
    expect(keys(lineTarget(1), WORDS, "ArrowRight", "ArrowRight")).toEqual([1, 2]);
    expect(keys(lineTarget(1), WORDS, "ArrowLeft")).toEqual([0, 0]);
    expect(keys(lineTarget(1), WORDS, "ArrowLeft", "ArrowLeft")).toEqual([0, 0]);
    expect(keys(lineTarget(1), WORDS, "End")).toEqual([4, 4]);
    expect(keys(lineTarget(1), WORDS, "End", "ArrowRight")).toEqual([4, 4]);
    expect(keys(lineTarget(1), WORDS, "End", "ArrowLeft")).toEqual([3, 4]);
  });

  test("to delete there are only words", () => {
    expect(keys(lineTarget(1), DELETE, "ArrowRight")).toEqual([1, 2]);
    expect(keys(lineTarget(1), DELETE, "ArrowLeft")).toEqual([0, 1]);
    expect(keys(lineTarget(1), DELETE, "End")).toEqual([3, 4]);
  });

  test("Shift takes more and fewer, over the word it began with too", () => {
    expect(keys(lineTarget(1), WORDS, "Shift+ArrowRight", "Shift+ArrowRight")).toEqual([0, 3]);
    expect(keys(lineTarget(1), WORDS, "Shift+ArrowRight", "Shift+ArrowLeft")).toEqual([0, 1]);
    expect(keys(wordsTarget(1, 2, 2), WORDS, "Shift+ArrowRight", "Shift+ArrowLeft", "Shift+ArrowLeft")).toEqual([1, 3]);
    expect(keys(wordsTarget(1, 2, 2), WORDS, "Shift+ArrowLeft", "Shift+ArrowLeft")).toEqual([0, 3]);
    expect(keys(wordsTarget(1, 2, 2), WORDS, "Shift+Home")).toEqual([0, 3]);
    expect(keys(wordsTarget(1, 2, 2), WORDS, "Shift+End")).toEqual([2, 4]);
    expect(keys(wordsTarget(1, 3, 3), WORDS, "Shift+ArrowRight")).toEqual([3, 4]);
  });

  test("from a spot Shift takes the word beside it", () => {
    expect(keys(gapTarget(1, 2), WORDS, "Shift+ArrowRight")).toEqual([2, 3]);
    expect(keys(gapTarget(1, 2), WORDS, "Shift+ArrowLeft")).toEqual([1, 2]);
    expect(keys(gapTarget(1, 2), WORDS, "Shift+ArrowLeft", "Shift+ArrowLeft")).toEqual([0, 2]);
    expect(keys(gapTarget(1, 2), WORDS, "Shift+End")).toEqual([2, 4]);
  });

  test("after a selection, on from its end", () => {
    expect(keys(wordsTarget(1, 1, 2), WORDS, "ArrowRight")).toEqual([3, 3]);
    expect(keys(wordsTarget(1, 1, 2), WORDS, "ArrowLeft")).toEqual([1, 1]);
  });

  test("a split takes one word, with Shift too", () => {
    expect(keys(lineTarget(1), CUT, "ArrowRight", "Shift+ArrowRight")).toEqual([2, 3]);
    expect(keys(lineTarget(1), CUT, "End", "ArrowRight")).toEqual([3, 4]);
    expect(keys(lineTarget(1), CUT, "End", "Home", "ArrowLeft")).toEqual([0, 1]);
  });

  test("not its keys: other ones, in a line without words, or for a whole line", () => {
    expect(keyTarget(lineTarget(1), "a", false, 4, WORDS)).toBeNull();
    expect(keyTarget(lineTarget(1), "ArrowRight", false, 0, WORDS)).toBeNull();
    expect(keyTarget(lineTarget(1), "ArrowRight", false, 4, LINE)).toBeNull();
  });
});

describe("for the command", () => {
  test("words, a spot, the start of the line", () => {
    expect(spotOf(wordsTarget(1, 2, 1), said, WORDS)).toEqual({ words: { from: 12, to: 13 } });
    expect(spotOf(gapTarget(1, 2), said, WORDS)).toEqual({ after: 12 });
    expect(spotOf(gapTarget(1, 0), said, WORDS)).toEqual({ after: null });
    expect(spotOf(gapTarget(1, 4), said, WORDS)).toEqual({ after: 14 });
  });

  test("words that are not here", () => {
    expect(spotOf(lineTarget(1), undefined, WORDS)).toBeNull();
    expect(spotOf(wordsTarget(1, 3, 4), said, WORDS)).toBeNull();
    expect(spotOf(lineTarget(1), undefined, LINE)).toEqual({ after: null });
  });

  test("how the line reads then", () => {
    const then = (t: Target, mine: string) => {
      const { before, after } = readsThen(t, said, mine);
      return `${before}[${mine}]${after}`;
    };
    expect(then(wordsTarget(1, 1, 2), "2 and 3")).toBe("one [2 and 3] four");
    expect(then(gapTarget(1, 0), "zero")).toBe("[zero] one two three four");
    expect(then(gapTarget(1, 4), "five")).toBe("one two three four [five]");
    expect(then(wordsTarget(1, 1, 2), "")).toBe("one[] four");
    expect(then(wordsTarget(1, 0, 1), "")).toBe("[]three four");
    const joined = [word(1, 1, "你"), { ...word(2, 1, "好"), sep: "" }, word(3, 1, "ok")];
    expect(readsThen(gapTarget(1, 3), joined, "x").before).toBe("你好 ok ");
  });
});
