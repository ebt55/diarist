// Typed wrappers over the Tauri commands in src-tauri/src/{commands,live}.rs.
// Types come from diarist_core::views and diarist_core::live via ts-rs
// (`cargo test -p diarist-core`); argument names are snake_case on the wire,
// like the command contract.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { AudioDevice } from "./generated/AudioDevice";
import type { Corrected } from "./generated/Corrected";
import type { Correction } from "./generated/Correction";
import type { DataRootInfo } from "./generated/DataRootInfo";
import type { DownloadItem } from "./generated/DownloadItem";
import type { EchoDroppedWord } from "./generated/EchoDroppedWord";
import type { EngineStatus } from "./generated/EngineStatus";
import type { JobEvent } from "./generated/JobEvent";
import type { HealthCheck } from "./generated/HealthCheck";
import type { JobId } from "./generated/JobId";
import type { LiveStateView } from "./generated/LiveStateView";
import type { LiveStatusView } from "./generated/LiveStatusView";
import type { MeetingDetail } from "./generated/MeetingDetail";
import type { MeetingId } from "./generated/MeetingId";
import type { MeetingSummary } from "./generated/MeetingSummary";
import type { ModelFile } from "./generated/ModelFile";
import type { ModelFileId } from "./generated/ModelFileId";
import type { ModelRole } from "./generated/ModelRole";
import type { MoveResult } from "./generated/MoveResult";
import type { Readiness } from "./generated/Readiness";
import type { ReviewList } from "./generated/ReviewList";
import type { RunId } from "./generated/RunId";
import type { RuntimePackage } from "./generated/RuntimePackage";
import type { RuntimeRelease } from "./generated/RuntimeRelease";
import type { SearchHit } from "./generated/SearchHit";
import type { SegmentId } from "./generated/SegmentId";
import type { Settings } from "./generated/Settings";
import type { SetupStatus } from "./generated/SetupStatus";
import type { ShownAt } from "./generated/ShownAt";
import type { SpeakerId } from "./generated/SpeakerId";
import type { SpeakerView } from "./generated/SpeakerView";
import type { StartRequest } from "./generated/StartRequest";
import type { StartupReport } from "./generated/StartupReport";
import type { StopSummary } from "./generated/StopSummary";
import type { TrackChannel } from "./generated/TrackChannel";
import type { TranscriptPage } from "./generated/TranscriptPage";
import type { TranscriptWords } from "./generated/TranscriptWords";
import type { UpdateCheck } from "./generated/UpdateCheck";
import type { Waveform } from "./generated/Waveform";
import type { WordsUpdate } from "./generated/WordsUpdate";
import type { BackfillOutcome, DownloadsNotice, PunctOutcome, PunctStatus } from "./punctuation";

export type { Waveform };

/** `diarist_core::export::ExportFormat` on the wire (its file extension). */
export type ExportFormat = "md" | "txt" | "json" | "srt" | "vtt";

/** Error text from a rejected command (commands reject with a string). */
export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return String(e);
}

let hitsChanged = () => {};
/** Called when a command given with `invokeChange` has ended. For the app state only (`hitsRev`). */
export function onHitsChanged(cb: () => void): void {
  hitsChanged = cb;
}

/**
 * `invoke` for a command that can change what a search finds or shows: the
 * words, the time or the speaker of a line, a title, which transcript is
 * shown. Told also when it failed: a delete can have come halfway.
 */
async function invokeChange<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } finally {
    hitsChanged();
  }
}

export const api = {
  listMeetings: () => invoke<MeetingSummary[]>("list_meetings"),
  getMeeting: (id: MeetingId) => invoke<MeetingDetail>("get_meeting", { id }),
  /** Lines of the transcript shown, with the run and revision they are of (lib/transcriptPages.ts). */
  transcriptPage: (meeting_id: MeetingId, offset: number, limit: number) =>
    invoke<TranscriptPage>("transcript_page", { meeting_id, offset, limit }),
  /** The words of the lines `from` up to, not including, `to`. */
  transcriptWords: (meeting_id: MeetingId, from: number, to: number) =>
    invoke<TranscriptWords>("transcript_words", { meeting_id, from, to }),
  search: (query: string, limit: number) => invoke<SearchHit[]>("search", { query, limit }),

  importFile: (path: string, title: string | null = null) =>
    invoke<JobId>("import_file", { path, title }),
  cancelJob: (job_id: JobId) => invoke<void>("cancel_job", { job_id }),

  renameSpeaker: (speaker_id: SpeakerId, name: string, anchor_segment_id: SegmentId | null) =>
    invokeChange<void>("rename_speaker", { speaker_id, name, anchor_segment_id }),
  /** Rename while recording, anchored at a live line's meeting-time range. */
  renameSpeakerAt: (speaker_id: SpeakerId, name: string, start_ms: number, end_ms: number) =>
    invokeChange<void>("rename_speaker_at", { speaker_id, name, start_ms, end_ms }),
  setSpeakerColor: (speaker_id: SpeakerId, color: string) =>
    invoke<void>("set_speaker_color", { speaker_id, color }),
  mergeSpeakers: (from: SpeakerId, into: SpeakerId) =>
    invokeChange<void>("merge_speakers", { from, into }),
  unmergeSpeaker: (speaker_id: SpeakerId) => invokeChange<void>("unmerge_speaker", { speaker_id }),
  markReviewed: (speaker_id: SpeakerId) => invokeChange<void>("mark_reviewed", { speaker_id }),
  /** A correction by hand, given on what was on screen (`shownAt`); `takeAnswer` puts the answer in. */
  correct: (at: ShownAt, change: Correction) => invokeChange<Corrected>("correct", { at, change }),
  /** The corrections and names that wait for the user. */
  review: (meeting_id: MeetingId) => invoke<ReviewList>("review", { meeting_id }),
  /** `person` (`UnresolvedName.person`) is this speaker, who gets the name and the colour. */
  givePerson: (meeting_id: MeetingId, person: number, to_speaker: SpeakerId) =>
    invokeChange<void>("give_person", { meeting_id, person, to_speaker }),
  /** Not asked about any more. */
  dismissPerson: (meeting_id: MeetingId, person: number) => invoke<void>("dismiss_person", { meeting_id, person }),
  /** The finished transcript that could not be shown yet; null: there is none. */
  pendingRun: (meeting_id: MeetingId) => invoke<RunId | null>("pending_run", { meeting_id }),
  showPendingRun: (meeting_id: MeetingId) => invokeChange<void>("show_pending_run", { meeting_id }),
  /** For the Move dialog: also speakers without lines, and those merged into another (`merged_into`). */
  allSpeakers: (meeting_id: MeetingId) => invoke<SpeakerView[]>("all_speakers", { meeting_id }),
  setMeetingTitle: (id: MeetingId, title: string) =>
    invokeChange<void>("set_meeting_title", { id, title }),
  setAudioKeep: (id: MeetingId, keep: boolean) => invoke<void>("set_audio_keep", { id, keep }),
  deleteMeeting: (id: MeetingId) => invokeChange<void>("delete_meeting", { id }),
  exportMeeting: (id: MeetingId, format: ExportFormat) =>
    invoke<string | null>("export_meeting", { id, format }),
  exportMeetingTo: (id: MeetingId, format: ExportFormat, path: string) =>
    invoke<string>("export_meeting_to", { id, format, path }),

  getAudioUrl: (id: MeetingId, channel: TrackChannel | null = null) =>
    invoke<string>("get_audio_url", { id, channel }),
  getWaveform: (id: MeetingId, buckets: number) =>
    invoke<Waveform>("get_waveform", { id, buckets }),

  getSettings: () => invoke<Settings>("get_settings"),
  setSetting: (key: string, value: string) => invoke<void>("set_setting", { key, value }),
  removeSetting: (key: string) => invoke<void>("remove_setting", { key }),
  engineStatus: () => invoke<EngineStatus>("engine_status"),
  listModelFiles: () => invoke<ModelFile[]>("list_model_files"),
  selectModel: (role: ModelRole, id: ModelFileId) => invoke<void>("select_model", { role, id }),
  rescanModels: () => invoke<ModelFile[]>("rescan_models"),
  installEngine: (name: string | null = null) => invoke<string>("install_engine", { name }),
  pullModel: (name: string) => invoke<string>("pull_model", { name }),
  recommendedDownloads: () => invoke<DownloadItem[]>("recommended_downloads"),
  openModelsFolder: () => invoke<void>("open_models_folder"),
  openEngineFolder: () => invoke<void>("open_engine_folder"),
  openDownloadFolder: (name: string) => invoke<void>("open_download_folder", { name }),
  openDataFolder: () => invoke<void>("open_data_folder"),
  openLogFolder: () => invoke<void>("open_log_folder"),
  setupStatus: () => invoke<SetupStatus>("setup_status"),
  checkReady: (action: "import" | "record") => invoke<Readiness>("check_ready", { action }),
  runtimeReleases: () => invoke<RuntimeRelease[]>("runtime_releases"),
  installRuntime: (pkg: RuntimePackage) => invoke<string>("install_runtime", { package: pkg }),
  addModelUrl: (url: string, sha256: string | null) => invoke<string>("add_model_url", { url, sha256 }),
  addModelFile: (path: string, link: boolean) => invoke<string>("add_model_file", { path, link }),
  healthCheck: () => invoke<HealthCheck[]>("health_check"),
  openSoundSettings: () => invoke<void>("open_sound_settings"),
  openMicrophonePrivacy: () => invoke<void>("open_microphone_privacy"),

  dataRootInfo: () => invoke<DataRootInfo>("data_root_info"),
  moveDataRoot: (to: string) => invoke<MoveResult>("move_data_root", { to }),
  restartApp: () => invoke<void>("restart_app"),
  /** Whether there is text that closing the app would lose. The app then sends `app:closing` first. */
  setUnsavedText: (unsaved: boolean) => invoke<void>("set_unsaved_text", { unsaved }),
  /** The answer to `app:closing`; "asking" at once, as the app closes when it hears nothing. */
  answerClosing: (answer: "asking" | "close" | "stay") => invoke<void>("answer_closing", { answer }),
  migrateLegacyData: () => invoke<MoveResult>("migrate_legacy_data"),
  startFresh: () => invoke<void>("start_fresh"),
  getAutostart: () => invoke<boolean>("get_autostart"),
  setAutostart: (enabled: boolean) => invoke<boolean>("set_autostart", { enabled }),
  checkForUpdate: () => invoke<UpdateCheck>("check_for_update"),
  /** The answer: why it was refused. */
  installUpdate: () => invoke<string | null>("install_update"),

  listAudioDevices: () => invoke<AudioDevice[]>("list_audio_devices"),
  prepareRecording: () => invoke<void>("prepare_recording"),
  startRecording: (opts: StartRequest) => invoke<LiveStateView>("start_recording", { opts }),
  stopRecording: () => invokeChange<StopSummary>("stop_recording"),
  recordingStatus: () => invoke<LiveStatusView>("recording_status"),
  liveSnapshot: (meeting_id: MeetingId) => invoke<WordsUpdate[]>("live_snapshot", { meeting_id }),
  rerunPostPass: (meeting_id: MeetingId) => invokeChange<JobId | null>("rerun_post_pass", { meeting_id }),
  /** Finishes a meeting that is not finished (`live:state` `unfinished`); says what it did. */
  finishRecording: (meeting_id: MeetingId) => invokeChange<string>("finish_recording", { meeting_id }),
  /** Whether "Process again" can run now, and from which audio (plan 16 section 12.5 J). */
  processAgainCheck: (meeting_id: MeetingId) =>
    invoke<import("./generated/RerunCheck").RerunCheck>("process_again_check", { meeting_id }),
  /** The echo banner's "Turn off for this recording"; false when there was nothing to turn off. */
  turnOffEchoForRecording: () => invoke<boolean>("turn_off_echo_for_recording"),
  /** The mic words the echo gate removed from a run (read on demand only). */
  echoDropped: (run_id: RunId) => invoke<EchoDroppedWord[]>("echo_dropped", { run_id }),
  /** Restore: the removed words back into "me" as a new current run; returns it. */
  restoreEchoDropped: (run_id: RunId) => invokeChange<RunId>("restore_echo_dropped", { run_id }),
  /** "Remove echo words again": the run without them becomes current; returns it. */
  removeRestoredEcho: (run_id: RunId) => invokeChange<RunId>("remove_restored_echo", { run_id }),

  readLogTail: (max_lines: number) => invoke<string>("read_log_tail", { max_lines }),
  lastEngineStderr: () => invoke<string | null>("last_engine_stderr"),
  diagnosticsReport: () => invoke<string>("diagnostics_report"),
  startupReport: () => invoke<StartupReport>("startup_report"),
  log: (level: "info" | "warn" | "error", message: string) =>
    invoke<void>("ui_log", { level, message }).catch(() => {}),
};

/** Subscribes to job:progress, job:done, job:error and job:cancelled. */
export async function onJobEvent(cb: (event: JobEvent) => void): Promise<UnlistenFn> {
  const names = ["job:progress", "job:done", "job:error", "job:cancelled"] as const;
  const unlisten = await Promise.all(names.map((n) => listen<JobEvent>(n, (e) => cb(e.payload))));
  return () => unlisten.forEach((u) => u());
}

/** Subscribes to one backend event (`live:*`, `models:progress`). */
export function onEvent<T>(name: string, cb: (payload: T) => void): Promise<UnlistenFn> {
  return listen<T>(name, (e) => cb(e.payload));
}

/**
 * The language-aware forms of `import_file`, `check_ready` and
 * `prepare_recording` (the import and start sheets, `lib/languages.ts`),
 * and the effective language table.
 */
export const langApi = {
  importFile: (path: string, language: string) => invoke<JobId>("import_file", { path, title: null, language }),
  checkReady: (action: "import" | "record", language: string) =>
    invoke<Readiness>("check_ready", { action, language }),
  prepareRecording: (language: string) => invoke<void>("prepare_recording", { language }),
  languageTable: () => invoke<import("./generated/LanguageEntry").LanguageEntry[]>("language_table"),
};

/**
 * Punctuation (plan 16 sections 3.8 and 3.9) and the "recommended downloads"
 * notice (4.3): the commands in src-tauri/src/commands.rs, their result types
 * in `lib/punctuation.ts`. Add, Remove and the bulk action run as jobs and
 * resolve when they are done; `job_id` is chosen here so the job list knows
 * the job before it starts.
 */
export const punctApi = {
  punctuateMeeting: (meeting_id: MeetingId, remove: boolean, job_id: JobId) =>
    invokeChange<PunctOutcome>("punctuate_meeting", { meeting_id, remove, job_id }),
  backfill: (job_id: JobId) => invokeChange<BackfillOutcome>("punctuation_backfill", { job_id }),
  status: () => invoke<PunctStatus>("punctuation_status"),
  downloadsNotice: () => invoke<DownloadsNotice | null>("recommended_downloads_notice"),
};
