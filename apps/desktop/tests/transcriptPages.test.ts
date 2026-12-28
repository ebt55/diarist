// `bun test` (apps/desktop): pages of a transcript are never put together from two states.
import { describe, expect, test } from "bun:test";
import type { TranscriptPage } from "../src/lib/generated/TranscriptPage";
import type { ReadLines } from "../src/lib/transcript";
import { TranscriptLoader, TranscriptReader, type PageRequest } from "../src/lib/transcriptPages";
import { RUN, lines } from "./transcriptFixtures";

/** A meeting with `total` lines, and the page the backend answers with. */
function meeting(total: number, rev = 1, run_id: number | null = RUN) {
  const all = lines(...Array.from({ length: total }, (_, n) => n + 1));
  return ({ offset, limit }: PageRequest): TranscriptPage => ({
    run_id,
    rev,
    total,
    lines: all.slice(offset, offset + limit),
  });
}

describe("reading a transcript", () => {
  test("a short one comes in one page", () => {
    const reader = new TranscriptReader();
    const asked = reader.open();
    const { read, next } = reader.take(asked, meeting(300)(asked));
    expect(next).toBeNull();
    expect(read?.complete).toBe(true);
    expect(read?.lines).toHaveLength(300);
  });

  test("a long one shows its first page, then all of it", () => {
    const reader = new TranscriptReader();
    const page = meeting(5_000);
    let step = reader.take(reader.open(), page({ turn: 1, offset: 0, limit: 300 }));
    const first = step.read!;
    expect([first.complete, first.lines.length]).toEqual([false, 300]);
    const shown: number[] = [];
    let pages = 1;
    while (step.next) {
      step = reader.take(step.next, page(step.next));
      if (step.read) shown.push(step.read.lines.length);
      pages++;
    }
    expect(pages).toBe(4);
    // Once more, at the end, and each line once.
    expect(shown).toEqual([5_000]);
    expect(step.read?.complete).toBe(true);
    expect(new Set(step.read?.lines.map((l) => l.id)).size).toBe(5_000);
    // The lines that were on screen already are the same ones.
    expect(step.read?.lines[0]).toBe(first.lines[0]!);
    expect(first.lines).toHaveLength(300);
  });

  test("changed while it was read: all of it once more, in one page", () => {
    const start = meeting(1_000, 4);
    const changes = [meeting(1_000, 5), meeting(1_000, 4, RUN + 1), meeting(999, 4)];
    for (const changed of changes) {
      const reader = new TranscriptReader();
      const asked = reader.open();
      const { next } = reader.take(asked, start(asked));
      const mixed = reader.take(next!, changed(next!));
      expect(mixed.read).toBeNull();
      expect(mixed.next?.offset).toBe(0);
      const { read, next: more } = reader.take(mixed.next!, changed(mixed.next!));
      const whole = changed({ turn: 0, offset: 0, limit: 1_000_000 });
      expect(more).toBeNull();
      expect(read).toEqual({ run_id: whole.run_id, rev: whole.rev, lines: whole.lines, complete: true });
    }
  });

  test("a page with a line missing is not trusted", () => {
    const reader = new TranscriptReader();
    const asked = reader.open();
    const page = meeting(1_000)(asked);
    const step = reader.take(asked, { ...page, lines: page.lines.slice(1) });
    expect(step.read).toBeNull();
    expect(step.next?.offset).toBe(0);
  });

  test("late pages of an earlier reading are dropped", () => {
    const reader = new TranscriptReader();
    const old = reader.open();
    const now = reader.again();
    const nothing = { read: null, next: null };
    expect(reader.isWanted(old)).toBe(false);
    expect(reader.take(old, meeting(10, 1)(old))).toEqual(nothing);
    expect(reader.take(now, meeting(10, 2)(now)).read?.rev).toBe(2);
    // Later than the newer one as well.
    expect(reader.take(old, meeting(10, 1)(old))).toEqual(nothing);
  });

  test("a later page of an earlier reading is dropped too", () => {
    const reader = new TranscriptReader();
    const page = meeting(1_000);
    const { next } = reader.take(reader.open(), page({ turn: 1, offset: 0, limit: 300 }));
    const now = reader.again();
    expect(reader.take(next!, page(next!))).toEqual({ read: null, next: null });
    expect(reader.take(now, page(now)).read?.lines).toHaveLength(1_000);
  });

  test("no transcript yet", () => {
    const reader = new TranscriptReader();
    const asked = reader.open();
    const { read, next } = reader.take(asked, meeting(0, 0, null)(asked));
    expect(read).toEqual({ run_id: null, rev: 0, lines: [], complete: true });
    expect(next).toBeNull();
  });
});

/** A backend whose answers come when the test says so, in any order. */
function slowBackend() {
  const waiting: { offset: number; limit: number; answer: (rev: number) => void; fail: (why: string) => void }[] = [];
  const shown: { rev: number; lines: number; meeting: string | null }[] = [];
  let meetings = 0;
  const loader = new TranscriptLoader<string>({
    meeting: async () => `meeting ${++meetings}`,
    page: (offset, limit) =>
      new Promise((resolve, reject) => {
        waiting.push({
          offset,
          limit,
          answer: (rev) => resolve(meeting(1_000, rev)({ turn: 0, offset, limit })),
          fail: (why) => reject(new Error(why)),
        });
      }),
    show: (read: ReadLines, m) => shown.push({ rev: read.rev, lines: read.lines.length, meeting: m }),
  });
  return { loader, waiting, shown };
}

/** Whatever is ready to go on has gone on. */
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

/** "waits", "done" or what it failed with. */
function outcome(p: Promise<void>): () => string {
  let state = "waits";
  p.then(
    () => (state = "done"),
    (e: Error) => (state = e.message),
  );
  return () => state;
}

describe("readings that overlap", () => {
  test("opened: the meeting comes with the first page only", async () => {
    const { loader, waiting, shown } = slowBackend();
    const open = outcome(loader.open());
    waiting[0]!.answer(1);
    await settle();
    expect(shown).toEqual([{ rev: 1, lines: 300, meeting: "meeting 1" }]);
    expect([open(), loader.isReading]).toEqual(["waits", true]);
    waiting[1]!.answer(1);
    await settle();
    expect(shown[1]).toEqual({ rev: 1, lines: 1_000, meeting: null });
    expect([open(), loader.isReading]).toEqual(["done", false]);
  });

  test("changed between two pages: the meeting is asked for again", async () => {
    const { loader, waiting, shown } = slowBackend();
    void loader.open();
    waiting[0]!.answer(1);
    await settle();
    waiting[1]!.answer(2);
    await settle();
    waiting[2]!.answer(2);
    await settle();
    expect(shown[1]).toEqual({ rev: 2, lines: 1_000, meeting: "meeting 2" });
  });

  test("the older answer comes last, or first: only the newer one is shown", async () => {
    for (const order of [[1, 0], [0, 1]]) {
      const { loader, waiting, shown } = slowBackend();
      void loader.again();
      void loader.again();
      for (const n of order) {
        waiting[n]!.answer(n + 1);
        await settle();
      }
      expect(shown).toEqual([{ rev: 2, lines: 1_000, meeting: "meeting 2" }]);
      expect(loader.isReading).toBe(false);
    }
  });

  test("one that was overtaken is done when the newer one is", async () => {
    const { loader, waiting, shown } = slowBackend();
    const first = outcome(loader.open());
    const second = outcome(loader.again());
    waiting[0]!.answer(1);
    await settle();
    expect([first(), second(), shown.length]).toEqual(["waits", "waits", 0]);
    waiting[1]!.answer(1);
    await settle();
    expect([first(), second(), shown.length]).toEqual(["done", "done", 1]);
  });

  test("a third one, started as soon as the second was done, still counts as reading", async () => {
    const { loader, waiting } = slowBackend();
    void loader.again();
    void loader.again().then(() => void loader.again());
    waiting[0]!.answer(1);
    await settle();
    waiting[1]!.answer(1);
    await settle();
    expect([waiting.length, loader.isReading]).toEqual([3, true]);
  });

  test("an error counts for the newest reading only", async () => {
    const { loader, waiting, shown } = slowBackend();
    const first = outcome(loader.again());
    const second = outcome(loader.again());
    waiting[0]!.fail("busy");
    waiting[1]!.answer(3);
    await settle();
    expect([first(), second(), shown.length]).toEqual(["done", "done", 1]);

    const third = outcome(loader.again());
    waiting[2]!.fail("disk full");
    await settle();
    expect([third(), loader.isReading, shown.length]).toEqual(["disk full", false, 1]);
  });
});
