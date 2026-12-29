<script lang="ts">
  import { onMount, tick, untrack } from "svelte";
  import { api, errorText, type ExportFormat, type Waveform } from "../lib/api";
  import {
    CLOSE_TEXT,
    TYPE_AGAIN,
    checkedText,
    draftNote,
    editedText,
    inMeeting,
    joinDialog,
    mergedText,
    otherDraftText,
    refusalText,
    restoreDialog,
    restoredText,
    staleText,
    usedNewText,
    type ReplacedText,
  } from "../lib/correctionText";
  import { Corrector } from "../lib/corrector";
  import { drafts } from "../lib/drafts.svelte";
  import { echoInfo, echoLine, echoReasonText } from "../lib/echo";
  import { editKey, isPlainLetter, type KeyFocus } from "../lib/editKeys";
  import { focusMark, isUnfocused } from "../lib/focus";
  import { formatClock, formatDate, formatDuration } from "../lib/format";
  import type { EchoDroppedWord } from "../lib/generated/EchoDroppedWord";
  import type { JobId } from "../lib/generated/JobId";
  import type { MeetingDetail } from "../lib/generated/MeetingDetail";
  import type { MeetingId } from "../lib/generated/MeetingId";
  import type { ModelFile } from "../lib/generated/ModelFile";
  import type { RerunAudio } from "../lib/generated/RerunAudio";
  import type { RunKind } from "../lib/generated/RunKind";
  import { shownWord } from "../lib/processAgain";
  import type { RerunCheck } from "../lib/generated/RerunCheck";
  import type { SegmentId } from "../lib/generated/SegmentId";
  import type { SpeakerId } from "../lib/generated/SpeakerId";
  import type { SpeakerView } from "../lib/generated/SpeakerView";
  import type { TranscriptWords } from "../lib/generated/TranscriptWords";
  import type { Word } from "../lib/generated/Word";
  import { SPEAKER_PALETTE as PALETTE } from "../lib/generated/palette";
  import { isAuto, languageLabel } from "../lib/languages";
  import { joinsWith, lineNear } from "../lib/lineCursor";
  import { cutAt } from "../lib/lineDialog";
  import {
    editLine,
    followDrafts,
    isEdited,
    leaveDraft,
    openIn,
    reopen,
    setAside,
    setOpen,
    sharing,
    startOver,
    typeAgain,
    type Drafts,
  } from "../lib/lineDraft";
  import { live } from "../lib/live.svelte";
  import { notShownBanner } from "../lib/notShown";
  import { Player } from "../lib/player.svelte";
  import { parseVolume, playbackGain } from "../lib/playerGain";
  import { punctLine, punctMode, punctModel, punctReport } from "../lib/punctuation";
  import { app, isTyping } from "../lib/state.svelte";
  import { ReviewState } from "../lib/review.svelte";
  import { heardAt, type Decision } from "../lib/review";
  import { decisionDialog, exportText, giveDialog } from "../lib/reviewText";
  import { show, withWords, type Line, type Shown } from "../lib/transcript";
  import { TranscriptLoader } from "../lib/transcriptPages";
  import { isStillSo, type Seen } from "../lib/turn";
  import { UNFINISHED_AUDIO, UNFINISHED_CHIP, UNFINISHED_LINES, unfinishedBanner } from "../lib/unfinished";
  import AudioBar from "./AudioBar.svelte";
  import Icon from "./Icon.svelte";
  import LineDialog, { type LineRequest } from "./LineDialog.svelte";
  import type { LineActions } from "./LineEditor.svelte";
  import LiveView from "./LiveView.svelte";
  import ReviewPanel from "./ReviewPanel.svelte";
  import Menu, { type MenuItem } from "./Menu.svelte";
  import SpeakerLegend from "./SpeakerLegend.svelte";
  import Transcript from "./Transcript.svelte";

  interface Props {
    meetingId: MeetingId;
    /** Visible and receiving shortcuts (false while Settings is open). */
    active: boolean;
  }
  let { meetingId: shownId, active }: Props = $props();
  // The view is made anew for every meeting. What it still waits for when it is
  // left must not find the next meeting here.
  // svelte-ignore state_referenced_locally
  const meetingId = shownId;
  /** The user went to another meeting, or away from this one and back. */
  let isLeft = false;

  /** A message about this meeting; left, it says which one that is. Errors go into the log, without the title. */
  function say(kind: "info" | "success" | "error", text: string) {
    const title = () => app.meetings.find((m) => m.id === meetingId)?.title ?? "";
    const own = isLeft ? inMeeting(title(), text) : text;
    if (kind === "error") app.error(text, own);
    else app.toast(kind, own);
  }

  function focusLines() {
    if (isLive) liveView?.focus();
    else transcript?.focus();
  }

  /** Gives the lines the focus once `done`, unless the user has gone on: the button of it may be gone by then. */
  async function thenList(done: Promise<unknown>) {
    const mayMove = focusMark();
    await done;
    await tick();
    if (!isLeft && mayMove()) focusLines();
  }

  const EXPORTS: { format: ExportFormat; label: string }[] = [
    { format: "md", label: "Markdown (.md)" },
    { format: "txt", label: "Plain text (.txt)" },
    { format: "json", label: "JSON (.json)" },
    { format: "srt", label: "Subtitles (.srt)" },
    { format: "vtt", label: "WebVTT (.vtt)" },
  ];
  const STAGE_TEXT: Record<string, string> = {
    queued: "Waiting for the GPU",
    decoding: "Reading the recording",
    transcribing: "Transcribing the recorded channels again",
    diarizing: "Finding speakers",
    saving: "Saving the final transcript",
  };

  const player = new Player();
  let audioEl: HTMLAudioElement | undefined = $state();
  let titleEl: HTMLInputElement | undefined = $state();
  let transcript: ReturnType<typeof Transcript> | undefined = $state();
  let liveView: ReturnType<typeof LiveView> | undefined = $state();

  let detail = $state.raw<MeetingDetail | null>(null);
  /** The transcript with its speakers; null until it was read. */
  let shown = $state.raw<Shown | null>(null);
  let loadError = $state<string | null>(null);
  let waveform = $state.raw<Waveform | null>(null);
  let noAudio = $state<string | null>(null);
  /** The speaker being renamed and its name anchor: a segment, or a live line's time range. */
  interface Rename {
    speakerId: SpeakerId;
    anchor: SegmentId | null;
    range: { start_ms: number; end_ms: number } | null;
  }
  let renaming = $state.raw<Rename | null>(null);
  let menu = $state.raw<{ items: MenuItem[]; x: number; y: number; label: string } | null>(null);
  let retrying = $state(false);
  let now = $state(Date.now());

  const meeting = $derived(detail?.meeting ?? null);
  const speakers = $derived(shown?.speakers ?? []);
  const roots = $derived(speakers.filter((s) => s.merged_into === null));
  const stereo = $derived(
    waveform ? waveform.channels === 2 : meeting?.source === "live" && player.ready,
  );
  const labelsFull = $derived(roots.filter((s) => s.channel !== "mic").length >= 8);

  // ---- Live recording and the post-pass ---------------------------------------

  /** This meeting is the one recording now. */
  const isLive = $derived(live.meetingId === meetingId && live.active);
  const postPass = $derived(app.postPassOf(meetingId));
  const postPassJob = $derived(postPass ? (app.jobs.find((j) => j.id === postPass.job_id) ?? null) : null);
  /** Its Stop failed, or what comes after it: the audio is there, the meeting is not finished yet. */
  const unfinished = $derived(live.unfinishedOf(meetingId));
  const finalizing = $derived(!isLive && (unfinished !== null || postPass !== null || meeting?.status === "processing"));
  const postPassError = $derived(
    !isLive && !postPass && meeting?.source === "live" && meeting.status === "failed"
      ? (app.postPassErrors.get(meetingId) ?? "The final transcript was not made.")
      : null,
  );
  /** What made the transcript on screen; an import says so already. */
  const RUN_NAME: Record<RunKind, string | null> = {
    live: "Live transcript",
    post_pass: "Final transcript",
    file: null,
    rediarize: "Speakers found again",
    refuse: "Speakers found again",
  };
  const runName = $derived(detail?.current_run ? RUN_NAME[detail.current_run.kind] : null);
  /** The echo line of the details (plan 15): what the echo handling did to "me", with Restore. */
  const echoData = $derived(isLive || finalizing ? null : echoInfo(detail?.current_run?.engine_info));
  const echo = $derived(echoLine(echoData));
  let echoBusy = $state(false);
  /** The removed words, fetched when the list is opened. */
  let removed = $state.raw<{ run: number; words: EchoDroppedWord[] } | null>(null);
  const REMOVED_SHOWN = 300;

  async function echoAction() {
    const run = detail?.current_run;
    const line = echo;
    const n = echoData?.dropped ?? 0;
    if (!run || !line?.action || echoBusy) return;
    echoBusy = true;
    try {
      if (line.action === "restore") {
        await corrector.names(() => api.restoreEchoDropped(run.id));
        say("success", `${n} echoed word${n === 1 ? " is" : "s are"} back in "me". Remove echo words again switches back.`);
      } else {
        await corrector.names(() => api.removeRestoredEcho(run.id));
        say("info", `The echo words are out of "me" again; Restore echo words puts them back.`);
      }
      removed = null;
    } catch (e) {
      say("error", `${line.actionLabel} did not work (${errorText(e)}); reopen the meeting and try again`);
    } finally {
      echoBusy = false;
    }
  }

  async function loadRemoved(e: Event) {
    const run = detail?.current_run;
    if (!(e.currentTarget as HTMLDetailsElement).open || !run || removed?.run === run.id) return;
    try {
      removed = { run: run.id, words: await api.echoDropped(run.id) };
    } catch (err) {
      app.error(`Could not list the removed words (${errorText(err)}); close the list and open it again`);
    }
  }

  /**
   * The punctuation line of the details (plan 16 sections 3.8 and 3.9): what
   * `engine_info.punctuation` of the current run says, with Add or Remove
   * punctuation. Both run as jobs; the transcript reloads when one ends.
   */
  let modelFiles = $state.raw<ModelFile[]>([]);
  const punct = $derived(
    isLive || finalizing || !meeting || !detail?.current_run
      ? null
      : punctLine(punctReport(detail?.current_run?.engine_info), {
          model: punctModel(modelFiles, app.setting("selected_model.punctuation")),
          files: modelFiles,
          off: punctMode(app.setting("transcript.punctuation")) === "off",
          language: meeting.language,
        }),
  );
  const punctBusy = $derived(app.punctuating.has(meetingId));

  async function loadModelFiles() {
    try {
      modelFiles = await api.listModelFiles();
    } catch {
      modelFiles = []; // The line then offers no Add; the meeting still opens.
    }
  }

  function punctAction() {
    const line = punct;
    if (!line?.action || !meeting || punctBusy) return;
    void app.punctuate(meetingId, meeting.title, line.action === "remove");
  }

  function punctLink() {
    const line = punct;
    if (line?.link === "settings") {
      app.settingsAnchor = "punctuation";
      app.route = "settings";
    } else if (line?.link === "diagnostics") {
      app.route = "diagnostics";
    }
  }

  /**
   * The loop line of the details (plan 16 section 12.3): how many of the
   * decoder's repeated-token loops the current run collapsed
   * (`engine_info.loops`, a `LoopReport`); nothing when it collapsed none.
   */
  const loopsLine = $derived.by(() => {
    if (isLive || finalizing) return null;
    const info = detail?.current_run?.engine_info;
    if (typeof info !== "object" || info === null || Array.isArray(info)) return null;
    const l = (info as Record<string, unknown>).loops;
    if (typeof l !== "object" || l === null || Array.isArray(l)) return null;
    const { runs, words_removed: words } = l as Record<string, unknown>;
    if (typeof runs !== "number" || typeof words !== "number" || runs < 1) return null;
    return `Repeated words removed in ${runs} place${runs === 1 ? "" : "s"} (${words} word${words === 1 ? "" : "s"})`;
  });

  /** Why an imported file failed (this session): unknown tokens, an engine error. */
  const importError = $derived(
    meeting?.source === "file" && meeting.status === "failed" ? (app.postPassErrors.get(meetingId) ?? null) : null,
  );

  /**
   * While recording, talk time comes from the live words (there are no
   * segments yet), and speakers without words are hidden: a label the engine
   * revised away (the "Unknown speaker 0:00" of a first partial) has a row
   * but nothing to show. A root stays while a speaker merged into it has words.
   */
  const shownSpeakers = $derived.by((): SpeakerView[] => {
    if (!isLive) return speakers;
    const talk = new Map<number, number>();
    for (const r of live.rows) {
      if (r.speakerId !== null) talk.set(r.speakerId, (talk.get(r.speakerId) ?? 0) + (r.end_ms - r.start_ms));
    }
    const rootOf = (s: SpeakerView) => s.merged_into ?? s.id;
    const rootTalk = new Map<number, number>();
    for (const s of speakers) {
      const t = talk.get(s.id);
      if (t !== undefined) rootTalk.set(rootOf(s), (rootTalk.get(rootOf(s)) ?? 0) + t);
    }
    return speakers
      .filter((s) => talk.has(s.id) || (s.merged_into === null && rootTalk.has(s.id)))
      .map((s) => ({ ...s, talk_ms: s.merged_into === null ? (rootTalk.get(s.id) ?? 0) : (talk.get(s.id) ?? 0) }));
  });

  // Playback level: the settings (shared by every meeting) and this track's peaks.
  $effect(() => {
    const normalize = app.settingBool("playback.normalize");
    const volume = parseVolume(app.setting("playback.volume"));
    untrack(() => {
      player.setNormalize(normalize);
      player.setVolume(volume);
    });
  });
  $effect(() => {
    const peaks = waveform?.peaks ?? null;
    untrack(() => player.setPeaks(peaks));
  });

  $effect(() => {
    if (!finalizing) return;
    const t = setInterval(() => (now = Date.now()), 500);
    return () => clearInterval(t);
  });

  // New provisional labels get speaker rows as they appear: fetch them.
  let speakerFetch: ReturnType<typeof setTimeout> | undefined;
  $effect(() => {
    if (!isLive || !detail) return;
    const known = new Set(speakers.map((s) => s.id));
    const missing = live.rows.some((r) => r.speakerId !== null && !known.has(r.speakerId));
    if (missing && speakerFetch === undefined) {
      speakerFetch = setTimeout(() => {
        speakerFetch = undefined;
        api
          .getMeeting(meetingId)
          .then((d) => {
            // After Stop the transcript is read, with everybody in it.
            if (!isLive) return;
            detail = d;
            shown = shown && { ...shown, speakers: d.speakers };
          })
          .catch(() => {});
      }, 300);
    }
  });

  // Stop finished: the live run is now a stored transcript; open it where the user was.
  let wasLive = false;
  $effect(() => {
    const now = isLive;
    untrack(() => {
      if (wasLive && !now) {
        const a = liveView?.anchor() ?? { follow: true, ms: null };
        void refreshAll(a.follow || a.ms === null ? "end" : a.ms);
      }
      wasLive = now;
    });
  });

  // The meeting is finished now: the same, at the place that is on screen.
  let wasUnfinished = false;
  $effect(() => {
    const now = unfinished !== null;
    untrack(() => {
      if (wasUnfinished && !now) void refreshAll(null);
      wasUnfinished = now;
    });
  });

  /** Scroll for a Transcript that mounts after a reload (live view to transcript). */
  let pendingScroll = $state<number | "end" | null>(null);
  $effect(() => {
    const p = pendingScroll;
    const t = transcript;
    if (!t || p === null || !shown?.lines.length) return;
    untrack(() => {
      pendingScroll = null;
      t.scrollTo(p);
    });
  });

  onMount(() => {
    if (audioEl) player.attach(audioEl);
    void load();
    // F5 and Ctrl+R.
    const refresh = () => {
      if (!active) return;
      if (shown) void reload();
      else void load();
    };
    window.addEventListener("app:refresh", refresh);
    void loadModelFiles();
    const offPunct = app.onPunctuated((id) => {
      if (id !== meetingId) return;
      removed = null;
      void loadModelFiles();
      void reload();
    });
    const off = app.onJob((e) => {
      if (e.type === "done" && e.meeting_id === meetingId) {
        const t0 = performance.now();
        void refreshAll(transcript?.anchorMs() ?? null).then(() => {
          // It could not be shown: the banner says so. The app tells the note.
          if (review.pending !== null || e.note) return;
          void api.log(
            "info",
            `meeting ${meetingId}: post-pass run shown ${Math.round(performance.now() - t0)} ms after job:done`,
          );
          if (active) app.toast("success", "The new transcript is ready.");
        });
      } else if ((e.type === "error" || e.type === "cancelled") && e.meeting_id === meetingId) {
        void refreshAll(transcript?.anchorMs() ?? null);
      }
    });
    return () => {
      isLeft = true;
      app.dismiss(wayBack);
      window.removeEventListener("app:refresh", refresh);
      off();
      offPunct();
      clearTimeout(speakerFetch);
      player.destroy();
    };
  });

  // ---- Reading the transcript ------------------------------------------------

  const loader = new TranscriptLoader<MeetingDetail>({
    meeting: () => api.getMeeting(meetingId),
    page: (offset, limit) => api.transcriptPage(meetingId, offset, limit),
    show: (read, d) => {
      if (d) detail = d;
      put(show(shown, meetingId, read, d?.speakers ?? shown?.speakers ?? []));
    },
  });

  /** Shows other lines, or another state of them. A text being typed goes along. */
  function put(next: Shown) {
    const before = shown;
    shown = next;
    // However it came to be here.
    if (next.complete) loadError = null;
    // Left and opened again, the new view does that: its lines may be ahead.
    if (!isLeft || app.openId !== meetingId) drafts.set(meetingId, followDrafts(drafts.of(meetingId), next));
    if (!isLeft) review.follow(before, next);
  }

  async function load() {
    // Changes from before the meeting was left: their answers go to the view that sent them.
    void drafts.queue(meetingId).rest?.then(() => (isLeft ? undefined : reload()));
    const mayMove = focusMark();
    try {
      await loader.open();
      readReview();
      if (isLeft || drafts.asked) return;
      // A text that is not saved yet, from the last time; also one whose edit box was closed before that was known.
      const texts = drafts.of(meetingId);
      // The user came for a search hit: the text waits at its mark in the list, unless it is on that very line.
      const hit = app.focus?.segmentId ?? hitShown;
      if (hit !== null && openIn(texts)?.line !== hit) return drafts.set(meetingId, setAside(texts));
      const line = openIn(texts)?.line;
      const lost = texts.find((d) => d.failed);
      if (line != null) void tick().then(() => transcript?.select(line));
      // It takes the focus. If he has gone on to something else meanwhile, it waits as well.
      else if (lost && active && mayMove()) drafts.open(lost);
    } catch (e) {
      loadError = errorText(e);
    }
  }

  // Playback does not wait for the rest of a long transcript.
  const opened = $derived(shown !== null);
  $effect(() => {
    if (opened) untrack(preparePlayback);
  });

  function preparePlayback() {
    const status = detail?.meeting.status;
    if (status === "recording") noAudio = "Recording…";
    else if (status === "processing") noAudio = "Playback is ready when finalizing finishes.";
    else void loadAudio(meetingId);
  }

  /** The words of the lines on screen, from the list. */
  function takeWords(from: number, to: number, words: TranscriptWords) {
    if (!shown) return;
    const next = withWords(shown, from, to, words);
    if (next !== shown) shown = next;
    // The transcript was changed and nobody said so (the bulk punctuation, the command line).
    else if (!loader.isReading) void reload();
  }

  async function loadAudio(id: MeetingId) {
    try {
      const url = await api.getAudioUrl(id);
      if (isLeft) return;
      noAudio = null;
      player.error = null;
      player.url = url;
    } catch (e) {
      noAudio = errorText(e);
      return;
    }
    try {
      waveform = await api.getWaveform(id, 1600);
    } catch {
      waveform = null; // Undecodable here: play without peaks.
      return;
    }
    const on = app.settingBool("playback.normalize");
    const level = playbackGain(waveform.peaks, player.mode, on, 1);
    void api.log(
      "info",
      `meeting ${id}: playback auto level ${on ? `${level.normalizeDb >= 0 ? "+" : ""}${level.normalizeDb.toFixed(1)} dB, limiter ${level.limit ? "on" : "off"}` : "off"}, volume ${Math.round(player.volume * 100)}%`,
    );
  }

  function readReview() {
    if (!isLeft) void review.read();
  }

  async function reload(focus?: SegmentId) {
    try {
      await loader.again();
      readReview();
      if (focus !== undefined) transcript?.select(focus);
    } catch (e) {
      if (!isLeft) app.error(`Could not reload the meeting (${errorText(e)}); press F5 to try again`);
    }
  }

  // Back from Settings: the box is still open, and the keys are for it.
  let wasActive = true;
  $effect(() => {
    const isBack = active && !wasActive;
    wasActive = active;
    if (isBack) untrack(() => draft && void tick().then(() => isUnfocused() && transcript?.focusBox()));
  });

  /**
   * Refetches everything (after Stop, a finished post-pass, a retry) and
   * scrolls to `scroll`: a meeting time, the end, or nowhere in particular.
   */
  async function refreshAll(scroll: number | "end" | null) {
    if (isLeft) return void app.refreshMeetings();
    try {
      await loader.again();
      if (isLeft) return void app.refreshMeetings();
      pendingScroll = scroll;
      void app.refreshMeetings();
      preparePlayback();
      await review.read();
    } catch (e) {
      say("error", `Could not reload the meeting (${errorText(e)}); press F5 to try again`);
    }
  }

  /** `job` null: there is no new one, because a finished transcript waited, and it is shown now. */
  async function afterRerun(job: JobId | null, title: string, audio?: RerunAudio) {
    if (job === null) say("success", "The finished transcript is shown now");
    else app.trackPostPass(job, meetingId, title, audio);
    await refreshAll(transcript?.anchorMs() ?? null);
  }

  async function retryPostPass() {
    retrying = true;
    const title = meeting?.title ?? "";
    try {
      await afterRerun(await api.rerunPostPass(meetingId), title);
    } catch (e) {
      app.error(`Retry failed (${errorText(e)}); Diagnostics, Why isn't it working, shows what is missing`);
    } finally {
      retrying = false;
    }
  }

  // Open-at-segment requests (search hits).
  let hitShown: number | null = null;
  $effect(() => {
    const f = app.focus;
    if (!f || f.meetingId !== meetingId || !shown?.complete) return;
    untrack(() => {
      transcript?.reveal(f.segmentId, f.startMs);
      player.seek(f.startMs);
      app.focus = null;
      hitShown = f.segmentId;
    });
  });

  // ---- Edits ---------------------------------------------------------------

  async function commitTitle() {
    if (!titleEl || !meeting) return;
    const title = titleEl.value.trim();
    const before = meeting.title;
    if (title === before) return;
    try {
      await api.setMeetingTitle(meetingId, title);
      detail = detail && { ...detail, meeting: { ...detail.meeting, title } };
      app.patchMeeting(meetingId, { title });
    } catch (e) {
      // Leaving the meeting takes the focus from the title as well.
      if (titleEl) titleEl.value = before;
      app.error(`Could not rename the meeting (${errorText(e)}); try again, or restart Diarist if it keeps failing`);
    }
  }

  async function togglePin() {
    if (!meeting) return;
    const keep = !meeting.audio_keep;
    try {
      await api.setAudioKeep(meeting.id, keep);
      detail = detail && { ...detail, meeting: { ...detail.meeting, audio_keep: keep } };
      app.patchMeeting(meeting.id, { audio_keep: keep });
      app.toast("info", keep ? "Audio pinned: it is never deleted automatically" : "Audio unpinned");
    } catch (e) {
      app.error(`Could not change the pin (${errorText(e)}); try again, or restart Diarist if it keeps failing`);
    }
  }

  // A correction can change how many speakers there are: the meeting list follows. Counted as in the store:
  // those with a line, and who is merged is the other one.
  const speaking = $derived(shown && roots.filter((s) => s.segment_count > 0).length);
  $effect(() => {
    const n = speaking;
    untrack(() => {
      const listed = app.meetings.find((m) => m.id === meetingId)?.speaker_count;
      if (n !== null && listed !== undefined && listed !== n) app.patchMeeting(meetingId, { speaker_count: n });
    });
  });

  // A pin changed from the meeting list's menu: the header button follows.
  $effect(() => {
    const keep = app.meetings.find((m) => m.id === meetingId)?.audio_keep;
    untrack(() => {
      if (keep !== undefined && detail && detail.meeting.audio_keep !== keep) {
        detail = { ...detail, meeting: { ...detail.meeting, audio_keep: keep } };
      }
    });
  });

  async function deleteMeeting() {
    if (meeting) await app.deleteMeeting(meeting);
  }

  async function exportAs(format: ExportFormat) {
    if (!meeting) return;
    const waiting = review.waiting.length;
    try {
      const path = await api.exportMeeting(meetingId, format);
      if (path) app.toast("success", `Exported to ${path}${exportText(waiting)}`);
    } catch (e) {
      app.error(`Export failed (${errorText(e)}); choose a folder you can write to and try again`);
    }
  }

  function exportMenu(x?: number, y?: number) {
    const btn = document.getElementById("export-btn")?.getBoundingClientRect();
    menu = {
      label: "Export transcript",
      x: x ?? btn?.left ?? 300,
      y: y ?? (btn ? btn.bottom + 4 : 80),
      items: [
        { kind: "header", label: "Export transcript as" },
        ...EXPORTS.map(
          (x, i): MenuItem => ({ kind: "item", label: x.label, hint: String(i + 1), run: () => void exportAs(x.format) }),
        ),
      ],
    };
  }

  function startRename(
    speakerId: SpeakerId,
    anchor: SegmentId | null,
    range: { start_ms: number; end_ms: number } | null = null,
  ) {
    renaming = { speakerId, anchor, range };
  }

  async function commitRename(name: string, isEnter: boolean) {
    const r = renaming;
    closeRename();
    if (!r) return;
    const sp = speakers.find((s) => s.id === r.speakerId);
    // Enter on the name that is there says that it is right, if somebody has to look.
    const isAnswer = isEnter && sp?.needs_review && sp.display_name;
    if (sp && name.trim() === (sp.display_name ?? "") && !isAnswer) return;
    try {
      await corrector.names(async () => {
        if (r.range) {
          // While recording there are no segments: the live line's range is the anchor.
          await api.renameSpeakerAt(r.speakerId, name, r.range.start_ms, r.range.end_ms);
        } else {
          await api.renameSpeaker(r.speakerId, name, r.anchor);
        }
      });
    } catch (e) {
      say("error", `Rename failed (${errorText(e)}); try again, or restart Diarist if it keeps failing`);
    }
  }

  /** The focus goes to the lines at once, and not only with the answer. A click elsewhere has taken it already. */
  function closeRename() {
    renaming = null;
    if (document.activeElement?.matches(".legend .rename")) focusLines();
  }

  async function edit(what: string, fn: () => Promise<void>, seen?: Seen) {
    try {
      await corrector.names(fn, seen);
    } catch (e) {
      say("error", `${what} failed (${errorText(e)}); try again, or restart Diarist if it keeps failing`);
    }
  }

  function markReviewed(sp: SpeakerView) {
    void thenList(edit("Taking the mark away", () => api.markReviewed(sp.id)));
  }

  function unmerge(sp: SpeakerView) {
    void thenList(edit("Unmerge", () => api.unmergeSpeaker(sp.id)));
  }

  /** A speaker's next or previous line, from the header: starts at the playhead, or the cursor before any playback. */
  function jumpSpeaker(sp: SpeakerView, dir: 1 | -1) {
    transcript?.jumpSpeaker(sp.id, sp.name, dir, true);
  }

  function speakerMenu(sp: SpeakerView, x: number, y: number) {
    const others = roots.filter((r) => r.id !== sp.id);
    // While recording there is no transcript to move in.
    const jumps: MenuItem[] =
      isLive || !shown?.lines.length
        ? []
        : [
            { kind: "item", label: "Next line", hint: "L", run: () => jumpSpeaker(sp, 1) },
            { kind: "item", label: "Previous line", hint: "H", run: () => jumpSpeaker(sp, -1) },
          ];
    const items: MenuItem[] = [
      ...jumps,
      { kind: "item", label: `Rename ${sp.name}…`, hint: "R", run: () => startRename(sp.id, null) },
      ...(sp.needs_review
        ? [{ kind: "item", label: checkedText(sp), run: () => markReviewed(sp) } as MenuItem]
        : []),
      {
        kind: "swatches",
        label: "Colour",
        colors: PALETTE.includes(sp.color as (typeof PALETTE)[number]) ? PALETTE : [...PALETTE, sp.color],
        current: sp.color,
        pick: (c) => void edit("Colour change", () => api.setSpeakerColor(sp.id, c)),
      },
    ];
    for (const s of speakers.filter((s) => s.merged_into === sp.id)) {
      items.push({ kind: "item", label: `Unmerge ${mergedText(s, sp.name)}`, run: () => unmerge(s) });
    }
    if (others.length > 0) {
      items.push({ kind: "header", label: `Merge ${sp.name} into` });
      for (const r of others) {
        items.push({
          kind: "item",
          label: r.name,
          color: r.color,
          run: () => void thenList(edit("Merge", () => api.mergeSpeakers(sp.id, r.id))),
        });
      }
    }
    menu = { items, x, y, label: `Actions for ${sp.name}` };
  }

  // ---- Corrections by hand (docs/plans/22, section 8) -------------------------

  /** The text in the edit box, if one is open here. */
  const draft = $derived(openIn(drafts.of(meetingId)));
  /** What came of saving it, until the user types on. */
  let note = $state<string | null>(null);
  /** The key that opened the edit box may still be down. */
  let opening = false;
  let dialog = $state.raw<LineRequest | null>(null);

  const corrector = new Corrector(
    {
      shown: () => shown,
      show: (next) => {
        put(next);
        readReview();
      },
      isOnScreen: () => !isLeft,
      drafts: () => drafts.of(meetingId),
      setDrafts: (d) => drafts.set(meetingId, d),
      cursor: () => transcript?.current()?.id ?? null,
      select: (line) => transcript?.select(line),
      send: (at, change) => api.correct(at, change),
      reload: () => reload(),
      mustWait: (...lines) => !isLeft && mustWait(...lines),
      askJoin: ({ line, next, between }) => app.confirm({ ...joinDialog(line, next, between), danger: false }),
      askRestore: (line, also) => app.confirm({ ...restoreDialog(line, also), danger: false }),
      tell: (text, where) => {
        if (where === "box") note = text;
        else say(where === "toast" ? "info" : "error", text);
      },
      tellNotSaved: (d, why) => drafts.tellNotSaved(d, why),
    },
    drafts.queue(meetingId),
  );

  /** Whether the line waits for something: its edit box, or the end of a job. Says so. */
  function mustWait(...lines: Line[]): boolean {
    const isOpen = draft && isEdited(drafts.of(meetingId), ...lines.map((l) => l.id));
    const why = finalizing ? refusalText("busy", "move") : isOpen ? editedText(draft.start_ms) : null;
    if (why) app.toast("info", why);
    return why !== null;
  }

  /** What E and the buttons that bring a text back do. `next` null: another one is open and not saved; false then. */
  function openBox(next: Drafts | null): boolean {
    const before = openIn(drafts.of(meetingId));
    if (!next && before) {
      app.toast("info", (before.line === null && draftNote(before)) || otherDraftText(before.start_ms));
      if (before.line !== null) transcript?.select(before.line);
    }
    if (!next) return false;
    const now = openIn(next);
    if (now?.key !== before?.key) note = null;
    drafts.set(meetingId, next);
    if (now?.line == null) return true;
    transcript?.select(now.line);
    void tick().then(() => transcript?.focusBox());
    return true;
  }

  // "Open it" on a text that could not be saved, also from another meeting.
  $effect(() => {
    const asked = drafts.asked;
    if (asked?.meetingId !== meetingId || !shown?.complete || !transcript) return;
    untrack(() => {
      drafts.asked = null;
      const all = drafts.of(meetingId);
      if (all.some((d) => d.key === asked.key)) openBox(reopen(all, asked.key));
    });
  });

  /** The words of the user's that were replaced, the latest first, until they are in an edit box or the meeting is left. */
  let replaced: { text: string; was: readonly Line[] }[] = [];
  /** The one message that brings them back, one line after the other. */
  let wayBack = -1;

  /** Says that the words of these lines, as they were, are replaced. Those of the one the user was on come back first. */
  function sayReplaced(text: ReplacedText, lines: readonly Line[], first?: SegmentId) {
    if (isLeft || !shown) return;
    if (lines.length === 0) return void app.toast("success", text(null, 0));
    // With the message closed the user has given the earlier ones up.
    if (!app.toasts.some((t) => t.id === wayBack)) replaced = [];
    const hasFirst = (part: Line[]) => Number(part.some((l) => l.id === first));
    const parts = sharing(shown, lines).sort((a, b) => hasFirst(b) - hasFirst(a));
    replaced = [...parts.map((was, n) => ({ text: text(was[0]!.start_ms, parts.length - n - 1), was })), ...replaced];
    offerWayBack();
  }

  function offerWayBack() {
    app.dismiss(wayBack);
    const next = replaced[0];
    if (!next) return;
    const run = () => {
      app.route = "library";
      if (!shown || !openBox(typeAgain(drafts.of(meetingId), shown, next.was))) return false;
      replaced = replaced.filter((r) => r !== next);
      offerWayBack();
    };
    wayBack = app.toast("success", next.text, { label: TYPE_AGAIN, meetingId, run }, null);
  }

  async function openSpeakerDialog(request: Omit<LineRequest, "speakers">) {
    try {
      const all = (await api.allSpeakers(meetingId)).filter((s) => s.merged_into === null);
      // The user has not waited for it.
      if (isLeft || mustWait(request.line)) return;
      if (!shown || !isStillSo(request, shown)) return void app.toast("info", staleText(request.kind));
      // As on the list and its number keys; then those who have no line now.
      const others = all.filter((s) => !roots.some((r) => r.id === s.id));
      dialog = { ...request, speakers: [...roots, ...others] } as LineRequest;
    } catch (e) {
      app.error(`Could not list the speakers (${errorText(e)}); try again, or restart Diarist if it keeps failing`);
    }
  }

  const lineActions: LineActions = {
    key: correctionKey,
    edit: (line) => {
      if (shown && !(finalizing && mustWait())) openBox(editLine(drafts.of(meetingId), shown, line));
    },
    move: (line) => {
      if (!mustWait(line)) void openSpeakerDialog({ kind: "move", line });
    },
    moveTo: (line, speaker) => {
      if (!mustWait(line)) void corrector.run({ type: "move", line: line.id, to: { speaker } }, { line });
    },
    split: (line, word) => {
      if (!mustWait(line)) void openSplit(line, word);
    },
    join: (line) => void corrector.join(line.id),
    restore: async (line) => {
      const lines = mustWait(line) ? null : await corrector.restore(line);
      if (lines) sayReplaced(restoredText, lines, line.id);
    },
    type: (text) => {
      note = null;
      if (draft) drafts.set(meetingId, setOpen(drafts.of(meetingId), { ...draft, text }));
    },
    save: (over) => {
      if (!draft?.save) note = null;
      void corrector.save(over);
    },
    leave: () => {
      note = null;
      drafts.set(meetingId, leaveDraft(drafts.of(meetingId)));
    },
    startOver: () => {
      if (draft) drafts.set(meetingId, setOpen(drafts.of(meetingId), startOver(draft)));
    },
    play: () => {
      // In the edit box: this line, if the playhead is somewhere else.
      const isOutside = draft && (player.currentMs < draft.start_ms || player.currentMs >= draft.end_ms);
      if (isOutside && !player.playing) player.seek(draft.start_ms);
      void player.toggle();
    },
  };

  function copyDraft() {
    if (!draft) return;
    navigator.clipboard.writeText(draft.text).then(
      () => app.toast("info", "Copied your text"),
      (e) => app.error(`Could not copy your text (${errorText(e)}); select it and press Ctrl+C`),
    );
  }

  /** The words of a line, also of one that was just scrolled to. */
  async function wordsOf(line: Line): Promise<readonly Word[]> {
    if (shown && !shown.words.has(line.id)) {
      const n = shown.lines.findIndex((l) => l.id === line.id);
      try {
        takeWords(n, n + 1, await api.transcriptWords(meetingId, n, n + 1));
      } catch {
        // As without words.
      }
    }
    return shown?.words.get(line.id) ?? [];
  }

  async function openSplit(line: Line, at: Word | null) {
    const words = await wordsOf(line);
    if (words.length < 2) return app.toast("info", refusalText("edge", "split"));
    await openSpeakerDialog({ kind: "split", line, words, cut: cutAt(words, at) } as Omit<LineRequest, "speakers">);
  }

  // ---- Review (docs/plans/22, section 7) ----------------------------------------

  let panel: ReturnType<typeof ReviewPanel> | undefined = $state();

  const review = new ReviewState({
    meetingId: () => meetingId,
    shown: () => shown,
    isLeft: () => isLeft,
    run: async (change) => {
      if (change.type === "place_here") {
        const lines = shown?.lines ?? [];
        const n = lines.findIndex((l) => l.id === change.line);
        const next = review.placing?.item.kind === "join" ? joinsWith(lines, n) : -1;
        if (mustWait(...[lines[n], lines[next]].filter((l) => l !== undefined))) return;
      }
      await corrector.run(change, { list: review.list ?? undefined });
    },
    wordsOf,
    reveal: (w) => {
      const [lines, at] = [shown?.lines ?? [], heardAt(w)];
      const line = lines.find((l) => l.id === w.item?.line) ?? (at && lineNear(lines, at));
      if (line) transcript?.reveal(line.id, line.start_ms);
    },
    focus: (where) => (where === "panel" ? void tick().then(() => panel?.focus()) : transcript?.focus()),
  });

  async function onDecide(decision: Decision) {
    const item = review.current?.item;
    const list = review.list;
    if (!item || !list) return;
    const line = shown?.lines.find((l) => l.id === item.line);
    if (mustWait(...(line ? [line] : []))) return;
    if (decision === "place_here") return review.startPlacing(item);
    const question = decisionDialog(decision, item);
    if (question && !(await app.confirm(question))) return panel?.focus();
    await review.decide(async () => {
      const lines = await corrector.run({ type: decision, edit: item.edit }, { list, line });
      if (lines && decision === "use_model" && item.kind === "text") sayReplaced(usedNewText, lines);
    });
  }

  async function onGive(to: SpeakerView | null) {
    const name = review.current?.name;
    const list = review.list;
    if (!name || !list || mustWait()) return;
    if (to?.display_name && !(await app.confirm(giveDialog(name.name, to.name)))) return panel?.focus();
    await review.decide(() =>
      to
        ? edit("Naming the speaker", () => api.givePerson(meetingId, name.person, to.id), { list })
        : edit("Taking the name off the list", () => api.dismissPerson(meetingId, name.person), { list }),
    );
  }

  let showingPending = $state(false);

  /** The finished transcript that could not be shown yet ("Finish the switch"). */
  async function showPending() {
    showingPending = true;
    try {
      await drafts.queue(meetingId).add(() => api.showPendingRun(meetingId));
      say("success", "This is the new transcript now");
    } catch (e) {
      say("error", `Could not show the new transcript (${errorText(e)}); it is kept, try again, or restart Diarist if it keeps failing`);
    }
    await refreshAll(transcript?.anchorMs() ?? null);
    showingPending = false;
  }

  function correctionKey(e: KeyboardEvent, focus: KeyFocus): boolean {
    const line = transcript?.current() ?? null;
    const action = editKey(e, {
      focus,
      overlay: isCovered(),
      recording: isLive,
      line: line !== null,
      opening,
    });
    if (focus === "editor" && !e.repeat) opening = false;
    if (action === null) return false;
    e.stopPropagation();
    if (action !== "text") e.preventDefault();
    if (action === "undo") void corrector.undo();
    else if (action === "save") lineActions.save();
    else if (action === "leave") lineActions.leave();
    else if (action === "play") lineActions.play();
    else if (line && action === "edit") {
      opening = true;
      lineActions.edit(line);
    } else if (line && action === "split") lineActions.split(line, transcript?.playheadWord(line) ?? null);
    else if (line && action === "join") lineActions.join(line);
    return true;
  }

  // ---- Keyboard --------------------------------------------------------------

  /** A menu, a dialog or the box for a name is open: the keys are theirs. */
  function isCovered(): boolean {
    return !!(menu || dialog || renaming || app.confirmRequest || app.helpOpen || live.sheetOpen);
  }

  /** While a place is chosen, a letter is nobody's shortcut, wherever the focus is. The list and the panel see to theirs. */
  function onkeydowncapture(e: KeyboardEvent) {
    if (!active || !review.placing || isCovered() || isTyping(e) || !isPlainLetter(e)) return;
    if ((e.target as Element).closest?.("#transcript, #review")) return;
    e.preventDefault();
    e.stopPropagation();
  }

  function onkeydown(e: KeyboardEvent) {
    if (!active || e.defaultPrevented || isCovered()) return;
    const onPage = e.target === document.body || (e.target as HTMLElement).closest?.(".meeting");
    // The click on a hit leaves the focus there, and Ctrl+Z would undo the typing in the search box.
    const onHit = (e.target as HTMLElement).closest?.("#search-results");
    if (correctionKey(e, isTyping(e) ? "field" : onPage || onHit ? "meeting" : "elsewhere")) return;
    const key = e.key;
    if (e.ctrlKey && !e.shiftKey && !e.altKey) {
      if ((key === "e" || key === "E") && !isLive) exportMenu();
      // In a text field, the title for example, it deletes a word.
      else if (key === "Delete" && !isLive && !isTyping(e)) void deleteMeeting();
      else if (key === "2") (isLive ? liveView : transcript)?.focus();
      else return;
      e.preventDefault();
      return;
    }
    if (e.ctrlKey || e.altKey || e.metaKey || isTyping(e)) return;
    const onButton = e.target instanceof HTMLButtonElement || e.target instanceof HTMLAnchorElement;
    // No audio to play while recording.
    if (isLive && !["F2", "p", "P", "g", "G", "n", "N"].includes(key)) return;
    switch (key) {
      case " ":
        if (onButton) return;
        void player.toggle();
        break;
      case "ArrowLeft":
        player.skip(e.shiftKey ? -15_000 : -5_000);
        break;
      case "ArrowRight":
        player.skip(e.shiftKey ? 15_000 : 5_000);
        break;
      case "[":
        player.stepRate(-1);
        break;
      case "]":
        player.stepRate(1);
        break;
      case "m":
      case "M":
        if (stereo) player.cycleMode();
        break;
      case "F2":
        titleEl?.focus();
        titleEl?.select();
        break;
      case "p":
      case "P":
        void togglePin();
        break;
      case ".":
        transcript?.revealPlayhead();
        break;
      case "v":
      case "V":
        // At the line of the cursor, if it has something to look at.
        if (review.waiting.length > 0) review.open(review.marks.get(transcript?.current()?.id ?? -1));
        else if (review.isOpen) panel?.focus();
        else app.toast("info", "Nothing is waiting for you in Review");
        break;
      case "g":
      case "G":
        document.querySelector<HTMLElement>(".legend .spk-chip")?.focus();
        break;
      case "n":
      case "N":
        // The echo banner's "Turn off for this recording", while it shows.
        if (!isLive || !live.echoActionShown) return;
        void live.turnOffEcho();
        break;
      default:
        return;
    }
    e.preventDefault();
  }

  // ---- Process again (plan 16 section 12.5 J) -------------------------------

  /**
   * "Process again": the post-pass once more over the stored audio (the
   * meeting's playback.flac, which it only reads, or the WAVs a cancelled
   * post-pass left), offered for a finished live meeting whose live
   * transcript is kept. Asked of the backend whenever the meeting's status
   * or current run changes.
   */
  let again = $state.raw<{ meeting: MeetingId; check: RerunCheck } | null>(null);
  let againBusy = $state(false);
  const processAgain = $derived(
    !isLive &&
      !finalizing &&
      meeting?.source === "live" &&
      meeting.status === "done" &&
      again?.meeting === meetingId &&
      again.check.audio !== null &&
      again.check.blocked === null,
  );

  $effect(() => {
    const id = meetingId;
    const ask = meeting?.source === "live" && meeting.status === "done" && !isLive && !finalizing;
    void detail?.current_run?.id;
    if (!ask) return;
    untrack(() => {
      api.processAgainCheck(id).then(
        (check) => {
          if (id === meetingId) again = { meeting: id, check };
        },
        () => (again = null), // Not offered then; the meeting still opens.
      );
    });
  });

  async function startAgain() {
    const m = meeting;
    const audio = again?.meeting === meetingId ? again.check.audio : null;
    if (!m || againBusy || !audio) return;
    const minutes = Math.max(1, Math.round((m.duration_ms ?? 0) / 60_000));
    // From the files of the recording it is the first post-pass, late, and does what that does.
    const after =
      audio === "flac"
        ? `It needs that audio and the live transcript, which Settings, "Keep the live transcript", keeps. The new ` +
          `transcript becomes the one shown; this one and every earlier transcript, the live one too, stay.`
        : `The new transcript becomes the one shown; the live one is deleted then, unless Settings, "Keep the live ` +
          `transcript", is on.`;
    const ok = await app.confirm({
      title: "Process again?",
      message:
        `Diarist transcribes this meeting's stored audio (${minutes} min) again with today's models and ` +
        `settings, on the GPU, after any job already queued. ${after} Names, merged speakers and your corrections ` +
        `carry over. What finds no place waits in Review.`,
      confirmLabel: "Process again",
      danger: false,
    });
    if (!ok) return;
    againBusy = true;
    try {
      // How it ends is told once, by the app (open meeting or not).
      await afterRerun(await api.rerunPostPass(meetingId), m.title, audio);
    } catch (e) {
      again = null;
      app.error(`Process again did not start (${errorText(e)}); the transcript stays as it is`);
    } finally {
      againBusy = false;
    }
  }
</script>

<svelte:window {onkeydowncapture} {onkeydown} />

<!-- svelte-ignore a11y_media_has_caption -->
<audio bind:this={audioEl} crossorigin="anonymous" preload="metadata" src={player.url ?? undefined}></audio>

<section class="meeting" class:reviewing={review.isOpen} aria-label={meeting?.title || "Meeting"}>
  {#if loadError}
    <p class="state error" role="alert">Could not open this meeting: {loadError}. Press F5 to try again.</p>
  {:else if !shown || !meeting}
    <p class="state">Loading…</p>
  {:else}
    <header class="m-head">
      <input
          bind:this={titleEl}
          class="title"
          value={meeting.title}
          placeholder="Untitled meeting"
          aria-label="Meeting title (F2)"
          spellcheck="false"
          onkeydown={(e) => {
            if (e.key === "Enter") e.currentTarget.blur();
            else if (e.key === "Escape") {
              e.currentTarget.value = meeting.title;
              e.currentTarget.blur();
            } else return;
            e.preventDefault();
            e.stopPropagation();
          }}
          onblur={commitTitle}
        />
      <div class="meta-row">
        <div class="meta">
          <span>{formatDate(meeting.started_at)}</span>
          {#if !isLive}<span>{formatDuration(meeting.duration_ms)}</span>{/if}
          <span>{meeting.source === "live" ? "Recorded live" : "Imported file"}</span>
          <span>{isAuto(meeting.language) ? "Language detected automatically" : languageLabel(meeting.language)}</span>
          {#if runName}<span>{runName}</span>{/if}
          {#if isLive}
            <span class="chip status-recording">recording</span>
          {:else if unfinished}
            <span class="chip status-recording">{UNFINISHED_CHIP}</span>
          {:else if finalizing}
            <span class="chip status-processing">finalizing</span>
          {:else if meeting.status !== "done"}
            <span class="chip status-{meeting.status}">{meeting.status}</span>
          {/if}
          {#if (meeting.duration_ms ?? 0) > 3 * 3_600_000}
            <span class="chip warn" title="Diarist tells at most 8 speakers apart in a recording; past that, labels are used again">Over 3 h</span>
          {/if}
          {#if labelsFull}<span class="chip warn">All 8 speaker labels in use</span>{/if}
        </div>
        <div class="actions">
          {#if review.waiting.length > 0 && !isLive}
            {@const n = review.waiting.length}
            <button
              type="button"
              class="btn waits"
              aria-expanded={review.isOpen}
              aria-label="{n} to review"
              onclick={() => (review.isOpen ? review.close() : review.open())}
              title="Corrections and names Diarist is not sure about (V)"
            >
              {n}<span class="btn-label">to review</span>
            </button>
          {/if}
          {#if shown.undo.label && !isLive}
            <button type="button" class="btn" onclick={() => thenList(corrector.undo())} title="{shown.undo.label} (Ctrl+Z)">
              <Icon name="undo" /><span class="btn-label">{shown.undo.label}</span>
            </button>
          {/if}
          <button
            type="button"
            class="btn"
            class:on={meeting.audio_keep}
            aria-pressed={meeting.audio_keep}
            onclick={togglePin}
            title="Pin this meeting's audio so it is never deleted automatically (P)"
          >
            <Icon name="pin" /><span class="btn-label">{meeting.audio_keep ? "Pinned" : "Pin audio"}</span>
          </button>
          {#if !isLive}
            <button type="button" id="export-btn" class="btn" onclick={() => exportMenu()} title="Export transcript (Ctrl+E)">
              <Icon name="export" /><span class="btn-label">Export</span>
            </button>
            <button type="button" class="btn btn-icon" onclick={deleteMeeting} title="Delete meeting (Ctrl+Delete)" aria-label="Delete meeting">
              <Icon name="trash" />
            </button>
          {/if}
        </div>
      </div>
      {#if echo}
        <div class="echo-line">
          <span>{echo.text}</span>
          {#if echo.aec}<span class="chip">Echo cancellation on</span>{/if}
          {#if echo.action}
            <button type="button" class="link" disabled={echoBusy} onclick={echoAction}>
              {echoBusy ? "Working…" : echo.actionLabel}
            </button>
          {/if}
          {#if echo.action === "restore"}
            <details class="removed" ontoggle={loadRemoved}>
              <summary>Show them</summary>
              {#if removed}
                <p class="removed-list">
                  {#each removed.words.slice(0, REMOVED_SHOWN) as w, i (i)}
                    <span class="rw" title={echoReasonText(w.reason) || undefined}
                      ><button type="button" class="link mono" title="Move the playhead to {formatClock(w.start_ms, true)}" onclick={() => player.seek(w.start_ms)}
                        >{formatClock(w.start_ms)}</button
                      >
                      {w.text}</span
                    >
                  {/each}
                  {#if removed.words.length > REMOVED_SHOWN}
                    <span>and {removed.words.length - REMOVED_SHOWN} more</span>
                  {/if}
                </p>
              {:else}
                <p class="removed-list">Loading…</p>
              {/if}
            </details>
          {/if}
        </div>
      {/if}
      {#if punct}
        <div class="echo-line punct-line">
          <span>{punct.text}</span>
          {#if punct.action}
            <button type="button" class="link" disabled={punctBusy} onclick={punctAction}>
              {punctBusy ? "Working…" : punct.actionLabel}
            </button>
          {/if}
          {#if punct.link}
            <button type="button" class="link" onclick={punctLink}>{punct.linkLabel}</button>
          {/if}
        </div>
      {/if}
      {#if loopsLine}
        <div class="echo-line loops-line">
          <span title="The speech model sometimes repeats one word many times in a fraction of a second; each burst is kept as one word">{loopsLine}</span>
        </div>
      {/if}
      {#if processAgain}
        <div class="echo-line">
          <span>The stored audio and the live transcript are kept.</span>
          <button
            type="button"
            class="link"
            disabled={againBusy}
            onclick={startAgain}
            title="Transcribe the stored audio again with today's models and settings"
          >
            {againBusy ? "Queuing…" : "Process again"}
          </button>
        </div>
      {/if}
    </header>

    <SpeakerLegend
      speakers={shownSpeakers}
      renaming={renaming?.speakerId ?? null}
      oncommit={commitRename}
      oncancel={closeRename}
      onstartrename={(id) => startRename(id, null)}
      onmenu={speakerMenu}
      onunmerge={unmerge}
      onreviewed={markReviewed}
      onjump={isLive ? undefined : jumpSpeaker}
    />

    {#if isLive}
      <LiveView bind:this={liveView} speakers={shownSpeakers} onrename={(id, range) => startRename(id, null, range)} />
    {:else}
      {#if unfinished}
        {@const banner = unfinishedBanner(unfinished)}
        <div class="banner error" role="alert">
          <div class="b-main">
            <strong>This meeting is not finished.</strong>
            <span>{banner.text}</span>
          </div>
          <button type="button" class="btn" disabled={unfinished.finishing} onclick={() => thenList(live.finish(meetingId))}>{banner.action}</button>
        </div>
      {:else if finalizing}
        {@const job = postPassJob}
        {@const pct = job?.totalMs ? Math.min(100, Math.round((job.doneMs / job.totalMs) * 100)) : null}
        <div class="banner info" role="status">
          <div class="b-main">
            <strong>Finalizing.</strong>
            <span>
              {job ? STAGE_TEXT[job.stage] : "Waiting to start"}{pct !== null ? ` · ${pct}%` : ""}.
              {detail?.current_run?.kind === "live"
                ? "This is the live transcript; the final one"
                : "This is the transcript from before; the new one"} replaces it when it is ready.
            </span>
            <div class="bar" role="progressbar" aria-label="Finalizing" aria-valuenow={pct ?? undefined} aria-valuemin={0} aria-valuemax={100}>
              <div class="bar-fill" class:indeterminate={pct === null} style="width: {pct ?? 30}%"></div>
            </div>
          </div>
          {#if job}<span class="mono elapsed">{formatClock(now - job.startedAt)}</span>{/if}
          {#if postPass}
            <button type="button" class="link" onclick={() => app.cancelJob(postPass.job_id)} title="Keep the {shownWord(detail?.current_run?.kind)} transcript">Cancel</button>
          {/if}
        </div>
      {:else if postPassError}
        <div class="banner error" role="alert">
          <div class="b-main">
            <strong>Finalizing failed.</strong>
            <span>{postPassError} The {shownWord(detail?.current_run?.kind)} transcript stays.</span>
          </div>
          <button type="button" class="btn" disabled={retrying} onclick={retryPostPass}>{retrying ? "Queuing…" : "Retry"}</button>
        </div>
      {:else if importError}
        <div class="banner error" role="alert">
          <div class="b-main">
            <strong>Import failed.</strong>
            <span>{importError} Import the file again to run it once more.</span>
          </div>
        </div>
      {/if}
      {#if review.pending !== null && !finalizing}
        {@const banner = notShownBanner(shown.runId === null ? null : detail?.current_run?.kind === "live" ? "live" : "other")}
        <div class="banner info" role="status">
          <div class="b-main">
            <strong>{banner.headline}</strong>
            <span>{banner.text}</span>
          </div>
          <button type="button" class="btn btn-primary" disabled={showingPending} onclick={() => thenList(showPending())}>
            {showingPending ? "Working…" : banner.action}
          </button>
        </div>
      {/if}
      {#if draft?.line === null}
        <div class="lost" role="status">
          <p>{draftNote(draft)}</p>
          <p class="lost-text">{draft.text}</p>
          <button type="button" class="btn" onclick={copyDraft}>Copy text</button>
          <button
            type="button"
            class="btn"
            onclick={() => {
              lineActions.leave();
              transcript?.focus();
            }}>{CLOSE_TEXT}</button
          >
        </div>
      {/if}
      {#if review.isOpen}
        <ReviewPanel bind:this={panel} {review} {shown} {roots} {player} ondecide={(d) => void onDecide(d)} ongive={(to) => void onGive(to)} />
      {/if}
      {#if shown.runId === null && review.pending !== null}
        <!-- There is one, as the banner says. -->
        <div class="state"></div>
      {:else if unfinished && shown.lines.length === 0}
        <p class="state">{UNFINISHED_LINES}</p>
      {:else}
        <Transcript
          bind:this={transcript}
          {shown}
          {roots}
          {player}
          {draft}
          {note}
          actions={lineActions}
          {review}
          onwords={takeWords}
          onrename={startRename}
        />
      {/if}
    {/if}
  {/if}

  {#if !isLive}
    <AudioBar {player} {waveform} {stereo} noAudio={shown || loadError ? (unfinished && noAudio ? UNFINISHED_AUDIO : noAudio) : null} fallbackMs={meeting?.duration_ms ?? 0} />
  {/if}
</section>

{#if dialog}
  {@const { line } = dialog}
  {#key dialog}
    <LineDialog
      request={dialog}
      numbered={roots.length}
      ondo={(change) => void corrector.run(change, { line })}
      onclose={() => {
        dialog = null;
        void tick().then(() => transcript?.focus());
      }}
    />
  {/key}
{/if}

{#if menu}
  <Menu items={menu.items} x={menu.x} y={menu.y} label={menu.label} onclose={() => (menu = null)} />
{/if}

<style>
  audio {
    display: none;
  }
  .meeting {
    display: flex;
    flex-direction: column;
    height: 100%;
    min-width: 0;
    container: meeting / inline-size;
  }
  .state {
    flex: 1;
    margin: 24px;
    color: var(--fg-muted);
  }
  .state.error {
    color: var(--danger);
  }
  .m-head {
    padding: 10px 14px 6px;
  }
  .meta-row {
    display: flex;
    gap: 10px;
    align-items: center;
    justify-content: space-between;
    margin-top: 2px;
  }
  .title {
    display: block;
    width: calc(100% + 6px);
    margin-left: -6px;
    padding: 2px 6px;
    border: 1px solid transparent;
    border-radius: var(--radius);
    background: transparent;
    font-size: 19px;
    font-weight: 650;
    letter-spacing: -0.01em;
  }
  .title:hover {
    border-color: var(--border);
  }
  .title:focus {
    border-color: var(--focus);
    background: var(--bg);
  }
  .actions {
    display: flex;
    flex: none;
    gap: 6px;
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: 2px 10px;
    align-items: center;
    min-width: 0;
    color: var(--fg-muted);
    font-size: 12px;
  }
  .waits {
    border-color: var(--warning-border);
    background: var(--warning-bg);
    color: var(--warning-fg);
  }
  @container meeting (max-width: 620px) {
    .btn-label {
      display: none;
    }
  }
  /* In a low window Review needs the room. */
  @media (max-height: 560px) {
    .reviewing :global(.legend) {
      display: none;
    }
  }
  .warn {
    border-color: var(--warning-border);
    background: var(--warning-bg);
    color: var(--warning-fg);
  }
  .echo-line {
    display: flex;
    flex-wrap: wrap;
    gap: 2px 10px;
    align-items: baseline;
    margin-top: 4px;
    color: var(--fg-muted);
    font-size: 12px;
  }
  .removed[open] {
    flex-basis: 100%;
  }
  .removed summary {
    width: max-content;
    cursor: pointer;
  }
  .removed-list {
    max-height: 9em;
    margin: 4px 0 0;
    overflow-y: auto;
  }
  .rw {
    margin-right: 10px;
    white-space: nowrap;
  }
  /* A typed text whose line is gone. */
  .lost {
    display: flex;
    flex: none;
    flex-wrap: wrap;
    gap: 6px 8px;
    align-items: center;
    margin: 0 14px 8px;
    padding: 8px 12px;
    border: 1px solid var(--warning-border);
    border-radius: var(--radius);
    background: var(--warning-bg);
  }
  .lost p {
    flex: 1 1 100%;
    margin: 0;
  }
  .lost .lost-text {
    max-height: 96px;
    padding: 6px 8px;
    overflow-y: auto;
    border-radius: 4px;
    background: var(--bg);
    overflow-wrap: anywhere;
    user-select: text;
  }
  .banner {
    display: flex;
    gap: 12px;
    align-items: center;
    margin: 0 14px 8px;
    padding: 8px 10px;
    border: 1px solid var(--accent-border);
    border-radius: var(--radius);
    background: var(--bg-selected);
  }
  .banner.error {
    border-color: var(--danger);
    background: var(--danger-bg);
    color: var(--danger);
  }
  .b-main {
    flex: 1;
    min-width: 0;
  }
  .elapsed {
    color: var(--fg-muted);
    font-size: 12px;
  }
  .bar {
    height: 4px;
    margin-top: 6px;
    overflow: hidden;
    border-radius: 2px;
    background: var(--bg-hover);
  }
  .bar-fill {
    height: 100%;
    background: var(--accent);
    transition: width 0.25s linear;
  }
  .bar-fill.indeterminate {
    animation: slide 1.4s ease-in-out infinite;
  }
  @keyframes slide {
    from {
      transform: translateX(-100%);
    }
    to {
      transform: translateX(340%);
    }
  }
</style>
