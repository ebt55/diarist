// `bun test` (apps/desktop): what the dialogs of a line send.
import { expect, test } from "bun:test";
import { cutAt, lineChange, speakerOfKey, splitWord } from "../src/lib/lineDialog";
import { line, speaker, word } from "./transcriptFixtures";

const words = [word(1, 2, "The"), word(2, 2, "first"), word(3, 2, "stand"), word(4, 2, "is"), word(5, 2, "ready.")];
const people = [speaker(1, "Alex"), speaker(2, "Dana"), speaker(3, "Tom")];

test("the menu does not offer a split before the first word", () => {
  expect(splitWord(words, words[0]!)).toBeNull();
  expect(splitWord(words, words[1]!)).toBe(words[1]!);
  expect(splitWord(words, null)).toBeNull();
  // Not loaded yet: the dialog looks again.
  expect(splitWord(undefined, words[1]!)).toBe(words[1]!);
});

test("a split begins at the playhead or the word that was clicked, else in the middle", () => {
  expect(cutAt(words, words[3]!)).toBe(3);
  for (const at of [null, words[0]!, word(99, 7, "elsewhere")]) expect(cutAt(words, at)).toBe(2);
  expect(cutAt(words.slice(0, 2), null)).toBe(1);
});

test("a number key chooses whom it chooses on the list, and nobody without a number", () => {
  expect(speakerOfKey(people, 3, "2")?.name).toBe("Dana");
  expect(speakerOfKey(people, 2, "3")).toBeNull();
  for (const key of ["0", "4", "a", "F1", "12"]) expect(speakerOfKey(people, 3, key)).toBeNull();
});

test("Move, to somebody who is there or a new speaker", () => {
  expect(lineChange(line(2, 1), 3, "")).toEqual({ type: "move", line: 2, to: { speaker: 3 } });
  expect(lineChange(line(2, 1), "new", " Kim ")).toEqual({ type: "move", line: 2, to: { new: { name: "Kim" } } });
  expect(lineChange(line(2, 1), "new", "  ")).toEqual({ type: "move", line: 2, to: { new: { name: null } } });
});

test("Split, with the second part given to somebody else or not", () => {
  const split = { type: "split", line: 2, before: 3 } as const;
  expect(lineChange(line(2, 1), 3, "", words[2])).toEqual({ ...split, to: { speaker: 3 } });
  // To the one who has it already is no move.
  expect(lineChange(line(2, 1), 1, "", words[2])).toEqual({ ...split, to: null });
});
