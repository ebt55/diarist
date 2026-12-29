// `bun test` (apps/desktop): corrections go out one at a time, and what the answers do to lines, cursor and drafts.
import { describe, expect, test } from "bun:test";
import { STILL_LOADING, editedText, notSavedText, refusalText, staleText } from "../src/lib/correctionText";
import { Corrector, Queue } from "../src/lib/corrector";
import type { Corrected } from "../src/lib/generated/Corrected";
import type { Correction } from "../src/lib/generated/Correction";
import type { ReviewList } from "../src/lib/generated/ReviewList";
import type { ShownAt } from "../src/lib/generated/ShownAt";
import {
  editLine,
  followDrafts,
  isEdited,
  leaveDraft,
  openDraft,
  openIn,
  setOpen,
  unsavedDrafts,
  type Drafts,
} from "../src/lib/lineDraft";
import type { Line, Shown } from "../src/lib/transcript";
import { REV, RUN, applied, line, lines, shown } from "./transcriptFixtures";

/** A meeting view with a backend that answers when the test says so. */
function view(start: Shown = shown(), queue = new Queue()) {
  const state = { shown: start, drafts: [] as Drafts, cursor: 2 as number | null, isLeft: false, isBusy: false };
  /** The questions before a join, and what the user says. */
  const asked: { next: string; answer: (yes: boolean) => void }[] = [];
  /** The same before a Restore that reaches into other lines. */
  const askedRestore: { also: number[]; answer: (yes: boolean) => void }[] = [];
  const sent: { at: ShownAt; change: Correction; answer: (a: Corrected) => void; fail: (why: string) => void }[] = [];
  const told: string[] = [];
  /** What the transcript is when it is read again; null: reading fails. */
  let stored: Shown | null = start;
  let reload = async () => {
    if (stored) show(stored);
  };
  const show = (next: Shown) => {
    state.shown = next;
    state.drafts = followDrafts(state.drafts, next);
  };
  const corrector = new Corrector({
    shown: () => state.shown,
    show,
    isOnScreen: () => !state.isLeft,
    mustWait: (...lines) => {
      if (state.isBusy) return told.push("toast: not ready yet"), true;
      const isIn = isEdited(state.drafts, ...lines.map((l) => l.id));
      if (isIn) told.push(`toast: ${editedText(0)}`);
      return isIn;
    },
    askJoin: ({ next }) => new Promise((answer) => asked.push({ next: next.text, answer })),
    askRestore: (_, also) => new Promise((answer) => askedRestore.push({ also: also.map((l) => l.id), answer })),
    tellNotSaved: (d, why) => told.push(`left: ${notSavedText(d, why)}`),
    drafts: () => state.drafts,
    setDrafts: (d) => (state.drafts = d),
    cursor: () => state.cursor,
    select: (id) => (state.cursor = id),
    send: (at, change) =>
      new Promise((resolve, reject) => sent.push({ at, change, answer: resolve, fail: (why) => reject(new Error(why)) })),
    reload: () => reload(),
    tell: (text, where) => told.push(`${where}: ${text}`),
  }, queue);
  return {
    state,
    asked,
    askedRestore,
    sent,
    told,
    corrector,
    /** Opens line `id` and types. */
    type(id: number, text: string) {
      const l = state.shown.lines.find((x) => x.id === id)!;
      state.drafts = setOpen(state.drafts, { ...openDraft(state.shown, l)!, text });
    },
    store: (next: Shown | null) => (stored = next),
    reload: (other: () => Promise<void>) => (reload = other),
    show,
    esc: () => (state.drafts = leaveDraft(state.drafts)),
    /** E on line `id`. */
    edit: (id: number) => (state.drafts = editLine(state.drafts, state.shown, state.shown.lines.find((l) => l.id === id)!)!),
    draft: () => openIn(state.drafts),
  };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
/** What it gives, or that it waits: on a command sent by mistake it would do so for ever, and `bun test` with it. */
const soon = <T>(done: Promise<T>) => Promise.race([done, new Promise<"it waits">((r) => setTimeout(r, 50, "it waits"))]);
const stale = (rev: number): Corrected => ({ answer: "stale", run_id: RUN, rev });

test("a decision in Review leaves the cursor and the scroll position alone", async () => {
  const v = view();
  void v.corrector.run({ type: "place_here", edit: 1, line: 4, spot: { after: null } });
  await settle();
  v.sent[0]!.answer(applied({ lines: [line(4, 3, { text: "typed" })], focus: 4 }));
  await settle();
  expect([v.state.cursor, v.state.shown.lines[3]!.text]).toEqual([2, "typed"]);
});

/** The answer to a join of line 1 with line 2, the first one given. */
const joined = applied({
  lines: [line(1, 0, { text: "text of 1 text of 2", end_ms: 18_000 })],
  removed: [2],
  shifted: [{ from: 2, to: 4, by: -1 }],
  undo: "Undo join",
});

describe("one at a time", () => {
  test("the second waits for the first; its line is the same, so it is sent on what is on screen then", async () => {
    const v = view();
    void v.corrector.run({ type: "join", line: 1 });
    void v.corrector.run({ type: "move", line: 4, to: { speaker: 2 } }, { line: v.state.shown.lines[3]! });
    await settle();
    expect(v.sent.map((s) => s.change.type)).toEqual(["join"]);
    v.sent[0]!.answer(joined);
    await settle();
    expect(v.sent[1]!.change).toEqual({ type: "move", line: 4, to: { speaker: 2 } });
    expect(v.sent[1]!.at.rev).toBe(REV + 1);
  });

  test("names wait as well, and the transcript is read again before the next one", async () => {
    const v = view();
    const done: string[] = [];
    void v.corrector.run({ type: "join", line: 1 });
    v.store(shown({ rev: REV + 2 }));
    void v.corrector.names(async () => void done.push("renamed"));
    void v.corrector.run({ type: "move", line: 4, to: { speaker: 2 } });
    await settle();
    expect(done).toEqual([]);
    v.sent[0]!.answer(joined);
    await settle();
    expect(done).toEqual(["renamed"]);
    expect(v.sent[1]!.at.rev).toBe(REV + 2);
  });

  test("a view that is left and opened again waits for what the first one sent", async () => {
    const queue = new Queue();
    const [left, again] = [view(shown(), queue), view(shown(), queue)];
    expect(queue.rest).toBeNull();
    void left.corrector.run({ type: "join", line: 1 });
    left.state.isLeft = true;
    let isDone = false;
    void queue.rest!.then(() => (isDone = true));
    void again.corrector.run({ type: "undo" });
    await settle();
    expect([isDone, again.sent.length]).toEqual([false, 0]);
    left.sent[0]!.answer(joined);
    await settle();
    expect([isDone, again.sent.length]).toEqual([true, 1]);
    again.sent[0]!.fail("disk full");
    await settle();
    expect(queue.rest).toBeNull();
  });

  test("one that failed does not hold up the next", async () => {
    const v = view();
    void v.corrector.run({ type: "undo" });
    void v.corrector.run({ type: "join", line: 1 });
    await settle();
    v.sent[0]!.fail("disk full");
    await settle();
    expect(v.told[0]).toMatch(/^error: Undo failed \(disk full\)/);
    expect(v.sent).toHaveLength(2);
  });

  test("nor does one that breaks on the way", async () => {
    const v = view();
    v.reload(() => Promise.reject(new Error("gone")));
    const first = v.corrector.run({ type: "undo" });
    void v.corrector.run({ type: "join", line: 1 });
    await settle();
    v.sent[0]!.answer(stale(REV + 1));
    expect(first).rejects.toThrow("gone");
    await settle();
    expect(v.sent).toHaveLength(2);
  });
});

describe("given on what was on screen", () => {
  test("not sent when the line has other words by then", async () => {
    const v = view();
    const one = v.state.shown.lines[0]!;
    void v.corrector.run({ type: "join", line: 1 });
    // Pressed before the answer: the user sees "text of 1" and gives only that away.
    const moved = v.corrector.run({ type: "move", line: 1, to: { speaker: 2 } }, { line: one });
    await settle();
    v.sent[0]!.answer(joined);
    expect(await soon(moved)).toBeNull();
    expect(v.sent).toHaveLength(1);
    expect(v.told).toEqual([`toast: ${staleText("move")}`]);
  });

  test("Undo takes back what its button meant, nothing newer that has the same name", async () => {
    const v = view(shown({ undo: { since: 0, label: "Undo edit", rev: REV } }));
    v.type(2, "typed");
    void v.corrector.save();
    const undone = v.corrector.undo();
    await settle();
    v.sent[0]!.answer(applied({ lines: [line(2, 1, { text: "typed" })], undo: "Undo edit" }));
    expect(await soon(undone)).toBe(false);
    expect(v.sent).toHaveLength(1);
    expect(v.told).toEqual([`toast: ${staleText("undo")}`]);
  });

  test("Undo three times at once: one after the other, as long as there is something", async () => {
    const v = view(shown({ undo: { since: 0, label: "Undo edit", rev: REV } }));
    const undone = [v.corrector.undo(), v.corrector.undo(), v.corrector.undo()];
    await settle();
    v.sent[0]!.answer(applied({ undo: "Undo move" }));
    await settle();
    v.sent[1]!.answer(applied({ rev: REV + 2, undo: null }));
    expect(await soon(Promise.all(undone))).toEqual([true, true, false]);
    expect(v.sent.map((s) => s.change.type)).toEqual(["undo", "undo"]);
    expect(v.told).toEqual([`toast: ${refusalText("nothing_to_undo", "undo")}`]);
    // With nothing there in the first place, that is said at once.
    expect(await soon(v.corrector.undo())).toBe(false);
    expect([v.sent.length, v.told.length]).toEqual([2, 2]);
  });

  test("a decision in Review only counts for the lines on screen; else both are read again", async () => {
    const v = view();
    const list: ReviewList = { run_id: RUN, rev: REV, items: [], names: [] };
    const now = shown({ rev: REV + 1 });
    v.show(now);
    v.store({ ...now, rev: REV + 2 });
    expect(await soon(v.corrector.run({ type: "keep_mine", edit: 7 }, { list }))).toBeNull();
    expect([v.sent.length, v.state.shown.rev]).toEqual([0, REV + 2]);
    expect(v.told).toEqual([`toast: ${staleText("keep_mine")}`]);
    let isGiven = false;
    await v.corrector.names(async () => void (isGiven = true), { list });
    expect(isGiven).toBe(false);

    const kept = v.corrector.run({ type: "keep_mine", edit: 7 }, { list: { ...list, rev: REV + 2 } });
    await settle();
    v.sent[0]!.answer(applied({ rev: REV + 3 }));
    expect(await soon(kept)).toEqual([]);
  });

  test("not on a line that went into the edit box meanwhile", async () => {
    const v = view();
    void v.corrector.run({ type: "join", line: 1 });
    const split = v.corrector.run({ type: "split", line: 4, before: 7, to: null }, { line: v.state.shown.lines[3]! });
    await settle();
    v.edit(4);
    v.sent[0]!.answer(joined);
    expect(await soon(split)).toBeNull();
    expect(v.told).toEqual([`toast: ${editedText(0)}`]);
  });
});

test("Undo waits while the meeting is not finished, and can be used after that", async () => {
  const start = shown();
  const v = view({ ...start, undo: { ...start.undo, label: "Undo edit" } });
  v.state.isBusy = true;
  expect(await soon(v.corrector.undo())).toBe(false);
  expect([v.sent.length, v.told]).toEqual([0, ["toast: not ready yet"]]);
  v.state.isBusy = false;
  void v.corrector.undo();
  await settle();
  expect(v.sent).toHaveLength(1);
});

describe("Restore original text", () => {
  const asks = (...lines: number[]): Corrected => ({ answer: "also_restores", run_id: RUN, rev: REV, lines });
  const second = shown().lines[1]!;
  /** Restore on line 2, and the store has answered `answer`. */
  async function restored(answer: Corrected) {
    const v = view();
    const done = v.corrector.restore(second);
    await settle();
    expect(v.sent[0]!.change).toEqual({ type: "restore", line: 2, also: [] });
    v.sent[0]!.answer(answer);
    await settle();
    return { v, done };
  }

  test("in its own line: at once, and the words it had come back to the caller", async () => {
    const { v, done } = await restored(applied({ lines: [line(2, 1, { text: "as heard" })] }));
    expect(await soon(done)).toEqual([second]);
    expect([v.askedRestore.length, v.state.shown.lines[1]!.text]).toEqual([0, "as heard"]);
  });

  test("into other lines: asks with these, and sends them along after a yes", async () => {
    const { v, done } = await restored(asks(3));
    expect(v.askedRestore.map((q) => q.also)).toEqual([[3]]);
    expect(v.sent).toHaveLength(1);
    v.askedRestore[0]!.answer(true);
    await settle();
    expect(v.sent[1]!.change).toEqual({ type: "restore", line: 2, also: [3] });
    v.sent[1]!.answer(applied({ lines: [line(2, 1, { text: "as" }), line(3, 2, { text: "heard" })] }));
    expect((await soon(done) as readonly Line[])?.map((l) => l.text)).toEqual(["text of 2", "text of 3"]);
  });

  test("the question holds up nothing else", async () => {
    const { v } = await restored(asks(3));
    void v.corrector.run({ type: "move", line: 4, to: { speaker: 2 } });
    await settle();
    expect(v.sent.map((s) => s.change.type)).toEqual(["restore", "move"]);
  });

  test("no: nothing is sent, nothing is said", async () => {
    const { v, done } = await restored(asks(3));
    v.askedRestore[0]!.answer(false);
    expect(await soon(done)).toBeNull();
    expect([v.sent.length, v.told]).toEqual([1, []]);
  });

  test("it reaches further by the time of the yes: asks again with those", async () => {
    const { v, done } = await restored(asks(3));
    v.askedRestore[0]!.answer(true);
    await settle();
    v.sent[1]!.answer(asks(3, 4));
    await settle();
    expect(v.askedRestore.map((q) => q.also)).toEqual([[3], [3, 4]]);
    v.askedRestore[1]!.answer(true);
    await settle();
    expect(v.sent[2]!.change).toEqual({ type: "restore", line: 2, also: [3, 4] });
    v.sent[2]!.answer(applied());
    expect(await soon(done)).toEqual([]);
  });

  test("not when the line reads otherwise by the time of the yes", async () => {
    const { v, done } = await restored(asks(3));
    v.show(shown({ rev: REV + 1, lines: [line(1, 0), line(2, 1, { text: "others" }), line(3, 2)] }));
    v.askedRestore[0]!.answer(true);
    expect(await soon(done)).toBeNull();
    expect([v.sent.length, v.told]).toEqual([1, [`toast: ${staleText("restore")}`]]);
  });

  test("nor when one of the others is in the edit box, is not on screen, or the meeting was left", async () => {
    const edited = view();
    const done = edited.corrector.restore(second);
    edited.edit(3);
    await settle();
    edited.sent[0]!.answer(asks(3));
    expect(await soon(done)).toBeNull();
    expect(edited.told).toEqual([`toast: ${editedText(0)}`]);

    const missing = await restored(asks(3, 77));
    expect(await soon(missing.done)).toBeNull();
    expect(missing.v.told).toEqual([`toast: ${staleText("restore")}`]);

    const left = view();
    const late = left.corrector.restore(second);
    await settle();
    left.state.isLeft = true;
    left.sent[0]!.answer(asks(3));
    expect(await soon(late)).toBeNull();
    for (const v of [edited, missing.v, left]) expect([v.askedRestore.length, v.sent.length]).toEqual([0, 1]);
  });
});

test("the words a decision in Review replaces come back too, those that are the same do not", async () => {
  const v = view();
  const done = v.corrector.run({ type: "use_model", edit: 7 });
  await settle();
  const other = { ...line(3, 2, { speaker_id: 2 }), seq: 1 };
  const one = line(1, 0, { text: "new words", end_ms: 18_000 });
  v.sent[0]!.answer(applied({ lines: [one, other], removed: [2], shifted: [{ from: 2, to: 4, by: -1 }] }));
  expect((await soon(done) as readonly Line[])?.map((l) => l.id)).toEqual([1, 2]);
  expect(v.state.shown.lines.map((l) => [l.id, l.text])).toEqual([[1, "new words"], [3, "text of 3"], [4, "text of 4"]]);
});

describe("Join", () => {
  const mic = { channel: "mic", speaker_id: 9 } as const;
  /** 1 and 2 by the same speaker, somebody on the microphone, then somebody else. */
  const start = () =>
    shown({ lines: [line(1, 0), line(2, 1), line(3, 2, mic), line(4, 3, { speaker_id: 5, text: "his words" })] });
  const twice = async () => {
    const v = view(start());
    void v.corrector.join(1);
    const second = v.corrector.join(1);
    await settle();
    expect(v.sent.map((s) => s.change)).toEqual([{ type: "join", line: 1 }]);
    v.sent[0]!.answer(joined);
    await settle();
    return { v, second };
  };

  test("twice before the first answer: the second is judged on the lines that leaves, and asks", async () => {
    const { v, second } = await twice();
    expect(v.sent).toHaveLength(1);
    expect(v.asked.map((q) => q.next)).toEqual(["his words"]);
    v.asked[0]!.answer(true);
    await settle();
    expect(v.sent[1]!.at.rev).toBe(REV + 1);
    v.sent[1]!.answer(applied({ rev: REV + 2 }));
    expect(await soon(second)).toBe(true);
  });

  test("the answer is no, or for lines that changed under the question", async () => {
    const no = await twice();
    no.v.asked[0]!.answer(false);
    expect(await soon(no.second)).toBe(false);
    expect(no.v.told).toEqual([]);

    const late = await twice();
    const { v } = late;
    v.show({ ...v.state.shown, rev: REV + 2, lines: v.state.shown.lines.map((l) => (l.id === 4 ? { ...l, text: "others" } : l)) });
    v.asked[0]!.answer(true);
    expect(await soon(late.second)).toBe(false);
    expect([v.sent.length, v.told]).toEqual([1, [`toast: ${staleText("join")}`]]);
  });

  test("plain twice: the next line, then the one after", async () => {
    const v = view();
    void v.corrector.join(1);
    void v.corrector.join(1);
    await settle();
    v.sent[0]!.answer(joined);
    await settle();
    expect([v.sent.length, v.asked.length, v.told]).toEqual([2, 0, []]);
  });

  test("nothing to join, or not yet, or the next line is in the edit box", async () => {
    const v = view();
    expect(await soon(v.corrector.join(4))).toBe(false);
    v.show(shown({ rev: REV + 1, complete: false }));
    expect(await soon(v.corrector.join(4))).toBe(false);
    v.show(shown({ rev: REV + 2 }));
    v.edit(3);
    expect(await soon(v.corrector.join(2))).toBe(false);
    const texts = [refusalText("no_next_line", "join", true), STILL_LOADING, editedText(0)];
    expect(v.told).toEqual(texts.map((t) => `toast: ${t}`));
    expect(v.sent).toHaveLength(0);
  });

  test("nothing on its channel, but the transcript goes on", async () => {
    const v = view(shown({ lines: [line(1, 0), line(2, 1, { channel: "mic" }), line(3, 2)] }));
    expect(await soon(v.corrector.join(2))).toBe(false);
    expect(v.told).toEqual([`toast: ${refusalText("no_next_line", "join")}`]);
  });

  test("the meeting was left: no question about lines nobody sees", async () => {
    const v = view(start());
    v.state.isLeft = true;
    expect(await soon(v.corrector.join(2))).toBe(false);
    expect([v.sent.length, v.asked.length]).toEqual([0, 0]);
  });
});

describe("the answer", () => {
  test("goes into the lines; the cursor goes where it says", async () => {
    const v = view();
    void v.corrector.run({ type: "split", line: 2, before: 7, to: null });
    await settle();
    v.sent[0]!.answer(applied({ lines: [line(2, 1), line(9, 2)], shifted: [{ from: 2, to: 4, by: 1 }], focus: 9 }));
    await settle();
    expect(v.state.shown.lines.map((l) => l.id)).toEqual([1, 2, 9, 3, 4]);
    expect(v.state.cursor).toBe(9);
  });

  test("but not when the user has gone on", async () => {
    const v = view();
    void v.corrector.run({ type: "join", line: 2 });
    await settle();
    v.state.cursor = 4;
    v.sent[0]!.answer(applied({ focus: 2 }));
    await settle();
    expect(v.state.cursor).toBe(4);
  });

  test("nor when he had gone on while the command waited for its turn", async () => {
    const v = view();
    void v.corrector.run({ type: "move", line: 1, to: { speaker: 2 } });
    void v.corrector.run({ type: "join", line: 2 });
    await settle();
    v.state.cursor = 4;
    v.sent[0]!.answer(applied());
    await settle();
    v.sent[1]!.answer(applied({ rev: REV + 2, focus: 2 }));
    await settle();
    expect(v.state.cursor).toBe(4);
  });

  test("but a cursor that only an answer has moved goes on with the next one", async () => {
    const v = view();
    void v.corrector.run({ type: "split", line: 2, before: 7, to: null });
    void v.corrector.run({ type: "join", line: 3 });
    await settle();
    v.sent[0]!.answer(applied({ focus: 3 }));
    await settle();
    expect(v.state.cursor).toBe(3);
    v.sent[1]!.answer(applied({ rev: REV + 2, focus: 4 }));
    await settle();
    expect(v.state.cursor).toBe(4);
    // Later, on the line it had then, it is the user who has put it there.
    v.state.cursor = 2;
    void v.corrector.run({ type: "join", line: 1 });
    await settle();
    v.sent[2]!.answer(applied({ rev: REV + 3, focus: 1 }));
    await settle();
    expect(v.state.cursor).toBe(1);
  });

  test("refused or stale: said, and read again where the screen was behind", async () => {
    const v = view();
    void v.corrector.run({ type: "join", line: 4 });
    await settle();
    v.sent[0]!.answer({ answer: "refused", why: "no_next_line" });
    await settle();
    expect(v.told).toEqual([`toast: ${refusalText("no_next_line", "join", true)}`]);

    v.store(shown({ rev: REV + 2, lines: lines(1, 3, 4) }));
    void v.corrector.run({ type: "join", line: 2 });
    await settle();
    v.sent[1]!.answer(stale(REV + 2));
    await settle();
    expect(v.told[1]).toBe(`toast: ${staleText("join")}`);
    expect(v.state.shown.rev).toBe(REV + 2);
    // Not by itself: the line it was given on may be another one now.
    expect(v.sent).toHaveLength(2);
  });
});

describe("a text", () => {
  test("is sent, and its box closes when it is saved", async () => {
    const v = view();
    v.type(2, "we meet on Monday");
    void v.corrector.save();
    await settle();
    expect(v.sent[0]!.change).toEqual({ type: "edit_text", line: 2, text: "we meet on Monday" });
    expect(v.draft()?.save?.step).toBe("sent");
    v.sent[0]!.answer(applied({ lines: [line(2, 1, { text: "we meet on Monday" })], focus: 2 }));
    await settle();
    expect(v.draft()).toBeNull();
    expect(v.state.shown.lines[1]!.text).toBe("we meet on Monday");
  });

  test("on a line with the id of one that is gone, where another text waits: each its own", async () => {
    const v = view();
    v.type(3, "left there");
    v.esc();
    // Line 3 is joined and split off again: the store gives its id once more, to other words.
    v.show(shown({ rev: REV + 1, lines: [line(1, 0), line(2, 1), line(3, 2, { text: "others", end_ms: 40_000 })] }));
    const again = openDraft(v.state.shown, v.state.shown.lines[2]!)!;
    v.state.drafts = [...v.state.drafts, { ...again, text: "typed" }];
    void v.corrector.save();
    await settle();
    expect(v.sent.map((s) => s.change)).toEqual([{ type: "edit_text", line: 3, text: "typed" }]);
    v.sent[0]!.answer(applied({ rev: REV + 2, lines: [line(3, 2, { text: "typed", end_ms: 40_000 })] }));
    await settle();
    expect(v.state.drafts.map((d) => d.text)).toEqual(["left there"]);
  });

  test("Enter twice sends it once", async () => {
    const v = view();
    v.type(2, "typed");
    void v.corrector.save();
    void v.corrector.save();
    await settle();
    v.sent[0]!.answer(applied({ lines: [line(2, 1, { text: "typed" })] }));
    await settle();
    expect(v.sent).toHaveLength(1);
  });

  test("saved while a join is under way: on the lines it leaves", async () => {
    const v = view();
    v.type(4, "typed");
    void v.corrector.run({ type: "join", line: 1 });
    void v.corrector.save();
    await settle();
    v.sent[0]!.answer(applied({ lines: [line(1, 0)], removed: [2], shifted: [{ from: 2, to: 4, by: -1 }] }));
    await settle();
    expect([v.sent[1]!.change.type, v.sent[1]!.at.rev]).toEqual(["edit_text", REV + 1]);
  });

  test("only the text Enter was pressed on, not the one that is open when its turn comes", async () => {
    const v = view();
    v.type(2, "typed");
    void v.corrector.run({ type: "move", line: 4, to: { speaker: 2 } });
    void v.corrector.save();
    void v.corrector.save();
    // From here on it cannot be typed on.
    expect(v.draft()?.save?.step).toBe("waiting");
    v.esc();
    v.type(3, "half a sen");
    await settle();
    v.sent[0]!.answer(applied());
    await settle();
    expect(v.sent.map((s) => s.change)).toEqual([
      { type: "move", line: 4, to: { speaker: 2 } },
      { type: "edit_text", line: 2, text: "typed" },
    ]);
    v.sent[1]!.answer(applied({ rev: REV + 2, lines: [line(2, 1, { text: "typed" })] }));
    await settle();
    expect(v.sent).toHaveLength(2);
    expect(v.state.drafts.map((d) => [d.line, d.text, d.save])).toEqual([[3, "half a sen", null]]);
    expect(v.told).toEqual([]);
  });

  test("two texts waiting: the answer to one is not that of the other", async () => {
    const v = view();
    void v.corrector.run({ type: "move", line: 4, to: { speaker: 2 } });
    v.type(2, "first");
    void v.corrector.save();
    v.esc();
    v.type(3, "second");
    void v.corrector.save();
    await settle();
    v.sent[0]!.answer(applied());
    await settle();
    v.sent[1]!.answer(applied({ rev: REV + 2, lines: [line(2, 1, { text: "first" })] }));
    await settle();
    expect(v.sent[2]!.change).toEqual({ type: "edit_text", line: 3, text: "second" });
    expect(v.sent[2]!.at.rev).toBe(REV + 2);
  });

  test("the line changed while it waited: not over the other words", async () => {
    const v = view();
    void v.corrector.run({ type: "join", line: 1 });
    v.type(1, "typed");
    const saved = v.corrector.save();
    await settle();
    v.sent[0]!.answer(joined);
    await soon(saved);
    expect(v.sent).toHaveLength(1);
    expect(v.draft()).toMatchObject({ text: "typed", now: "text of 1 text of 2", save: null });
    // The edit box says it.
    expect(v.told).toEqual([]);
  });

  test("nothing typed, or blank: not sent", async () => {
    const v = view();
    v.type(2, "text of 2");
    await v.corrector.save();
    expect(v.draft()).toBeNull();
    v.type(2, "  ");
    await v.corrector.save();
    expect(v.draft()?.text).toBe("  ");
    expect(v.told).toEqual([`box: ${refusalText("blank", "edit_text")}`]);
    expect(v.sent).toHaveLength(0);
  });

  test("stale, and the line reads as it did: once more by itself, then not again", async () => {
    const v = view();
    v.type(2, "typed");
    v.store(shown({ rev: REV + 1 }));
    void v.corrector.save();
    await settle();
    v.sent[0]!.answer(stale(REV + 1));
    await settle();
    expect(v.sent[1]!.at.rev).toBe(REV + 1);
    expect(v.told).toEqual([]);
    v.store(shown({ rev: REV + 2 }));
    v.sent[1]!.answer(stale(REV + 2));
    await settle();
    expect(v.sent).toHaveLength(2);
    expect([v.draft()?.text, v.draft()?.save]).toEqual(["typed", null]);
    expect(v.told).toEqual([`box: ${staleText("edit_text")}`]);
  });

  test("stale, and the line reads otherwise: only the button puts the text over it", async () => {
    const v = view();
    v.type(2, "typed");
    v.store(shown({ rev: REV + 1, lines: [line(1, 0), line(2, 1, { text: "changed elsewhere" }), line(3, 2), line(4, 3)] }));
    void v.corrector.save();
    await settle();
    v.sent[0]!.answer(stale(REV + 1));
    await settle();
    expect(v.draft()?.now).toBe("changed elsewhere");
    await v.corrector.save();
    expect(v.sent).toHaveLength(1);
    void v.corrector.save(true);
    await settle();
    expect(v.sent[1]!.change).toEqual({ type: "edit_text", line: 2, text: "typed" });
  });

  test("typed on lines that are being replaced: sent as of those, so the new ones are safe", async () => {
    const v = view();
    v.type(2, "typed");
    // The first page of a newer transcript; the draft goes along when all of it is there.
    v.state.shown = { ...shown({ rev: REV + 1 }), complete: false };
    void v.corrector.save();
    await settle();
    expect(v.sent[0]!.at.rev).toBe(REV);
  });

  test("stale, and it cannot be read again: the text waits for Enter", async () => {
    const v = view();
    v.type(2, "typed");
    v.store(null);
    void v.corrector.save();
    await settle();
    v.sent[0]!.answer(stale(REV + 1));
    await settle();
    expect(v.sent).toHaveLength(1);
    expect([v.draft()?.text, v.draft()?.save]).toEqual(["typed", null]);
  });

  test("refused, or the command failed: the text stays, and why is said at the box", async () => {
    const v = view();
    v.type(2, "typed");
    void v.corrector.save();
    await settle();
    v.sent[0]!.answer({ answer: "refused", why: "busy" });
    await settle();
    void v.corrector.save();
    await settle();
    v.sent[1]!.fail("disk full");
    await settle();
    expect([v.draft()?.text, v.draft()?.save]).toEqual(["typed", null]);
    expect(v.told[0]).toBe(`box: ${refusalText("busy", "edit_text")}`);
    expect(v.told[1]).toMatch(/^box: Could not save your text \(disk full\)/);
  });
});

describe("a text whose edit box is closed", () => {
  const notSaved = "left: Your text for the line at 0:10 is not saved";
  /** Enter, then Esc, or the user goes to another meeting. */
  async function entered(how: "esc" | "left") {
    const v = view();
    v.type(2, "typed");
    void v.corrector.save();
    await settle();
    if (how === "esc") v.esc();
    else v.state.isLeft = true;
    return v;
  }

  for (const how of ["esc", "left"] as const) {
    test(`${how}: saved like any other`, async () => {
      const v = await entered(how);
      v.sent[0]!.answer(applied({ lines: [line(2, 1, { text: "typed" })] }));
      await settle();
      expect([v.state.drafts, v.told]).toEqual([[], []]);
    });

    test(`${how}: it failed or was refused, and that is said where the user is`, async () => {
      for (const [answer, why] of [
        [(v: Awaited<ReturnType<typeof entered>>) => v.sent[0]!.fail("disk full"), " (disk full)."],
        [(v) => v.sent[0]!.answer({ answer: "refused", why: "busy" }), ": the final transcript is not ready yet."],
      ] as [(v: Awaited<ReturnType<typeof entered>>) => void, string][]) {
        const v = await entered(how);
        answer(v);
        await settle();
        expect(v.told).toEqual([notSaved + why]);
        expect(v.state.drafts).toMatchObject([{ line: 2, text: "typed", save: null }]);
        // Closing the app still asks about it.
        expect(unsavedDrafts([v.state.drafts])).toHaveLength(1);
      }
    });

    test(`${how}: stale, and the line reads as it did: once more by itself`, async () => {
      const v = await entered(how);
      v.store(shown({ rev: REV + 1 }));
      v.sent[0]!.answer(stale(REV + 1));
      await settle();
      expect(v.sent[1]!.at.rev).toBe(REV + 1);
      v.store(shown({ rev: REV + 2 }));
      v.sent[1]!.answer(stale(REV + 2));
      await settle();
      expect(v.told).toEqual([`${notSaved}: the transcript changed meanwhile.`]);
    });

    test(`${how}: stale, and the line reads otherwise, or is gone: the text is kept`, async () => {
      for (const [lines, why] of [
        [[line(1, 0), line(2, 1, { text: "others" })], ": the line reads differently now."],
        [[line(1, 0)], ": there is no line any more where you typed it."],
      ] as const) {
        const v = await entered(how);
        v.store(shown({ rev: REV + 1, lines: [...lines] }));
        v.sent[0]!.answer(stale(REV + 1));
        await settle();
        expect([v.sent.length, v.told]).toEqual([1, [notSaved + why]]);
        expect(v.state.drafts).toMatchObject([{ text: "typed", save: null }]);
      }
    });
  }
});
