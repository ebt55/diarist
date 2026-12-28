// Review of the open meeting: what waits, which one the panel shows, and the
// place the user is choosing for it (docs/plans/22, sections 7 and 8). Read
// anew after every change of the transcript. The scroll position and the focus
// move only when the user asks for another one or decides on this one
// (review.ts and placing.ts have the rules).
import { api, errorText } from "./api";
import type { Correction } from "./generated/Correction";
import type { MeetingId } from "./generated/MeetingId";
import type { ReviewItem } from "./generated/ReviewItem";
import type { ReviewList } from "./generated/ReviewList";
import type { RunId } from "./generated/RunId";
import type { Word } from "./generated/Word";
import { focusMark } from "./focus";
import { lineNear } from "./lineCursor";
import { guessTarget, placeMode, spotOf, type PlaceMode, type Target } from "./placing";
import { marksOf, stillWaiting, waitingOf, type Waiting } from "./review";
import { PLACE_CHANGED, noPlaceText } from "./reviewText";
import { app } from "./state.svelte";
import type { Line, Shown } from "./transcript";

export interface ReviewHost {
  meetingId: () => MeetingId;
  shown: () => Shown | null;
  /** The user went to another meeting: nothing is shown or said any more, whatever comes of what is under way. */
  isLeft: () => boolean;
  /** Sends a decision and takes the answer in. */
  run: (change: Correction) => Promise<void>;
  wordsOf: (line: Line) => Promise<readonly Word[]>;
  /** Shows the line in the transcript, or the one at this time. */
  reveal: (w: Waiting) => void;
  /** The focus goes to the panel, or to the transcript to choose a place in it. */
  focus: (where: "panel" | "transcript") => void;
}

export interface Placing {
  item: ReviewItem;
  mode: PlaceMode;
  target: Target;
}

export class ReviewState {
  #host: ReviewHost;
  #list = $state.raw<ReviewList | null>(null);
  #key = $state<string | null>(null);

  /** The finished transcript that could not be shown yet. */
  pending = $state.raw<RunId | null>(null);
  /** The panel is there until the user closes it, also when nothing waits any more. */
  isOpen = $state(false);
  isBusy = $state(false);
  placing = $state.raw<Placing | null>(null);

  /** What was read last: a decision is about this one. */
  get list(): ReviewList | null {
    return this.#list;
  }

  readonly waiting = $derived(this.#list ? waitingOf(this.#list) : []);
  readonly marks = $derived(marksOf(this.waiting));
  readonly current = $derived(this.waiting.find((w) => w.key === this.#key) ?? null);

  constructor(host: ReviewHost) {
    this.#host = host;
  }

  // ---- reading -------------------------------------------------------------

  #last: Promise<void> = Promise.resolve();
  #next: Promise<void> | null = null;

  /** After every change. Done when a reading that began after this call is. */
  read(): Promise<void> {
    this.#next ??= this.#last = this.#last.then(async () => {
      // Those who ask for one in the same moment share it.
      await new Promise((resolve) => setTimeout(resolve));
      this.#next = null;
      await this.#readNow();
    });
    return this.#next;
  }

  async #readNow(): Promise<void> {
    const id = this.#host.meetingId();
    try {
      const [list, pending] = await Promise.all([api.review(id), api.pendingRun(id)]);
      if (this.#host.isLeft()) return;
      const before = this.waiting;
      this.#list = list;
      this.pending = pending;
      this.#key = stillWaiting(before, this.waiting, this.#key);
      if (this.placing && this.placing.item.edit !== this.current?.item?.edit) this.placing = null;
    } catch (e) {
      void api.log("warn", `review failed: ${errorText(e)}`);
      if (!this.#list && !this.#host.isLeft()) app.error(`Could not read what is to review (${errorText(e)}); press F5 to try again`);
    }
  }

  // ---- which one -------------------------------------------------------------

  /** Opens the panel at `key`, or at the one it was at. */
  open(key?: string): void {
    this.isOpen = true;
    this.goTo(key ?? this.#key ?? this.waiting[0]?.key ?? null);
    this.#host.focus("panel");
  }

  close(): void {
    this.placing = null;
    this.isOpen = false;
    this.#host.focus("transcript");
  }

  goTo(key: string | null): void {
    this.placing = null;
    this.#key = key;
    if (this.current) this.#host.reveal(this.current);
  }

  /** The next one, or the one before. */
  step(dir: 1 | -1): void {
    const n = this.waiting.findIndex((w) => w.key === this.#key);
    const to = this.waiting[n + dir];
    if (to) this.goTo(to.key);
  }

  // ---- decisions -------------------------------------------------------------

  /** Makes a decision about the current one, and goes on to the next when it is settled. */
  async decide(make: () => Promise<void>): Promise<void> {
    const was = this.#key;
    if (this.isBusy) return;
    const mayMove = focusMark("#review");
    this.isBusy = true;
    try {
      await make();
      await this.read();
    } finally {
      this.isBusy = false;
    }
    // Nor is the transcript scrolled for a user who has gone on in it.
    if (this.#host.isLeft() || !this.isOpen || !mayMove()) return;
    if (this.current && this.#key !== was) this.#host.reveal(this.current);
    // Also when it was refused: the button was off for a moment, which takes the focus from it.
    this.#host.focus(this.placing ? "transcript" : "panel");
  }

  // ---- choosing a place --------------------------------------------------------

  /** Begins at the line, and the words, at the time the correction was made on. */
  async startPlacing(item: ReviewItem): Promise<void> {
    const lines = this.#host.shown()?.lines.filter((l) => l.channel === item.channel) ?? [];
    const line = lineNear(lines, item);
    if (!line) return void app.toast("info", noPlaceText(item));
    const mode = placeMode(item);
    const isThere = focusMark("#review");
    const words = mode.what === "line" ? [] : await this.#host.wordsOf(line);
    if (this.#host.isLeft() || this.current?.item?.edit !== item.edit || !isThere()) return;
    // Other lines came while its words were read.
    if (!this.#host.shown()?.lines.includes(line)) return this.startPlacing(item);
    this.placing = { item, mode, target: guessTarget(mode, line.id, words, item) };
    this.#host.focus("transcript");
  }

  choose(target: Target): void {
    if (this.placing) this.placing = { ...this.placing, target };
  }

  stopPlacing(): void {
    this.placing = null;
    this.#host.focus("panel");
  }

  /** Puts it where the user chose. */
  async put(): Promise<void> {
    const shown = this.#host.shown();
    const p = this.placing;
    if (!p || !shown) return;
    const spot = spotOf(p.target, shown.words.get(p.target.line), p.mode);
    if (!spot) return;
    const start = shown.lines.find((l) => l.id === p.target.line)?.start_ms ?? 0;
    await this.decide(() => this.#host.run({ type: "place_here", edit: p.item.edit, line: p.target.line, spot }));
    if (this.#host.isLeft()) return;
    // Refused or late: the user chooses again.
    if (this.waiting.some((w) => w.item?.edit === p.item.edit)) return this.follow(shown, this.#host.shown() ?? shown);
    // The panel has gone on, so the transcript may show another place now.
    this.#placed(start);
  }

  #placed(ms: number): void {
    const line = lineNear(this.#host.shown()?.lines ?? [], { start_ms: ms, end_ms: ms, channel: null });
    if (!line) return;
    const meetingId = this.#host.meetingId();
    const run = () => app.open(meetingId, { segmentId: line.id, startMs: line.start_ms });
    app.toast("success", "Your correction is in its new place", { label: "Show it", meetingId, run });
  }

  /** Other lines are on screen: a place chosen in one that changed is none any more. */
  follow(before: Shown | null, after: Shown): void {
    const id = this.placing?.target.line;
    if (id === undefined || this.isBusy) return;
    const text = (s: Shown | null) => s?.lines.find((l) => l.id === id)?.text;
    if (text(after) !== undefined && text(after) === text(before)) return;
    this.stopPlacing();
    app.toast("info", PLACE_CHANGED);
  }
}
