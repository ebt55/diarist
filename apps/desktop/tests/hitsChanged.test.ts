// `bun test` (apps/desktop): which commands make an open search ask again (`invokeChange` in lib/api.ts). A new command has
// to be put into one of the two lists.
import { afterAll, beforeEach, expect, test } from "bun:test";
import { api, langApi, onHitsChanged, punctApi } from "../src/lib/api";

/** They change a line, a name, a title, or which transcript is shown. */
const CHANGES = [
  "correct",
  "delete_meeting",
  "finish_recording",
  "give_person",
  "mark_reviewed",
  "merge_speakers",
  "punctuate_meeting",
  "punctuation_backfill",
  "remove_restored_echo",
  "rename_speaker",
  "rename_speaker_at",
  "rerun_post_pass",
  "restore_echo_dropped",
  "set_meeting_title",
  "show_pending_run",
  "stop_recording",
  "unmerge_speaker",
];
/** These read, are about files, settings or the app, or end with an event that reads the library again. */
const OTHERS = [
  "add_model_file", "add_model_url", "all_speakers", "answer_closing", "cancel_job", "check_for_update", "check_ready",
  "data_root_info", "diagnostics_report", "dismiss_person", "echo_dropped", "engine_status", "export_meeting",
  "export_meeting_to", "get_audio_url", "get_autostart", "get_meeting", "get_settings", "get_waveform", "health_check",
  "import_file", "install_engine", "install_runtime", "install_update", "language_table", "last_engine_stderr",
  "list_audio_devices", "list_meetings", "list_model_files", "live_snapshot", "migrate_legacy_data", "move_data_root",
  "open_data_folder", "open_download_folder", "open_engine_folder", "open_log_folder", "open_microphone_privacy",
  "open_models_folder", "open_sound_settings", "pending_run", "prepare_recording", "process_again_check", "pull_model",
  "punctuation_status", "read_log_tail", "recommended_downloads", "recommended_downloads_notice", "recording_status",
  "remove_setting", "rescan_models", "restart_app", "review", "runtime_releases", "search", "select_model",
  "set_audio_keep", "set_autostart", "set_setting", "set_speaker_color", "set_unsaved_text", "setup_status",
  "start_fresh", "start_recording", "startup_report", "transcript_page", "transcript_words", "turn_off_echo_for_recording",
  "ui_log",
];

const commands = Object.values({ ...api, ...punctApi }).concat(Object.values(langApi) as never) as ((...args: unknown[]) => Promise<unknown>)[];
let fails = false;
let asked: string[] = [];
let told = 0;
beforeEach(() => {
  [fails, asked, told] = [false, [], 0];
  const invoke = async (cmd: string) => {
    asked.push(cmd);
    // It is told at the end, not before.
    expect(told).toBe(0);
    await new Promise((done) => setTimeout(done));
    expect(told).toBe(0);
    if (fails) throw "locked";
  };
  (globalThis as { window?: unknown }).window = { __TAURI_INTERNALS__: { invoke } };
  onHitsChanged(() => told++);
});

afterAll(() => {
  onHitsChanged(() => {});
  delete (globalThis as { window?: unknown }).window;
});

test.each([false, true])("told once, when such a command has ended (it fails: %p)", async (isError) => {
  const changing = new Set<string>();
  const others = new Set<string>();
  for (const command of commands) {
    [fails, asked, told] = [isError, [], 0];
    await command(1, 2, 3).catch(() => {});
    expect(asked).toHaveLength(1);
    expect(told).toBeLessThan(2);
    (told ? changing : others).add(asked[0]!);
  }
  expect([...changing].sort()).toEqual(CHANGES);
  expect([...others].sort()).toEqual([...OTHERS].sort());
});

test("the answer and the error come through", async () => {
  fails = true;
  expect(api.setMeetingTitle(1, "x")).rejects.toBe("locked");
});
