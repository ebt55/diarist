// What the app says about a transcript that is finished and kept, but could
// not be shown when it was (`pending_run`): how the job ended when its meeting
// is not on screen, and the banner of the meeting. The transcript from before
// stays, and can be corrected. Plain functions, so `bun test` covers the
// wording (tests/notShown.test.ts).

/** Instead of "is final" or "Imported", with a button that opens the meeting. */
export function notShownText(title: string): string {
  return `The transcript of "${title}" is finished, but it could not be shown yet. Open the meeting to show it.`;
}

/** `shown`: the kind of the transcript the meeting shows meanwhile; null: none. */
export function notShownBanner(shown: "live" | "other" | null): { headline: string; text: string; action: string } {
  const later = "If you do nothing, Diarist tries again at its next start.";
  if (shown === null) {
    return { headline: "The transcript is finished.", text: `It could not be shown yet. ${later}`, action: "Show the transcript" };
  }
  const now = shown === "live" ? "the live transcript" : "the one from before";
  return {
    headline: "A new transcript is ready.",
    text: `It could not be shown yet, so this is still ${now}. Names, merged speakers and your corrections carry over. ${later}`,
    action: "Show the new transcript",
  };
}
