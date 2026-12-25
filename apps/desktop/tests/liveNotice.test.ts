// `bun test` (apps/desktop): when the live view warns, when it only notes, and
// how long a dismissal holds.
import { describe, expect, test } from "bun:test";
import type { Channel } from "../src/lib/generated/Channel";
import type { DegradedCause } from "../src/lib/generated/DegradedCause";
import type { DegradedUpdate } from "../src/lib/generated/DegradedUpdate";
import { liveNotice, stillDismissed, type Dismissal } from "../src/lib/liveNotice";

const REASONS: Record<DegradedCause, string> = {
  down: "live transcription stopped: gone",
  behind: "the engine fell behind; recording only",
  no_text: "some sound has no live text",
  no_text_alone: "some sound has no live text",
};
const HEADLINE = "Live text may be incomplete, still recording.";
const now = (causes: Partial<Record<Channel, DegradedCause>>): Record<string, DegradedUpdate> =>
  Object.fromEntries(
    Object.entries(causes).map(([channel, cause]) => [
      channel,
      { channel: channel as Channel, degraded: true, cause, reason: REASONS[cause] },
    ]),
  );

describe("live text notice", () => {
  test("nothing to say", () => {
    expect(liveNotice({}, [])).toBeNull();
    expect(liveNotice({}, ["mic"])).toBeNull();
  });

  test("one channel without text is a calm note that names the harmless causes", () => {
    expect(liveNotice(now({ mic: "no_text_alone" }), [])).toEqual({
      headline: null,
      text: "Mic: some sound has no live text. Normal for typing or noise. Speech will be in the transcript after you stop.",
      dismiss: "mic",
    });
    expect(liveNotice(now({ loopback: "no_text_alone" }), [])).toEqual({
      headline: null,
      text: "System audio: some sound has no live text. Normal for music. Speech will be in the transcript after you stop.",
      dismiss: "loopback",
    });
  });

  test("both channels without text warn, whatever notes were dismissed", () => {
    expect(liveNotice(now({ mic: "no_text", loopback: "no_text" }), ["mic", "loopback"])).toEqual({
      headline: HEADLINE,
      text:
        "Mic: some sound has no live text · System audio: some sound has no live text. " +
        "The recording is transcribed again when you stop.",
      dismiss: "all",
    });
  });

  test("does not say it is still recording while it stops", () => {
    const both = now({ mic: "no_text", loopback: "no_text" });
    expect(liveNotice(both, [], true)?.headline).toBe("Live text may be incomplete.");
    expect(liveNotice(both, [], false)?.headline).toBe(HEADLINE);
  });

  test("an engine that stopped or fell behind warns on one channel", () => {
    for (const cause of ["down", "behind"] as const) {
      const n = liveNotice(now({ mic: cause }), ["mic", "all"]);
      expect(n?.headline).toBe(HEADLINE);
      expect(n?.text).toStartWith(`Mic: ${REASONS[cause]}. The recording`);
      expect(n?.dismiss).toBeNull();
    }
    const n = liveNotice(now({ mic: "no_text_alone", loopback: "down" }), []);
    expect(n?.headline).toBe(HEADLINE);
    expect(n?.text).toContain("Mic: some sound has no live text · System audio: live transcription stopped: gone.");
  });
});

describe("dismissal", () => {
  type Step = Partial<Record<Channel, DegradedCause>>;
  /** The notice after each of `steps`, when `what` was dismissed before them. */
  const dismissing = (what: Dismissal, ...steps: Step[]) => {
    let dismissed: Dismissal[] = [what];
    return steps.map((s) => {
      dismissed = stillDismissed(dismissed, now(s));
      return liveNotice(now(s), dismissed);
    });
  };
  const after = (...steps: Step[]) => dismissing("mic", ...steps);

  test("holds for its channel when the note comes and goes", () => {
    expect(after({ mic: "no_text_alone" }, {}, { mic: "no_text_alone" })).toEqual([null, null, null]);
    expect(after({ loopback: "no_text_alone" })[0]?.dismiss).toBe("loopback");
    // The other channel's note does not end it.
    expect(after({ loopback: "no_text_alone" }, {}, { mic: "no_text_alone" })[2]).toBeNull();
  });

  test("ends when its session goes down: a new one that is dead is shown", () => {
    const [down, up, dead] = after({ mic: "down" }, {}, { mic: "no_text_alone" });
    expect(down?.headline).toBe(HEADLINE);
    expect(up).toBeNull();
    expect(dead?.dismiss).toBe("mic");
  });

  test("ends with a warning on both: what is left of it stays on screen", () => {
    const [both, left] = after({ mic: "no_text", loopback: "no_text" }, { mic: "no_text_alone" });
    expect(both?.headline).toBe(HEADLINE);
    expect(left?.dismiss).toBe("mic");
    // Also when the other channel's session was down.
    expect(after({ mic: "no_text_alone", loopback: "down" }, { mic: "no_text_alone" })[1]?.dismiss).toBe("mic");
  });

  const both: Step = { mic: "no_text", loopback: "no_text" };

  test("of the warning holds for all missing text, on both channels or one", () => {
    const steps: Step[] = [both, { mic: "no_text_alone" }, {}, { loopback: "no_text_alone" }, both];
    expect(dismissing("all", ...steps)).toEqual([null, null, null, null, null]);
  });

  test("of the warning ends when the engine stops or falls behind, on either channel", () => {
    for (const fault of [{ mic: "down" }, { loopback: "behind" }, { mic: "no_text_alone", loopback: "down" }] as Step[]) {
      const [quiet, shown, up, again] = dismissing("all", both, fault, {}, both);
      expect(quiet).toBeNull();
      expect(shown?.headline).toBe(HEADLINE);
      expect(shown?.dismiss).toBeNull();
      expect(up).toBeNull();
      expect(again?.dismiss).toBe("all");
    }
  });
});
