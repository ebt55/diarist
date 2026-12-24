// What the live view says when a channel's live text is missing or behind
// (`live:degraded`). Plain functions, so `bun test` covers the rules and the
// wording. Which case a channel is in is decided in the recorder
// (`diarist_core::live`, `Feeds`).
import type { Channel } from "./generated/Channel";
import type { DegradedUpdate } from "./generated/DegradedUpdate";

type Degraded = Readonly<Record<string, DegradedUpdate>>;

export interface LiveNotice {
  /** A warning's headline. Null: a calm note, which can be dismissed. */
  headline: string | null;
  text: string;
  /** The channel whose note Dismiss puts away; null on a warning. */
  dismiss: Channel | null;
}

const NAME: Record<Channel, string> = { mic: "Mic", loopback: "System audio", source: "Audio" };
/** What else has sound and no words. */
const NORMAL: Record<Channel, string> = { mic: "typing or noise", loopback: "music", source: "music or noise" };

/** One channel with sound and no live text, and nothing wrong with the other: often typing or music, not a fault. */
function noteOf(degraded: Degraded): DegradedUpdate | null {
  const [only, ...others] = Object.values(degraded);
  return only?.cause === "no_text_alone" && others.length === 0 ? only : null;
}

/** A note, unless it was dismissed for its channel, or a warning, which nothing dismisses. */
export function liveNotice(degraded: Degraded, dismissed: readonly Channel[]): LiveNotice | null {
  const all = Object.values(degraded);
  if (all.length === 0) return null;
  const note = noteOf(degraded);
  if (!note) {
    return {
      headline: "Live text may be incomplete, still recording.",
      text:
        `${all.map((d) => `${NAME[d.channel]}: ${d.reason}`).join(" · ")}. ` +
        "The recording is transcribed again when you stop.",
      dismiss: null,
    };
  }
  const c = note.channel;
  if (dismissed.includes(c)) return null;
  return {
    headline: null,
    text: `${NAME[c]}: ${note.reason}. Normal for ${NORMAL[c]}. Speech will be in the transcript after you stop.`,
    dismiss: c,
  };
}

/**
 * The dismissals that hold on after `degraded`. A warning ends those of the
 * channels it names: a session that went down may come back and lose its words,
 * and what is left of a warning must not vanish with it.
 */
export function stillDismissed(dismissed: readonly Channel[], degraded: Degraded): Channel[] {
  const note = noteOf(degraded);
  return dismissed.filter((c) => !(c in degraded) || note?.channel === c);
}
