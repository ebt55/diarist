// `bun test` (apps/desktop): Stop in the real stores (`live`, `app`), with the
// backend's events and replies in the orders they can come in.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { plugin } from "bun";
import { emit } from "@tauri-apps/api/event";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { compileModule } from "svelte/compiler";
import type { JobEvent } from "../src/lib/generated/JobEvent";
import type { LivePhase } from "../src/lib/generated/LivePhase";
import type { Toggled } from "../src/lib/generated/Toggled";
import type { UnfinishedView } from "../src/lib/generated/UnfinishedView";
import { gaveUpText } from "../src/lib/unfinished";

// The stores use runes: compiled here as Vite does it for the app.
plugin({
  name: "svelte modules",
  setup(build) {
    const ts = new Bun.Transpiler({ loader: "ts" });
    build.onLoad({ filter: /\.svelte\.ts$/ }, async ({ path }) => {
      const js = ts.transformSync(await Bun.file(path).text());
      return { contents: compileModule(js, { filename: path, generate: "client" }).js.code, loader: "js" };
    });
  },
});

const MEETING = 7;
const STOP_FAILED =
  "Stopping failed: database is locked. The recorded audio is saved. While Diarist is open it tries to finish the " +
  "meeting; if it cannot, open the meeting and choose Finish now.";

/** What the backend does when it is asked to stop. */
let stopRecording: () => Promise<unknown>;
/** What it does on "Finish now". */
let finishRecording: () => Promise<unknown>;
/** How often the meeting list was asked for. */
let listed = 0;

const view = (phase: LivePhase, meeting: number | null, jobs: string[] = [], unfinished: UnfinishedView[] = []) => ({
  phase,
  meeting_id: meeting,
  run_id: null,
  title: "Standup",
  started_at: 0,
  elapsed_ms: 0,
  devices: {},
  degraded: {},
  warnings: [],
  post_passes: jobs.map((job_id) => ({ job_id, meeting_id: MEETING, title: "Standup" })),
  unfinished,
  queue_paused: false,
  echo_off: false,
  error: null,
});
const state = (phase: LivePhase, jobs: string[] = [], unfinished: UnfinishedView[] = []) =>
  emit("live:state", view(phase, phase === "idle" ? null : MEETING, jobs, unfinished));
const job = (e: JobEvent) => emit(`job:${e.type}`, e);
const progress = (job_id: string) => job({ type: "progress", job_id, stage: "transcribing", done_ms: 1, total_ms: 2 });

async function stores() {
  const [{ app }, { live }] = await Promise.all([import("../src/lib/state.svelte"), import("../src/lib/live.svelte")]);
  return { app, live };
}
let app: Awaited<ReturnType<typeof stores>>["app"];
let live: Awaited<ReturnType<typeof stores>>["live"];

/** Records, then stops as the user does. */
async function stop(): Promise<void> {
  await state("recording");
  const stopped = live.stop();
  app.confirmRequest?.resolve(true);
  await stopped;
}
const lastToast = () => app.toasts.at(-1)?.message;
const lastToastId = () => app.toasts.at(-1)?.id;

beforeAll(async () => {
  (globalThis as { window?: unknown }).window ??= globalThis;
  mockIPC(
    (cmd) => {
      if (cmd === "stop_recording") return stopRecording();
      if (cmd === "finish_recording") return finishRecording();
      if (cmd === "list_meetings") {
        listed++;
        return [];
      }
      if (cmd === "ui_log") return null;
      throw new Error(`${cmd} is not mocked`);
    },
    { shouldMockEvents: true },
  );
  ({ app, live } = await stores());
  app.init();
  live.init();
  await app.ready;
});
afterAll(async () => {
  await state("idle");
  clearMocks();
});

describe("the post-pass after Stop", () => {
  const reply = (job_id: string) => ({ job_id, meeting_id: MEETING, message: "Recording stopped." });

  test("that is still running when Stop answers is listed until it ends", async () => {
    stopRecording = async () => {
      await state("idle", ["running"]);
      return reply("running");
    };
    await stop();
    expect(app.jobs.map((j) => [j.id, j.kind, j.name])).toEqual([["running", "postpass", "Standup"]]);
    await progress("running");
    await job({ type: "done", job_id: "running", meeting_id: MEETING });
    expect(app.jobs).toEqual([]);
  });

  test("that failed before Stop answers does not come back, and its reason stays", async () => {
    stopRecording = async () => {
      await state("stopping", ["failed"]);
      await progress("failed");
      expect(app.jobs).toHaveLength(1);
      await job({ type: "error", job_id: "failed", meeting_id: MEETING, message: "engine exited" });
      await state("idle");
      return reply("failed");
    };
    await stop();
    expect(app.jobs).toEqual([]);
    expect(app.postPassErrors.get(MEETING)).toBe("engine exited");
  });

  test("of a later try clears the reason of the one that failed", async () => {
    expect(app.postPassErrors.has(MEETING)).toBe(true);
    app.trackPostPass("retry", MEETING, "Standup");
    expect(app.postPassErrors.has(MEETING)).toBe(false);
    await job({ type: "done", job_id: "retry", meeting_id: MEETING });
    expect(app.jobs).toEqual([]);
  });
});

describe("a Stop that fails", () => {
  test("says what the backend says, and not to press Stop again", async () => {
    stopRecording = async () => {
      await state("idle");
      throw STOP_FAILED;
    };
    await stop();
    expect(lastToast()).toBe(STOP_FAILED);
  });

  test("from the shortcut is not a recording that did not start", async () => {
    const failed = (action: Toggled["action"], message: string): Toggled => ({ action, via: "shortcut", meeting_id: null, message });
    await emit("live:toggled", failed("stop_failed", STOP_FAILED));
    expect(lastToast()).toBe(STOP_FAILED);
    await emit("live:toggled", failed("failed", "no engine"));
    expect(lastToast()).toStartWith("Recording (Ctrl+Alt+R) did not start: no engine");
  });
});

describe("a recording whose Stop failed", () => {
  const left = (over: Partial<UnfinishedView> = {}): UnfinishedView => ({
    meeting_id: MEETING,
    title: "Standup",
    error: "database is locked",
    finishing: false,
    retrying: true,
    ...over,
  });

  test("is not finished until the backend says so, and the list is read again then", async () => {
    await state("idle", [], [left()]);
    expect(live.unfinishedOf(MEETING)?.retrying).toBe(true);
    expect(live.unfinishedOf(MEETING + 1)).toBeNull();
    const before = listed;
    const told = lastToastId();
    await state("idle", [], [left({ finishing: true })]);
    expect(listed).toBe(before);
    await state("idle", ["late"]);
    expect(live.unfinishedOf(MEETING)).toBeNull();
    expect(listed).toBe(before + 1);
    // The post-pass tells how it went on, as after any Stop.
    expect(lastToastId()).toBe(told);
    expect(app.postPassOf(MEETING)?.job_id).toBe("late");
  });

  test("stays while another one records", async () => {
    await emit("live:state", view("recording", MEETING + 1, [], [left()]));
    expect(live.meetingId).toBe(MEETING + 1);
    expect(live.unfinishedOf(MEETING)).not.toBeNull();
    await state("idle");
  });

  test("is up to the user once the backend stops trying, which is told once", async () => {
    await state("idle", [], [left()]);
    await state("idle", [], [left({ retrying: false })]);
    expect(lastToast()).toBe(gaveUpText(left()));
    expect(app.toasts.at(-1)?.action?.label).toBe("Open");
    const told = lastToastId();
    await state("idle", [], [left({ retrying: false })]);
    expect(lastToastId()).toBe(told);
  });

  test("is finished by hand, or says why not", async () => {
    finishRecording = async () => {
      throw "database is locked";
    };
    await live.finish(MEETING);
    expect(lastToast()).toContain("still not finished (database is locked). The recorded audio is saved");
    finishRecording = async () => "The recording was saved (61 s); the transcript is being finalized.";
    await live.finish(MEETING);
    expect(lastToast()).toStartWith("The recording was saved (61 s)");
    await state("idle");
  });
});
