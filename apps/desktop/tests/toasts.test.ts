// `bun test` (apps/desktop): which messages go when there are too many.
import { expect, test } from "bun:test";
import { kept } from "../src/lib/toasts";

const plain = (id: number) => ({ id });
const button = (id: number) => ({ id, action: {} });
const stays = (id: number) => ({ id, action: {}, stays: true });
const ids = (list: { id: number }[]) => kept(list).map((m) => m.id);

test("up to four: all of them", () => {
  expect(ids([plain(1), button(2), stays(3), plain(4)])).toEqual([1, 2, 3, 4]);
});

test("one without a button goes first, the oldest of them", () => {
  expect(ids([button(1), plain(2), plain(3), button(4), button(5)])).toEqual([1, 3, 4, 5]);
  expect(ids([button(1), button(2), button(3), button(4), button(5)])).toEqual([2, 3, 4, 5]);
});

test("one that waits for the user never goes for another", () => {
  expect(ids([stays(1), button(2), plain(3), plain(4), plain(5), plain(6)])).toEqual([1, 2, 5, 6]);
  expect(ids([stays(1), stays(2), stays(3), stays(4), stays(5)])).toEqual([1, 2, 3, 4, 5]);
});

test("the two newest are always shown: nobody has read them yet", () => {
  expect(ids([stays(1), stays(2), stays(3), stays(4), plain(5)])).toEqual([1, 2, 3, 4, 5]);
  expect(ids([stays(1), stays(2), stays(3), stays(4), plain(5), plain(6), plain(7)])).toEqual([1, 2, 3, 4, 6, 7]);
  expect(ids([button(1), button(2), button(3), plain(4), plain(5)])).toEqual([2, 3, 4, 5]);
});
