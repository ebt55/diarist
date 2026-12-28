// What the app says about a meeting that is not finished yet (`live:state`
// `unfinished`): its Stop failed, or storing its final transcript, or its
// recovery at launch. Its audio is saved in all three, and none of the texts
// says which one it was. The backend tries again by itself for some minutes,
// then leaves it to Finish now. Plain functions, so `bun test` covers the
// wording and the rules.
import type { UnfinishedView } from "./generated/UnfinishedView";

/** In place of the meeting's status. */
export const UNFINISHED_CHIP = "not finished";
/** Why there is nothing to play. */
export const UNFINISHED_AUDIO = "Playback is ready when Diarist has finished this meeting.";
/** In place of the lines, when they are not written yet. */
export const UNFINISHED_LINES = "The transcript is here as soon as Diarist has finished this meeting.";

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

/** A job ended with `error`, and the backend tries again: it has not failed yet. */
export function notYetText(title: string, error: string): string {
  return `Diarist could not finish "${title}" yet (${error}). The recorded audio is saved; Diarist tries again by itself`;
}

/** Those the backend has just stopped trying: from now on it is up to the user. */
export function gaveUp(before: readonly UnfinishedView[], now: readonly UnfinishedView[]): UnfinishedView[] {
  const retried = new Set(before.filter((u) => u.retrying).map((u) => u.meeting_id));
  return now.filter((u) => !u.retrying && !u.finishing && retried.has(u.meeting_id));
}

/** `title`: the meeting's now, which can have changed since then. */
export function gaveUpText(u: UnfinishedView, title: string = u.title): string {
  return `Diarist could not finish "${title || "Untitled meeting"}" (${u.error}). The recorded audio is saved; open the meeting and choose Finish now`;
}
