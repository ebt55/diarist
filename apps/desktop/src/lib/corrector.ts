// Sends the corrections of a meeting, one at a time, and takes the answers in
// (docs/plans/22, sections 5 and 8). One at a time, because a second one given
// before the first is answered names lines that are gone. When its turn comes,
// each is held against what the user saw when he gave it (turn.ts); if that is
// something else by now, nothing is sent and he is told. A text that was stale
// goes out once more by itself when its line still reads as it did
// (lineDraft.ts). The meeting view lends it the lines, the drafts and the
// backend, so `bun test` can run it (tests/corrector.test.ts).
import { STILL_LOADING, failedText, refusalText, staleText, type NotSaved } from "./correctionText";
import type { Corrected } from "./generated/Corrected";
import type { Correction } from "./generated/Correction";
import type { SegmentId } from "./generated/SegmentId";
import type { ShownAt } from "./generated/ShownAt";
import {
  answerDrafts,
  enterDraft,
  lineAt,
  notSaved,
  openIn,
  saveOver,
  setOpen,
  type Draft,
  type Drafts,
} from "./lineDraft";
import { shownAt, takeAnswer, type Line, type Shown } from "./transcript";
import { isLastLine, isSameJoin, isStillSo, planJoin, type JoinedLines, type Seen } from "./turn";

export interface CorrectorHost {
  shown: () => Shown | null;
  /** Puts other lines on screen; the drafts follow them. */
  show: (next: Shown) => void;
  /** The user sees this meeting; false once he left it, though its changes go on. */
  isOnScreen: () => boolean;
  drafts: () => Drafts;
  setDrafts: (drafts: Drafts) => void;
  cursor: () => SegmentId | null;
  select: (line: SegmentId) => void;
  send: (at: ShownAt, change: Correction) => Promise<Corrected>;
  /** Reads the transcript again, and says so itself when that fails. */
  reload: () => Promise<void>;
  /** Whether one of these lines, or anything, cannot be changed now (it is in the edit box, a job is running). Says why. */
  mustWait: (...lines: Line[]) => boolean;
  /** The question before a join that skips lines or changes who said something. */
  askJoin: (join: JoinedLines) => Promise<boolean>;
  /** The question before Restore original text changes these other lines as well. */
  askRestore: (line: Line, also: readonly Line[]) => Promise<boolean>;
  /** `box`: at the edit box. */
  tell: (text: string, where: "box" | "toast" | "error") => void;
  /** The text of an edit box that is not on screen could not be saved. */
  tellNotSaved: (draft: Draft, why: NotSaved) => void;
}

/** The changes of one meeting. It outlives the view, so what was given before the meeting was left is still done first. */
export class Queue {
  #last: Promise<void> | null = null;

  add<T>(job: () => Promise<T>): Promise<T> {
    const mine = (this.#last ?? Promise.resolve()).then(job);
    const last = mine.then(
      () => {},
      () => {},
    );
    this.#last = last;
    void last.then(() => {
      if (this.#last === last) this.#last = null;
    });
    return mine;
  }

  /** Done when everything that is in it now is; null: nothing is under way. */
  get rest(): Promise<void> | null {
    return this.#last;
  }
}

interface Sent {
  answer: Corrected["answer"];
  /** Of `also_restores`. */
  also: readonly SegmentId[];
  /** The lines whose words it replaced, as they were. */
  replaced: readonly Line[];
}

/** What the last answer did, for a command that was given before it: it was given on `from`, and `to` is there now. */
interface Step<T> {
  from: T;
  to: T;
}

export class Corrector {
  #host: CorrectorHost;
  #queue: Queue;
  /** The line the cursor was put on. */
  #jump: Step<SegmentId | null> | null = null;
  /** The revision that names what can be undone. */
  #undone: Step<number> | null = null;

  constructor(host: CorrectorHost, queue: Queue = new Queue()) {
    this.#host = host;
    this.#queue = queue;
  }

  #enter<T>(job: () => Promise<T>): Promise<T> {
    // Nothing is under way: the cursor is where the user put it.
    if (!this.#queue.rest) this.#jump = null;
    return this.#queue.add(job);
  }

  /**
   * Everything that has nothing of its own below. `seen`: what it was given
   * on. null: it was not done; else the lines whose words it replaced, as they
   * were.
   */
  run(change: Correction, seen: Seen = {}): Promise<readonly Line[] | null> {
    const was = this.#host.cursor();
    return this.#enter(async () => {
      const sent = (await this.#isStillSo(seen)) ? await this.#send(change, was) : null;
      return sent?.answer === "applied" ? sent.replaced : null;
    });
  }

  /**
   * Restore original text, answered as `run`. What was typed there can reach
   * into other lines: then the store names them and the user is asked, and
   * nothing in the queue waits for him.
   */
  async restore(line: Line): Promise<readonly Line[] | null> {
    const { shown, cursor, isOnScreen, mustWait, askRestore, tell } = this.#host;
    const was = cursor();
    let also: SegmentId[] = [];
    for (;;) {
      const sent = await this.#enter(async () => {
        return (await this.#isStillSo({ line })) ? this.#send({ type: "restore", line: line.id, also }, was) : null;
      });
      if (sent?.answer !== "also_restores") return sent?.answer === "applied" ? sent.replaced : null;
      also = [...sent.also];
      const others = shown()?.lines.filter((l) => also.includes(l.id)) ?? [];
      if (!isOnScreen() || mustWait(...others)) return null;
      // One the user cannot be shown: it is not here yet, or gone again.
      if (others.length < also.length) return tell(staleText("restore"), "toast"), null;
      if (!(await askRestore(line, others))) return null;
    }
  }

  /** Takes back what the button named. Pressed again before the answer: what was done before that. */
  async undo(): Promise<boolean> {
    const { shown, cursor, mustWait, tell } = this.#host;
    const [asked, was] = [shown()?.undo, cursor()];
    const nothing = () => (tell(refusalText("nothing_to_undo", "undo"), "toast"), false);
    if (!asked?.label) return nothing();
    return this.#enter(async () => {
      const now = shown()?.undo;
      if (now?.rev !== (this.#undone?.from === asked.rev ? this.#undone.to : asked.rev)) {
        return tell(staleText("undo"), "toast"), false;
      }
      if (now.label === null) return nothing();
      if (mustWait()) return false;
      if ((await this.#send({ type: "undo" }, was))?.answer !== "applied") return false;
      this.#undone = { from: asked.rev, to: shown()?.undo.rev ?? now.rev };
      return true;
    });
  }

  /** A change of names or speakers waits for its turn as well; the transcript is read again after it. */
  names(change: () => Promise<unknown>, seen: Seen = {}): Promise<void> {
    return this.#enter(async () => {
      if (!(await this.#isStillSo(seen))) return;
      await change();
      await this.#host.reload();
    });
  }

  /** The line and the next one of its channel, whichever that is when its turn comes. */
  join(line: SegmentId): Promise<boolean> {
    const was = this.#host.cursor();
    return this.#enter(async () => {
      const { shown, isOnScreen, mustWait, askJoin, tell } = this.#host;
      const plan = planJoin(shown(), line);
      if (plan.kind === "none") return tell(refusalText("no_next_line", "join", isLastLine(shown(), line)), "toast"), false;
      if (plan.kind === "loading") return tell(STILL_LOADING, "toast"), false;
      if ("next" in plan) {
        if (mustWait(plan.line, plan.next)) return false;
        let isMeant = plan.kind === "plain";
        if (!isMeant && isOnScreen()) {
          if (!(await askJoin(plan))) return false;
          isMeant = isSameJoin(plan, planJoin(shown(), line));
        }
        if (isMeant) return (await this.#send({ type: "join", line }, was))?.answer === "applied";
      }
      tell(staleText("join"), "toast");
      return false;
    });
  }

  /**
   * Enter in the edit box; `over`: the button that puts the text over a line
   * that reads otherwise now. From here on the box is read-only: what is sent
   * when its turn comes is this text, and no other that is open by then.
   */
  async save(over = false): Promise<void> {
    const { shown, drafts, setDrafts, cursor, tell } = this.#host;
    const [draft, was] = [openIn(drafts()), cursor()];
    const undoSince = shown()?.undo.since;
    if (!draft || draft.save || undoSince === undefined) return;
    const step = over ? saveOver(draft, undoSince) : enterDraft(draft, undoSince);
    if (step.kind === "close") setDrafts(setOpen(drafts(), null));
    if (step.kind === "blank") tell(refusalText("blank", "edit_text"), "box");
    // The other ones are said at the edit box already (`draftNote`).
    if (step.kind !== "save") return;
    setDrafts(setOpen(drafts(), { ...step.draft, save: { step: "waiting", at: step.at } }));
    await this.#enter(() => this.#saveText(draft.key, was));
  }

  async #isStillSo(seen: Seen): Promise<boolean> {
    const { shown, reload, mustWait, tell } = this.#host;
    const now = shown();
    if (now && isStillSo(seen, now)) return !(seen.line && mustWait(seen.line));
    // The list in Review can also be newer than the lines.
    if (seen.list) await reload();
    // They all say the same.
    tell(staleText("undo"), "toast");
    return false;
  }

  async #saveText(key: number, was: SegmentId | null): Promise<void> {
    const { shown, drafts, setDrafts } = this.#host;
    const draft = this.#draft(key);
    const undoSince = shown()?.undo.since;
    if (!draft || undoSince === undefined) return;
    const put = (next: Draft | null) => setDrafts(drafts().flatMap((d) => (d === draft ? (next ?? []) : d)));
    const step = enterDraft(draft, undoSince);
    if (step.kind !== "save") {
      // The line changed while it waited: it reads as typed now, or otherwise, or is gone.
      put(step.kind === "close" ? null : notSaved(draft));
      return this.#tellNotSaved(key, null, "stale");
    }
    put(step.draft);
    await this.#send(step.change, was, step.at, key);
    if (this.#draft(key)?.save?.step === "due") await this.#saveText(key, was);
  }

  #draft(key: number): Draft | null {
    return this.#host.drafts().find((d) => d.key === key) ?? null;
  }

  /** At its edit box, if the user sees that (`text` null: it says so itself), else where he is now. */
  #tellNotSaved(key: number, text: string | null, why: NotSaved): void {
    const { isOnScreen, tell, tellNotSaved } = this.#host;
    const draft = this.#draft(key);
    if (!draft) return;
    if (!draft.open || !isOnScreen()) tellNotSaved(draft, why);
    else if (text !== null) tell(text, "box");
  }

  /**
   * `was`: where the cursor was when the command was given; `at`: what the
   * change was made on, if not what is on screen now; `text`: the draft it
   * saves. null: it failed.
   */
  async #send(change: Correction, was: SegmentId | null, at?: ShownAt, text?: number): Promise<Sent | null> {
    const { shown, show, drafts, setDrafts, cursor, select, send, reload, tell } = this.#host;
    const { type } = change;
    const before = shown();
    const given = at ?? (before && shownAt(before));
    if (!given) return null;
    let answer: Corrected;
    try {
      answer = await send(given, change);
    } catch (e) {
      const error = e instanceof Error ? e.message : String(e);
      if (text === undefined) tell(failedText(type, error), "error");
      else {
        setDrafts(answerDrafts(drafts(), null));
        this.#tellNotSaved(text, failedText(type, error), { error });
      }
      return null;
    }
    if (text !== undefined) setDrafts(answerDrafts(drafts(), answer));
    const sent: Sent = { answer: answer.answer, also: answer.answer === "also_restores" ? answer.lines : [], replaced: [] };
    const now = shown();
    if (!now) return sent;
    const taken = takeAnswer(now, given, answer);
    // The user has not gone on to another line since he gave the command.
    const isThere = () => cursor() === (this.#jump?.from === was ? this.#jump.to : was);
    let follows = isThere();
    if (taken.shown !== now) show(taken.shown);
    if (taken.load) {
      await reload();
      follows &&= isThere();
    }
    switch (answer.answer) {
      case "applied": {
        const touched = new Set([...answer.removed, ...answer.lines.map((l) => l.id)]);
        const after = shown() ?? now;
        sent.replaced = (before?.lines ?? []).filter((l) => touched.has(l.id) && lineAt(after, l)?.text !== l.text);
        // A decision in Review shows its next one.
        if (answer.focus === null || !follows || "edit" in change) break;
        select(answer.focus);
        this.#jump = { from: was, to: answer.focus };
        break;
      }
      case "refused":
        if (text === undefined) tell(refusalText(answer.why, type, "line" in change && isLastLine(shown(), change.line)), "toast");
        else this.#tellNotSaved(text, refusalText(answer.why, type), answer.why);
        break;
      case "stale": {
        if (text === undefined) {
          tell(staleText(type), "toast");
          break;
        }
        const draft = this.#draft(text);
        if (draft?.save?.step === "due") break;
        // It could not be read again: nothing is sent by itself, and why was said.
        const isUnread = draft?.save?.step === "stale";
        if (isUnread) setDrafts(answerDrafts(drafts(), null));
        // A line that reads otherwise now, or is gone, says so itself.
        const saysSo = isUnread || draft?.now !== null || draft.line === null;
        this.#tellNotSaved(text, saysSo ? null : staleText(type), "stale");
      }
    }
    return sent;
  }
}
