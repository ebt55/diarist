// Lines, words and answers for the tests of corrections by hand.
import type { AppliedCorrection } from "../src/lib/generated/AppliedCorrection";
import type { ReviewItem } from "../src/lib/generated/ReviewItem";
import type { SegmentView } from "../src/lib/generated/SegmentView";
import type { ShownAt } from "../src/lib/generated/ShownAt";
import type { SpeakerView } from "../src/lib/generated/SpeakerView";
import type { Word } from "../src/lib/generated/Word";
import { shownAt, type Shown } from "../src/lib/transcript";

export const MEETING = 3;
export const RUN = 10;
export const REV = 5;

/** Line `seq`, said from `seq` times 10 s on for 8 s. */
export function line(id: number, seq: number, over: Partial<SegmentView> = {}): SegmentView {
  return {
    id,
    seq,
    start_ms: seq * 10_000,
    end_ms: seq * 10_000 + 8_000,
    text: `text of ${id}`,
    speaker_id: 1,
    speaker_name: "Speaker 1",
    speaker_color: "#4e79a7",
    channel: "loopback",
    needs_review: false,
    corrected: false,
    ...over,
  };
}

/** Lines with these ids, in this order. */
export const lines = (...ids: number[]): SegmentView[] => ids.map((id, seq) => line(id, seq));

export function word(id: number, segment_id: number, text: string): Word {
  return {
    id,
    segment_id,
    meeting_id: MEETING,
    start_ms: id * 100,
    end_ms: id * 100 + 80,
    text,
    confidence: null,
    raw_label: null,
    margin: null,
    overlap: false,
    edited: false,
  };
}

/** A changed text that waits. */
export function reviewItem(over: Partial<ReviewItem> = {}): ReviewItem {
  return {
    edit: 1,
    kind: "text",
    state: "unplaced",
    reason: "context",
    channel: "loopback",
    start_ms: 62_000,
    end_ms: 63_000,
    line: null,
    speakers: ["Dana"],
    to: null,
    before: "we order",
    after: "next week",
    old: "the car pets",
    mine: "the carpets",
    new: null,
    closes: [],
    ...over,
  };
}

export function speaker(id: number, name: string): SpeakerView {
  return {
    id,
    channel: "loopback",
    engine_label: `spk_${id - 1}`,
    display_name: null,
    name,
    color: "#4e79a7",
    merged_into: null,
    needs_review: false,
    segment_count: 1,
    talk_ms: 8_000,
  };
}

export function shown(over: Partial<Shown> = {}): Shown {
  return {
    meetingId: MEETING,
    runId: RUN,
    rev: REV,
    lines: lines(1, 2, 3, 4),
    complete: true,
    words: new Map(),
    speakers: [speaker(1, "Speaker 1")],
    undo: { since: REV, label: null, rev: REV },
    review: null,
    ...over,
  };
}

/** What a command names that is given on `s`. */
export function at(s: Shown): ShownAt {
  const named = shownAt(s);
  if (!named) throw new Error("no transcript");
  return named;
}

type Applied = { answer: "applied" } & AppliedCorrection;

/** The answer to a command given on `shown()`; without more, one that touched no line. */
export function applied(over: Partial<AppliedCorrection> = {}): Applied {
  return {
    answer: "applied",
    run_id: RUN,
    rev: REV + 1,
    removed: [],
    shifted: [],
    lines: [],
    words: [],
    speakers: [speaker(1, "Speaker 1")],
    focus: null,
    undo_since: REV,
    undo: "Undo edit",
    review: 0,
    ...over,
  };
}
