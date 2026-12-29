// `bun test` (apps/desktop): the wording of src/lib/notShown.ts.
import { describe, expect, test } from "bun:test";
import { notShownBanner, notShownText } from "../src/lib/notShown";

describe("a finished transcript that could not be shown", () => {
  test("the message names the meeting, says that it is finished, and what to do", () => {
    expect(notShownText("Standup")).toBe(
      'The transcript of "Standup" is finished, but it could not be shown yet. Open the meeting to show it.',
    );
  });

  test("the banner says which transcript is there meanwhile, and that nothing is lost with it", () => {
    expect(notShownBanner("live").text).toContain("so this is still the live transcript. Names, merged speakers and your corrections carry over.");
    expect(notShownBanner("other").text).toContain("so this is still the one from before.");
  });

  test("the first transcript of an import is not a new one, and nothing is there to carry over", () => {
    const { headline, text, action } = notShownBanner(null);
    expect([headline, action]).toEqual(["The transcript is finished.", "Show the transcript"]);
    expect(headline + text).not.toMatch(/new|still|carry/);
  });

  test("the user can also leave it to Diarist", () => {
    for (const shown of ["live", "other", null] as const) expect(notShownBanner(shown).text).toEndWith("Diarist tries again at its next start.");
  });
});
