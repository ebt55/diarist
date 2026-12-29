// `bun test` (apps/desktop): every refusal and state has words, and plain ones.
import { describe, expect, test } from "bun:test";
import {
  OPEN_FIRST,
  OPEN_UNSAVED,
  SAVE_OVER,
  START_OVER,
  OPEN_TEXT,
  QUIT_MOVE,
  STILL_LOADING,
  TYPE_AGAIN,
  checkedText,
  closeDialog,
  draftNote,
  editedText,
  failedText,
  inMeeting,
  joinDialog,
  manyNotSavedText,
  mergedText,
  notSavedText,
  otherDraftText,
  refusalText,
  restoreDialog,
  restoredText,
  staleText,
  unsavedText,
  usedNewText,
  type CorrectionType,
  type NotSaved,
} from "../src/lib/correctionText";
import type { Refusal } from "../src/lib/generated/Refusal";
import { openDraft, type Draft } from "../src/lib/lineDraft";
import { line, shown } from "./transcriptFixtures";

const TYPES: CorrectionType[] = [
  "edit_text",
  "move",
  "split",
  "join",
  "undo",
  "restore",
  "keep_mine",
  "use_model",
  "place_here",
  "discard",
];
const REFUSALS: Refusal[] = [
  "busy",
  "nothing_to_undo",
  "no_change",
  "blank",
  "same_person",
  "edge",
  "no_next_line",
  "not_waiting",
  "other_channel",
  "not_there",
];
/** Line 2 in the edit box, with something typed. */
const draft = (over: Partial<Draft> = {}): Draft => {
  const s = shown();
  return { ...openDraft(s, s.lines[1]!)!, text: "typed", ...over };
};

describe("what is said about corrections", () => {
  test("a blank line, a blank place", () => {
    expect(refusalText("blank", "edit_text")).toBe(
      "A line cannot be left blank. Type what was said, or press Esc to keep the line as it was.",
    );
    expect(refusalText("blank", "place_here")).toContain("Select fewer words");
  });

  test("nothing to join: the last line, or the last one of its channel", () => {
    const last = refusalText("no_next_line", "join", true);
    expect(last).toBe(
      "This is the last line, so there is no next line to join. To join two lines, select the first one and press Shift+J.",
    );
    expect(refusalText("no_next_line", "join")).toContain("same channel (microphone or system audio)");
  });

  test("the text of an edit is still there", () => {
    expect(refusalText("busy", "edit_text")).toContain("Your text stays");
    expect(refusalText("busy", "join")).not.toContain("Your text");
    expect(staleText("edit_text")).toContain("Press Enter to save it");
    expect(refusalText("not_there", "edit_text")).toBe(staleText("edit_text"));
    expect(failedText("edit_text", "disk full")).toContain("(disk full); it is still here");
    expect(failedText("move", "disk full")).toStartWith("Move failed (disk full); nothing was changed");
  });

  test("a draft whose line changed or went", () => {
    expect(draftNote(draft())).toBeNull();
    expect(draftNote(draft({ line: null }))).toContain("Copy your text");
    const differs = draftNote(draft({ now: "new words" }))!;
    expect(differs).toContain("Enter does not save");
    expect(differs).toContain(SAVE_OVER);
    // It reads what the user typed: nothing to choose.
    expect(draftNote(draft({ now: "typed" }))).toBeNull();
    expect(draftNote(draft({ back: true }))).toContain(START_OVER);
    // What it reads now matters more than where the text comes from.
    expect(draftNote(draft({ back: true, now: "new words" }))).toBe(differs);
  });

  test("where the unsaved text is", () => {
    expect(otherDraftText(754_000)).toContain("the line at 12:34");
    const one = { title: "Weekly sync", startMs: 754_000, hasLine: true };
    expect(closeDialog([one]).message).toStartWith(
      `The text you typed in "Weekly sync" at 12:34 is not saved yet and will be lost.`,
    );
    expect(closeDialog([one, { title: "", startMs: 5_000, hasLine: true }]).message).toStartWith(
      `The texts you typed in "Weekly sync" at 12:34, "Untitled meeting" at 0:05 are not saved yet and will be lost.`,
    );
  });

  test("closing: Enter in the line where there is one, else copy the text", () => {
    const [one, orphan] = [true, false].map((hasLine) => ({ title: "Weekly sync", startMs: 0, hasLine }));
    const ends = (...texts: Parameters<typeof closeDialog>[0]) => closeDialog(texts).message.split("lost. ")[1];
    expect(ends(one!, one!)).toBe("To save, choose Cancel, then press Enter in the line.");
    expect(ends(orphan!)).toBe("To keep it, choose Cancel, then copy the text.");
    expect(ends(one!, orphan!)).toContain("press Enter in the line. Where the line is gone, copy the text.");
  });

  test("closing while recording: the recording ends as well", () => {
    const one = { title: "Weekly sync", startMs: 0, hasLine: true };
    expect(closeDialog([one], "Standup").message).toContain(
      `will be lost. The recording "Standup" ends, too; Diarist finishes it at its next start. To save, choose`,
    );
    expect(closeDialog([one], "").message).toContain(`The recording "Untitled meeting" ends, too`);
    expect(closeDialog([one], null).message).not.toContain("recording");
  });

  test("an update or a move that waits for a text names the meeting and what to do", () => {
    const one = { title: "Weekly sync", startMs: 62_000, hasLine: true };
    expect(unsavedText([one], "update")).toBe(
      'The text you typed in "Weekly sync" at 1:02 is not saved yet. ' +
        "Press Enter in the line to save it, or Esc to leave it. Then update.",
    );
    const two = unsavedText([one, { title: "", startMs: 5_000, hasLine: false }], "move");
    expect(two).toStartWith('The texts you typed in "Weekly sync" at 1:02, "Untitled meeting" at 0:05 are not saved yet.');
    expect(two).toEndWith("Then move the data folder.");
    expect(unsavedText([{ ...one, hasLine: false }], "move")).toContain("Copy it if you need it, then close it.");
  });

  test("Restore that reaches into other lines shows them, and how the words come back", () => {
    const own = line(1, 0, { start_ms: 47_000 });
    const tom = line(2, 1, { start_ms: 62_000, speaker_name: "Tom", text: "my words here" });
    const one = restoreDialog(own, [tom]).message.split("\n");
    expect(one[0]).toBe("What you typed at 0:47 reaches into this line, too:");
    expect(one[1]).toBe("1:02 Tom: “my words here”");
    expect(one[2]).toStartWith("Both go back to the original text together. If they were one line before, they are one again.");
    expect(one[2]).toContain(TYPE_AGAIN);
    const two = restoreDialog(own, [tom, { ...tom, start_ms: 70_000, text: "a word ".repeat(40).trim() }]).message;
    expect(two).toContain("reaches into these 2 lines, too:");
    expect(two).toContain("All 3 go back to the original text together.");
    expect(two).toContain("1:10 Tom: “a word");
    expect(two).toContain("a…”");
  });

  test("after it: which line, and how many more", () => {
    expect(restoredText(47_000, 0)).toBe("Original text restored at 0:47.");
    expect(restoredText(47_000, 1)).toBe("Original text restored at 0:47 and in 1 more line.");
    expect(usedNewText(47_000, 2)).toBe("The new text is used at 0:47 and in 2 more lines.");
    expect(usedNewText(null, 0)).toBe("The new text is used.");
  });

  test("a message about a meeting that was left names it", () => {
    expect(inMeeting("Weekly sync", "The echo words are back")).toBe('"Weekly sync": The echo words are back');
    expect(inMeeting("", "Done")).toBe('"Untitled meeting": Done');
  });

  test("check who this is: a name can be right, a number can only be left", () => {
    expect(checkedText({ name: "Dana", display_name: "Dana" })).toBe("The name is right");
    expect(checkedText({ name: "Speaker 3", display_name: null })).toBe("Leave as Speaker 3");
  });

  test("a merged speaker is named, and another voice of the same person told by its time", () => {
    expect(mergedText({ name: "Speaker 3", talk_ms: 3_000 }, "Dana")).toBe("Speaker 3");
    for (const name of ["Dana", "dana"]) expect(mergedText({ name, talk_ms: 63_000 }, "Dana")).toBe("another voice of Dana (1:03)");
  });

  test("a text that is not saved, when its edit box is not there to say so", () => {
    const text = (why: NotSaved, over: Partial<Draft> = {}) => notSavedText(draft({ start_ms: 47_000, ...over }), why);
    const start = "Your text for the line at 0:47 is not saved";
    expect(text({ error: "disk full" })).toBe(`${start} (disk full).`);
    expect(text("busy")).toBe(`${start}: the final transcript is not ready yet.`);
    for (const why of ["stale", "not_there"] as const) expect(text(why)).toBe(`${start}: the transcript changed meanwhile.`);
    // What became of the line says more than the answer.
    expect(text("stale", { now: "new words" })).toBe(`${start}: the line reads differently now.`);
    expect(text("stale", { line: null })).toBe(`${start}: there is no line any more where you typed it.`);
  });

  test("a join that takes the words of somebody else, over a line in between", () => {
    const dana = line(1, 6, { speaker_id: 1, speaker_name: "Dana", start_ms: 62_000 });
    const kim = line(2, 7, { speaker_id: 3, speaker_name: "Kim", start_ms: 65_000 });
    const tom = line(3, 8, { speaker_id: 2, speaker_name: "Tom", start_ms: 70_000, text: "a word ".repeat(40).trim() });
    const text = joinDialog(dana, tom, [kim]).message;
    expect(text).toStartWith("Tom's line at 1:10, “a word a word");
    expect(text).toContain("a…”, becomes part of Dana's line at 1:02. Its words then count as said by Dana.");
    expect(text).toEndWith("Kim's line at 1:05 stays, after the joined one.");
    const own = joinDialog(dana, { ...tom, speaker_id: 1, speaker_name: "Dana", text: "yes" }, [kim, kim]).message;
    expect(own).toBe(
      "Dana's line at 1:10, “yes”, becomes part of Dana's line at 1:02. The 2 lines between them stay, after the joined one.",
    );
  });

  test("everything has words, whole sentences without jargon", () => {
    const all = [
      ...REFUSALS.flatMap((why) => TYPES.map((type) => refusalText(why, type))),
      ...TYPES.map(staleText),
        ...TYPES.map((type) => failedText(type, "disk full")),
      draftNote(draft({ now: "new words" }))!,
      draftNote(draft({ line: null }))!,
      draftNote(draft({ back: true }))!,
      editedText(0),
      SAVE_OVER,
      START_OVER,
      otherDraftText(0),
      joinDialog(line(1, 0), line(2, 1), []).message,
      ...Object.values(closeDialog([{ title: "Weekly sync", startMs: 0, hasLine: true }])),
      ...Object.values(restoreDialog(line(1, 0), [line(2, 1)])),
      ...Object.values(QUIT_MOVE),
      ...[restoredText(0, 1), usedNewText(0, 1), unsavedText([{ title: "Weekly sync", startMs: 0, hasLine: true }], "move")],
      ...[OPEN_TEXT, OPEN_FIRST, OPEN_UNSAVED, TYPE_AGAIN, STILL_LOADING, manyNotSavedText(3)],
    ];
    for (const text of all) {
      expect(text).toMatch(/^[A-Z3]/);
      expect(text).not.toMatch(/undefined|\b(runs?|revisions?|segments?|stale|store|drafts?|passages?)\b/i);
    }
  });
});
