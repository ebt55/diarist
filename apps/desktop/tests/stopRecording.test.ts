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
const STOP_FAILED = "Stopping failed: database is locked. The audio is saved; restart Diarist to finish the meeting.";

/** What the backend does when it is asked to stop. */
let stopRecording: () => Promise<unknown>;

const state = (phase: LivePhase, jobs: string[] = []) =>
  emit("live:state", {
    phase,
    meeting_id: phase === "idle" ? null : MEETING,
    run_id: null,
    title: "Standup",
    started_at: 0,
    elapsed_ms: 0,
    devices: {},
    degraded: {},
    warnings: [],
    post_passes: jobs.map((job_id) => ({ job_id, meeting_id: MEETING, title: "Standup" })),
    queue_paused: false,
    echo_off: false,
    error: null,
  });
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

beforeAll(async () => {
  (globalThis as { window?: unknown }).window ??= globalThis;
  mockIPC(
    (cmd) => {
      if (cmd === "stop_recording") return stopRecording();
      if (cmd === "list_meetings") return [];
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
