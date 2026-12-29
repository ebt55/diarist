//! Crash recovery at launch (`docs/01`, "Live flow" step 5).
//!
//! - Meetings left in `recording`: WAV headers repaired from the file
//!   lengths, the live run materialised into a readable transcript, and the
//!   post-pass queued like after a normal Stop (its echo transfer gate takes
//!   the live run's stored mic words, or transcribes `mic.wav` when there
//!   are none: [`super::postpass`]).
//! - Meetings left in `processing` (the post-pass was queued or running, or
//!   could not store its result): a transcription that has its words is shown
//!   and kept, and only the audio work is queued if both WAVs are there; the
//!   engine is not asked again. Without one, what the interrupted post-pass
//!   wrote is discarded and the post-pass queued again, or, without the WAVs,
//!   the materialised live run becomes current with a note in its
//!   `engine_info`. The live run goes when a normal post-pass would delete it.
//! - A meeting with its registered `playback.flac` (a post-pass that got as
//!   far as registering it), or with the marker of a run from the stored
//!   audio ([`super::rerun::RERUN_MARKER`], plan 16 section 12.5 J), is
//!   finished as it is instead, whatever WAVs are beside it: the FLAC is
//!   never touched nor encoded again; `mic.wav` and `loopback.wav` go only
//!   once the FLAC has its recorded size, decodes in full and holds what
//!   they hold ([`super::rerun::flac_holds`]); the `.part` files and
//!   `mic-aec.wav` go; a transcription that has its words is shown, one that
//!   was cut short goes, and no other run; the marker goes last; the meeting
//!   is `done` (`failed` without a current run).
//! - A meeting left in either state whose WAVs are gone and whose
//!   `playback.flac` the database does not know gets both WAVs back from it
//!   first, if it is whole: after a power cut the database can be older than
//!   the files.
//! - `done` and `failed` meetings with something left ([`needs_recovery`]):
//!   such files beside the FLAC, a transcription that waits to be shown, or
//!   one whose audio could not be stored and is still the two WAVs. One try
//!   at each start; what fails stays as it is.
//! - When it cannot tell (the FLAC cannot be looked at for any reason but
//!   `NotFound`, the marker is there and the FLAC is not, the WAVs are not
//!   copies of the FLAC), recovery changes nothing but the status: the
//!   meeting is `failed`, [`RecoveredMeeting::note`] says why, and every
//!   file and run stays ([`RecoveryAction::Untouched`]).
//!
//! A meeting that cannot be recovered at all (a locked database, a damaged
//! row) does not hold up the others: [`Recovery::failed`] has it.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::Arc;

use super::postpass::{finished_run, is_shown, live_run_is_spent, show_finished};
use super::rerun::{
    discard_unfinished_post_passes, flac_holds, playback_flac, read_marker, NotHeld, RerunMarker,
    RERUN_MARKER,
};
use super::{
    live_run_of, register_wavs, submit_post_pass, LiveContext, PostPassHandle, PostPassJob,
    StopFailed,
};
use crate::audio::capture::audio_err;
use crate::audio::flac::{
    check_copies, decode_stereo_to_wavs, part_path, sync_dir, sync_file_and_dir,
};
use crate::audio::wav::repair_header;
use crate::engine::Engine;
use crate::error::{CoreError, Result};
use crate::pipeline::NOT_SHOWN;
use crate::punct::rebuild::descends_from;
use crate::settings;
use crate::store::{RunStore, StoreError};
use crate::transcript::SegmentOptions;
use crate::types::{
    AudioTrack, JobId, Meeting, MeetingId, MeetingStatus, RunId, RunStatus, Source, TranscriptRun,
};
use crate::views::MeetingSummary;

/// The note a promoted live run gets in its `engine_info` (key `recovery`).
pub const PROMOTED_NOTE: &str = "Processing after Stop was interrupted and the recorded audio is \
     gone, so the live transcript is the final one.";

/// What [`recover`] did with one meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// The post-pass was queued ([`RecoveredMeeting::post_pass`]).
    PostPassQueued,
    /// The post-pass had finished its transcript, which is shown: the meeting
    /// is done, or will be once its audio is stored
    /// ([`RecoveredMeeting::post_pass`]).
    Finished,
    /// The live run became current and final (no audio to run again).
    PromotedLive,
    /// Neither audio nor a live transcript: the meeting is `failed`.
    Failed,
    /// Recovery could not tell what the files beside the recording are, so
    /// it changed nothing but the status (`failed`); the note says why.
    Untouched,
}

/// One meeting [`recover`] picked up.
pub struct RecoveredMeeting {
    pub meeting_id: MeetingId,
    /// `recording` or `processing`; `done` or `failed` for a meeting with
    /// something left ([`needs_recovery`]).
    pub was: MeetingStatus,
    pub action: RecoveryAction,
    pub live_run: Option<RunId>,
    /// Sample frames found in each WAV (after repair; 0 when missing).
    pub mic_frames: u64,
    pub loopback_frames: u64,
    /// The queued post-pass (`None` when there was no audio to process).
    pub post_pass: Option<PostPassHandle>,
    /// For the user: why the meeting was left as it is, or what could not
    /// be deleted (the next start tries again).
    pub note: Option<String>,
}

/// What [`recover_with`] did.
#[derive(Default)]
pub struct Recovery {
    pub done: Vec<RecoveredMeeting>,
    /// Meetings that are still `recording` or `processing`, although nobody
    /// works on them: [`super::recover_stopped`] tries again.
    pub failed: Vec<StopFailed>,
}

/// Makes sure the live run has its transcript, is finished and is shown,
/// unless a copy of it is (Restore, a punctuation rebuild). For a meeting
/// without a finished transcription: that is never replaced by the live run.
fn settle_live_run(store: &dyn RunStore, meeting: MeetingId, run: RunId) -> Result<()> {
    match store.materialise_live_run(run, &SegmentOptions::default()) {
        Ok(()) | Err(StoreError::Conflict(_)) => {}
        Err(e) => return Err(e.into()),
    }
    if store.get_run(run)?.status == RunStatus::Running {
        store.finish_run(run, RunStatus::Done)?;
    }
    let copy = store
        .get_meeting(meeting)?
        .current_run
        .is_some_and(|c| c.id != run && descends_from(store, &c, run));
    if !copy {
        store.set_current_run(meeting, run)?;
    }
    Ok(())
}

fn post_pass_job(
    ctx: &LiveContext,
    meeting: &Meeting,
    live_run: RunId,
    folder: std::path::PathBuf,
    transcribe: bool,
) -> Result<PostPassJob> {
    let stored = settings::effective(&*ctx.store)?;
    Ok(PostPassJob {
        job_id: JobId::new(),
        meeting: meeting.id,
        live_run,
        data_root: ctx.data_root.clone(),
        folder,
        language: meeting.language.clone(),
        diarize_mic: meeting.diarize_mic,
        transcribe,
        keep_live_runs: settings::get_bool(&stored, settings::KEEP_LIVE_RUNS),
        segment: SegmentOptions::default(),
        punct: ctx.punct.clone(),
        from_flac: false,
    })
}

/// Whether [`recover`] has something to do for `m`: a live meeting still
/// `recording` or `processing`, or a `done` or `failed` one with something
/// left: files of an interrupted post-pass beside its recording (the marker of
/// a run from the FLAC, or `mic.wav` / `loopback.wav` beside its registered
/// `playback.flac`), a finished transcription that waits to be shown, or one
/// whose audio is still the two WAVs. What cannot be looked at counts as
/// nothing to do here.
pub fn needs_recovery(store: &dyn RunStore, data_root: &Path, m: &MeetingSummary) -> bool {
    if m.source != Source::Live {
        return false;
    }
    match m.status {
        MeetingStatus::Recording | MeetingStatus::Processing => true,
        MeetingStatus::Done | MeetingStatus::Failed => {
            let folder = data_root.join("audio").join(&m.uid);
            let there = |f: &str| std::fs::symlink_metadata(folder.join(f)).is_ok();
            let [mic, lb] = WAVS.map(there);
            let flac = || playback_flac(store, data_root, m.id, &folder.join("playback.flac"));
            there(RERUN_MARKER)
                || ((mic || lb)
                    && match flac() {
                        Ok(Some(_)) => true,
                        Ok(None) => {
                            mic && lb && finished_run(store, m.id).is_ok_and(|r| r.is_some())
                        }
                        Err(_) => false,
                    })
                || waits(store, m.id).unwrap_or(false)
        }
    }
}

/// The recorded channels.
const WAVS: [&str; 2] = ["mic.wav", "loopback.wav"];

/// Whether `meeting` has a transcription that waits to be shown, or one that
/// could not even be marked as done.
fn waits(store: &dyn RunStore, meeting: MeetingId) -> Result<bool> {
    let is_open = |run: TranscriptRun| run.status == RunStatus::Running;
    Ok(store.pending_run(meeting)?.is_some() || finished_run(store, meeting)?.is_some_and(is_open))
}

/// Finishes every live meeting a crash left in `recording` or `processing`,
/// and what an interrupted post-pass left of a finished one (see the module
/// docs). Never call it while a [`super::Recorder`] runs or a post-pass is
/// queued. The post-passes run on the context's file engine, whatever the
/// meetings' languages: [`recover_with`] picks one for each.
pub fn recover(ctx: &LiveContext) -> Result<Vec<RecoveredMeeting>> {
    Ok(recover_with(ctx, &|_| Arc::clone(&ctx.file_engine))?.done)
}

/// [`recover`], each post-pass on the engine `engine_for` gives for its
/// meeting's language. Without a model for one it gives an engine that says
/// so ([`crate::engine::Unavailable`]): the meeting is recovered all the
/// same, and its post-pass fails and can be run again.
///
/// A meeting that cannot be recovered does not hold up the next one.
pub fn recover_with(
    ctx: &LiveContext,
    engine_for: &dyn Fn(&str) -> Arc<dyn Engine>,
) -> Result<Recovery> {
    let store: &dyn RunStore = &*ctx.store;
    let one = |m: &MeetingSummary| -> Result<Option<RecoveredMeeting>> {
        let language = store.get_meeting(m.id)?.meeting.language;
        let ctx = LiveContext {
            file_engine: engine_for(&language),
            ..ctx.clone()
        };
        match m.status {
            MeetingStatus::Recording => recover_recording(&ctx, m.id).map(Some),
            MeetingStatus::Processing => recover_processing(&ctx, m.id).map(Some),
            MeetingStatus::Done | MeetingStatus::Failed => recover_finished(&ctx, m.id),
        }
    };
    // A panic ends only the meeting it happens in.
    let tried = |m: &MeetingSummary| {
        let recovered = || match needs_recovery(store, &ctx.data_root, m) {
            true => one(m),
            false => Ok(None),
        };
        catch_unwind(AssertUnwindSafe(recovered)).unwrap_or_else(|_| {
            let why = "recovering it ended unexpectedly (the log says more)";
            Err(CoreError::Engine(why.into()))
        })
    };
    let mut out = Recovery::default();
    for m in store.list_meetings()? {
        match tried(&m) {
            Ok(done) => out.done.extend(done),
            Err(e) => {
                log::error!("meeting {} ({}) is not recovered: {e}", m.id, m.status);
                // A finished one can be used as it is; the next start tries
                // again.
                if matches!(
                    m.status,
                    MeetingStatus::Recording | MeetingStatus::Processing
                ) {
                    out.failed.push(StopFailed::new(m.id, e));
                }
            }
        }
    }
    Ok(out)
}

/// What Retry does before it asks the engine: shows the transcription of
/// `meeting` that is finished and waits, and does what is left of its audio
/// work. `None`: there is none, or it cannot be shown now either, or the
/// meeting is busy.
pub fn finish_waiting(ctx: &LiveContext, meeting: MeetingId) -> Result<Option<RecoveredMeeting>> {
    let store: &dyn RunStore = &*ctx.store;
    let m = store.get_meeting(meeting)?.meeting;
    let Some(run) = finished_run(store, meeting)?.filter(|_| is_idle(&m)) else {
        return Ok(None);
    };
    if is_shown(store, meeting, &run)? || !show_finished(store, meeting, &run)? {
        return Ok(None);
    }
    match beside_flac(store, &ctx.data_root, meeting, m.status)? {
        Some(done) => Ok(Some(done)),
        None => finish_audio(ctx, &m, true),
    }
}

fn is_idle(m: &Meeting) -> bool {
    matches!(m.status, MeetingStatus::Done | MeetingStatus::Failed)
}

/// A meeting that is done or failed and has something left
/// ([`needs_recovery`]). `None`: nothing could be done about it now.
fn recover_finished(ctx: &LiveContext, id: MeetingId) -> Result<Option<RecoveredMeeting>> {
    let store: &dyn RunStore = &*ctx.store;
    let m = store.get_meeting(id)?.meeting;
    if !is_idle(&m) {
        // It is processed again meanwhile.
        return Ok(None);
    }
    let folder = ctx.data_root.join("audio").join(&m.uid);
    audio_in_reach(&folder)?;
    let there = |f: &str| std::fs::symlink_metadata(folder.join(f)).is_ok();
    if there(RERUN_MARKER) || WAVS.into_iter().any(there) {
        if let Some(done) = beside_flac(store, &ctx.data_root, id, m.status)? {
            return Ok(Some(done));
        }
    }
    let Some(run) = finished_run(store, id)? else {
        return Ok(None);
    };
    let is_new = !is_shown(store, id, &run)? && show_finished(store, id, &run)?;
    finish_audio(ctx, &m, is_new)
}

/// Queues the audio work of a finished transcription whose WAVs are the
/// recording, without the engine. `None`: they are gone, and nothing else
/// `is_new` about the meeting.
fn finish_audio(ctx: &LiveContext, m: &Meeting, is_new: bool) -> Result<Option<RecoveredMeeting>> {
    let store: &dyn RunStore = &*ctx.store;
    let folder = ctx.data_root.join("audio").join(&m.uid);
    let [mic_frames, loopback_frames] = WAVS.map(|f| wav_frames(&folder.join(f)));
    let live_run = live_run_of(&store.list_runs(m.id)?).map(|r| r.id);
    let mut r = RecoveredMeeting {
        meeting_id: m.id,
        was: m.status,
        action: RecoveryAction::Finished,
        live_run,
        mic_frames,
        loopback_frames,
        post_pass: None,
        note: None,
    };
    match live_run {
        Some(run) if mic_frames > 0 && loopback_frames > 0 => {
            let duration_ms = duration_ms(m, mic_frames.max(loopback_frames));
            register_wavs(store, m.id, &ctx.data_root, &folder, duration_ms)?;
            let job = post_pass_job(ctx, m, run, folder, false)?;
            // Last: an error above leaves the meeting as it was.
            store.set_meeting_status(m.id, MeetingStatus::Processing)?;
            r.post_pass = Some(submit_post_pass(ctx, job, true));
        }
        _ if !is_new => return Ok(None),
        _ => store.set_meeting_status(m.id, MeetingStatus::Done)?,
    }
    Ok(Some(r))
}

/// An error while another program holds one of the WAVs, a backup or a virus
/// scanner. They would be taken for gone, and the live transcript would become
/// the final one.
fn audio_in_reach(folder: &Path) -> Result<()> {
    for wav in WAVS {
        let mut options = OpenOptions::new();
        match options.read(true).write(true).open(folder.join(wav)) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(audio_err(format!("cannot open {wav}: {e}")));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Decodes both WAVs again from a `playback.flac` that the database of a
/// meeting that is not finished does not know, if they are gone. After a power
/// cut the database can be older than the files, and that FLAC is then all there
/// is of the audio. Nothing is done unless it is whole: it decodes in full and
/// to its MD5, which the encoder writes last.
///
/// The WAVs get their names once both are on the disk. One alone comes from a
/// start that ended between the two, and is replaced if the FLAC holds it.
fn bring_back_wavs(ctx: &LiveContext, id: MeetingId, folder: &Path) -> Result<()> {
    let wavs = WAVS.map(|f| folder.join(f));
    let there = wavs.each_ref().map(|w| w.exists().then_some(w));
    let flac = folder.join("playback.flac");
    if there.iter().all(Option::is_some)
        || playback_flac(&*ctx.store, &ctx.data_root, id, &flac)?.is_some()
        || !flac.exists()
    {
        return Ok(());
    }
    if let Err(e) = std::fs::File::open(&flac) {
        return Err(audio_err(format!("cannot open playback.flac: {e}")));
    }
    if let Err(e) = check_copies(&flac, there) {
        log::warn!("recovery: meeting {id}: an unknown playback.flac is left alone: {e}");
        return Ok(());
    }
    let parts = wavs.each_ref().map(|w| part_path(w));
    for p in parts.iter().flat_map(|p| [p.clone(), part_path(p)]) {
        let _ = std::fs::remove_file(p);
    }
    // It is whole, so what fails now is the disk: another try.
    let got = decode_stereo_to_wavs(&flac, &parts[0], &parts[1], None, &|_, _| {})?;
    if !got.verified {
        for p in &parts {
            let _ = std::fs::remove_file(p);
        }
        log::warn!("recovery: meeting {id}: an unknown playback.flac has no MD5 and is left alone");
        return Ok(());
    }
    for p in &parts {
        sync_file_and_dir(p)?;
    }
    for (part, wav) in parts.iter().zip(&wavs) {
        std::fs::rename(part, wav)?;
    }
    sync_dir(Some(folder));
    log::warn!(
        "recovery: meeting {id}: the database did not know its playback.flac; both WAVs come from it ({} frames)",
        got.frames
    );
    Ok(())
}

/// Sample frames of a WAV once its header is repaired; 0 without the file.
fn wav_frames(p: &Path) -> u64 {
    match p.is_file() {
        true => repair_header(p).map_or(0, |r| r.frames),
        false => 0,
    }
}

fn duration_ms(m: &Meeting, frames: u64) -> i64 {
    m.duration_ms.unwrap_or((frames * 1_000 / 16_000) as i64)
}

/// A meeting whose recorder died, or could not finish it at Stop
/// ([`super::recover_stopped`]).
pub(super) fn recover_recording(ctx: &LiveContext, id: MeetingId) -> Result<RecoveredMeeting> {
    let store: &dyn RunStore = &*ctx.store;
    let meeting = store.get_meeting(id)?.meeting;
    let folder = ctx.data_root.join("audio").join(&meeting.uid);
    audio_in_reach(&folder)?;
    bring_back_wavs(ctx, id, &folder)?;
    let [mic_frames, loopback_frames] = WAVS.map(|f| wav_frames(&folder.join(f)));
    let live = live_run_of(&store.list_runs(id)?).map(|r| r.id);
    if let Some(run) = live {
        settle_live_run(store, id, run)?;
    }
    let frames = mic_frames.max(loopback_frames);
    let duration_ms = (frames * 1_000 / 16_000) as i64;
    store.finish_meeting(id, meeting.started_at + duration_ms, duration_ms)?;
    let mut r = RecoveredMeeting {
        meeting_id: id,
        was: MeetingStatus::Recording,
        action: RecoveryAction::Failed,
        live_run: live,
        mic_frames,
        loopback_frames,
        post_pass: None,
        note: None,
    };
    match live {
        Some(run) if mic_frames > 0 && loopback_frames > 0 => {
            store.set_meeting_status(id, MeetingStatus::Processing)?;
            register_wavs(store, id, &ctx.data_root, &folder, duration_ms)?;
            let job = post_pass_job(ctx, &meeting, run, folder, true)?;
            r.post_pass = Some(submit_post_pass(ctx, job, true));
            r.action = RecoveryAction::PostPassQueued;
        }
        // Nothing to run again: keep whatever transcript there is.
        Some(_) => {
            store.set_meeting_status(id, MeetingStatus::Done)?;
            r.action = RecoveryAction::PromotedLive;
        }
        None => store.set_meeting_status(id, MeetingStatus::Failed)?,
    }
    Ok(r)
}

/// A meeting whose post-pass was queued or running or could not store its
/// result, or whose Stop failed before it queued one. A transcription that is
/// finished is shown and kept, and the engine is not asked again.
pub(super) fn recover_processing(ctx: &LiveContext, id: MeetingId) -> Result<RecoveredMeeting> {
    let store: &dyn RunStore = &*ctx.store;
    let meeting = store.get_meeting(id)?.meeting;
    let folder = ctx.data_root.join("audio").join(&meeting.uid);
    audio_in_reach(&folder)?;
    if let Some(r) = beside_flac(store, &ctx.data_root, id, MeetingStatus::Processing)? {
        return Ok(r);
    }
    bring_back_wavs(ctx, id, &folder)?;
    let [mic_frames, loopback_frames] = WAVS.map(|f| wav_frames(&folder.join(f)));
    let live = live_run_of(&store.list_runs(id)?).map(|r| r.id);
    let mut r = RecoveredMeeting {
        meeting_id: id,
        was: MeetingStatus::Processing,
        action: RecoveryAction::Failed,
        live_run: live,
        mic_frames,
        loopback_frames,
        post_pass: None,
        note: None,
    };
    if let Some(run) = live {
        discard_unfinished_post_passes(store, id, run)?;
    }
    let made = finished_run(store, id)?;
    if let Some(run) = &made {
        if !show_finished(store, id, run)? {
            r.note = Some(NOT_SHOWN.into());
        }
    }
    match (live, made) {
        // The WAVs are the recording (no registered FLAC, no marker: see
        // `beside_flac`).
        (Some(run), made) if mic_frames > 0 && loopback_frames > 0 => {
            let transcribe = made.is_none();
            if transcribe {
                settle_live_run(store, id, run)?;
            }
            let duration_ms = duration_ms(&meeting, mic_frames.max(loopback_frames));
            register_wavs(store, id, &ctx.data_root, &folder, duration_ms)?;
            let job = post_pass_job(ctx, &meeting, run, folder, transcribe)?;
            // It is that already. But a job that could not store what it makes
            // is not worth its time, and an error here is tried again.
            store.set_meeting_status(id, MeetingStatus::Processing)?;
            r.post_pass = Some(submit_post_pass(ctx, job, true));
            r.action = match transcribe {
                true => RecoveryAction::PostPassQueued,
                false => RecoveryAction::Finished,
            };
        }
        (live, Some(made)) => {
            // The post-pass wrote its run and deleted the WAVs; only the
            // bookkeeping after that was lost. The live run goes as after a
            // normal post-pass.
            if let Some(run) = live {
                let stored = settings::effective(store)?;
                if !settings::get_bool(&stored, settings::KEEP_LIVE_RUNS)
                    && live_run_is_spent(store, run, &made)?
                {
                    store.delete_run(run)?;
                }
            }
            store.set_meeting_status(id, MeetingStatus::Done)?;
            r.action = RecoveryAction::Finished;
        }
        (Some(run), None) => {
            settle_live_run(store, id, run)?;
            let mut info = store.get_run(run)?.engine_info;
            if !info.is_object() {
                info = serde_json::json!({});
            }
            info["recovery"] = serde_json::json!(PROMOTED_NOTE);
            store.set_run_engine_info(run, info)?;
            store.set_meeting_status(id, MeetingStatus::Done)?;
            r.action = RecoveryAction::PromotedLive;
        }
        (None, None) => store.set_meeting_status(id, MeetingStatus::Failed)?,
    }
    Ok(r)
}

/// A meeting whose audio is its registered `playback.flac`, or that a run
/// from it marked: finished as it is ([`finish_beside_flac`]), or left
/// untouched when recovery cannot tell (see the module docs). `None`: no
/// marker and no registered FLAC (`NotFound`), the WAVs are the recording.
fn beside_flac(
    store: &dyn RunStore,
    data_root: &Path,
    id: MeetingId,
    was: MeetingStatus,
) -> Result<Option<RecoveredMeeting>> {
    let meeting = store.get_meeting(id)?.meeting;
    let folder = data_root.join("audio").join(&meeting.uid);
    let flac = folder.join("playback.flac");
    let marker = match read_marker(&folder) {
        Ok(m) => m,
        Err(e) => {
            return untouched(
                store,
                id,
                was,
                format!(
                    "{RERUN_MARKER} beside the recording cannot be read ({e}), so recovery \
                     cannot tell what the files beside it are and changed nothing."
                ),
            )
            .map(Some)
        }
    };
    let track = match playback_flac(store, data_root, id, &flac) {
        Ok(Some(t)) => t,
        Ok(None) if marker.is_some() => {
            return untouched(
                store,
                id,
                was,
                format!(
                    "playback.flac is not in the meeting's folder ({}) or not registered, and an \
                     interrupted Process again left the files it decoded from it there. Nothing \
                     was deleted. Put playback.flac back and restart Diarist; if it is lost, \
                     Retry makes the final transcript from the two WAVs (copies of it, once both are \
                     there) and stores them again.",
                    folder.display()
                ),
            )
            .map(Some)
        }
        Ok(None) => return Ok(None),
        Err(e) => return untouched(store, id, was, flac_out_of_reach(&e.to_string())).map(Some),
    };
    finish_beside_flac(store, id, was, &folder, &flac, &track, marker).map(Some)
}

/// The note for a registered FLAC that cannot be looked at or read now.
fn flac_out_of_reach(e: &str) -> String {
    format!(
        "{e}. It is this meeting's only copy of the audio, so recovery changed nothing: the \
         transcripts, playback.flac and the files beside it are as they were. Once it can be \
         read again, restart Diarist."
    )
}

/// Changes nothing but the status: `failed`, with why.
fn untouched(
    store: &dyn RunStore,
    id: MeetingId,
    was: MeetingStatus,
    note: String,
) -> Result<RecoveredMeeting> {
    store.set_meeting_status(id, MeetingStatus::Failed)?;
    log::warn!("recovery: meeting {id} left as it is (failed): {note}");
    Ok(RecoveredMeeting {
        meeting_id: id,
        was,
        action: RecoveryAction::Untouched,
        live_run: live_run_of(&store.list_runs(id)?).map(|r| r.id),
        mic_frames: 0,
        loopback_frames: 0,
        post_pass: None,
        note: Some(note),
    })
}

/// The files beside a registered `playback.flac` (see the module docs):
/// the WAVs go only as copies of it, never the FLAC; a transcription that is
/// finished is shown; the marked run and any other `post_pass` run go if they
/// were cut short, no other run; the meeting is `done` (`failed` without any
/// run to show).
fn finish_beside_flac(
    store: &dyn RunStore,
    id: MeetingId,
    was: MeetingStatus,
    folder: &Path,
    flac: &Path,
    track: &AudioTrack,
    marker: Option<RerunMarker>,
) -> Result<RecoveredMeeting> {
    let (mic, lb) = (folder.join("mic.wav"), folder.join("loopback.wav"));
    let mut wavs: [Option<&Path>; 2] = [None, None];
    for (slot, p) in wavs.iter_mut().zip([&mic, &lb]) {
        match std::fs::symlink_metadata(p) {
            Ok(_) => *slot = Some(p.as_path()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return untouched(
                    store,
                    id,
                    was,
                    format!(
                        "{} cannot be looked at ({e}), so recovery changed nothing.",
                        p.display()
                    ),
                )
            }
        }
    }
    let has_wavs = wavs != [None, None];
    // As after a post-pass they go once a power cut cannot cost what the
    // database has instead.
    let flushed = if has_wavs { store.flush() } else { Ok(()) };
    // Comparing them takes seconds for an hour of audio. A meeting that is done
    // does without while they have to stay, or every start would take them.
    if has_wavs && (flushed.is_ok() || was != MeetingStatus::Done) {
        match flac_holds(flac, track, wavs) {
            Ok(()) => {}
            Err(NotHeld::Unreadable(e)) => {
                return untouched(store, id, was, flac_out_of_reach(&e));
            }
            Err(NotHeld::Differs(why)) => {
                return untouched(
                    store,
                    id,
                    was,
                    format!(
                        "The WAVs beside playback.flac could not be matched to it ({why}), so \
                         recovery deleted nothing: the transcripts, playback.flac and the WAVs \
                         are as they were. Keep whichever holds the recording and move the rest \
                         out of {}.",
                        folder.display()
                    ),
                );
            }
        }
    }
    let mut stuck = Vec::new();
    let mut copies = vec![mic.clone(), lb.clone()];
    if let Err(e) = flushed {
        stuck.push(format!("mic.wav and loopback.wav ({e})"));
        copies.clear();
    }
    copies.extend([
        part_path(&mic),
        part_path(&lb),
        folder.join(super::postpass::MIC_AEC_WAV),
        // A marker rewrite the crash cut short.
        folder.join(format!("{RERUN_MARKER}.tmp")),
    ]);
    for p in copies {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => stuck.push(format!("{} ({e})", p.display())),
        }
    }
    for t in store.list_audio_tracks(id)? {
        if t.format == crate::types::AudioFormat::Wav
            && matches!(
                t.channel,
                crate::types::TrackChannel::Mic | crate::types::TrackChannel::Loopback
            )
        {
            store.delete_audio_track(t.id)?;
        }
    }
    let waits = match finished_run(store, id)? {
        Some(run) => !show_finished(store, id, &run)?,
        None => false,
    };
    let is_shown = store.get_meeting(id)?.current_run.is_some();
    // Any that was cut short, that of the run from the FLAC among them.
    let live = live_run_of(&store.list_runs(id)?).map(|r| r.id);
    discard_unfinished_post_passes(store, id, live.unwrap_or(RunId(0)))?;
    if marker.is_some() && stuck.is_empty() {
        match std::fs::remove_file(folder.join(RERUN_MARKER)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => stuck.push(format!("{RERUN_MARKER} ({e})")),
        }
    }
    let (status, action) = if is_shown {
        (MeetingStatus::Done, RecoveryAction::Finished)
    } else {
        (MeetingStatus::Failed, RecoveryAction::Failed)
    };
    store.set_meeting_status(id, status)?;
    let mut notes = Vec::new();
    if waits {
        notes.push(NOT_SHOWN.to_owned());
    }
    if !stuck.is_empty() {
        notes.push(format!(
            "Could not delete {}; the next start tries again.",
            stuck.join(", ")
        ));
    }
    let note = (!notes.is_empty()).then(|| notes.join(" "));
    log::info!(
        "recovery: meeting {id} keeps its playback.flac and its current run; the files beside it went{}",
        note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default()
    );
    Ok(RecoveredMeeting {
        meeting_id: id,
        was,
        action,
        live_run: live,
        mic_frames: 0,
        loopback_frames: 0,
        post_pass: None,
        note,
    })
}
