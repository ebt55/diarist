//! Tauri commands: thin wrappers that run one `diarist_core` call (or a few) on
//! the blocking pool and map errors to strings. Argument names are
//! snake_case on the wire, matching `docs/plans/03-phase2-desktop-ui.md`.

use std::collections::HashMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use diarist_core::audio::{self, ChainDecoder};
use diarist_core::diagnostics::{self, DiagnosticsInput, HealthCheck};
use diarist_core::engine::ServeStatus;
use diarist_core::export::{self, ExportDoc, ExportFormat};
use diarist_core::gpu;
use diarist_core::models::releases::{self, RuntimeRelease};
use diarist_core::models::{self, legacy, relocate, DataPaths, Manifest};
use diarist_core::pipeline::{self, CancelOutcome, CancelToken, ImportOptions, ImportRequest};
use diarist_core::punct::{self, PunctReason, PunctReport, PunctSource, RebuildReport, RebuildWhy};
use diarist_core::retention::{self, RetentionAction, RetentionReport, RetentionStatus};
use diarist_core::settings;
use diarist_core::store::{Activation, Expect, NotShown, RunStore, Store, StoreError};
use diarist_core::types::{
    AudioTrack, EchoDroppedWord, JobId, MeetingId, MeetingStatus, ModelFile, ModelFileId,
    ModelRole, RunId, SegmentId, Source, SpeakerId, TrackChannel,
};
use diarist_core::views::{
    Corrected, Correction, DataRootInfo, DownloadItem, DownloadKind, DownloadProgress,
    EngineStatus, JobEvent, MeetingDetail, MeetingSummary, MoveProgress, MoveResult, ReviewList,
    SearchHit, Settings, ShownAt, SpeakerView, StartupReport, TranscriptPage, TranscriptWords,
    UpdateCheck, Waveform,
};
use diarist_core::CoreError;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

use crate::asset::asset_url;
use crate::events::{emit_download, emit_job};
use crate::{closing, demo, AppPaths, AppStore, GpuCache, Jobs, Legacy, Startup};

/// How long a `nemo-speech doctor` report (GPU, free VRAM) is reused.
const DOCTOR_TTL: Duration = Duration::from_secs(20);
/// Bytes of the last engine log shown in Diagnostics.
const ENGINE_LOG_TAIL: usize = 8_192;

type CmdResult<T> = Result<T, String>;

/// Runs a store call on the blocking pool.
pub(crate) async fn with_store<T, E, F>(store: &State<'_, AppStore>, f: F) -> CmdResult<T>
where
    T: Send + 'static,
    E: Display,
    F: FnOnce(&dyn RunStore) -> Result<T, E> + Send + 'static,
{
    let store = Arc::clone(&store.0);
    tauri::async_runtime::spawn_blocking(move || f(store.as_ref()).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// Runs any blocking closure on the blocking pool.
async fn blocking<T, F>(f: F) -> CmdResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> CmdResult<T> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

// ---- Library and meeting view ----------------------------------------------

#[tauri::command]
pub async fn list_meetings(store: State<'_, AppStore>) -> CmdResult<Vec<MeetingSummary>> {
    with_store(&store, |s| s.list_meetings()).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_meeting(store: State<'_, AppStore>, id: MeetingId) -> CmdResult<MeetingDetail> {
    with_store(&store, move |s| s.get_meeting(id)).await
}

/// Lines of the transcript shown, with the run and the revision they are of.
#[tauri::command(rename_all = "snake_case")]
pub async fn transcript_page(
    store: State<'_, AppStore>,
    meeting_id: MeetingId,
    offset: u32,
    limit: u32,
) -> CmdResult<TranscriptPage> {
    with_store(&store, move |s| {
        s.transcript_page(meeting_id, offset, limit)
    })
    .await
}

/// The words of the lines `from..to` of the transcript shown, line by line.
#[tauri::command(rename_all = "snake_case")]
pub async fn transcript_words(
    store: State<'_, AppStore>,
    meeting_id: MeetingId,
    from: i64,
    to: i64,
) -> CmdResult<TranscriptWords> {
    with_store(&store, move |s| s.transcript_words(meeting_id, from, to)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn search(
    store: State<'_, AppStore>,
    query: String,
    limit: u32,
) -> CmdResult<Vec<SearchHit>> {
    with_store(&store, move |s| s.search(&query, limit)).await
}

// ---- Import jobs -------------------------------------------------------------

/// Queues an import on the process-wide [`Jobs`] queue in `language`
/// (default: the `default_language` setting). Progress, `job:done`,
/// `job:error` and `job:cancelled` arrive as events.
#[tauri::command(rename_all = "snake_case")]
pub async fn import_file(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    jobs: State<'_, Jobs>,
    path: String,
    title: Option<String>,
    language: Option<String>,
) -> CmdResult<JobId> {
    let job_id = JobId::new();
    let req = ImportRequest {
        job_id: job_id.clone(),
        path: PathBuf::from(&path),
        title: title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()),
        diarize: true,
    };
    let language = language
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty());
    log::info!(
        "import queued: {path} (job {job_id}, language {})",
        language.as_deref().unwrap_or("default")
    );
    let store = Arc::clone(&store.0);
    let data_paths = paths.paths.clone();
    jobs.0.submit(job_id.clone(), move |token| {
        run_import(&app, store.as_ref(), &data_paths, req, language, token)
    });
    Ok(job_id)
}

/// The job body: the engine and models for `language` (default
/// `default_language`), the current settings, the decoder chain, then
/// `pipeline::import_file`.
fn run_import(
    app: &AppHandle,
    store: &dyn RunStore,
    paths: &DataPaths,
    req: ImportRequest,
    language: Option<String>,
    token: &CancelToken,
) {
    let job_id = req.job_id.clone();
    let source = req.path.display().to_string();
    let fail = |message: String| {
        log::error!("import failed: {source}: {message}");
        emit_job(
            app,
            &JobEvent::Error {
                job_id: job_id.clone(),
                meeting_id: None,
                message,
            },
        );
    };
    let settings = match settings::effective(store) {
        Ok(s) => s,
        Err(e) => return fail(e.to_string()),
    };
    let low_vram = settings::get_bool(&settings, settings::ENGINE_LOW_VRAM);
    let language = models::languages::LanguageTable::load(&paths.root)
        .canonical(&language.unwrap_or_else(|| settings::default_language(&settings)));
    // A language the selected model does not cover runs on Nemotron 3.5, or
    // fails here naming it (the readiness check offers the download first).
    // The device follows the runtime package (`cuda:0`, `vulkan:0`, `cpu`).
    let (built, switched) = match models::select_import_engine(paths, store, low_vram, &language) {
        Ok(b) => b,
        Err(e) => return fail(e.to_string()),
    };
    if let Some(n) = models::cpu_notice_once(&built.device) {
        log::warn!("import: {n}");
    }
    let notice = switched.and_then(|reason| {
        let selected = models::selected_file(store, ModelRole::Asr)
            .ok()
            .flatten()?;
        Some(models::switch_notice(
            reason,
            &selected,
            &built.selection.asr_file,
            &language,
        ))
    });
    log::info!(
        "import {job_id}: engine {} | device {} | asr {}{} | diarizer {}{} | language {language}",
        built.selection.engine_version.as_deref().unwrap_or("?"),
        built.device,
        built.selection.asr_file.display_name,
        notice.map(|n| format!(" ({n})")).unwrap_or_default(),
        built.selection.diarizer_file.display_name,
        if built.experimental {
            " (experimental cascade)"
        } else {
            ""
        }
    );
    let mut opts = ImportOptions::new(paths, &settings);
    opts.language = language;
    opts.diarize_runner = Some(built.diarize_runner);
    let started = Instant::now();
    let result = pipeline::import_file(
        store,
        &*built.engine,
        &ChainDecoder::new(),
        req,
        &opts,
        token,
        &|ev| emit_job(app, &ev),
    );
    let secs = started.elapsed().as_secs_f64();
    match result {
        Ok(id) => log::info!("import done: {source} -> meeting {id} in {secs:.1} s"),
        Err(CoreError::Cancelled) => log::info!("import cancelled: {source} after {secs:.1} s"),
        Err(e) => log::error!("import failed: {source}: {e}"),
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_job(app: AppHandle, jobs: State<'_, Jobs>, job_id: JobId) -> CmdResult<()> {
    match jobs.0.cancel(&job_id) {
        // The running job notices its token and emits job:cancelled itself.
        CancelOutcome::Signalled => Ok(()),
        CancelOutcome::Dequeued => {
            // A queued post-pass leaves its meeting with the live transcript.
            let meeting_id = crate::live::dequeued_post_pass(&app, &job_id);
            emit_job(&app, &JobEvent::Cancelled { job_id, meeting_id });
            Ok(())
        }
        CancelOutcome::NotFound => Err(format!("job {job_id} is not queued or running")),
    }
}

// ---- Speaker and segment edits -------------------------------------------------

#[tauri::command(rename_all = "snake_case")]
pub async fn rename_speaker(
    store: State<'_, AppStore>,
    speaker_id: SpeakerId,
    name: String,
    anchor_segment_id: Option<SegmentId>,
) -> CmdResult<()> {
    with_store(&store, move |s| {
        s.rename_speaker(speaker_id, &name, anchor_segment_id)
    })
    .await
}

/// Renames a speaker while recording: the anchor is the time range (meeting
/// ms) of the live line the rename was invoked on, since there are no
/// segments yet.
#[tauri::command(rename_all = "snake_case")]
pub async fn rename_speaker_at(
    store: State<'_, AppStore>,
    speaker_id: SpeakerId,
    name: String,
    start_ms: i64,
    end_ms: i64,
) -> CmdResult<()> {
    with_store(&store, move |s| {
        s.rename_speaker_at(speaker_id, &name, start_ms, end_ms)
    })
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn set_speaker_color(
    store: State<'_, AppStore>,
    speaker_id: SpeakerId,
    color: String,
) -> CmdResult<()> {
    with_store(&store, move |s| s.set_speaker_color(speaker_id, &color)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn merge_speakers(
    store: State<'_, AppStore>,
    from: SpeakerId,
    into: SpeakerId,
) -> CmdResult<()> {
    with_store(&store, move |s| s.merge_speakers(from, into)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn unmerge_speaker(store: State<'_, AppStore>, speaker_id: SpeakerId) -> CmdResult<()> {
    with_store(&store, move |s| s.unmerge_speaker(speaker_id)).await
}

/// Clears the "new label" badge.
#[tauri::command(rename_all = "snake_case")]
pub async fn mark_reviewed(store: State<'_, AppStore>, speaker_id: SpeakerId) -> CmdResult<()> {
    with_store(&store, move |s| s.mark_reviewed(speaker_id)).await
}

// ---- Corrections by hand (docs/plans/22) -----------------------------------------

/// Makes, takes back or decides on a correction, given on what the screen was
/// showing (`at`). Stale or refused is an answer, not an error. Neither the
/// correction nor the answer is logged: both say what was said in the meeting.
#[tauri::command(rename_all = "snake_case")]
pub async fn correct(
    store: State<'_, AppStore>,
    at: ShownAt,
    change: Correction,
) -> CmdResult<Corrected> {
    with_store(&store, move |s| s.correct(&at, &change)).await
}

/// What the user should look at: corrections and names that wait.
#[tauri::command(rename_all = "snake_case")]
pub async fn review(store: State<'_, AppStore>, meeting_id: MeetingId) -> CmdResult<ReviewList> {
    with_store(&store, move |s| s.review(meeting_id)).await
}

/// The speakers a line can be moved to, also those without lines now.
#[tauri::command(rename_all = "snake_case")]
pub async fn all_speakers(
    store: State<'_, AppStore>,
    meeting_id: MeetingId,
) -> CmdResult<Vec<SpeakerView>> {
    with_store(&store, move |s| s.all_speakers(meeting_id)).await
}

/// Somebody named earlier whom nobody is on the transcript shown
/// (`ReviewList::names`) is this speaker, who gets the name and the colour.
#[tauri::command(rename_all = "snake_case")]
pub async fn give_person(
    store: State<'_, AppStore>,
    meeting_id: MeetingId,
    person: i64,
    to_speaker: SpeakerId,
) -> CmdResult<()> {
    with_store(&store, move |s| {
        s.give_person(meeting_id, person, to_speaker)
    })
    .await
}

/// They are not asked about any more.
#[tauri::command(rename_all = "snake_case")]
pub async fn dismiss_person(
    store: State<'_, AppStore>,
    meeting_id: MeetingId,
    person: i64,
) -> CmdResult<()> {
    with_store(&store, move |s| s.dismiss_person(meeting_id, person)).await
}

/// The finished transcription that could not be shown yet.
#[tauri::command(rename_all = "snake_case")]
pub async fn pending_run(
    store: State<'_, AppStore>,
    meeting_id: MeetingId,
) -> CmdResult<Option<RunId>> {
    with_store(&store, move |s| s.pending_run(meeting_id)).await
}

/// Shows it. Neither the engine nor the recording is needed.
#[tauri::command(rename_all = "snake_case")]
pub async fn show_pending_run(store: State<'_, AppStore>, meeting_id: MeetingId) -> CmdResult<()> {
    let store = Arc::clone(&store.0);
    blocking(move || show_pending(store.as_ref(), meeting_id)).await
}

/// Nothing to do is no error: the page reads the meeting again either way.
fn show_pending(store: &dyn RunStore, meeting: MeetingId) -> CmdResult<()> {
    let text = |e: StoreError| user_error(e.into());
    let Some(run) = store.pending_run(meeting).map_err(text)? else {
        return Ok(());
    };
    let shown = store.get_meeting(meeting).map_err(text)?.current_run;
    let expect = shown.map_or(Expect::Nothing, |r| Expect::Run(r.id));
    match store.activate(meeting, run, expect).map_err(text)? {
        Activation::Shown(r) => {
            log::info!(
                "meeting {meeting}: waiting run {run} shown; {} corrections, {} to check, {} wait, {} names without a speaker",
                r.applied, r.check, r.waiting, r.unresolved
            );
            Ok(())
        }
        Activation::Refused(NotShown::Busy) => {
            Err("this meeting is still being recorded or finalized".into())
        }
        Activation::Refused(_) => Err("the transcript changed at the same moment".into()),
    }
}

// ---- The meeting ---------------------------------------------------------------

#[tauri::command(rename_all = "snake_case")]
pub async fn set_meeting_title(
    store: State<'_, AppStore>,
    id: MeetingId,
    title: String,
) -> CmdResult<()> {
    with_store(&store, move |s| s.set_meeting_title(id, &title)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn set_audio_keep(
    store: State<'_, AppStore>,
    id: MeetingId,
    keep: bool,
) -> CmdResult<()> {
    with_store(&store, move |s| s.set_audio_keep(id, keep)).await
}

/// Deletes a meeting, unless it is still recording or its post-pass is
/// queued or running (the recorder and the job hold its id).
#[tauri::command(rename_all = "snake_case")]
pub async fn delete_meeting(
    app: AppHandle,
    store: State<'_, AppStore>,
    id: MeetingId,
) -> CmdResult<()> {
    if let Some(why) = crate::live::delete_blocker(&app, id) {
        return Err(why.into());
    }
    if punct_job_of(&app, id) {
        return Err(PUNCT_DELETE_BLOCKER.into());
    }
    with_store(&store, move |s| {
        delete(s, id, || {
            log::info!("deleted meeting {id}");
            crate::live::forget(&app, id);
        })
    })
    .await
}

/// Deletes a meeting. `gone` is called when it is, also if one of its files
/// was in use and stays: that is the error then.
fn delete(store: &dyn RunStore, id: MeetingId, gone: impl FnOnce()) -> Result<(), StoreError> {
    let deleted = store.delete_meeting(id);
    if matches!(store.get_meeting(id), Err(StoreError::NotFound { .. })) {
        gone();
    }
    deleted
}

// ---- Echo (plan 15) ----------------------------------------------------------------

/// A core error as the user should read it (the message of `Invalid` and
/// `Conflict`, which say what to do).
fn user_error(e: CoreError) -> String {
    match e {
        CoreError::Store(StoreError::Invalid(m) | StoreError::Conflict(m)) => m,
        other => other.to_string(),
    }
}

/// The mic words the echo gate removed from `run_id` (empty when it removed
/// none). Read only on demand (the meeting details' list), never with
/// `get_meeting`.
#[tauri::command(rename_all = "snake_case")]
pub async fn echo_dropped(
    store: State<'_, AppStore>,
    run_id: RunId,
) -> CmdResult<Vec<EchoDroppedWord>> {
    with_store(&store, move |s| {
        s.echo_dropped(run_id).map(Option::unwrap_or_default)
    })
    .await
}

/// Restore: the words the echo gate removed from `run_id` (the meeting's
/// current run) go back into "me" as a new current run, punctuated again
/// with the selected punctuation model; the old run stays
/// (`diarist_core::live::restore_echo_dropped`). Returns the new run.
#[tauri::command(rename_all = "snake_case")]
pub async fn restore_echo_dropped(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    run_id: RunId,
) -> CmdResult<RunId> {
    let store = Arc::clone(&store.0);
    let punct = diarist_core::punct::PunctSource::Data(paths.paths.clone());
    blocking(move || {
        diarist_core::live::restore_echo_dropped(store.as_ref(), &punct, run_id)
            .map(|r| r.run)
            .map_err(user_error)
    })
    .await
}

/// "Remove echo words again": the run a restore was built from becomes
/// current again (`diarist_core::live::remove_restored_echo`). Returns it.
#[tauri::command(rename_all = "snake_case")]
pub async fn remove_restored_echo(store: State<'_, AppStore>, run_id: RunId) -> CmdResult<RunId> {
    let store = Arc::clone(&store.0);
    blocking(move || {
        diarist_core::live::remove_restored_echo(store.as_ref(), run_id).map_err(user_error)
    })
    .await
}

/// `engine_info.echo` of the newest finished live recording's current run,
/// when it has one (the "Recording with speakers" row).
fn last_recording_echo(store: &dyn RunStore) -> Option<serde_json::Value> {
    let last = store
        .list_meetings()
        .ok()?
        .into_iter()
        .filter(|m| m.source == Source::Live && m.status == MeetingStatus::Done)
        .max_by_key(|m| m.started_at)?;
    let echo = store.get_meeting(last.id).ok()?.current_run?.engine_info["echo"].clone();
    echo.is_object().then_some(echo)
}

// ---- Export ------------------------------------------------------------------------

/// The meeting rendered as `format` (`diarist_core::export`) and its file name.
async fn render_export(
    store: &State<'_, AppStore>,
    id: MeetingId,
    format: ExportFormat,
) -> CmdResult<(String, String)> {
    with_store(store, move |s| -> diarist_core::Result<(String, String)> {
        let doc = ExportDoc::from_store(s, id)?;
        Ok((
            export::file_name(&doc.meeting.title, format),
            export::render(&doc, format),
        ))
    })
    .await
}

fn write_export(id: MeetingId, format: ExportFormat, path: &Path, text: &str) -> CmdResult<()> {
    export::write_file(path, text).map_err(|e| e.to_string())?;
    log::info!("exported meeting {id} as {format:?} to {}", path.display());
    Ok(())
}

/// Asks for a location with the save dialog and writes the transcript there.
/// Returns the written path, or `None` when the user cancelled.
#[tauri::command(rename_all = "snake_case")]
pub async fn export_meeting(
    app: AppHandle,
    store: State<'_, AppStore>,
    id: MeetingId,
    format: ExportFormat,
) -> CmdResult<Option<String>> {
    let (name, text) = render_export(&store, id, format).await?;
    blocking(move || {
        let Some(target) = app
            .dialog()
            .file()
            .set_title("Export transcript")
            .set_file_name(name)
            .add_filter(format.filter_name(), &[format.extension()])
            .blocking_save_file()
        else {
            return Ok(None);
        };
        let path = target.into_path().map_err(|e| e.to_string())?;
        write_export(id, format, &path, &text)?;
        Ok(Some(path.display().to_string()))
    })
    .await
}

/// Writes the transcript to `path` without a dialog (automation, tests).
#[tauri::command(rename_all = "snake_case")]
pub async fn export_meeting_to(
    store: State<'_, AppStore>,
    id: MeetingId,
    format: ExportFormat,
    path: String,
) -> CmdResult<String> {
    let (_, text) = render_export(&store, id, format).await?;
    blocking(move || {
        let path = PathBuf::from(path);
        write_export(id, format, &path, &text)?;
        Ok(path.display().to_string())
    })
    .await
}

// ---- Audio --------------------------------------------------------------------

/// The track to play (`Store::playback_track`, or the newest of `channel`),
/// its file resolved against the data root, and the meeting's uid.
async fn playable_track(
    store: &State<'_, AppStore>,
    paths: &DataPaths,
    id: MeetingId,
    channel: Option<TrackChannel>,
) -> CmdResult<(AudioTrack, PathBuf, String)> {
    let (track, uid) = with_store(store, move |s| {
        let track = match channel {
            None | Some(TrackChannel::Playback) => s.playback_track(id)?,
            Some(c) => s
                .list_audio_tracks(id)?
                .into_iter()
                .filter(|t| t.channel == c)
                .max_by_key(|t| t.id),
        };
        Ok::<_, diarist_core::store::StoreError>((track, s.get_meeting(id)?.meeting.uid))
    })
    .await?;
    let track = track.ok_or_else(|| "No audio file for this meeting (audio retention may have deleted it; pin meetings with P to keep their audio)".to_owned())?;
    let file = paths.absolute(&track.path);
    if !file.is_file() {
        return Err(format!(
            "The audio file is missing: {} (it was moved or deleted; put it back there to play it)",
            file.display()
        ));
    }
    Ok((track, file, uid))
}

/// Asset-protocol URL of the meeting's audio. The file is added to the asset
/// scope on demand (imports live outside the data root).
#[tauri::command(rename_all = "snake_case")]
pub async fn get_audio_url(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    id: MeetingId,
    channel: Option<TrackChannel>,
) -> CmdResult<String> {
    let (_, file, _) = playable_track(&store, &paths.paths, id, channel).await?;
    app.asset_protocol_scope()
        .allow_file(&file)
        .map_err(|e| e.to_string())?;
    Ok(asset_url(&file))
}

/// Peak envelope of the playback track (`diarist_core::audio::peaks`), cached
/// next to stored audio or in the meeting folder for an import's original.
#[tauri::command(rename_all = "snake_case")]
pub async fn get_waveform(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    id: MeetingId,
    buckets: u32,
) -> CmdResult<Waveform> {
    let (track, file, uid) = playable_track(&store, &paths.paths, id, None).await?;
    let root = paths.paths.root.clone();
    blocking(move || {
        let cache = audio::peaks::cache_path(&root, &uid, &track, &file);
        audio::peaks_cached(&file, buckets as usize, &cache, &ChainDecoder::new())
            .map_err(|e| e.to_string())
    })
    .await
}

// ---- Settings, models, engine -------------------------------------------------

/// Stored settings laid over `diarist_core::settings::DEFAULTS`.
#[tauri::command]
pub async fn get_settings(store: State<'_, AppStore>) -> CmdResult<Settings> {
    with_store(&store, |s| settings::effective(s)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn set_setting(store: State<'_, AppStore>, key: String, value: String) -> CmdResult<()> {
    with_store(&store, move |s| s.set_setting(&key, &value)).await
}

/// Restores a setting's default.
#[tauri::command(rename_all = "snake_case")]
pub async fn remove_setting(store: State<'_, AppStore>, key: String) -> CmdResult<()> {
    with_store(&store, move |s| s.remove_setting(&key)).await
}

#[tauri::command]
pub async fn engine_status(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    gpu: State<'_, GpuCache>,
) -> CmdResult<EngineStatus> {
    let data_paths = paths.paths.clone();
    if paths.demo {
        return with_store(&store, move |s| -> diarist_core::Result<EngineStatus> {
            let (free, device) = demo::gpu();
            Ok(EngineStatus::from_parts(
                data_paths.root.display().to_string(),
                s.list_model_files()?,
                &s.get_settings()?,
                models::TESTED_ENGINE_VERSIONS,
                free,
                device,
            ))
        })
        .await;
    }
    let cache = Arc::clone(&gpu.0);
    with_store(&store, move |s| {
        let doctor = {
            let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
            match c.as_ref() {
                Some((at, report)) if at.elapsed() < DOCTOR_TTL => report.clone(),
                _ => {
                    let report = models::selected_file(s, ModelRole::Engine)
                        .ok()
                        .flatten()
                        .and_then(|e| models::doctor(&data_paths.absolute(&e.path)).ok());
                    *c = Some((Instant::now(), report.clone()));
                    report
                }
            }
        };
        models::status(&data_paths, s, doctor.as_ref())
    })
    .await
}

#[tauri::command]
pub async fn list_model_files(store: State<'_, AppStore>) -> CmdResult<Vec<ModelFile>> {
    with_store(&store, |s| s.list_model_files()).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn select_model(
    store: State<'_, AppStore>,
    gpu: State<'_, GpuCache>,
    role: ModelRole,
    id: ModelFileId,
) -> CmdResult<()> {
    let file = with_store(&store, move |s| models::select_by_id(s, role, id)).await?;
    if role == ModelRole::Engine {
        *gpu.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    log::info!("selected {role}: {} ({})", file.display_name, file.path);
    Ok(())
}

/// Scans `models\` and `engine\` (`diarist_core::models::scan`), keeping the
/// selections valid. The demo has no folders to scan.
#[tauri::command]
pub async fn rescan_models(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    gpu: State<'_, GpuCache>,
) -> CmdResult<Vec<ModelFile>> {
    if paths.demo {
        return with_store(&store, |s| s.list_model_files()).await;
    }
    *gpu.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let data_paths = paths.paths.clone();
    with_store(&store, move |s| -> diarist_core::Result<Vec<ModelFile>> {
        let manifest = Manifest::load(&data_paths.root)?;
        install_dropped(&data_paths, &manifest);
        let report = models::scan(&data_paths, s, &manifest)?;
        for n in &report.notes {
            log::info!("model scan: {n}");
        }
        for e in &report.errors {
            log::warn!("model scan: {e}");
        }
        Ok(report.files)
    })
    .await
}

/// The last download that failed (for the firewall hint in the checklist):
/// what it was, which process opened the connection, and the error.
#[derive(Default)]
pub(crate) struct LastDownloadError(pub(crate) std::sync::Mutex<Option<(String, String, String)>>);

fn note_download(app: &AppHandle, what: &str, process: &str, result: &Result<(), String>) {
    let state = app.state::<LastDownloadError>();
    let mut slot = state.0.lock().unwrap_or_else(|e| e.into_inner());
    *slot = result
        .as_ref()
        .err()
        .map(|e| (what.to_owned(), process.to_owned(), e.clone()));
}

/// Emits `models:progress` for one item.
fn emit_progress(
    app: &AppHandle,
    kind: DownloadKind,
    name: &str,
    done: u64,
    total: Option<u64>,
    finished: bool,
    error: Option<String>,
) {
    emit_download(
        app,
        &DownloadProgress {
            kind,
            name: name.to_owned(),
            done_bytes: done,
            total_bytes: total,
            finished,
            error,
        },
    );
}

/// Downloads, checks and extracts `entry`, rescans and selects it (the user
/// chose this package). Progress arrives as `models:progress`.
fn run_engine_install(
    app: &AppHandle,
    s: &dyn RunStore,
    data_paths: &DataPaths,
    manifest: &Manifest,
    entry: &models::EngineEntry,
) -> diarist_core::Result<String> {
    let mut last = Instant::now() - Duration::from_secs(1);
    let size = Some(entry.size_bytes);
    let result = models::install_engine(entry, data_paths, &mut |done, total| {
        if last.elapsed() >= Duration::from_millis(250) {
            last = Instant::now();
            emit_progress(
                app,
                DownloadKind::Engine,
                &entry.name,
                done,
                total,
                false,
                None,
            );
        }
    })
    .and_then(|dir| {
        models::scan(data_paths, s, manifest)?;
        let rel = data_paths.relative(&dir);
        if let Ok(f) = models::select(s, ModelRole::Engine, &rel) {
            log::info!("selected engine {} ({})", f.display_name, f.path);
        }
        Ok(dir)
    });
    match &result {
        Ok(dir) => {
            log::info!("installed engine {}", dir.display());
            emit_progress(
                app,
                DownloadKind::Engine,
                &entry.name,
                entry.size_bytes,
                size,
                true,
                None,
            );
        }
        Err(e) => {
            log::error!("engine install {} failed: {e}", entry.name);
            emit_progress(
                app,
                DownloadKind::Engine,
                &entry.name,
                0,
                size,
                true,
                Some(e.to_string()),
            );
        }
    }
    note_download(
        app,
        &entry.name,
        "diarist.exe",
        &result.as_ref().map(|_| ()).map_err(|e| e.to_string()),
    );
    result.map(|d| d.display().to_string())
}

/// Downloads and extracts a runtime package from the manifest (`name` or
/// version; the recommended package for this GPU when absent), then rescans
/// and selects it. Progress arrives as `models:progress`. Returns the folder.
#[tauri::command(rename_all = "snake_case")]
pub async fn install_engine(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    gpu: State<'_, GpuCache>,
    name: Option<String>,
) -> CmdResult<String> {
    *gpu.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let data_paths = paths.paths.clone();
    with_store(&store, move |s| -> diarist_core::Result<String> {
        let manifest = Manifest::load(&data_paths.root)?;
        let backend = recommended_backend_now();
        let entry = match name.as_deref() {
            Some(n) => manifest
                .engines
                .iter()
                .find(|e| e.name == n || e.version == n),
            None => manifest
                .engine_for_backend(backend)
                .or_else(|| manifest.default_engine()),
        }
        .ok_or_else(|| {
            CoreError::Models(
                "no such runtime in the manifest; use Check for newer runtime, or put an extracted \
                 runtime into the engine folder"
                    .into(),
            )
        })?
        .clone();
        run_engine_install(&app, s, &data_paths, &manifest, &entry)
    })
    .await
}

/// The runtime package this machine should use (NVML, then DXGI).
fn recommended_backend_now() -> &'static str {
    gpu::recommended_backend(gpu::gpu_info(0).as_ref(), &gpu::adapters())
}

/// Fetches a manifest model and verifies it, then rescans. Every entry goes
/// through our own downloader (`models::fetch_entry`: every file of a
/// multi-file entry, the others first and the primary file last, each with
/// resume, size and SHA-256 and the `.sha256` cache) into the manifest's
/// layout (`<repo>\<revision>\<file>`, where `nemo-speech pull` put files
/// before 0.1.0-beta.5, so those are found; the entry's `dir`; `user\` for
/// `models.user.json` entries). No engine is needed. Returns the file.
#[tauri::command(rename_all = "snake_case")]
pub async fn pull_model(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    name: String,
) -> CmdResult<String> {
    let data_paths = paths.paths.clone();
    with_store(&store, move |s| -> diarist_core::Result<String> {
        let manifest = Manifest::load(&data_paths.root)?;
        let entry = manifest
            .model(&name)
            .ok_or_else(|| {
                CoreError::Models(format!(
                    "no model {name:?} in the manifest; press Refresh, or add it with Add from URL"
                ))
            })?
            .clone();
        let total = Some(entry.size_bytes);
        let progress = |done: u64, finished: bool, error: Option<String>| {
            emit_progress(
                &app,
                DownloadKind::Model,
                &entry.name,
                done,
                total,
                finished,
                error,
            )
        };
        progress(0, false, None);
        // The downloader reports every 256 KiB; the UI needs four a second.
        let mut last = Instant::now() - Duration::from_secs(1);
        // fetch_entry fetches every file of an entry, the other files of a
        // multi-file entry (a punctuation model) first and the primary last.
        let result = models::fetch_entry(&entry, &data_paths, &mut |done, _| {
            if last.elapsed() >= Duration::from_millis(250) {
                last = Instant::now();
                progress(done, false, None);
            }
        });
        let result = result.and_then(|p| {
            models::scan(&data_paths, s, &manifest)?;
            Ok(p)
        });
        match &result {
            Ok(p) => {
                log::info!("fetched {} to {}", entry.name, p.display());
                progress(entry.size_bytes, true, None);
            }
            Err(e) => {
                log::error!("fetching {} failed: {e}", entry.name);
                progress(0, true, Some(e.to_string()))
            }
        }
        note_download(
            &app,
            &entry.name,
            "diarist.exe",
            &result.as_ref().map(|_| ()).map_err(|e| e.to_string()),
        );
        result.map(|p| p.display().to_string())
    })
    .await
}

/// Runtime releases on GitHub with their Windows packages ("Check for
/// newer runtime"); packages already under `engine\` are marked installed.
#[tauri::command]
pub async fn runtime_releases(paths: State<'_, AppPaths>) -> CmdResult<Vec<RuntimeRelease>> {
    let engine_root = paths.paths.engine();
    blocking(move || {
        let mut list = releases::fetch_releases().map_err(|e| e.to_string())?;
        for r in &mut list {
            for p in &mut r.packages {
                p.installed = engine_root.join(&p.name).join("bin").is_dir();
            }
        }
        Ok(list)
    })
    .await
}

/// Installs a package from the GitHub releases into `engine\<name>\`,
/// checked against the release's `.sha256`, and selects it.
#[tauri::command(rename_all = "snake_case")]
pub async fn install_runtime(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    gpu: State<'_, GpuCache>,
    package: releases::RuntimePackage,
) -> CmdResult<String> {
    *gpu.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let data_paths = paths.paths.clone();
    with_store(&store, move |s| -> diarist_core::Result<String> {
        let sha_url = package.sha_url.clone().ok_or_else(|| {
            CoreError::Models(format!(
                "{} has no published SHA-256; download it by hand from {} and put the zip into the \
                 engine folder",
                package.name,
                releases::RELEASES_PAGE
            ))
        })?;
        let sha = releases::fetch_sha(&sha_url)?;
        let entry = releases::package_entry(&package, sha);
        let manifest = Manifest::load(&data_paths.root)?;
        run_engine_install(&app, s, &data_paths, &manifest, &entry)
    })
    .await
}

/// "Add from URL": downloads a model no manifest lists into `models\user\`
/// (resumable; checked against `sha256` when given), then rescans. Progress
/// arrives as `models:progress` under the file name. Returns the file.
#[tauri::command(rename_all = "snake_case")]
pub async fn add_model_url(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    url: String,
    sha256: Option<String>,
) -> CmdResult<String> {
    let data_paths = paths.paths.clone();
    with_store(&store, move |s| -> diarist_core::Result<String> {
        let name = models::add::file_name_from_url(url.trim())?;
        let mut last = Instant::now() - Duration::from_secs(1);
        let result = models::add::add_from_url(
            &data_paths,
            url.trim(),
            sha256.as_deref(),
            &mut |done, total| {
                if last.elapsed() >= Duration::from_millis(250) {
                    last = Instant::now();
                    emit_progress(&app, DownloadKind::Model, &name, done, total, false, None);
                }
            },
        )
        .and_then(|p| {
            let manifest = Manifest::load(&data_paths.root)?;
            models::scan(&data_paths, s, &manifest)?;
            Ok(p)
        });
        match &result {
            Ok(p) => {
                log::info!("added {} from {url}", p.display());
                let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                emit_progress(
                    &app,
                    DownloadKind::Model,
                    &name,
                    size,
                    Some(size),
                    true,
                    None,
                );
            }
            Err(e) => {
                log::error!("adding {url} failed: {e}");
                emit_progress(
                    &app,
                    DownloadKind::Model,
                    &name,
                    0,
                    None,
                    true,
                    Some(e.to_string()),
                );
            }
        }
        note_download(
            &app,
            &name,
            "diarist.exe",
            &result.as_ref().map(|_| ()).map_err(|e| e.to_string()),
        );
        result.map(|p| p.display().to_string())
    })
    .await
}

/// "Add from file": copies (or with `link`, hard-links) a model file into
/// `models\user\`, then rescans. Returns the new file.
#[tauri::command(rename_all = "snake_case")]
pub async fn add_model_file(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    path: String,
    link: bool,
) -> CmdResult<String> {
    let data_paths = paths.paths.clone();
    with_store(&store, move |s| -> diarist_core::Result<String> {
        let dest = models::add::add_from_file(&data_paths, Path::new(&path), link)?;
        let manifest = Manifest::load(&data_paths.root)?;
        models::scan(&data_paths, s, &manifest)?;
        log::info!(
            "added {} ({}) from {path}",
            dest.display(),
            if link { "linked" } else { "copied" }
        );
        Ok(dest.display().to_string())
    })
    .await
}

/// Whether Import or Record (`action`) can run now; each missing part comes
/// with its fix (`diarist_core::models::readiness`). `language` (imports:
/// default `default_language`) adds a `language` part with the Nemotron 3.5
/// download when neither the selected model nor an installed Nemotron 3.5
/// covers it (`models::select_for_language`).
#[tauri::command(rename_all = "snake_case")]
pub async fn check_ready(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    action: String,
    language: Option<String>,
) -> CmdResult<models::Readiness> {
    let data_paths = paths.paths.clone();
    let demo = paths.demo;
    with_store(
        &store,
        move |s| -> diarist_core::Result<models::Readiness> {
            let manifest = Manifest::load(&data_paths.root)?;
            if demo {
                return Ok(models::Readiness {
                    action,
                    ok: true,
                    missing: Vec::new(),
                });
            }
            // Only when something is not selected: a scan picks up files dropped in.
            if models::resolve_selection(&data_paths, s).is_err() {
                install_dropped(&data_paths, &manifest);
                models::scan(&data_paths, s, &manifest)?;
            }
            let (gpu, adapters) = (gpu::gpu_info(0), gpu::adapters());
            let mut ready =
                models::readiness(&data_paths, s, &manifest, gpu.as_ref(), &adapters, &action)?;
            let language = language
                .map(|l| l.trim().to_owned())
                .filter(|l| !l.is_empty())
                .or_else(|| {
                    (action == "import").then(|| {
                        settings::default_language(&settings::effective(s).unwrap_or_default())
                    })
                });
            let asr = models::selected_file(s, ModelRole::Asr)?;
            if let (Some(language), Some(asr)) = (language, asr) {
                let files = s.list_model_files()?;
                let table = languages_logged(&data_paths.root);
                if let Err(need) =
                    models::select_for_language(&asr, &files, &language, false, &table)
                {
                    let backend = gpu::recommended_backend(gpu.as_ref(), &adapters);
                    let item = models::download_items(&data_paths, &manifest, &files, backend)
                        .into_iter()
                        .find(|i| i.name == need.install && !i.installed);
                    let fix = if action == "import" {
                        "Download it here, or choose another default language in Settings."
                    } else {
                        "Download it here, or choose another language."
                    };
                    ready.ok = false;
                    ready.missing.push(models::MissingPart {
                        what: "language".into(),
                        message: format!(
                            "{} needs Nemotron 3.5: {}. {fix}",
                            need.what(),
                            need.reason
                        ),
                        item,
                    });
                }
            }
            Ok(ready)
        },
    )
    .await
}

/// The effective language table (`manifests/languages.json` with the data
/// root's `languages.user.json`), skipped files logged.
fn languages_logged(root: &Path) -> models::languages::LanguageTable {
    let table = models::languages::LanguageTable::load(root);
    for n in &table.notes {
        log::warn!("languages: {n}");
    }
    table
}

/// The language table the lists are built from (the front end falls back
/// to the generated copy of the shipped one).
#[tauri::command]
pub async fn language_table(
    paths: State<'_, AppPaths>,
) -> CmdResult<Vec<models::languages::LanguageEntry>> {
    let root = paths.paths.root.clone();
    blocking(move || Ok(languages_logged(&root).entries)).await
}

/// Every manifest download (engine first, then required, optional and
/// experimental models) with whether it is installed, its URL and hash.
#[tauri::command]
pub async fn recommended_downloads(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
) -> CmdResult<Vec<DownloadItem>> {
    let data_paths = paths.paths.clone();
    with_store(
        &store,
        move |s| -> diarist_core::Result<Vec<DownloadItem>> {
            let manifest = Manifest::load(&data_paths.root)?;
            Ok(models::download_items(
                &data_paths,
                &manifest,
                &s.list_model_files()?,
                recommended_backend_now(),
            ))
        },
    )
    .await
}

fn open_folder(path: &Path) -> CmdResult<()> {
    std::fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program)
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Cannot open {}: {e}", path.display()))
}

#[tauri::command]
pub async fn open_models_folder(paths: State<'_, AppPaths>) -> CmdResult<()> {
    open_folder(&paths.paths.models())
}

#[tauri::command]
pub async fn open_data_folder(paths: State<'_, AppPaths>) -> CmdResult<()> {
    open_folder(&paths.paths.root)
}

// ---- Diagnostics ----------------------------------------------------------------

/// The last `max_lines` lines of the newest app log file (`<data root>ogs`).
#[tauri::command(rename_all = "snake_case")]
pub async fn read_log_tail(paths: State<'_, AppPaths>, max_lines: u32) -> CmdResult<String> {
    let dir = paths.paths.logs();
    blocking(move || {
        let newest = std::fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
            .ok_or_else(|| format!("No log file in {}", dir.display()))?;
        let bytes = std::fs::read(newest.path()).map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(max_lines as usize);
        Ok(format!(
            "{}\n{}",
            newest.path().display(),
            lines[start..].join("\n")
        ))
    })
    .await
}

/// The runtime's stderr from the most recent engine job (its `engine.log` in
/// the meeting folder), or `None` when no job has run on this data root.
#[tauri::command]
pub async fn last_engine_stderr(paths: State<'_, AppPaths>) -> CmdResult<Option<String>> {
    let audio_root = paths.paths.audio();
    blocking(move || {
        Ok(pipeline::last_engine_log(&audio_root, ENGINE_LOG_TAIL)
            .map(|(path, tail)| format!("{}\n{tail}", path.display())))
    })
    .await
}

/// Lets the UI write to the app log (startup timing, unexpected errors).
#[tauri::command(rename_all = "snake_case")]
pub async fn ui_log(level: String, message: String) -> CmdResult<()> {
    match level.as_str() {
        "error" => log::error!(target: "ui", "{message}"),
        "warn" => log::warn!(target: "ui", "{message}"),
        _ => log::info!(target: "ui", "{message}"),
    }
    Ok(())
}

// ---- First run ---------------------------------------------------------------------

/// The first-run state: scans `models\` and `engine\`, then reports what is
/// present, what the recommended downloads are (with URLs and hashes), the
/// GPU (NVML) and the free disk space.
#[tauri::command]
pub async fn setup_status(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    gpu: State<'_, GpuCache>,
) -> CmdResult<models::SetupStatus> {
    let data_paths = paths.paths.clone();
    let demo = paths.demo;
    if !demo {
        *gpu.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    with_store(
        &store,
        move |s| -> diarist_core::Result<models::SetupStatus> {
            let manifest = Manifest::load(&data_paths.root)?;
            let files = if demo {
                s.list_model_files()?
            } else {
                install_dropped(&data_paths, &manifest);
                let report = models::scan(&data_paths, s, &manifest)?;
                for e in &report.errors {
                    log::warn!("model scan: {e}");
                }
                report.files
            };
            Ok(models::setup_status(
                &data_paths,
                &manifest,
                &files,
                gpu::gpu_info(0),
                gpu::adapters(),
            ))
        },
    )
    .await
}

#[tauri::command]
pub async fn open_engine_folder(paths: State<'_, AppPaths>) -> CmdResult<()> {
    open_folder(&paths.paths.engine())
}

/// Runtime zips put into `engine` by hand are checked and extracted.
fn install_dropped(paths: &DataPaths, manifest: &Manifest) {
    for r in models::download::install_dropped_engines(paths, manifest) {
        match r {
            Ok(dir) => log::info!("installed a runtime zip put in by hand: {}", dir.display()),
            Err(e) => log::warn!("runtime zip put in by hand not installed: {e}"),
        }
    }
}

/// Opens the folder a download item goes to, so a file fetched by hand can
/// be dropped there: `engine` for a runtime zip, the model's pull folder
/// for a model.
#[tauri::command(rename_all = "snake_case")]
pub async fn open_download_folder(paths: State<'_, AppPaths>, name: String) -> CmdResult<()> {
    let manifest = Manifest::load(&paths.paths.root).map_err(|e| e.to_string())?;
    if manifest.engines.iter().any(|e| e.name == name) {
        return open_folder(&paths.paths.engine());
    }
    let entry = manifest
        .model(&name)
        .ok_or_else(|| format!("no download named {name:?}"))?;
    open_folder(&models::pull_dir(&paths.paths.models(), entry))
}

#[tauri::command]
pub async fn open_log_folder(paths: State<'_, AppPaths>) -> CmdResult<()> {
    open_folder(&paths.paths.logs())
}

// ---- Data folder ---------------------------------------------------------------------

#[tauri::command]
pub async fn data_root_info(paths: State<'_, AppPaths>) -> CmdResult<DataRootInfo> {
    let mut info = paths.paths.info();
    if paths.demo {
        info.move_blocked = Some("Not available in the demo.".into());
    }
    Ok(info)
}

/// Set while the data folder is moved, and then until the restart: what is
/// written meanwhile would stay behind in the old folder. The page is covered
/// (`MoveCover`), so only the tray, the shortcut and the window's X have to ask.
#[derive(Default)]
pub(crate) struct Moving(AtomicBool);

pub(crate) fn is_moving(app: &AppHandle) -> bool {
    app.state::<Moving>().0.load(Ordering::SeqCst)
}

/// Record and Stop from the tray or the shortcut. During a move they open the
/// window instead, which says what is going on.
pub(crate) fn toggle_recording(app: &AppHandle, via: diarist_core::live::ToggleVia) {
    if is_moving(app) {
        crate::tray::show_main(app);
    } else {
        crate::live::toggle(app, via);
    }
}

/// "Move data folder": copies the database (backup API), audio, engine and
/// models to `to`, verifies them, points the registry at it and returns;
/// the UI then restarts the app, and the next launch deletes the old copy
/// (`diarist_core::models::relocate`). Progress arrives as `data:move_progress`.
#[tauri::command(rename_all = "snake_case")]
pub async fn move_data_root(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    jobs: State<'_, Jobs>,
    to: String,
) -> CmdResult<MoveResult> {
    // Before the checks: no recording can begin between them and the copy.
    if app.state::<Moving>().0.swap(true, Ordering::SeqCst) {
        return Err("The data folder is being moved already.".into());
    }
    let moved = copy_data_root(app.clone(), store, paths, jobs, to).await;
    app.state::<Moving>()
        .0
        .store(moved.is_ok(), Ordering::SeqCst);
    moved
}

async fn copy_data_root(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    jobs: State<'_, Jobs>,
    to: String,
) -> CmdResult<MoveResult> {
    if paths.demo {
        return Err("Not available in the demo.".into());
    }
    if let Some(why) = paths.paths.info().move_blocked {
        return Err(why);
    }
    if crate::live::handle(&app).is_recording() {
        return Err("Stop the recording first.".into());
    }
    if crate::live::handle(&app).is_finishing() {
        return Err(crate::live::FINISHING.into());
    }
    if jobs.0.running().is_some() || !jobs.0.queued().is_empty() {
        return Err("Wait until the queued transcriptions have finished.".into());
    }
    if closing::has_unsaved_text(&app) {
        return Err(closing::REFUSED.into());
    }
    let to = PathBuf::from(to.trim());
    let from = paths.paths.root.clone();
    let store = Arc::clone(&store.0);
    blocking(move || {
        let plan = relocate::plan_move(&from, &to).map_err(|e| e.to_string())?;
        log::info!(
            "moving the data folder {} -> {}: {} files, {} MB",
            from.display(),
            to.display(),
            plan.files,
            plan.bytes >> 20
        );
        // Nothing may hold engine files or the GPU while copying.
        crate::live::handle(&app).stop_server();
        let backup = |dest: &Path| -> diarist_core::Result<()> {
            store.backup(dest)?;
            let copy = diarist_core::store::SqliteStore::open(dest)?;
            let (a, b) = (store.list_meetings()?.len(), copy.list_meetings()?.len());
            if a != b {
                return Err(CoreError::Models(format!(
                    "the database copy has {b} meetings, the original {a}"
                )));
            }
            Ok(())
        };
        let report =
            relocate::copy_data(&plan, &backup, &mut move_progress(&app)).map_err(|e| {
                log::error!("moving the data folder failed: {e}");
                e.to_string()
            })?;
        // Back to the default folder: clear the key instead of naming it.
        let is_default = DataPaths::default_root().is_ok_and(|d| {
            d.to_string_lossy()
                .eq_ignore_ascii_case(&to.to_string_lossy())
        });
        let root = (!is_default).then_some(to.as_path());
        models::paths::set_registry_root(root).map_err(|e| {
            relocate::forget_move(&to);
            log::error!("moving the data folder failed at the end: {e}");
            format!(
                "{e}. The data folder is still {}; the copy in {} can be deleted.",
                from.display(),
                to.display()
            )
        })?;
        log::info!(
            "data folder copied to {} ({} files, {} MB, {} links); restart to use it",
            to.display(),
            report.files,
            report.bytes >> 20,
            report.links
        );
        Ok(MoveResult {
            to: to.display().to_string(),
            files: report.files,
            bytes: report.bytes,
        })
    })
    .await
}

/// Emits `data:move_progress` at most every 200 ms (and at the end).
fn move_progress(app: &AppHandle) -> impl FnMut(u64, u64) + '_ {
    let mut last = Instant::now() - Duration::from_secs(1);
    move |done, total| {
        if last.elapsed() >= Duration::from_millis(200) || done == total {
            last = Instant::now();
            let _ = app.emit(
                MoveProgress::EVENT,
                MoveProgress {
                    done_bytes: done,
                    total_bytes: total,
                },
            );
        }
    }
}

/// First launch after the rename, "Move": copies the pre-rename data root
/// (`diarist_core::models::legacy`) into this one with the data-folder move
/// and verifies it; the UI then restarts the app, and the next launch
/// deletes the old copy. Progress arrives as `data:move_progress`.
#[tauri::command]
pub async fn migrate_legacy_data(
    app: AppHandle,
    paths: State<'_, AppPaths>,
    legacy: State<'_, Legacy>,
) -> CmdResult<MoveResult> {
    let Some(old) = legacy.0.clone() else {
        return Err("There is no earlier data to move.".into());
    };
    let to = paths.paths.root.clone();
    blocking(move || {
        let plan = legacy::plan_legacy_move(&old.root, &to).map_err(|e| e.to_string())?;
        log::info!(
            "moving pre-rename data {} -> {}: {} files, {} MB",
            old.root.display(),
            to.display(),
            plan.files,
            plan.bytes >> 20
        );
        crate::live::handle(&app).stop_server();
        let src = old.root.join(legacy::LEGACY_DB_FILE);
        let backup = |dest: &Path| legacy::copy_legacy_database(&src, dest);
        let report =
            relocate::copy_data(&plan, &backup, &mut move_progress(&app)).map_err(|e| {
                log::error!("moving the pre-rename data failed: {e}");
                e.to_string()
            })?;
        log::info!(
            "pre-rename data copied to {} ({} files, {} MB, {} links); restart to use it",
            to.display(),
            report.files,
            report.bytes >> 20,
            report.links
        );
        Ok(MoveResult {
            to: to.display().to_string(),
            files: report.files,
            bytes: report.bytes,
        })
    })
    .await
}

/// First launch after the rename, "Start fresh": creates the new database
/// (so the question is not asked again) and leaves the old folder alone;
/// the UI then restarts the app.
#[tauri::command]
pub async fn start_fresh(paths: State<'_, AppPaths>, legacy: State<'_, Legacy>) -> CmdResult<()> {
    let Some(old) = legacy.0.clone() else {
        return Ok(());
    };
    let db = paths.paths.db();
    blocking(move || {
        diarist_core::store::SqliteStore::open(&db).map_err(|e| e.to_string())?;
        log::info!(
            "starting fresh in {}; the earlier data in {} is left as it is",
            db.display(),
            old.root.display()
        );
        Ok(())
    })
    .await
}

/// Restarts the app (after a data-folder move or an update). Asks first if a
/// text is not saved, like Quit.
#[tauri::command]
pub async fn restart_app(app: AppHandle) -> CmdResult<()> {
    closing::restart(&app);
    Ok(())
}

// ---- Retention ------------------------------------------------------------------------

/// What retention would delete and is waiting for (Settings: storage and
/// reclaimable space, the library: the first-deletion hold, the heads-up,
/// held meetings and the storage prompt).
#[tauri::command]
pub async fn retention_preview(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
) -> CmdResult<RetentionStatus> {
    if paths.demo {
        return Ok(RetentionStatus::default());
    }
    let root = paths.paths.root.clone();
    with_store(&store, move |s| retention::status(s, &root, now_ms())).await
}

/// What the user chose: "Free up now" or "Delete now" (an explicit
/// approval of the meetings listed), "Delete as set" at the first-deletion
/// hold, or a notice that was on screen. The automatic check is
/// `maintenance::run_retention`.
#[tauri::command]
pub async fn apply_retention(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    action: RetentionAction,
) -> CmdResult<RetentionReport> {
    if paths.demo {
        return Ok(RetentionReport::default());
    }
    let root = paths.paths.root.clone();
    let report = with_store(&store, move |s| retention::act(s, &root, &action, now_ms())).await?;
    if report.files > 0 || !report.errors.is_empty() {
        log::info!(
            "retention (approved): deleted {} audio files ({} MB) of {} meetings{}",
            report.files,
            report.bytes >> 20,
            report.meetings,
            if report.errors.is_empty() {
                String::new()
            } else {
                format!(", errors: {:?}", report.errors)
            }
        );
    }
    Ok(report)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---- Autostart and updates -------------------------------------------------------------

#[tauri::command]
pub async fn get_autostart(app: AppHandle) -> CmdResult<bool> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

/// Starts Diarist with Windows (in the tray) or stops doing so.
#[tauri::command(rename_all = "snake_case")]
pub async fn set_autostart(app: AppHandle, enabled: bool) -> CmdResult<bool> {
    use tauri_plugin_autostart::ManagerExt;
    let al = app.autolaunch();
    if enabled { al.enable() } else { al.disable() }.map_err(|e| e.to_string())?;
    log::info!("start with Windows: {enabled}");
    al.is_enabled().map_err(|e| e.to_string())
}

/// The update endpoint in `tauri.conf.json` is a real URL, not the
/// placeholder a fork has to fill in.
fn updater_configured(app: &AppHandle) -> bool {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("endpoints"))
        .and_then(|e| e.as_array())
        .is_some_and(|eps| {
            !eps.is_empty()
                && eps
                    .iter()
                    .all(|e| e.as_str().is_some_and(|s| !s.contains("REPLACE_WITH")))
        })
}

/// "Check for updates" (manual only; the app never checks by itself).
#[tauri::command]
pub async fn check_for_update(app: AppHandle) -> CmdResult<UpdateCheck> {
    use tauri_plugin_updater::UpdaterExt;
    let current = app.package_info().version.to_string();
    if !updater_configured(&app) {
        return Ok(UpdateCheck {
            configured: false,
            current,
            available: None,
            notes: None,
        });
    }
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| format!("Update check failed: {e}"))?;
    log::info!(
        "update check: {}",
        update.as_ref().map_or("up to date".to_owned(), |u| format!(
            "{} available",
            u.version
        ))
    );
    Ok(UpdateCheck {
        configured: true,
        current,
        available: update.as_ref().map(|u| u.version.clone()),
        notes: update.and_then(|u| u.body),
    })
}

/// Why an update must wait for the job queue: `running` names the job that
/// runs (`None`: none), `queued` counts the ones waiting. The update
/// restarts the app, which would end them. `None` when the queue is empty.
fn update_busy_message(running: Option<&str>, queued: usize) -> Option<String> {
    let waiting = match queued {
        1 => "1 job waits".to_owned(),
        n => format!("{n} jobs wait"),
    };
    match (running, queued) {
        (None, 0) => None,
        (Some(what), 0) => Some(format!(
            "{what} is still running, and updating restarts Diarist. Wait for it to finish or \
             cancel it, then update."
        )),
        (Some(what), _) => Some(format!(
            "{what} is still running and {} in the queue, and updating restarts Diarist. \
             Wait for them to finish or cancel them, then update.",
            waiting.replacen(" job", " more job", 1)
        )),
        (None, 1) => Some(format!(
            "{waiting} in the queue, and updating restarts Diarist. Wait for it to finish or \
             cancel it, then update."
        )),
        (None, _) => Some(format!(
            "{waiting} in the queue, and updating restarts Diarist. Wait for them to finish or \
             cancel them, then update."
        )),
    }
}

/// Why an update cannot start now: a recording that runs or is still being
/// finished, or an import or post-pass queued or running (the restart would
/// end it).
fn update_blocker(app: &AppHandle) -> Option<String> {
    let live = crate::live::handle(app);
    if live.is_recording() {
        return Some("Stop the recording before updating.".into());
    }
    if live.is_finishing() {
        return Some(crate::live::FINISHING.into());
    }
    if closing::has_unsaved_text(app) {
        return Some(closing::REFUSED.into());
    }
    let jobs = &app.state::<Jobs>().0;
    let running = jobs
        .running()
        .map(|id| match crate::live::post_pass_title(app, &id) {
            Some(t) if !t.is_empty() => format!("Finalizing \"{t}\""),
            Some(_) => "Finalizing a recording".to_owned(),
            None if is_punct_job(app, &id) => "A punctuation job".to_owned(),
            None => "An import".to_owned(),
        });
    update_busy_message(running.as_deref(), jobs.queued().len())
}

/// Downloads and installs the available update (signature-checked by the
/// updater), then restarts. The answer is why it was refused: while recording,
/// while the job queue is busy or a text is not saved.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> CmdResult<Option<String>> {
    use tauri_plugin_updater::UpdaterExt;
    if let Some(why) = update_blocker(&app) {
        log::info!("update refused: {why}");
        return Ok(Some(why));
    }
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "No update is available.".to_owned())?;
    log::info!("installing update {}", update.version);
    let failed = |e| format!("Update failed: {e}");
    let installer = update.download(|_, _| {}, || {}).await.map_err(failed)?;
    // The installer ends the app, and the download took a while.
    if let Some(why) = update_blocker(&app) {
        log::info!("update refused: {why}");
        return Ok(Some(why));
    }
    update.install(installer).map_err(failed)?;
    tauri_plugin_single_instance::destroy(&app);
    app.request_restart();
    Ok(None)
}

// ---- Diagnostics: copy and startup report -----------------------------------------------

/// "Copy diagnostics": versions, OS, GPU and driver, data root, the selected
/// engine and models with hashes, the live server, and the tail of the last
/// engine stderr. No transcript text, titles or audio.
#[tauri::command]
pub async fn diagnostics_report(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
) -> CmdResult<String> {
    use tauri_plugin_autostart::ManagerExt;
    let data_paths = paths.paths.clone();
    let live = crate::live::status(&app);
    let autostart = app.autolaunch().is_enabled().unwrap_or(false);
    let server = match &live.server {
        Some(s) => format!(
            "{:?}, {} restarts{}",
            s.server.status,
            s.server.restarts,
            s.resident_vram_mb
                .map_or(String::new(), |m| format!(", holds {m} MB"))
        ),
        None => "not started".into(),
    };
    with_store(&store, move |s| -> diarist_core::Result<String> {
        let stored = settings::effective(s)?;
        let engine_stderr = pipeline::last_engine_log(&data_paths.audio(), ENGINE_LOG_TAIL)
            .map(|(p, tail)| format!("{}\n{tail}", p.display()))
            .or_else(|| {
                let p = data_paths.logs().join("serve.log");
                let bytes = std::fs::read(&p).ok()?;
                let text = String::from_utf8_lossy(&bytes).into_owned();
                Some(format!("{}\n{text}", p.display()))
            });
        let input = DiagnosticsInput {
            app: format!("Diarist {}", diarist_core::VERSION),
            os: diagnostics::os_version(),
            gpu: gpu::gpu_info(0),
            extra: vec![
                ("live server".into(), server),
                (
                    "settings".into(),
                    format!(
                        "preload {}, idle stop {} min, low-VRAM {}, retention {} days",
                        settings::get(&stored, settings::ENGINE_PRELOAD),
                        settings::get(&stored, settings::ENGINE_IDLE_MINUTES),
                        settings::get(&stored, settings::ENGINE_LOW_VRAM),
                        settings::get(&stored, settings::AUDIO_RETENTION_DAYS),
                    ),
                ),
                ("start with Windows".into(), autostart.to_string()),
                ("app log".into(), data_paths.logs().display().to_string()),
                ("meetings".into(), s.list_meetings()?.len().to_string()),
            ],
            engine_stderr,
            stderr_lines: 40,
            checks: health_checks(&app, s, &data_paths),
        };
        Ok(diagnostics::report(&data_paths, s, &input))
    })
    .await
}

/// What launch recovered (and whether a data-folder move finished).
#[tauri::command]
pub async fn startup_report(startup: State<'_, Startup>) -> CmdResult<StartupReport> {
    Ok(startup.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

// ---- "Why isn't it working?" ------------------------------------------------------------

/// The download hosts a firewall must allow. Since 0.1.0-beta.5 every
/// download is `diarist.exe`'s own (the runtime's `curl.exe` no longer
/// fetches models).
const DOWNLOAD_HOSTS: &str = "github.com and its download servers \
     (objects.githubusercontent.com, release-assets.githubusercontent.com), huggingface.co \
     and its download servers (*.hf.co)";

/// An error that looks like the network, a firewall or a proxy, not the file.
fn connection_error(e: &str) -> bool {
    let e = e.to_ascii_lowercase();
    [
        "10013",
        "10060",
        "10061",
        "10065",
        "11001",
        "no such host",
        "dns",
        "resolve",
        "connect",
        "timed out",
        "timeout",
        "revocation",
        "certificate",
        "stalled",
        "network",
        "unreachable",
    ]
    .iter()
    .any(|k| e.contains(k))
}

/// The checklist (Diagnostics, Copy diagnostics). Runs the engine's
/// `doctor` (a second or two) and lists audio devices.
fn health_checks(app: &AppHandle, store: &dyn RunStore, paths: &DataPaths) -> Vec<HealthCheck> {
    use diarist_core::types::ModelFile;
    let mut out = Vec::new();
    let manifest = Manifest::load(&paths.root).ok();
    let gpu_info = gpu::gpu_info(0);
    let adapters = gpu::adapters();

    // 1. Runtime present and runnable.
    let engine = models::selected_file(store, ModelRole::Engine)
        .ok()
        .flatten();
    let doctor = engine
        .as_ref()
        .map(|e| models::doctor(&paths.absolute(&e.path)));
    out.push(match (&engine, &doctor) {
        (None, _) => HealthCheck::new(
            "runtime",
            "Speech engine",
            "fail",
            "Not installed. Install it, or put an extracted runtime into the engine folder and \
             press Refresh.",
        )
        .fix("setup", "Install engine"),
        (Some(e), Some(Ok(r))) => HealthCheck::new(
            "runtime",
            "Speech engine",
            "pass",
            format!(
                "{} runs (nemo-speech {} answered doctor)",
                e.display_name, r.version
            ),
        ),
        (Some(e), Some(Err(err))) => HealthCheck::new(
            "runtime",
            "Speech engine",
            "fail",
            format!(
                "{} does not run: {err}. Windows Smart App Control or an antivirus may block the \
                 unsigned runtime; reinstall it or allow nemo-speech.exe.",
                e.display_name
            ),
        )
        .fix("open_engine", "Open engine folder"),
        (Some(_), None) => unreachable!(),
    });

    // 2. GPU and driver, for the selected runtime package (else the one
    // this PC should install): only the CUDA package needs CUDA 13.
    let backend = engine
        .as_ref()
        .and_then(models::engine_backend)
        .or_else(|| models::Backend::parse(gpu::recommended_backend(gpu_info.as_ref(), &adapters)))
        .unwrap_or(models::Backend::Cuda);
    out.push(diagnostics::gpu_check(
        backend,
        gpu_info.as_ref(),
        &adapters,
    ));

    // 3 and 4. Selected models present, hashes as published.
    let model_check = |role: ModelRole, id: &str, label: &str| -> HealthCheck {
        let required = manifest
            .as_ref()
            .and_then(|m| m.models.iter().find(|e| e.required && e.role == role))
            .map(|e| e.name.clone());
        match models::selected_file(store, role).ok().flatten() {
            None => {
                let c = HealthCheck::new(
                    id,
                    label,
                    "fail",
                    "None selected or the file is gone. Download the recommended one, or put a \
                     .gguf into the models folder and press Refresh.",
                );
                match required {
                    Some(n) => c.fix(format!("download:{n}"), "Download"),
                    None => c.fix("open_models", "Open models folder"),
                }
            }
            Some(f) => file_check(&f, manifest.as_ref(), id, label),
        }
    };
    fn file_check(
        f: &ModelFile,
        manifest: Option<&Manifest>,
        id: &str,
        label: &str,
    ) -> HealthCheck {
        let published = manifest
            .zip(f.manifest_name.as_deref())
            .and_then(|(m, n)| m.model(n))
            .map(|e| e.sha256.clone());
        match (published, &f.sha256) {
            (Some(want), Some(got)) if want.eq_ignore_ascii_case(got) => HealthCheck::new(
                id,
                label,
                "pass",
                format!("{}: SHA-256 matches the published one", f.display_name),
            ),
            (Some(_), _) => HealthCheck::new(
                id,
                label,
                "fail",
                format!(
                    "{}: the SHA-256 does not match the published one; delete it and download it again",
                    f.display_name
                ),
            )
            .fix("open_models", "Open models folder"),
            (None, _) if f.role == ModelRole::Unknown => HealthCheck::new(
                id,
                label,
                "warn",
                format!(
                    "{}: not recognised from its header; the runtime decides whether it can run it",
                    f.display_name
                ),
            ),
            (None, _) => HealthCheck::new(
                id,
                label,
                "pass",
                format!("{}: added by you (no published hash to compare)", f.display_name),
            ),
        }
    }
    out.push(model_check(ModelRole::Asr, "asr", "Speech-to-text model"));
    out.push(model_check(
        ModelRole::Diarizer,
        "diarizer",
        "Speaker model",
    ));

    // 5 and 6. Free VRAM for live and for file mode (NVML; none for the
    // CPU package, which uses no GPU memory).
    let free = (backend != models::Backend::Cpu)
        .then(|| gpu::nvml_vram(0))
        .flatten()
        .map(|r| r.free_mb);
    let need = models::selected_file(store, ModelRole::Asr)
        .ok()
        .flatten()
        .and_then(|f| {
            f.capabilities
                .vram_mb_measured
                .or(f.capabilities.vram_mb_estimate)
        });
    out.extend(diagnostics::vram_checks(backend, free, need));

    // 7. Free disk.
    out.push(match models::free_disk_bytes(&paths.root) {
        Some(free) if free >= pipeline::MIN_FREE_BYTES => HealthCheck::new(
            "disk",
            "Free disk",
            "pass",
            format!("{} MB free in {}", free >> 20, paths.root.display()),
        ),
        Some(free) => HealthCheck::new(
            "disk",
            "Free disk",
            "fail",
            format!(
                "Only {} MB free in {}; recording and import need {} MB. Free up old audio or move \
                 the data folder in Settings.",
                free >> 20,
                paths.root.display(),
                pipeline::MIN_FREE_BYTES >> 20
            ),
        )
        .fix("settings", "Open Settings"),
        None => HealthCheck::new("disk", "Free disk", "skip", "Free space unknown."),
    });

    // 8. Audio devices.
    out.push(match audio::capture::list_devices() {
        Ok(devs) => {
            use audio::capture::DeviceFlow;
            let mics = devs.iter().filter(|d| d.flow == DeviceFlow::Capture).count();
            let outs = devs.iter().filter(|d| d.flow == DeviceFlow::Render).count();
            if mics > 0 && outs > 0 {
                HealthCheck::new(
                    "audio",
                    "Microphone and system audio",
                    "pass",
                    format!("{mics} microphones, {outs} outputs to record from"),
                )
            } else {
                HealthCheck::new(
                    "audio",
                    "Microphone and system audio",
                    "fail",
                    format!(
                        "{mics} microphones and {outs} outputs found. Connect or enable a device in \
                         the Windows sound settings, then check again."
                    ),
                )
                .fix("sound_settings", "Sound settings")
            }
        }
        Err(e) => HealthCheck::new(
            "audio",
            "Microphone and system audio",
            "fail",
            format!("Cannot list audio devices: {e}. Open the Windows sound settings and check again."),
        )
        .fix("sound_settings", "Sound settings"),
    });
    // 8b. Windows' microphone privacy switches for desktop apps.
    out.push(diagnostics::mic_privacy_check(&diagnostics::mic_consent()));
    // 8c. Recording with speakers: echo handling, and what it did last time.
    let echo_mode = settings::effective(store)
        .map(|s| settings::echo_mode(&s))
        .unwrap_or_default();
    out.push(diagnostics::echo_check(
        echo_mode,
        last_recording_echo(store).as_ref(),
    ));
    // 8d. Punctuation: the model's ONNX Runtime library and its VC++ runtime.
    out.push(diagnostics::punctuation_check(paths, store));

    // 9. Live server reachable when it should be.
    let live = crate::live::status(app);
    let ready = live
        .server
        .as_ref()
        .is_some_and(|s| matches!(s.server.status, ServeStatus::Ready { .. }));
    let should = live.state.phase != diarist_core::live::LivePhase::Idle
        || settings::effective(store)
            .map(|s| settings::get_bool(&s, settings::ENGINE_PRELOAD))
            .unwrap_or(false);
    out.push(match (should, ready, &live.server) {
        (_, true, _) => HealthCheck::new("server", "Live engine", "pass", "Running and answering"),
        (true, false, Some(s)) => HealthCheck::new(
            "server",
            "Live engine",
            "fail",
            format!(
                "Should be running but is {:?}. Its log is in {}; start it again.",
                s.server.status,
                s.log_path.as_deref().unwrap_or("the logs folder")
            ),
        )
        .fix("start_engine", "Start engine"),
        (true, false, None) => HealthCheck::new(
            "server",
            "Live engine",
            "warn",
            "Not started yet; start it to check that it loads.",
        )
        .fix("start_engine", "Start engine"),
        (false, false, _) => HealthCheck::new(
            "server",
            "Live engine",
            "skip",
            "Starts when you open the record sheet; not needed until then.",
        ),
    });

    // 10. Downloads and the firewall.
    let last = app
        .state::<LastDownloadError>()
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    out.push(match last {
        Some((what, process, err)) if connection_error(&err) => HealthCheck::new(
            "network",
            "Downloads",
            "fail",
            format!(
                "Downloading {what} failed: {err}. If a firewall such as simplewall asked about \
                 {process}, allow it (it connects to {}) and press Retry; or use Copy link to \
                 fetch the file with a browser and put it into the folder Open folder shows.",
                DOWNLOAD_HOSTS
            ),
        )
        .fix("setup", "Open downloads"),
        Some((what, _, err)) => HealthCheck::new(
            "network",
            "Downloads",
            "warn",
            format!("Downloading {what} failed: {err}. Retry, or fetch it by hand with Copy link."),
        )
        .fix("setup", "Open downloads"),
        None => HealthCheck::new(
            "network",
            "Downloads",
            "pass",
            "No failed download in this session.",
        ),
    });
    out
}

/// "Why isn't it working?": the checklist with a fix per failing row.
#[tauri::command]
pub async fn health_check(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
) -> CmdResult<Vec<HealthCheck>> {
    let data_paths = paths.paths.clone();
    let store = Arc::clone(&store.0);
    blocking(move || Ok(health_checks(&app, &*store, &data_paths))).await
}

/// Opens a page of the Windows Settings app (`ms-settings:<page>`);
/// `fallback` says where it is when that fails.
fn open_ms_settings(page: &str, fallback: &str) -> CmdResult<()> {
    std::process::Command::new("explorer")
        .arg(format!("ms-settings:{page}"))
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Cannot open the Windows settings ({e}); open {fallback}"))
}

/// Opens the Windows sound settings (a fix in the checklist).
#[tauri::command]
pub async fn open_sound_settings() -> CmdResult<()> {
    open_ms_settings("sound", "Settings, System, Sound")
}

/// Opens Windows' microphone privacy page (the `mic_privacy` fix).
#[tauri::command]
pub async fn open_microphone_privacy() -> CmdResult<()> {
    open_ms_settings(
        "privacy-microphone",
        "Settings, Privacy & security, Microphone",
    )
}

// ---- Punctuation (plan 16 sections 3.8, 3.9 and 4.3) ------------------------------------
//
// "Add punctuation", "Remove punctuation" and the bulk action run as jobs on
// the job queue (CPU only, seconds per meeting; they wait while a recording
// holds the queue). The command resolves when its job is done, with what it
// did; `punctuation:progress` reports meetings done meanwhile. The result
// types are mirrored by hand in `src/lib/punctuation.ts`.

/// Punctuation jobs queued or running, with the meeting each works on
/// (`None`: the bulk action), so the update and delete checks can name them.
#[derive(Default)]
pub(crate) struct PunctJobs(pub(crate) Mutex<HashMap<JobId, Option<MeetingId>>>);

fn is_punct_job(app: &AppHandle, job: &JobId) -> bool {
    app.state::<PunctJobs>()
        .inner()
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(job)
}

/// A punctuation job is queued or running for `meeting`.
fn punct_job_of(app: &AppHandle, meeting: MeetingId) -> bool {
    app.state::<PunctJobs>()
        .inner()
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .any(|m| *m == Some(meeting))
}

/// Why `delete_meeting` waits while a punctuation job works on the meeting.
const PUNCT_DELETE_BLOCKER: &str =
    "punctuation is being added or removed; wait a moment, or cancel it in the job list";

/// A punctuation job that panicked (the queue survives it).
const PUNCT_PANIC: &str = "Punctuation stopped unexpectedly; the app log has the details.";

/// `punctuation:progress`: meetings done of a punctuation job.
pub(crate) const PUNCT_PROGRESS: &str = "punctuation:progress";

#[derive(Debug, Clone, Serialize)]
struct PunctProgress {
    job_id: JobId,
    done: usize,
    total: usize,
}

fn emit_punct_progress(app: &AppHandle, job_id: &JobId, done: usize, total: usize) {
    let p = PunctProgress {
        job_id: job_id.clone(),
        done,
        total,
    };
    if let Err(e) = app.emit(PUNCT_PROGRESS, p) {
        log::warn!("emit {PUNCT_PROGRESS} failed: {e}");
    }
}

/// What Add or Remove punctuation did to one meeting.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PunctOutcome {
    pub meeting_id: MeetingId,
    /// The new current run; `None` when nothing would have changed (no run
    /// was made), after an error and when cancelled.
    pub run: Option<RunId>,
    /// `engine_info.punctuation` of the new run, or what it would have been.
    pub punctuation: Option<PunctReport>,
    /// Why the meeting was left as it was (it records, it is being
    /// finalized, it changed meanwhile), as the user should read it.
    pub error: Option<String>,
    /// The meeting's transcript changed while the rebuild ran (an edit, a
    /// Restore, another rebuild finished first), so nothing was switched
    /// (`punct::rebuild::is_meeting_changed`): worth another try.
    pub changed: bool,
    pub cancelled: bool,
}

/// What a rebuild that lost a race to another change of the meeting says.
const PUNCT_CHANGED_ADD: &str =
    "This meeting changed while punctuation was being added. Try again.";
const PUNCT_CHANGED_REMOVE: &str =
    "This meeting changed while punctuation was being removed. Try again.";

impl PunctOutcome {
    fn of(r: RebuildReport) -> Self {
        Self {
            meeting_id: r.meeting,
            run: r.run,
            punctuation: Some(r.punctuation),
            error: None,
            changed: false,
            cancelled: false,
        }
    }

    fn failed(meeting_id: MeetingId, error: String) -> Self {
        Self {
            meeting_id,
            run: None,
            punctuation: None,
            error: Some(error),
            changed: false,
            cancelled: false,
        }
    }

    /// The meeting changed while the rebuild ran ([`PunctOutcome::changed`]).
    fn changed(meeting_id: MeetingId, why: RebuildWhy) -> Self {
        let text = match why {
            RebuildWhy::Add => PUNCT_CHANGED_ADD,
            RebuildWhy::Remove => PUNCT_CHANGED_REMOVE,
        };
        Self {
            changed: true,
            ..Self::failed(meeting_id, text.to_owned())
        }
    }

    fn cancelled(meeting_id: MeetingId) -> Self {
        Self {
            cancelled: true,
            error: None,
            ..Self::failed(meeting_id, String::new())
        }
    }
}

/// What the bulk action did.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BackfillOutcome {
    /// Meetings it set out to punctuate.
    pub total: usize,
    /// One per meeting it got to, in order.
    pub outcomes: Vec<PunctOutcome>,
    /// No punctuator could be loaded (no model, the setting off, ONNX
    /// Runtime missing, a broken model): nothing was done.
    pub unavailable: Option<PunctReport>,
    /// The model failed beyond use part way (the session is gone): the
    /// meetings after the last outcome were left as they were.
    pub stopped: Option<PunctReport>,
    pub cancelled: bool,
}

/// Runs `body` as a job on the queue (after the jobs queued before it; it
/// waits while a recording holds the queue) and returns its result, or
/// `dequeued` when the job was cancelled before it ran.
async fn punct_job<T, F>(
    app: AppHandle,
    job_id: JobId,
    meeting: Option<MeetingId>,
    dequeued: T,
    body: F,
) -> CmdResult<T>
where
    T: Send + 'static,
    F: FnOnce(&CancelToken) -> CmdResult<T> + Send + 'static,
{
    let jobs = Arc::clone(&app.state::<Jobs>().inner().0);
    let tracked = app.state::<PunctJobs>().inner();
    tracked
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(job_id.clone(), meeting);
    let (tx, rx) = std::sync::mpsc::channel::<CmdResult<T>>();
    jobs.submit(job_id.clone(), move |token| {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(token)))
            .unwrap_or_else(|_| Err(PUNCT_PANIC.to_owned()));
        let _ = tx.send(r);
    });
    // A job taken off the queue before it ran drops its sender unsent.
    let result = blocking(move || rx.recv().unwrap_or(Ok(dequeued))).await;
    tracked
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&job_id);
    result
}

/// "Add punctuation" (with `remove`: "Remove punctuation") on a finished
/// meeting, as a job: a new current run from the speech model's text,
/// punctuated with the selected model (or not), the earlier runs kept
/// (`punct::rebuild_run`). `job_id` comes from the UI, so the job list knows
/// the job before it starts. Resolves when the job is done.
#[tauri::command(rename_all = "snake_case")]
pub async fn punctuate_meeting(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    meeting_id: MeetingId,
    remove: bool,
    job_id: Option<JobId>,
) -> CmdResult<PunctOutcome> {
    let job_id = job_id.unwrap_or_default();
    let store = Arc::clone(&store.0);
    let source = PunctSource::Data(paths.paths.clone());
    let why = if remove {
        RebuildWhy::Remove
    } else {
        RebuildWhy::Add
    };
    log::info!("punctuation {why:?} queued for meeting {meeting_id} (job {job_id})");
    let (a, id) = (app.clone(), job_id.clone());
    let body = move |token: &CancelToken| -> CmdResult<PunctOutcome> {
        emit_punct_progress(&a, &id, 0, 1);
        let started = Instant::now();
        let r = punct::rebuild_run(store.as_ref(), &source, meeting_id, why, &|| {
            token.is_cancelled()
        });
        emit_punct_progress(&a, &id, 1, 1);
        match r {
            Ok(rep) => {
                log::info!(
                    "punctuation {why:?} for meeting {meeting_id}: {} ({}) in {:.1} s",
                    rep.punctuation.reason.as_str(),
                    rep.run
                        .map_or("no new run".to_owned(), |r| format!("run {r}")),
                    started.elapsed().as_secs_f64()
                );
                Ok(PunctOutcome::of(rep))
            }
            Err(CoreError::Cancelled) => Ok(PunctOutcome::cancelled(meeting_id)),
            Err(e) if punct::rebuild::is_meeting_changed(&e) => {
                log::info!(
                    "punctuation {why:?} for meeting {meeting_id}: the meeting changed meanwhile"
                );
                Ok(PunctOutcome::changed(meeting_id, why))
            }
            Err(e) => {
                log::warn!("punctuation {why:?} for meeting {meeting_id} failed: {e}");
                Err(user_error(e))
            }
        }
    };
    punct_job(
        app,
        job_id,
        Some(meeting_id),
        PunctOutcome::cancelled(meeting_id),
        body,
    )
    .await
}

/// The bulk action, "Add punctuation to N older meetings": every finished
/// meeting [`backfill_candidates`] lists, newest first, in one job with one
/// ONNX Runtime session (`punct::rebuild_run_with`). A meeting that cannot
/// be rebuilt (it records, it changed meanwhile) is skipped with its
/// reason. Resolves when the job is done.
#[tauri::command(rename_all = "snake_case")]
pub async fn punctuation_backfill(
    app: AppHandle,
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
    job_id: Option<JobId>,
) -> CmdResult<BackfillOutcome> {
    let job_id = job_id.unwrap_or_default();
    let store = Arc::clone(&store.0);
    let data_paths = paths.paths.clone();
    log::info!("punctuation for older meetings queued (job {job_id})");
    let (a, id) = (app.clone(), job_id.clone());
    let body = move |token: &CancelToken| -> CmdResult<BackfillOutcome> {
        let s = store.as_ref();
        let cancel = || token.is_cancelled();
        let manifest = Manifest::load(&data_paths.root).unwrap_or_else(|_| Manifest::builtin());
        let model = punct_model_name(s, &manifest);
        let (list, _) = backfill_candidates(s, model.as_deref()).map_err(user_error)?;
        let total = list.len();
        let mut out = BackfillOutcome {
            total,
            ..BackfillOutcome::default()
        };
        emit_punct_progress(&a, &id, 0, total);
        if total == 0 {
            return Ok(out);
        }
        // One session for the whole batch, dropped with `loaded` at the end.
        let mut loaded = PunctSource::Data(data_paths.clone()).load(s);
        if let Err(report) = &loaded {
            log::info!(
                "punctuation for older meetings: nothing to punctuate with ({})",
                report.reason.as_str()
            );
            out.unavailable = Some((**report).clone());
            return Ok(out);
        }
        let started = Instant::now();
        for (i, m) in list.into_iter().enumerate() {
            if cancel() {
                out.cancelled = true;
                break;
            }
            match punct::rebuild_run_with(s, &mut loaded, m, RebuildWhy::Add, &cancel) {
                Ok(rep) => out.outcomes.push(PunctOutcome::of(rep)),
                Err(CoreError::Cancelled) => {
                    out.cancelled = true;
                    break;
                }
                Err(e) if punct::rebuild::is_meeting_changed(&e) => {
                    log::info!("punctuation for meeting {m} skipped: it kept changing meanwhile");
                    out.outcomes.push(PunctOutcome::changed(m, RebuildWhy::Add));
                }
                Err(e) => {
                    log::warn!("punctuation for meeting {m} skipped: {e}");
                    out.outcomes.push(PunctOutcome::failed(m, user_error(e)));
                }
            }
            emit_punct_progress(&a, &id, i + 1, total);
            // The model failed beyond use (a panic drops the session): the
            // rest would only say so one by one.
            if let Err(report) = &loaded {
                log::warn!(
                    "punctuation for older meetings stopped: {}",
                    report.message.as_deref().unwrap_or(report.reason.as_str())
                );
                out.stopped = Some((**report).clone());
                break;
            }
        }
        log::info!(
            "punctuation for older meetings: {} of {total} got a new run in {:.1} s{}",
            out.outcomes.iter().filter(|o| o.run.is_some()).count(),
            started.elapsed().as_secs_f64(),
            if out.cancelled { " (cancelled)" } else { "" }
        );
        Ok(out)
    };
    let dequeued = BackfillOutcome {
        cancelled: true,
        ..BackfillOutcome::default()
    };
    punct_job(app, job_id, None, dequeued, body).await
}

/// The name `engine_info.punctuation.model` gets with the model a build
/// would use now (`punct::current`'s choice: the selected punctuation file,
/// else the recommended one); `None` when none is installed.
fn punct_model_name(store: &dyn RunStore, manifest: &Manifest) -> Option<String> {
    let file = match models::selected_file(store, ModelRole::Punctuation) {
        Ok(Some(f)) => f,
        _ => {
            let files = store.list_model_files().ok()?;
            models::recommended(ModelRole::Punctuation, &files, manifest)?.clone()
        }
    };
    Some(file.manifest_name.unwrap_or(file.display_name))
}

/// Whether the bulk action should punctuate a finished meeting whose current
/// run carries `report` (`None`: a run from before punctuation), when a build
/// now would use the model named `model`. Left alone: a run that is
/// punctuated; one whose speech model punctuates by itself (a rebuild gives
/// the same); one the user took the punctuation off by hand; one in a
/// language the same model was found not to cover.
fn backfill_wanted(report: Option<&PunctReport>, model: Option<&str>) -> bool {
    let Some(r) = report else {
        return true;
    };
    if r.applied {
        return false;
    }
    match r.reason {
        PunctReason::AsrPunctuates => false,
        PunctReason::Off => r.rebuilt_from.is_none(),
        PunctReason::Language => r.model.as_deref() != model,
        _ => true,
    }
}

/// The finished meetings the bulk action would punctuate, newest first, and
/// how many it leaves alone on purpose ([`backfill_wanted`]).
fn backfill_candidates(
    store: &dyn RunStore,
    model: Option<&str>,
) -> diarist_core::Result<(Vec<MeetingId>, usize)> {
    let mut wanted = Vec::new();
    let mut settled = 0;
    for m in punct::rebuild::meetings_missing_punctuation(store)? {
        let report = store
            .get_meeting(m)?
            .current_run
            .and_then(|r| PunctReport::of_engine_info(&r.engine_info));
        if backfill_wanted(report.as_ref(), model) {
            wanted.push(m);
        } else {
            settled += 1;
        }
    }
    Ok((wanted, settled))
}

/// What Settings shows about punctuation.
#[derive(Debug, Clone, Serialize)]
pub struct PunctStatus {
    /// The Diagnostics row "Punctuation runtime": the library, its Visual
    /// C++ runtime, and a restart needed after a change of model.
    pub check: HealthCheck,
    /// Finished meetings the bulk action would punctuate.
    pub candidates: usize,
    /// Finished meetings it leaves alone on purpose: the speech model
    /// punctuates them, the model does not cover their language, or the
    /// punctuation was removed by hand.
    pub settled: usize,
}

#[tauri::command]
pub async fn punctuation_status(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
) -> CmdResult<PunctStatus> {
    let data_paths = paths.paths.clone();
    with_store(&store, move |s| -> diarist_core::Result<PunctStatus> {
        let manifest = Manifest::load(&data_paths.root).unwrap_or_else(|_| Manifest::builtin());
        let model = punct_model_name(s, &manifest);
        let (wanted, settled) = backfill_candidates(s, model.as_deref())?;
        Ok(PunctStatus {
            check: diagnostics::punctuation_check(&data_paths, s),
            candidates: wanted.len(),
            settled,
        })
    })
    .await
}

/// The setting that records, per data root, that the user answered the
/// "recommended downloads" notice (plan 16 section 4.3).
pub(crate) const MODELS_NOTICE_KEY: &str = "notice.models_2026_10_shown";

/// One reason the notice gives, with the downloads it offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoticePart {
    /// `punctuation`; chunk G adds the corrected speech models.
    pub id: String,
    pub title: String,
    pub text: String,
    pub items: Vec<DownloadItem>,
}

/// The "recommended downloads available" notice: shown once per data root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DownloadsNotice {
    /// The setting the UI sets to `true` when the user answers it.
    pub key: String,
    pub parts: Vec<NoticePart>,
}

/// The notice's content, or `None`: nothing to offer, answered already
/// (`shown`), or a first run (no engine, speech model or diarizer yet: the
/// setup screen offers every download). `punctuation_off`: the user turned
/// punctuation off, so it is not offered.
fn downloads_notice(
    manifest: &Manifest,
    files: &[ModelFile],
    items: &[DownloadItem],
    shown: bool,
    punctuation_off: bool,
) -> Option<DownloadsNotice> {
    if shown {
        return None;
    }
    let present = |role: ModelRole| files.iter().any(|f| f.role == role && !f.missing);
    if !(present(ModelRole::Engine) && present(ModelRole::Asr) && present(ModelRole::Diarizer)) {
        return None;
    }
    let mut parts = Vec::new();
    // New in 0.1.0-beta.5: punctuation, for upgraders without a punctuation
    // model (they never see the setup screen; plan 16 section 3.8). The
    // manifest's punctuation entry, required first.
    if !punctuation_off && !present(ModelRole::Punctuation) {
        let mut entries: Vec<_> = manifest
            .models
            .iter()
            .filter(|e| e.role == ModelRole::Punctuation && !e.experimental)
            .collect();
        entries.sort_by_key(|e| !e.required);
        let item = entries.iter().find_map(|e| {
            items
                .iter()
                .find(|i| i.kind == DownloadKind::Model && i.name == e.name && !i.installed)
        });
        if let Some(item) = item {
            parts.push(NoticePart {
                id: "punctuation".into(),
                title: "New: punctuation.".into(),
                text: "Transcripts get punctuation and capitals after Stop and on import; words, \
                       times and speakers never change."
                    .into(),
                items: vec![item.clone()],
            });
        }
    }
    // Chunk G (plan 16 section 4.3): the corrected speech models, for the
    // entries the user has installed, go here as one more part.
    (!parts.is_empty()).then(|| DownloadsNotice {
        key: MODELS_NOTICE_KEY.into(),
        parts,
    })
}

/// The "recommended downloads available" notice for this data root, or
/// `None` (see [`downloads_notice`]). Reads the stored files; no scan.
#[tauri::command]
pub async fn recommended_downloads_notice(
    store: State<'_, AppStore>,
    paths: State<'_, AppPaths>,
) -> CmdResult<Option<DownloadsNotice>> {
    if paths.demo {
        return Ok(None);
    }
    let data_paths = paths.paths.clone();
    with_store(
        &store,
        move |s| -> diarist_core::Result<Option<DownloadsNotice>> {
            let stored = settings::effective(s)?;
            // Answered: no need to list (and hash) the downloads at every launch.
            if settings::get_bool(&stored, MODELS_NOTICE_KEY) {
                return Ok(None);
            }
            let manifest = Manifest::load(&data_paths.root)?;
            let files = s.list_model_files()?;
            let items =
                models::download_items(&data_paths, &manifest, &files, recommended_backend_now());
            Ok(downloads_notice(
                &manifest,
                &files,
                &items,
                settings::get_bool(&stored, MODELS_NOTICE_KEY),
                punct::setting(s) == punct::PunctSetting::Off,
            ))
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use diarist_core::store::{MemoryStore, NewMeeting, SqliteStore};
    use diarist_core::types::RunKind;

    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_meeting_is_gone_even_if_one_of_its_files_is_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("diarist.db")).unwrap();
        let new = NewMeeting {
            title: "Standup".into(),
            source: Source::Live,
            source_path: None,
            language: "en".into(),
            diarize_mic: false,
            started_at: 0,
            status: MeetingStatus::Recording,
        };
        let m = store.create_meeting(new).unwrap();
        let folder = dir.path().join("audio").join(&m.uid);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("mic.wav"), "sound").unwrap();
        let mut options = std::fs::OpenOptions::new();
        let held = options.read(true).share_mode(0);
        let held = held.open(folder.join("mic.wav")).unwrap();
        let mut is_gone = false;
        let deleted = delete(&store, m.id, || is_gone = true);
        assert!(deleted.is_err() && is_gone);
        drop(held);
    }

    #[test]
    fn update_waits_for_the_queue_and_names_what_runs() {
        assert_eq!(update_busy_message(None, 0), None);
        let one = update_busy_message(Some("An import"), 0).unwrap();
        assert!(one.starts_with("An import is still running"), "{one}");
        assert!(one.contains("restarts Diarist"), "{one}");
        assert!(one.contains("cancel it"), "{one}");
        let more = update_busy_message(Some("Finalizing \"Standup\""), 2).unwrap();
        assert!(
            more.starts_with("Finalizing \"Standup\" is still running and 2 more jobs wait"),
            "{more}"
        );
        assert!(more.contains("cancel them"), "{more}");
        assert!(update_busy_message(Some("An import"), 1)
            .unwrap()
            .contains("1 more job wait"));
        let waiting = update_busy_message(None, 1).unwrap();
        assert!(waiting.starts_with("1 job waits in the queue"), "{waiting}");
        assert!(waiting.contains("cancel it"), "{waiting}");
        assert!(update_busy_message(None, 3)
            .unwrap()
            .starts_with("3 jobs wait in the queue"));
    }

    #[test]
    fn a_waiting_transcript_is_shown_once_the_meeting_is_idle() {
        let store = MemoryStore::demo();
        let done = |m: &MeetingSummary| m.status == MeetingStatus::Done;
        let m = store.list_meetings().unwrap().into_iter().find(done);
        let m = m.unwrap().id;
        let shown = || store.get_meeting(m).unwrap().current_run.unwrap().id;
        let before = shown();
        show_pending(&store, m).unwrap();
        assert_eq!(shown(), before, "nothing waits");

        let info = serde_json::json!({});
        let run = store.create_run(m, RunKind::PostPass, info).unwrap().id;
        store.complete_run(m, run, Expect::Nothing).unwrap();
        assert_eq!(store.pending_run(m).unwrap(), Some(run));
        store
            .set_meeting_status(m, MeetingStatus::Processing)
            .unwrap();
        assert!(show_pending(&store, m).unwrap_err().contains("finalized"));
        assert_eq!(shown(), before);
        store.set_meeting_status(m, MeetingStatus::Done).unwrap();
        show_pending(&store, m).unwrap();
        assert_eq!((shown(), store.pending_run(m).unwrap()), (run, None));
    }

    fn report(reason: PunctReason) -> PunctReport {
        PunctReport::not_applied(reason)
    }

    #[test]
    fn the_bulk_action_leaves_settled_meetings_alone() {
        // Runs from before punctuation, and the reasons a rebuild can change.
        assert!(backfill_wanted(None, Some("punct")));
        for r in [
            PunctReason::NoModel,
            PunctReason::Runtime,
            PunctReason::Error,
            PunctReason::Invariant,
        ] {
            assert!(backfill_wanted(Some(&report(r)), Some("punct")), "{r:?}");
        }
        // Punctuated, or the speech model punctuates by itself.
        let applied = PunctReport {
            applied: true,
            reason: PunctReason::Ok,
            ..PunctReport::default()
        };
        assert!(!backfill_wanted(Some(&applied), Some("punct")));
        assert!(!backfill_wanted(
            Some(&report(PunctReason::AsrPunctuates)),
            Some("punct")
        ));
        // Off when it was built: yes; removed by hand: the user's choice stays.
        assert!(backfill_wanted(Some(&report(PunctReason::Off)), None));
        let removed = PunctReport {
            rebuilt_from: Some(RunId(7)),
            ..report(PunctReason::Off)
        };
        assert!(!backfill_wanted(Some(&removed), Some("punct")));
        // A language the same model does not cover: no; another model: try.
        let language = PunctReport {
            model: Some("punct".into()),
            language: Some("vi".into()),
            ..report(PunctReason::Language)
        };
        assert!(!backfill_wanted(Some(&language), Some("punct")));
        assert!(backfill_wanted(Some(&language), Some("punct-large")));
    }

    fn file(id: i64, role: ModelRole, missing: bool) -> ModelFile {
        ModelFile {
            id: ModelFileId(id),
            path: format!("models/f{id}"),
            role,
            architecture: None,
            display_name: format!("f{id}"),
            quant: None,
            size_bytes: 1,
            sha256: None,
            source: diarist_core::types::ModelSource::Manifest,
            capabilities: Default::default(),
            manifest_name: None,
            first_seen_at: 0,
            last_seen_at: 0,
            missing,
        }
    }

    fn item(name: &str, installed: bool) -> DownloadItem {
        DownloadItem {
            kind: DownloadKind::Model,
            name: name.into(),
            label: format!("{name} label"),
            size_bytes: 300 << 20,
            installed,
            required: true,
            experimental: false,
            url: format!("https://example.invalid/{name}"),
            sha256: "ab".repeat(32),
            dest: "C:\\data\\models\\x".into(),
            licence: "Apache-2.0".into(),
            backend: None,
            tested: true,
            files: Vec::new(),
        }
    }

    fn manifest_with_punctuation() -> Manifest {
        let mut m = Manifest::builtin();
        m.models.push(
            serde_json::from_value(serde_json::json!({
                "name": "punct-small",
                "role": "punctuation",
                "required": true,
                "file": "model.onnx",
                "url": "https://example.invalid/punct-small/model.onnx",
                "size_bytes": 300u64 << 20,
                "sha256": "ab".repeat(32),
            }))
            .unwrap(),
        );
        m
    }

    #[test]
    fn the_notice_offers_punctuation_to_upgraders_once() {
        let m = manifest_with_punctuation();
        let ready = vec![
            file(1, ModelRole::Engine, false),
            file(2, ModelRole::Asr, false),
            file(3, ModelRole::Diarizer, false),
        ];
        let items = vec![item("nemotron-en", true), item("punct-small", false)];
        let n = downloads_notice(&m, &ready, &items, false, false).unwrap();
        assert_eq!(n.key, MODELS_NOTICE_KEY);
        assert_eq!(n.parts.len(), 1);
        assert_eq!(n.parts[0].id, "punctuation");
        assert_eq!(n.parts[0].items[0].name, "punct-small");
        assert!(
            n.parts[0].text.contains("never change"),
            "{}",
            n.parts[0].text
        );
        // Once: answered.
        assert_eq!(downloads_notice(&m, &ready, &items, true, false), None);
        // A first run: the setup screen offers it.
        assert_eq!(
            downloads_notice(&m, &ready[1..], &items, false, false),
            None
        );
        let gone = [ready.clone(), vec![file(4, ModelRole::Asr, true)]].concat();
        assert!(downloads_notice(&m, &gone, &items, false, false).is_some());
        // Punctuation off, or a punctuation model already there (any one).
        assert_eq!(downloads_notice(&m, &ready, &items, false, true), None);
        let with = [ready.clone(), vec![file(5, ModelRole::Punctuation, false)]].concat();
        assert_eq!(downloads_notice(&m, &with, &items, false, false), None);
        // Downloaded already, or no punctuation entry in the manifest yet.
        let both = vec![item("punct-small", true)];
        assert_eq!(downloads_notice(&m, &ready, &both, false, false), None);
        assert_eq!(
            downloads_notice(&Manifest::builtin(), &ready, &items, false, false),
            None
        );
    }
}
