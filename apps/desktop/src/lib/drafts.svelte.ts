// The texts typed into lines and not saved yet (lineDraft.ts), of all
// meetings, as long as the app runs: here and not in the meeting view, so
// that opening another meeting does not lose them. `unsaved` says where there
// are any. The mark in the list, a reload of the page, an update, a move of
// the data folder and closing the app all go by it. The backend is told,
// because it closes the app: then it asks here first
// (src-tauri/src/closing.rs).
import { api, onEvent } from "./api";
import {
  OPEN_FIRST,
  OPEN_TEXT,
  QUIT_MOVE,
  closeDialog,
  inMeeting,
  manyNotSavedText,
  notSavedText,
  unsavedText,
  type NotSaved,
  type UnsavedText,
} from "./correctionText";
import { Queue } from "./corrector";
import type { MeetingId } from "./generated/MeetingId";
import { unsavedDrafts, type Draft, type Drafts } from "./lineDraft";
import { live } from "./live.svelte";
import { app } from "./state.svelte";

const NONE: Drafts = [];

class DraftState {
  #meetings = $state.raw(new Map<MeetingId, Drafts>());
  #queues = new Map<MeetingId, Queue>();
  /** The texts that could not be saved, by their key: what is said about each, and in which message (null: not yet). */
  #told = new Map<number, { draft: Draft; text: string; toast: number | null }>();
  /** The one message for all of them, when they are too many. */
  #all: number | null = null;
  /** The meetings with a text that is not saved; true: one could not be saved, and its edit box is not on screen. */
  unsaved = $state.raw<ReadonlyMap<MeetingId, boolean>>(new Map());
  /** A text the user asked to see again, here or in the meeting he left it in. */
  asked = $state.raw<{ meetingId: MeetingId; key: number } | null>(null);
  #isAsking = false;

  init(): void {
    app.onMeetingDeleted((id) => this.set(id, NONE));
    // The page is new; the backend may remember the one before.
    void api.setUnsavedText(false).catch(() => {});
    void onEvent("app:closing", () => void this.#askToClose());
  }

  of(id: MeetingId): Drafts {
    return this.#meetings.get(id) ?? NONE;
  }

  /** One for each meeting, also when it is left and opened again. */
  queue(id: MeetingId): Queue {
    let queue = this.#queues.get(id);
    if (!queue) this.#queues.set(id, (queue = new Queue()));
    return queue;
  }

  set(id: MeetingId, drafts: Drafts): void {
    if (drafts.length === 0 && !this.#meetings.has(id)) return;
    const next = new Map(this.#meetings);
    if (drafts.length === 0) next.delete(id);
    else next.set(id, drafts);
    this.#meetings = next;
    const isLost = (d: Draft) => d.failed && !(d.open && d.meetingId === app.openId);
    // Such a message goes once its text is in the edit box again, saved, or given up.
    const isStill = (key: number) => drafts.some((d) => d.key === key && isLost(d));
    const seen = [...this.#told].filter(([key, { draft }]) => draft.meetingId === id && !isStill(key));
    for (const [key, { toast }] of seen) {
      this.#told.delete(key);
      if (toast !== null && toast !== this.#all) app.dismiss(toast);
    }
    if (seen.length > 0 && this.#all !== null) this.#tell();
    const unsaved = new Map<MeetingId, boolean>();
    for (const d of this.#texts()) unsaved.set(d.meetingId, isLost(d) || !!unsaved.get(d.meetingId));
    const was = this.unsaved;
    // This runs at every key typed.
    if (unsaved.size === was.size && [...unsaved].every(([m, lost]) => was.get(m) === lost)) return;
    this.unsaved = unsaved;
    if (unsaved.size > 0 !== was.size > 0) void api.setUnsavedText(unsaved.size > 0).catch(() => {});
  }

  /** For a text whose edit box is not on screen: says why, with a button that opens it, whatever is open by then. */
  tellNotSaved(draft: Draft, why: NotSaved): void {
    const { meetingId, key } = draft;
    void api.log("warn", `a text was not saved: ${typeof why === "object" ? why.error : why}`);
    const said = notSavedText(draft, why);
    const text = meetingId === app.openId ? said : inMeeting(this.#title(meetingId), said);
    const last = this.#told.get(key)?.toast ?? null;
    if (last !== null && last !== this.#all) app.dismiss(last);
    this.#told.set(key, { draft, text, toast: null });
    this.#tell();
  }

  /** A message for each of these texts, or one for all if there are more than two. */
  #tell(): void {
    // Closed by the user: he has read it, and the mark in the list is still there.
    const isClosed = (toast: number | null) => toast !== null && !app.toasts.some((t) => t.id === toast);
    for (const [key, { toast }] of this.#told) if (isClosed(toast)) this.#told.delete(key);
    const told = [...this.#told.values()];
    const isMany = told.length > 2;
    if (isMany || this.#all !== null) {
      for (const id of new Set(told.map((t) => t.toast))) if (id !== null) app.dismiss(id);
      if (this.#all !== null) app.dismiss(this.#all);
      for (const t of told) t.toast = null;
    }
    const say = (text: string, label: string, draft: Draft, meetingId?: MeetingId) =>
      // It stays until the text is open, which can take a while or not work.
      app.toast("error", text, { label, meetingId, run: () => (this.open(draft), false) }, null);
    this.#all = isMany ? say(manyNotSavedText(told.length), OPEN_FIRST, told[0]!.draft) : null;
    for (const t of told) t.toast ??= this.#all ?? say(t.text, OPEN_TEXT, t.draft, t.draft.meetingId);
  }

  /** Shows the text in its edit box, wherever the user is. */
  open({ meetingId, key }: Draft): void {
    this.asked = { meetingId, key };
    app.open(meetingId);
  }

  /** The mark in the list: first a text that is in no edit box. */
  openUnsaved(id: MeetingId): void {
    const texts = this.#texts().filter((d) => d.meetingId === id);
    const next = texts.find((d) => !d.open) ?? texts[0];
    if (next) this.open(next);
  }

  /** Why an update or a move of the data folder has to wait; null: no text is in the way. */
  waitText(then: "update" | "move"): string | null {
    return this.unsaved.size === 0 ? null : unsavedText(this.#said(this.#texts()), then);
  }

  /** Before the folder for a move is chosen: says so. True: it has to wait. */
  stopMove(): boolean {
    const [why, text] = [this.waitText("move"), this.#texts()[0]];
    if (!why || !text) return false;
    app.toast("info", why, { label: OPEN_TEXT, meetingId: text.meetingId, run: () => this.open(text) });
    return true;
  }

  #texts(): Draft[] {
    return unsavedDrafts(this.#meetings.values());
  }

  #title(id: MeetingId): string {
    return app.meetings.find((m) => m.id === id)?.title ?? "";
  }

  #said(texts: readonly Draft[]): UnsavedText[] {
    return texts.map((d) => ({ title: this.#title(d.meetingId), startMs: d.start_ms, hasLine: d.line !== null }));
  }

  /** The app is about to close. The backend waits only until it hears that the user is asked. */
  async #askToClose(): Promise<void> {
    const isMoving = app.moving !== null && app.moving !== "done";
    if (!isMoving && this.unsaved.size === 0) return void api.answerClosing("close");
    void api.answerClosing("asking");
    // X once more while the question is there: that one decides.
    if (this.#isAsking) return;
    this.#isAsking = true;
    let closes = false;
    try {
      closes = await (isMoving ? app.confirm({ ...QUIT_MOVE, danger: true, cancelFirst: true }) : this.#mayLose());
    } finally {
      // Whatever went wrong: the next X asks again.
      this.#isAsking = false;
      void api.answerClosing(closes ? "close" : "stay");
    }
  }

  async #mayLose(): Promise<boolean> {
    // What is on its way is saved in a moment, and nothing to ask about.
    const saves = Promise.all([...this.#queues.values()].map((q) => q.rest));
    await Promise.race([saves, new Promise((done) => setTimeout(done, 2_000))]);
    const texts = this.#texts();
    if (texts.length === 0) return true;
    // Quit in the tray ends it without a word otherwise.
    const recording = live.active && live.meetingId !== null ? this.#title(live.meetingId) : null;
    const closes = await app.confirm({ ...closeDialog(this.#said(texts), recording), danger: true, cancelFirst: true });
    // Then Enter saves, as the question says: first in the meeting on screen.
    const here = texts.filter((d) => d.meetingId === app.openId);
    const first = here.find((d) => d.open) ?? here[0] ?? texts[0]!;
    if (!closes) this.open(first);
    return closes;
  }
}

export const drafts = new DraftState();
