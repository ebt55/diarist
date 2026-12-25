// What the live view says when a channel's live text is missing or behind
// (`live:degraded`). Plain functions, so `bun test` covers the rules and the
// wording. Which case a channel is in is decided in the recorder
// (`diarist_core::live`, `Feeds`).
import type { Channel } from "./generated/Channel";
import type { DegradedUpdate } from "./generated/DegradedUpdate";

type Degraded = Readonly<Record<string, DegradedUpdate>>;

/** What Dismiss puts away: a channel's note, or every notice about missing text. */
export type Dismissal = Channel | "all";

export interface LiveNotice {
  /** A warning's headline. Null: a calm note. */
  headline: string | null;
  text: string;
  /** Null: the engine stopped or fell behind, which is never a false alarm. */
  dismiss: Dismissal | null;
}

const NAME: Record<Channel, string> = { mic: "Mic", loopback: "System audio", source: "Audio" };
/** What else has sound and no words. */
const NORMAL: Record<Channel, string> = { mic: "typing or noise", loopback: "music", source: "music or noise" };

/** One channel with sound and no live text, and nothing wrong with the other: often typing or music, not a fault. */
function noteOf(degraded: Degraded): DegradedUpdate | null {
  const [only, ...others] = Object.values(degraded);
  return only?.cause === "no_text_alone" && others.length === 0 ? only : null;
}

/** A session that is down or a feed that is behind, on any channel. */
function engineFault(degraded: Degraded): boolean {
  return Object.values(degraded).some((d) => d.cause === "down" || d.cause === "behind");
}

/**
 * A note or a warning, unless it was dismissed. Music from speakers reaches
 * the mic too, so missing text on both channels can be as harmless as on one.
 */
export function liveNotice(degraded: Degraded, dismissed: readonly Dismissal[], stopping = false): LiveNotice | null {
  const all = Object.values(degraded);
  const fault = engineFault(degraded);
  if (all.length === 0 || (dismissed.includes("all") && !fault)) return null;
  const note = noteOf(degraded);
  if (!note) {
    return {
      headline: stopping ? "Live text may be incomplete." : "Live text may be incomplete, still recording.",
      text:
        `${all.map((d) => `${NAME[d.channel]}: ${d.reason}`).join(" · ")}. ` +
        "The recording is transcribed again when you stop.",
      dismiss: fault ? null : "all",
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
 * notes on the channels it names: a session that went down may come back and
 * lose its words, and what is left of a warning must not vanish with it. The
 * dismissal of the warning itself holds until the engine stops or falls behind.
 */
export function stillDismissed(dismissed: readonly Dismissal[], degraded: Degraded): Dismissal[] {
  const note = noteOf(degraded);
  const fault = engineFault(degraded);
  return dismissed.filter((d) => (d === "all" ? !fault : !(d in degraded) || note?.channel === d));
}
