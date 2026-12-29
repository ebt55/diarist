// `bun test` (apps/desktop): everything Review lists has words, and plain ones.
import { describe, expect, test } from "bun:test";
import type { EditKind } from "../src/lib/generated/EditKind";
import type { EditState } from "../src/lib/generated/EditState";
import type { Reason } from "../src/lib/generated/Reason";
import type { ReviewItem } from "../src/lib/generated/ReviewItem";
import type { UnresolvedName } from "../src/lib/generated/UnresolvedName";
import { gapTarget, placeMode, wordsTarget } from "../src/lib/placing";
import { decisionsFor, waitingOf } from "../src/lib/review";
import {
  PLACE_CHANGED,
  PLACE_KEYS,
  chosenText,
  decisionDialog,
  decisionText,
  didText,
  dismissText,
  exportText,
  giveDialog,
  nameText,
  noPlaceText,
  placeText,
  readingsOf,
  waitingText,
  whyText,
} from "../src/lib/reviewText";
import { REV, RUN, reviewItem, word } from "./transcriptFixtures";

const REASONS = (
  "neighbours time context second repeats words ends place speaker none_there new_speech other_words covered " +
  "text speakers action wording others lost gained legacy"
).split(" ") as Reason[];
const KINDS: EditKind[] = ["text", "reassign", "split", "join"];
const STATES: EditState[] = ["check", "unplaced", "applied"];
const NAME = { person: 3, name: "Anna", channel: "loopback", start_ms: 62_000, end_ms: 63_000 } as const;

/** Its readings, the text in brackets. */
const read = (over: Partial<ReviewItem>) =>
  readingsOf(reviewItem(over)).map((r) => `${r.label}: ${r.before} [${r.text ?? "|"}] ${r.after}`.trim());

describe("what stands where", () => {
  test("a text to check: mine, the new one, and the earlier one if that is a third", () => {
    expect(read({ state: "check", new: "the car nets" })).toEqual([
      "Your text: we order [the carpets] next week",
      "New transcript: we order [the car nets] next week",
      "Earlier transcript:  [the car pets]",
    ]);
    expect(read({ state: "check", new: "the car pets" })).toHaveLength(2);
    // Nothing is there now: that is what is new.
    expect(read({ state: "check", new: "" })[1]).toBe("New transcript: we order [] next week");
  });

  test("a text that waits: mine, and what to look for", () => {
    expect(read({})).toEqual(["Your text: we order [the carpets] next week", "Earlier transcript: we order [the car pets] next week"]);
  });

  test("a line that was moved, and one with other words now", () => {
    const moved = { kind: "reassign", mine: null, old: "Yes.", before: "a", after: "b" } as const;
    expect(read({ ...moved, state: "check", new: "Yes." })).toEqual(["The line: a [Yes.] b"]);
    expect(read({ ...moved, state: "check", new: "Yes, but" })).toEqual(["The line: a [Yes, but] b", "Earlier transcript:  [Yes.]"]);
    expect(read(moved)).toEqual(["The line: a [Yes.] b"]);
  });

  test("a cut and a join show the spot", () => {
    expect(read({ kind: "split", mine: null, old: "" })).toEqual(["Cut: we order [|] next week"]);
    expect(read({ kind: "join", mine: null, old: "" })).toEqual(["Joined: we order [|] next week"]);
  });

  test("words deleted with their whole channel", () => {
    expect(read({ state: "applied", mine: "", new: "" })).toEqual(["Deleted:  [the car pets]"]);
    expect(whyText(reviewItem({ state: "applied", mine: "", reason: null, channel: "mic" }))).toContain("the microphone");
  });
});

describe("the buttons", () => {
  const texts = (over: Partial<ReviewItem>) => {
    const item = reviewItem(over);
    return decisionsFor(item).map((d) => decisionText(d, item));
  };

  test("say what they do for a text, a speaker and deleted words", () => {
    expect(texts({ state: "check" })).toEqual(["Keep mine", "Use the new text"]);
    expect(texts({ state: "check", kind: "reassign", mine: null })).toEqual(["Keep mine", "Use the new speaker"]);
    // A split whose move is to be checked.
    expect(texts({ state: "check", kind: "split", mine: null })).toEqual(["Keep mine", "Use the new speaker"]);
    expect(texts({ state: "applied", mine: "" })).toEqual(["Bring the words back"]);
    expect(texts({})).toEqual(["Choose its place…", "Discard…"]);
  });

  test("Discard asks and names what goes with it", () => {
    const ask = (closes: EditKind[]) => decisionDialog("discard", reviewItem({ closes }))!.message;
    expect(ask([])).toBe("Your text “the carpets” at 1:02 is not used, and Diarist does not ask about it again.");
    expect(ask(["split"])).toEndWith("again. A split of yours waits inside it and goes with it.");
    expect(ask(["split", "join", "split"])).toEndWith("again. 2 splits and a join of yours wait inside it and go with it.");
    expect(ask(["reassign"])).toEndWith("again. A move of yours waits inside it and goes with it.");
    expect(decisionDialog("discard", reviewItem({ mine: null, kind: "join" }))!.message).toStartWith("Your correction at 1:02");
    const long = decisionDialog("discard", reviewItem({ mine: "many words ".repeat(40) }))!.message;
    expect(long.length).toBeLessThan(180);
  });

  test("the others are made at once, unless something goes with them", () => {
    expect(decisionDialog("keep_mine", reviewItem({ state: "check", closes: ["split"] }))).toBeNull();
    expect(decisionDialog("use_model", reviewItem({ state: "check" }))).toBeNull();
    const ask = (...closes: EditKind[]) => decisionDialog("use_model", reviewItem({ state: "check", closes }))!;
    expect([ask("split").title, ask("split").confirmLabel]).toEqual(["Use the new text?", "Use the new text"]);
    // They are on screen: nothing waits.
    expect(ask("reassign").message).toBe("Your text at 1:02 is taken out of the line. A move of yours goes with it.");
    expect(ask("reassign", "reassign").message).toEndWith("the line. 2 moves of yours go with it.");
    expect(ask("split", "reassign").message).toEndWith("the line. A split and a move of yours go with it.");
  });
});

test("what the user did", () => {
  expect(didText(reviewItem())).toBe("You changed the text");
  expect(didText(reviewItem({ mine: "" }))).toBe("You deleted words");
  expect(didText(reviewItem({ old: "" }))).toBe("You added words");
  expect(didText(reviewItem({ kind: "reassign", mine: null, to: "Tom" }))).toBe("You moved this line to Tom");
  expect(didText(reviewItem({ kind: "split", mine: null, to: null }))).toBe("You split this line");
  const cut = didText(reviewItem({ kind: "split", mine: null, to: "Tom" }));
  expect(cut).toBe("You split this line and moved the second part to Tom");
});

test("what is chosen can be heard", () => {
  const words = [word(1, 1, "we"), word(2, 1, "order")];
  expect(chosenText(wordsTarget(1, 0, 1), words)).toBe("we order");
  expect([0, 1, 2].map((n) => chosenText(gapTarget(1, n), words))).toEqual(["Before “we”", "Between “we” and “order”", "After “order”"]);
  expect(chosenText(gapTarget(1, 0), [])).toBe("");
});

test("a name without any words: no time, and why there is nothing to play", () => {
  const silent = { ...NAME, start_ms: null, end_ms: null } as unknown as UnresolvedName;
  expect(nameText(silent).why).toEndWith("no words are left from Anna, so there is nothing to play.");
  const [w] = waitingOf({ run_id: RUN, rev: REV, items: [], names: [silent] });
  expect(waitingText(w!)).toBe("Who is Anna?");
});

test("the question about a name says who gets it, and the other button that it is for good", () => {
  const { title, message, confirmLabel } = giveDialog("Robin", "Dana");
  expect(title).toBe("Is Dana Robin?");
  expect(message).toBe("Dana has a name already. All of these lines will say Robin instead.");
  expect(confirmLabel).toBe("Yes, this is Robin");
  expect(dismissText("Robin")).toBe("Do not ask about Robin again");
});

test("exporting mentions what is open", () => {
  expect(exportText(0)).toBe("");
  expect(exportText(1)).toBe(". 1 thing is still to review; the file shows what the screen shows");
  expect(exportText(12)).toStartWith(". 12 things are still to review");
});

test("everything has words, whole sentences without jargon", () => {
  const items = KINDS.flatMap((kind) =>
    STATES.flatMap((state) =>
      [null, ...REASONS].flatMap((reason) =>
        [null, "Tom"].map((to) => reviewItem({ kind, state, reason, to, mine: kind === "text" ? "typed" : null, closes: ["join"] })),
      ),
    ),
  );
  const list = { run_id: RUN, rev: REV, items: [reviewItem()], names: [NAME] };
  const all = [
    ...items.flatMap((item) => [
      whyText(item),
      didText(item),
      noPlaceText(item),
      placeText(item, placeMode(item)),
      ...decisionsFor(item).map((d) => decisionText(d, item)),
      ...decisionsFor(item).flatMap((d) => decisionDialog(d, item)?.message ?? []),
    ]),
    ...Object.values(PLACE_KEYS),
    PLACE_CHANGED,
    giveDialog("Anna", "Tom").message,
    nameText(NAME).why,
  ];
  for (const text of all) {
    expect(text).toMatch(/^[A-Z]/);
    expect(text).not.toMatch(/undefined|null|\b(runs?|revisions?|segments?|stale|store|models?|unplaced|edits?|passages?)\b/i);
  }
  for (const w of waitingOf(list)) expect(waitingText(w)).toStartWith("1:02 ");
});
