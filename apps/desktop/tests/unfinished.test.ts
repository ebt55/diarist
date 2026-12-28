// `bun test` (apps/desktop): the rules and the wording of src/lib/unfinished.ts.
import { describe, expect, test } from "bun:test";
import type { UnfinishedView } from "../src/lib/generated/UnfinishedView";
import { gaveUp, gaveUpText, unfinishedBanner } from "../src/lib/unfinished";

const left = (over: Partial<UnfinishedView> = {}): UnfinishedView => ({
  meeting_id: 7,
  title: "Standup",
  error: "database is locked",
  finishing: false,
  retrying: true,
  ...over,
});

describe("the banner", () => {
  test("says that the audio is saved, whatever happens", () => {
    for (const u of [left(), left({ retrying: false }), left({ finishing: true })]) {
      expect(unfinishedBanner(u).text).toStartWith("The recorded audio is saved");
    }
  });

  test("promises another try only while there will be one", () => {
    expect(unfinishedBanner(left()).text).toContain("tries again by itself");
    const last = unfinishedBanner(left({ retrying: false })).text;
    expect(last).not.toContain("by itself");
    expect(last).toContain("Finish now tries again");
    expect(last).not.toContain("restart");
    expect(last).toContain("(database is locked)");
  });

  test("shows a try that is under way", () => {
    expect(unfinishedBanner(left({ finishing: true })).action).toBe("Finishing…");
    expect(unfinishedBanner(left({ retrying: false })).action).toBe("Finish now");
  });
});

describe("giving up", () => {
  test("is noticed when the backend stops trying", () => {
    expect(gaveUp([left()], [left({ retrying: false })])).toHaveLength(1);
    expect(gaveUp([left()], [left()])).toEqual([]);
    // Seen for the first time, for example after a reload of the window.
    expect(gaveUp([], [left({ retrying: false })])).toEqual([]);
    // A try by hand is under way and tells how it ends itself.
    expect(gaveUp([left()], [left({ retrying: false, finishing: true })])).toEqual([]);
    expect(gaveUp([left()], [])).toEqual([]);
  });

  test("names the recording", () => {
    expect(gaveUpText(left())).toContain('"Standup" (database is locked)');
    expect(gaveUpText(left({ title: "" }))).toContain('"Recording"');
    expect(gaveUpText(left(), "Renamed")).toContain('"Renamed"');
  });
});
