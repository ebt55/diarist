// What the app says about a recording whose Stop failed: its audio is saved,
// its meeting is not finished yet (`live:state` `unfinished`). The backend
// tries again by itself for some minutes, then leaves it to Finish now. Plain
// functions, so `bun test` covers the wording and the rules.
import type { UnfinishedView } from "./generated/UnfinishedView";

/** In place of the meeting's status, which still says "recording" or "processing". */
export const UNFINISHED_CHIP = "not finished";
/** Why there is nothing to play. */
export const UNFINISHED_AUDIO = "Playback is ready when the recording is finished.";

/** The meeting's banner: its text and its button. */
export function unfinishedBanner(u: UnfinishedView): { text: string; action: string } {
  if (u.finishing) return { text: "The recorded audio is saved. Diarist is finishing the meeting now.", action: "Finishing…" };
  const why = `The recorded audio is saved, but Diarist could not finish the meeting (${u.error}).`;
  return {
    text: u.retrying
      ? `${why} It tries again by itself; Finish now tries at once.`
      : `${why} Finish now tries again.`,
    action: "Finish now",
  };
}

/** Those the backend has just stopped trying: from now on it is up to the user. */
export function gaveUp(before: readonly UnfinishedView[], now: readonly UnfinishedView[]): UnfinishedView[] {
  const retried = new Set(before.filter((u) => u.retrying).map((u) => u.meeting_id));
  return now.filter((u) => !u.retrying && !u.finishing && retried.has(u.meeting_id));
}

/** `title`: the meeting's now, which can have changed since it was recorded. */
export function gaveUpText(u: UnfinishedView, title: string = u.title): string {
  return `Diarist could not finish "${title || "Recording"}" (${u.error}). The recorded audio is saved; open the meeting and choose Finish now`;
}
