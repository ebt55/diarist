// `bun test` (apps/desktop): text typed into a line is saved, refused or carried along, never lost.
import { describe, expect, test } from "bun:test";
import type { SegmentView } from "../src/lib/generated/SegmentView";
import {
  answerDrafts,
  editLine,
  enterDraft,
  followDrafts,
  hasUnsaved,
  isEdited,
  leaveDraft,
  lineAt,
  openDraft,
  openIn,
  readDraft,
  reopen,
  saveOver,
  setAside,
  setOpen,
  sharing,
  startOver,
  typeAgain,
  unsavedDrafts,
  type Draft,
  type Drafts,
  type SaveStep,
} from "../src/lib/lineDraft";
import { takeAnswer, type Shown } from "../src/lib/transcript";
import { MEETING, REV, RUN, applied, at, line, lines, shown } from "./transcriptFixtures";

/** Line `n` of `s` in the edit box, with `text` typed. Its key is `n`, not the next one. */
function draft(text?: string, s: Shown = shown(), n = 1): Draft {
  const opened = { ...openDraft(s, s.lines[n]!)!, key: n };
  return text === undefined ? opened : { ...opened, text };
}
const newKey = { key: expect.any(Number) };

const left = (text: string, n = 1): Draft => ({ ...draft(text, shown(), n), open: false });
const saving = (text: string, step: SaveStep = "sent"): Draft => ({ ...draft(text), save: { step, at: at(shown()) } });
const stale = { answer: "stale", run_id: RUN, rev: REV + 1 } as const;
/** Line 2 reads `text` in the next state of the meeting. */
const nextText = (text: string) => shown({ rev: REV + 1, lines: [line(1, 0), line(2, 1, { text })] });
/** The next transcript of the meeting. */
const nextRun = (...list: SegmentView[]) => shown({ runId: RUN + 1, lines: list });

describe("changed and blank", () => {
  const read = (original: string, text: string) => readDraft({ ...draft(text), original });

  test("as it was", () => {
    expect(read("we met", "we met")).toEqual({ text: "we met", changed: false, blank: false });
    // Blanks at the ends do not count.
    expect(read("we met", "  we met \t").changed).toBe(false);
  });

  test("changed: a word, a comma, the blanks between two words", () => {
    expect(read("we met", "we meet")).toEqual({ text: "we meet", changed: true, blank: false });
    expect(read("we met", "we, met").changed).toBe(true);
    expect(read("we met", "we  met")).toEqual({ text: "we  met", changed: true, blank: false });
  });

  test("blank, whatever kind of blank it is", () => {
    for (const text of ["", "   ", "\n", "\u00a0\u3000", "\u0085"]) {
      expect(read("we met", text)).toEqual({ text: "", changed: true, blank: true });
    }
    // Not a blank to the store either.
    expect(read("we met", "\ufeff").blank).toBe(false);
  });

  test("a pasted line break is a space", () => {
    expect(read("we met", "we \r\n\n met").changed).toBe(false);
    expect(read("we met", "we meet\r\ntoday\n").text).toBe("we meet today");
  });
});

describe("E", () => {
  const s = shown();

  test("on the line in the edit box: goes on there", () => {
    const drafts = [draft("typed")];
    expect(editLine(drafts, s, s.lines[1]!)).toBe(drafts);
  });

  test("on another line: only when nothing would be lost", () => {
    for (const open of [[], [draft()], [draft("   ")]]) {
      expect(editLine(open, s, s.lines[2]!)).toEqual([{ ...draft(undefined, s, 2), ...newKey }]);
    }
    expect(editLine([draft("typed")], s, s.lines[2]!)).toBeNull();
  });

  test("on another line while the text is on its way: that one is saved all the same", () => {
    const drafts = editLine([saving("typed")], s, s.lines[2]!)!;
    expect(drafts).toEqual([{ ...saving("typed"), open: false }, { ...draft(undefined, s, 2), ...newKey }]);
    expect(answerDrafts(drafts, applied())).toEqual([drafts[1]]);
  });

  test("each time another text: the store gives the id of a line that is gone again", () => {
    const [first, second] = [openDraft(s, s.lines[1]!)!, openDraft(s, s.lines[1]!)!];
    expect(first.key).not.toBe(second.key);
  });

  test("on a line left with Esc: the text is back, and the others stay", () => {
    const drafts = editLine([left("typed"), left("other", 2)], s, s.lines[1]!)!;
    expect(drafts).toEqual([left("other", 2), { ...draft("typed"), back: true }]);
    expect(startOver(openIn(drafts)!)).toEqual(draft());
  });
});

describe("Esc", () => {
  test("keeps what was typed", () => {
    const drafts = leaveDraft([left("other", 2), draft("typed")]);
    expect(drafts).toEqual([left("other", 2), left("typed")]);
    expect(openIn(drafts)).toBeNull();
  });

  test("keeps nothing when nothing was typed, or no line is there to come back to", () => {
    for (const open of [draft(), draft("  "), { ...draft("typed"), line: null }]) expect(leaveDraft([open])).toEqual([]);
    expect(leaveDraft([])).toEqual([]);
  });

  test("again and again: E brings it back each time", () => {
    const s = shown();
    let drafts: Drafts = [draft("typed")];
    for (let n = 0; n < 3; n++) drafts = editLine(leaveDraft(drafts), s, s.lines[1]!)!;
    expect(drafts).toEqual([{ ...draft("typed"), back: true }]);
  });

  test("closes the edit box and nothing else: a save goes on as it would", () => {
    for (const step of ["waiting", "sent", "stale", "due", "resent"] as const) {
      expect(leaveDraft([saving("typed", step)])).toEqual([{ ...saving("typed", step), open: false }]);
    }
    const drafts = leaveDraft([saving("typed")]);
    expect(answerDrafts(drafts, applied())).toEqual([]);
    expect(answerDrafts(drafts, stale)[0]).toMatchObject({ open: false, save: { step: "stale" } });
  });
});

test("a line in the edit box is not split, joined or moved", () => {
  expect(isEdited([draft()], 2)).toBe(true);
  // Joined into the line before it.
  expect(isEdited([draft()], 1, 2)).toBe(true);
  expect(isEdited([draft()], 3)).toBe(false);
  expect(isEdited([left("typed")], 2)).toBe(false);
  expect(isEdited([], 2)).toBe(false);
});

describe("Enter", () => {
  test("saves the line on the state it was typed on", () => {
    const d = draft(" we meet ");
    const named = { meeting_id: MEETING, run_id: RUN, rev: REV, undo_since: 2 };
    expect(enterDraft(d, 2)).toEqual({
      kind: "save",
      draft: { ...d, save: { step: "sent", at: named } },
      at: named,
      change: { type: "edit_text", line: 2, text: "we meet" },
    });
  });

  test("nothing typed: closes; blank: stays; no line: stays", () => {
    expect(enterDraft(draft(), 0).kind).toBe("close");
    expect(enterDraft(draft("  "), 0).kind).toBe("blank");
    expect(enterDraft({ ...draft("typed"), line: null }, 0).kind).toBe("gone");
  });

  test("pressed again before the answer: waits", () => {
    for (const step of ["sent", "stale", "resent"] as const) {
      expect(enterDraft(saving("typed", step), 0).kind).toBe("wait");
    }
  });

  test("never puts the text over a line that reads otherwise now; the button does", () => {
    const d = openIn(followDrafts([draft("typed")], nextText("new words")))!;
    expect(enterDraft(d, 0).kind).toBe("differs");
    const over = saveOver(d, 0);
    if (over.kind !== "save") throw new Error(over.kind);
    expect(over.change).toEqual({ type: "edit_text", line: 2, text: "typed" });
    expect(over.at.rev).toBe(REV + 1);
    // From here on the line counts as the user saw it then.
    expect(over.draft).toMatchObject({ original: "new words", now: null });
    expect(startOver(d)).toMatchObject({ text: "new words", original: "new words", now: null });
  });
});

describe("the answer to a save", () => {
  const other = left("other", 2);

  test("saved, or nothing to save: done", () => {
    expect(answerDrafts([other, saving("typed")], applied())).toEqual([other]);
    expect(answerDrafts([other, saving("typed")], { answer: "refused", why: "no_change" })).toEqual([other]);
  });

  test("refused or failed: the text stays in the edit box", () => {
    const answers = [{ answer: "refused", why: "busy" }, { answer: "refused", why: "not_there" }, null] as const;
    const back = { ...draft("typed"), failed: true };
    for (const answer of answers) expect(answerDrafts([other, saving("typed")], answer)).toEqual([other, back]);
  });

  test("another line was opened meanwhile: that one is left alone", () => {
    const drafts = [...leaveDraft([saving("typed")]), draft("next", shown(), 2)];
    expect(answerDrafts(drafts, applied())).toEqual([draft("next", shown(), 2)]);
  });
});

describe("a stale save", () => {
  test("goes out once more by itself when the line reads as it did", () => {
    const start = shown();
    const first = enterDraft(draft("typed", start), start.undo.since);
    if (first.kind !== "save") throw new Error(first.kind);
    expect(takeAnswer(start, first.at, stale).load).toBe(true);
    let drafts = answerDrafts([first.draft], stale);
    expect(openIn(drafts)?.save?.step).toBe("stale");
    // Not on what was refused already.
    expect(followDrafts(drafts, start)).toEqual(drafts);

    // Somebody was renamed: the same lines, another revision.
    drafts = followDrafts(drafts, shown({ rev: REV + 1 }));
    expect(openIn(drafts)?.save?.step).toBe("due");
    const second = enterDraft(openIn(drafts)!, start.undo.since);
    if (second.kind !== "save") throw new Error(second.kind);
    expect(second.at.rev).toBe(REV + 1);
    expect(second.change).toEqual(first.change);
    expect(answerDrafts([second.draft], applied())).toEqual([]);

    // Stale again: now it is up to the user.
    drafts = answerDrafts([second.draft], { ...stale, rev: REV + 2 });
    expect(drafts).toEqual([{ ...draft("typed"), rev: REV + 1, failed: true }]);
  });

  test("stays when the line reads otherwise, or is gone", () => {
    const [differs] = followDrafts([saving("typed", "stale")], nextText("new words"));
    expect(differs).toMatchObject({ save: null, now: "new words", text: "typed" });
    const [gone] = followDrafts([saving("typed", "stale")], nextRun());
    expect(gone).toMatchObject({ save: null, line: null, text: "typed" });
  });

  test("read again before the answer came: sent again at once", () => {
    const drafts = followDrafts([saving("typed")], shown({ rev: REV + 1 }));
    expect(drafts[0]!.save?.step).toBe("sent");
    expect(answerDrafts(drafts, stale)[0]!.save?.step).toBe("due");
    // Another transcript is shown since the answer was given: a later state all the same.
    const other = followDrafts([saving("typed")], nextRun(line(22, 1, { text: "text of 2" })));
    expect(answerDrafts(other, stale)[0]).toMatchObject({ line: 22, save: { step: "due" } });
  });

  test("due, and the line changed before it was sent: not any more", () => {
    const [due] = followDrafts([saving("typed", "stale")], shown({ rev: REV + 1 }));
    const [now] = followDrafts([due!], { ...nextText("new words"), rev: REV + 2 });
    expect(now).toMatchObject({ save: null, now: "new words" });
  });

  test("the transcript cannot be read: back in the user's hands", () => {
    expect(answerDrafts([saving("typed", "stale")], null)).toEqual([{ ...draft("typed"), failed: true }]);
  });
});

describe("the lines change under a draft", () => {
  const follow = (d: Draft, s: Shown): Draft | undefined => followDrafts([d], s)[0];

  test("a correction of another line leaves it alone", () => {
    const start = shown();
    const answer = applied({ lines: [line(1, 0, { text: "other" })] });
    const after = takeAnswer(start, at(start), answer).shown;
    expect(follow(draft("typed", start), after)).toEqual({ ...draft("typed"), rev: REV + 1 });
    expect(follow(left("typed"), after)).toEqual({ ...left("typed"), rev: REV + 1 });
  });

  test("its own line reads otherwise: both are shown", () => {
    const now = follow(draft("typed"), nextText("new words"))!;
    expect(now).toMatchObject({ line: 2, original: "text of 2", now: "new words", text: "typed" });
    // Back as it was: nothing to say any more.
    expect(follow(now, shown({ rev: REV + 2 }))?.now).toBeNull();
    // The new line says what was typed: nothing to save.
    expect(enterDraft({ ...now, text: "new words" }, 0).kind).toBe("close");
  });

  test("a finished job: the line at the same time, with another id", () => {
    const same = nextRun(line(21, 0), line(22, 1, { text: "text of 2", end_ms: 18_300 }));
    expect(follow(draft("typed"), same)).toMatchObject({ runId: RUN + 1, line: 22, now: null, end_ms: 18_300 });
    const other = nextRun(line(21, 0, { end_ms: 40_000, text: "one long line" }));
    expect(follow(draft("typed"), other)).toMatchObject({ line: 21, now: "one long line", text: "typed" });
    // One left with Esc goes along, and E on the new line brings it back.
    const drafts = followDrafts([left("typed")], same);
    expect(openIn(editLine(drafts, same, same.lines[1]!)!)).toMatchObject({ line: 22, text: "typed", back: true });
  });

  test("no line at its place: the text is kept, but goes over nothing", () => {
    const beside = [line(21, 0, { end_ms: 10_000 }), line(22, 2)];
    const otherChannel = [line(21, 1, { channel: "mic" })];
    for (const list of [beside, otherChannel, []]) {
      const now = follow(draft("typed"), nextRun(...list))!;
      expect(now).toMatchObject({ line: null, now: null, text: "typed" });
      expect(enterDraft(now, 0).kind).toBe("gone");
      expect(hasUnsaved(now)).toBe(true);
      // Left with Esc, there is no line to press E on.
      expect(follow(left("typed"), nextRun(...list))).toBeUndefined();
      // Unless it is being saved: what becomes of it is still to be said.
      expect(follow({ ...saving("typed"), open: false }, nextRun(...list))).toMatchObject({ line: null, text: "typed" });
    }
  });

  test("nothing typed yet: opens again on the new text, and is the same edit box", () => {
    const after = nextRun(line(21, 0), line(22, 1, { text: "new words" }));
    expect(follow(draft(), after)).toEqual(draft(undefined, after));
    expect(follow(draft(), nextRun())).toBeUndefined();
  });

  test("read again before the answer: still being saved", () => {
    const once = follow(saving("typed"), nextText("typed"))!;
    const twice = follow(once, { ...nextText("typed"), rev: REV + 2 })!;
    expect(twice.save?.step).toBe("sent");
    expect(answerDrafts([twice], applied())).toEqual([]);
  });

  test("an older state that comes late moves nothing back", () => {
    const now = follow(draft("typed"), shown({ rev: REV + 2, lines: [line(1, 0), line(2, 1, { text: "new words" })] }))!;
    expect(follow(now, shown())).toEqual(now);
    expect(follow(now, nextText("in between"))).toEqual(now);
    // Of another transcript the number says nothing.
    expect(follow(now, nextRun(line(22, 1)))).toMatchObject({ runId: RUN + 1, line: 22, rev: REV });
  });

  test("only the first page is here: wait for the rest", () => {
    const drafts = [draft("typed")];
    expect(followDrafts(drafts, shown({ rev: REV + 1, complete: false, lines: lines(1) }))).toBe(drafts);
  });
});

describe("the button of a message", () => {
  test("Open it: the text that could not be saved, in its edit box again", () => {
    const { key } = draft();
    expect(reopen([left("other", 2), left("typed")], key)).toEqual([left("other", 2), { ...draft("typed"), back: true }]);
    // It is open already, or gone.
    for (const drafts of [[draft("typed")], [left("other", 2)]]) expect(reopen(drafts, key)).toBe(drafts);
    // Another one is open and not saved: the user goes to that one first.
    expect(reopen([left("typed"), draft("other", shown(), 2)], key)).toBeNull();
    expect(reopen([left("typed"), draft(undefined, shown(), 2)], key)).toEqual([{ ...draft("typed"), back: true }]);
  });

  test("it finds the text after a finished job, on a line with another id", () => {
    const same = nextRun(line(21, 0), line(22, 1, { text: "text of 2" }));
    expect(openIn(reopen(followDrafts([left("typed")], same), draft().key)!)).toMatchObject({ line: 22, text: "typed" });
  });

  const mine = line(2, 1, { text: "my careful words" });

  test("Edit my text again: the words from before, to be saved with Enter", () => {
    const drafts = typeAgain([left("other", 3)], shown(), [mine])!;
    const again = openIn(drafts)!;
    expect(again).toMatchObject({ line: 2, original: "text of 2", text: "my careful words", now: null, back: true, save: null });
    expect(enterDraft(again, 0)).toMatchObject({ kind: "save", change: { line: 2, text: "my careful words" } });
    expect(drafts).toHaveLength(2);
    // Start over: the line as it reads.
    expect(startOver(again).text).toBe("text of 2");
    // E alone, without the button, never brings them.
    expect(openIn(editLine([], shown(), shown().lines[1]!)!)?.text).toBe("text of 2");
  });

  test("Edit my text again, after its line was cut in two, or is gone", () => {
    const cut = shown({ lines: [line(7, 0, { end_ms: 9_000 }), line(8, 1, { end_ms: 12_000 }), line(9, 2, { start_ms: 13_000, end_ms: 18_000 })] });
    expect(openIn(typeAgain([], cut, [mine])!)).toMatchObject({ line: 9, text: "my careful words" });
    const gone = openIn(typeAgain([], shown({ lines: [line(7, 0)] }), [mine])!)!;
    expect(gone).toMatchObject({ line: null, text: "my careful words" });
    expect(enterDraft(gone, 0).kind).toBe("gone");
  });

  test("Edit my text again: not over another text that is not saved", () => {
    expect(typeAgain([draft("typed", shown(), 2)], shown(), [mine])).toBeNull();
    // An older one that was left on this line goes, unless Enter was pressed on it.
    expect(typeAgain([left("typed")], shown(), [mine])).toHaveLength(1);
    for (const own of [saving("typed"), { ...left("typed"), failed: true }]) {
      expect(typeAgain([own], shown(), [mine])?.map((d) => [d.text, d.open])).toEqual([["typed", false], ["my careful words", true]]);
    }
  });

  test("lines that are one line now come back in one text, in reading order", () => {
    // Line 2 was cut twice inside a text; without it there are lines 1 to 3 again.
    const [a, b] = [{ ...mine, end_ms: 13_000 }, line(8, 1, { start_ms: 13_000, end_ms: 15_000, text: "and more" })];
    const third = line(3, 2, { text: "something else" });
    expect(sharing(shown(), [a, b, third])).toEqual([[a, b], [third]]);
    expect(openIn(typeAgain([], shown(), [a, b])!)).toMatchObject({ line: 2, original: "text of 2", text: "my careful words and more" });
    // Typed behind the last word, or before the first: such a line has no time of its own.
    const [behind, before] = [18_000, 10_000].map((ms) => ({ ...b, start_ms: ms, end_ms: ms }));
    expect(sharing(shown(), [mine, behind!, third])).toEqual([[mine, behind!], [third]]);
    expect(sharing(shown(), [before!, mine])).toEqual([[before!, mine]]);
    expect(openIn(typeAgain([], shown(), [before!, mine])!)).toMatchObject({ line: 2, text: "and more my careful words" });
    // Alone it has no line.
    expect(sharing(shown(), [behind!])).toEqual([[behind!]]);
    expect(openIn(typeAgain([], shown(), [behind!])!)).toMatchObject({ line: null, text: "and more" });
  });

  test("the id of a line that is gone can belong to another one by now", () => {
    const later = shown({ lines: [line(1, 0), line(5, 1), line(2, 9)] });
    expect(lineAt(later, mine)?.id).toBe(5);
    expect(lineAt(shown({ lines: [line(2, 1, { channel: "mic" })] }), mine)).toBeNull();
  });
});

describe("a search hit in a meeting with an open text", () => {
  test("the text is put aside, and counts as not saved until the user has seen it again", () => {
    const [aside] = setAside([draft("typed")]);
    expect(aside).toEqual({ ...left("typed"), failed: true });
    expect(unsavedDrafts([[aside!]])).toHaveLength(1);
    expect(openIn(reopen([aside!], aside!.key)!)?.text).toBe("typed");
  });

  test("one on its way is saved behind the closed box, and counts only if that does not work", () => {
    expect(setAside([saving("typed")])).toEqual([{ ...saving("typed"), open: false }]);
  });

  test("nothing typed: the box stays as it is", () => {
    for (const drafts of [[], [draft()], [draft("  ")], [left("typed")]]) expect(setAside(drafts)).toBe(drafts);
  });
});

describe("Enter, and it could not be saved", () => {
  // Enter, Esc, and then the answer: it failed.
  const [lost] = answerDrafts(leaveDraft([saving("typed")]), null);
  const counts = (...drafts: Draft[]) => unsavedDrafts([drafts]).length;

  test("the user takes it for saved: it counts until he has seen it again", () => {
    expect(lost).toMatchObject({ open: false, save: null, failed: true });
    expect(counts(lost!)).toBe(1);
    const open = reopen([lost!], lost!.key)!;
    expect(counts(...open)).toBe(1);
    // Now he leaves it himself.
    expect(leaveDraft(open)).toEqual([{ ...left("typed"), back: true }]);
    expect(counts(...leaveDraft(open))).toBe(0);
  });

  test("a new transcript without its line does not drop it", () => {
    const [kept] = followDrafts([lost!], nextRun());
    expect(kept).toMatchObject({ line: null, text: "typed", failed: true });
    expect(counts(kept!)).toBe(1);
    expect(openIn(reopen([kept!], kept!.key)!)).toMatchObject({ line: null, text: "typed" });
  });

  test("the same when it was answered with other words on the line, or none", () => {
    const closed = { ...saving("typed", "stale"), open: false };
    for (const next of [nextText("new words"), nextRun()]) {
      expect(followDrafts([closed], next)).toMatchObject([{ text: "typed", save: null, failed: true }]);
    }
  });

  test("Enter once more: on its way again", () => {
    const again = enterDraft(openIn(reopen([lost!], lost!.key)!)!, 0);
    expect(again).toMatchObject({ kind: "save", draft: { failed: false, save: { step: "sent" } } });
  });

  test("in the edit box without a line, while it is on its way: Esc does not drop it", () => {
    const [gone] = followDrafts([saving("typed")], nextRun());
    expect(leaveDraft([gone!])).toEqual([{ ...gone!, open: false }]);
  });
});

test("closing the app asks about texts in an edit box, in any meeting", () => {
  const meetings = new Map<number, Drafts>([
    [3, [left("other", 2), draft("typed")]],
    [4, [draft()]],
    [5, [draft("  ")]],
    [6, [left("typed")]],
    [7, [saving("sent")]],
    // Enter, then Esc: the user takes it for saved.
    [8, [{ ...saving("on its way"), open: false }]],
  ]);
  expect(unsavedDrafts(meetings.values()).map((d) => d.text)).toEqual(["typed", "sent", "on its way"]);
  expect(unsavedDrafts([])).toEqual([]);
});

test("the edit box closes without touching the drafts beside it", () => {
  const other = left("other", 2);
  expect(setOpen([draft("typed"), other], null)).toEqual([other]);
  expect(setOpen([other, draft("typed")], draft("typed more"))).toEqual([other, draft("typed more")]);
});
