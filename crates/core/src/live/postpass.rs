//! The canonical post-pass of a live meeting (`docs/01`, "Live flow" step 4).
//!
//! Runs as a [`crate::pipeline::JobQueue`] job after Stop (or after crash
//! recovery): the file engine over `loopback.wav` (diarized) and `mic.wav`
//! (speaker `me`, diarized only with `diarize_mic`), word times mapped from
//! channel time to meeting time through the clock anchors, each channel
//! segmented on its own and the segments ordered by start time
//! ([`build_transcript_channels`]) into a `post_pass` run, which is then shown
//! with the names and corrections ([`RunStore::complete_run`]). Then the audio
//! work: the stereo `playback.flac` (left mic, right loopback) encoded and
//! registered, the WAVs deleted, and the live run deleted unless
//! `keep_live_runs`, or somebody still needs it ([`live_run_is_spent`]). With
//! `transcribe = false` (`post_pass_mode = on_issues` and a clean
//! recording) the live run is promoted instead and only the audio work runs.
//!
//! From the moment its words are stored the new run is finished, whatever fails
//! after it: it is never deleted, made again or called failed. If it cannot be
//! shown it waits ([`RunStore::pending_run`]), and the rest goes on; if the
//! audio cannot be stored, the WAVs stay. [`PostPassReport::note`] says so, and
//! the next start does what is left ([`super::recover`]).
//!
//! Words that come back mostly unknown-token markers fail the post-pass
//! before anything is stored ([`CoreError::UnknownTokens`]): the live run
//! and the WAVs stay, so it can run again.
//!
//! Punctuation (plan 16 section 3.2), with the job's [`PunctSource`]: after
//! the echo step and the unknown-token check, before segmentation, both
//! channels are punctuated, each as its own stream
//! ([`crate::punct::punctuate_loaded`]); the report is the run's
//! `engine_info.punctuation`, and `echo_dropped` keeps the raw words. With
//! `transcribe = false` and a punctuator that
//! changes the text of at least one word, the live run is not promoted as
//! it is: a `post_pass` run is built from the words the models heard (each
//! under the speaker row of its own segment, `punct::rebuild::source_run`),
//! punctuated, with `promoted_live`, the live run's `engine_info.echo` and
//! `echo_dropped`; it is shown and the live run goes as after a transcribing
//! post-pass. Without a punctuator (or
//! `off`), or when no word changed (a language the model does not cover, a
//! failure, nothing to mark), the live run is promoted as before.
//!
//! Repeated-token loops (plan 16 section 12.3, [`loops`]): both channels
//! are collapsed after the echo step and the unknown-token check (which see
//! the raw words) and before punctuation, behind `transcript.collapse_loops`;
//! the counts are the run's `engine_info.loops`. The removed words of a
//! transcribing post-pass survive in the file engine's words JSON in the
//! meeting folder. The promoted live run is collapsed too: a loop it holds
//! builds the inline `post_pass` run above even without a punctuator, and
//! then the live run stays, whatever `keep_live_runs` says, because it is
//! the only place the removed words survive (the live engine writes no
//! words JSON; a re-run needs it too). Crash recovery keeps it as well
//! ([`promotion_collapsed`]).
//!
//! Echo (plan 15; nothing with `echo.mode = off`), on a thread of its own
//! while the loopback is transcribed ([`prepare_echo`]):
//! [`EchoProfile::scan`] judges the WAVs in 2 s blocks (always rescanned:
//! crash recovery and re-runs have no live monitor). When it found coupling
//! with an echo return loss under [`AEC_ERL_BELOW_DB`] (the AGCs' gain
//! tracks taken out, when the recording has them), or the mode is `always`,
//! Diarist's echo canceller ([`crate::audio::aec::offline`], chunk B2a)
//! runs over `mic.wav` with `loopback.wav` as the reference (its AGC
//! replayed backwards from `loopback.gain` when there is one) into a
//! temporary [`MIC_AEC_WAV`], which is transcribed instead of `mic.wav` and
//! deleted after the echo step. Then the layered gate
//! ([`crate::audio::echo::layers`], plan 15 section 9) drops the mic words
//! that are the far end's before segmentation: text matching against the
//! loopback's words and the near-end level (on what was transcribed) on
//! every recording, once the text matches show echo; the canceller's
//! attenuation of each word where it ran; the correlation, scored against
//! the raw `mic.wav` (the cancelled mic no longer correlates with the
//! loopback), when the profile found coupling, a canceller ran (here, or
//! `aec` in the live run's `engine_info.echo`) or the mode is `always`,
//! with a band of its own after the canceller ([`band_after_canceller`]).
//! Where the canceller ran here, the transfer gate
//! ([`crate::audio::echo::transfer`], plan 15 section 9.2) also decides on
//! the raw mic's words, which the speech model heard cleanly: the live
//! run's mic words ([`live_mic_words`]; crash recovery and re-runs keep
//! the live run until the post-pass is done), or, when it has none, one
//! more pass of the file engine over `mic.wav` (undiarized, its progress
//! the last quarter of the bar); the layered gate with the raw band on
//! them, against the raw mic, and its echo decisions carried over to the
//! cancelled words they overlap (reason `transfer`). A raw transcription
//! that fails leaves the post-canceller layers alone (`transfer.error`).
//! The loopback is never touched. The counts and parameters go to
//! `engine_info.echo` (with the canceller's `erle_db`, `aec_wall_s`,
//! `aec_wait_s` and `gain_track`, the gate's `band`, `layers` and
//! `floor_db` / `owner_db`, the transfer's `transfer`: its raw `source`,
//! counts per guard and the raw gate's), the dropped words with their
//! reason to the run's `echo_dropped` (for Restore), one count-only log
//! line. A recording whose echo handling the user turned off while it
//! ran (`user_off` in the live run's `engine_info.echo`) is scanned but
//! neither cancelled nor gated: the counts are written with mode
//! [`super::ECHO_OFF_FOR_RECORDING`], and there is no `echo_dropped`. The
//! echo step never fails the post-pass: on an error (an unreadable WAV) the
//! mic stays ungated, `engine_info.echo` is `{"error": "<message>"}` and the
//! error is logged; a canceller that fails leaves the raw mic to be
//! transcribed and gated, with `aec_error` in `engine_info.echo`.
//!
//! Run again from the stored audio ([`PostPassJob::from_flac`], plan 16
//! section 12.5 J): the job first writes its marker and decodes the
//! registered `playback.flac` into the two WAVs
//! ([`crate::audio::flac::decode_stereo_to_wavs`]: `.part` files first,
//! never over WAVs that are there, each channel cut back to its stored
//! length), then runs as above, and never encodes, moves or deletes the
//! FLAC or touches its row. Every step that can fail comes before its run
//! is made, and no earlier run is deleted (the live run neither);
//! the decoded WAVs go when the job ends, whatever happens, then the
//! marker ([`super::rerun`]). No post-pass encodes over a registered
//! `playback.flac`, and WAVs beside one go only once it is seen to hold
//! them. A post-pass that fails deletes the run it made, unless its words
//! are stored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use crate::audio::aec::offline::{cancel_wavs, OfflineOptions, OfflineReport};
use crate::audio::clock::{channel_anchors, origin_from_anchors, ClockMap};
use crate::audio::echo::layers::{self, GateWord, LayerOptions};
use crate::audio::echo::presence::{floor_sources, presence_sources, Presence};
use crate::audio::echo::text::{norm, FarIndex, TextWindow};
use crate::audio::echo::transfer;
use crate::audio::echo::{
    score_sources, ClockPair, EchoMode, EchoProfile, GateBand, GatePad, PcmSource, WavSamples,
    WordScore, ACTIVE_DBFS,
};
use crate::audio::flac::{encode_stereo, part_path, sync_dir};
use crate::audio::gain_track::{self, GainTrack};
use crate::engine::{DiarPreset, Engine, EngineEvent, EngineWord, ErrorCode, FileJob};
use crate::error::{CoreError, Result};
use crate::models::languages;
use crate::pipeline::{complete, insist, CancelToken, NOT_SHOWN};
use crate::punct::rebuild::{descends_from, is_copy, rebuild_transcript, source_run, texts_of};
use crate::punct::{punctuate_loaded, PunctSource, RunLanguage};
use crate::settings;
use crate::store::{
    Activation, Completion, Expect, NewAudioTrack, NewTranscript, Operation, RunStore, StoreError,
    StoreResult, SwitchReport,
};
use crate::transcript::{
    build_transcript_channels, loops, words_from_engine, SegmentOptions, TranscriptWord, ME_LABEL,
    UNKNOWN_LABEL,
};
use crate::types::{
    AudioFormat, Channel, EchoDroppedWord, JobId, LiveUtterance, MeetingId, MeetingStatus, RunId,
    RunKind, RunStatus, TrackChannel, TranscriptRun,
};
use crate::views::{JobEvent, JobStage};

/// One post-pass to run.
#[derive(Debug, Clone)]
pub struct PostPassJob {
    pub job_id: JobId,
    pub meeting: MeetingId,
    pub live_run: RunId,
    /// The data root (tracks are stored relative to it).
    pub data_root: PathBuf,
    /// `audio/<uid>` under the data root.
    pub folder: PathBuf,
    pub language: String,
    pub diarize_mic: bool,
    /// Run the engine (false: promote the live run, audio work only).
    pub transcribe: bool,
    pub keep_live_runs: bool,
    pub segment: SegmentOptions,
    /// Where the punctuator comes from (the context's data paths).
    pub punct: PunctSource,
    /// Run again from the stored audio (plan 16 section 12.5 J,
    /// [`super::rerun_post_pass`]): the WAVs are decoded from the meeting's
    /// registered `playback.flac` when the job starts and deleted when it
    /// ends, whatever happens; the FLAC and its track row are never touched
    /// and no earlier run is deleted (`keep_live_runs` aside). Needs
    /// `transcribe`.
    pub from_flac: bool,
}

impl PostPassJob {
    pub fn mic_wav(&self) -> PathBuf {
        self.folder.join("mic.wav")
    }
    pub fn loopback_wav(&self) -> PathBuf {
        self.folder.join("loopback.wav")
    }
    pub fn flac(&self) -> PathBuf {
        self.folder.join("playback.flac")
    }
    /// The canceller's output (temporary).
    pub fn mic_aec_wav(&self) -> PathBuf {
        self.folder.join(MIC_AEC_WAV)
    }
}

/// The echo canceller's output beside the WAVs, transcribed instead of
/// `mic.wav` and deleted right after (and with the WAVs).
pub const MIC_AEC_WAV: &str = "mic-aec.wav";

/// The canceller engages on a coupled recording whose echo return loss is
/// under this (dB; plan 15 section 3.3: meeting 12 has 10 to 13 dB, a leaky
/// headset 30 to 40 dB, which the gate handles alone).
pub const AEC_ERL_BELOW_DB: f32 = 20.0;

/// The gate's band over the cancelled mic's words (still scored on the raw
/// mic): keep under 0.60, drop at 0.95, in between the neighbours' median at
/// `echo.gate_threshold` + 0.20 (0.70 by default). The canceller has
/// already removed most of the echo (meeting 12: duplicates 12,260 → 681),
/// so the gate is there for its residue, while the owner's words spoken over
/// the far end, now recognised, still correlate with it in the raw mic.
/// With the 300 to 3,400 Hz correlator (round two) the owner's words over
/// continuous echo correlate higher than with the 100 Hz high-pass, and the
/// round-one band (0.40 / 0.60 / 0.80) took the spliced double-talk set's
/// word error rate from 7.6 to 9.0 percent; this band keeps it at 7.6 and
/// the FLEURS fixture's at 12.61, and leaves meeting 12 1.95 percent
/// duplicates among the kept words (docs/eval/2026-10-21-echo-round2.md).
/// Not self-calibrated: every calibrated band was lower and cost the
/// owner's words.
pub fn band_after_canceller(threshold: f32) -> GateBand {
    GateBand {
        keep_under: 0.60,
        threshold: (threshold + 0.20).clamp(0.60, 0.95),
        drop_at: 0.95,
    }
}

/// Deletes a file when dropped (the canceller's output, whatever happens).
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A post-pass run being built: deleted when this drops unless its words are
/// stored, so a post-pass that fails leaves no run without them.
struct NewRun<'a> {
    store: &'a dyn RunStore,
    run: RunId,
    is_stored: bool,
}

impl Drop for NewRun<'_> {
    fn drop(&mut self) {
        if !self.is_stored {
            if let Err(e) = self.store.delete_run(self.run) {
                log::warn!(
                    "post-pass: cannot delete run {} it did not finish ({e})",
                    self.run
                );
            }
        }
    }
}

/// `(channel, engine label, display name)` of a run's speakers.
type Speakers = Vec<(Channel, String, Option<String>)>;

fn speakers_of(store: &dyn RunStore, run: RunId) -> Result<Speakers> {
    Ok(store
        .run_speakers(run)?
        .into_iter()
        .map(|s| (s.channel, s.engine_label, s.display_name))
        .collect())
}

/// Deletes the meeting's `mic` and `loopback` WAV track rows (the WAVs are
/// gone, or go right after).
fn delete_wav_rows(store: &dyn RunStore, meeting: MeetingId) -> Result<()> {
    for t in store.list_audio_tracks(meeting)? {
        if t.format == AudioFormat::Wav
            && matches!(t.channel, TrackChannel::Mic | TrackChannel::Loopback)
        {
            store.delete_audio_track(t.id)?;
        }
    }
    Ok(())
}

/// What a finished post-pass did.
#[derive(Debug, Clone, PartialEq)]
pub struct PostPassReport {
    pub meeting: MeetingId,
    /// The run that is shown now: the post-pass run, or the live run if that
    /// was promoted or the new one waits.
    pub current_run: RunId,
    pub promoted_live: bool,
    pub live_run_deleted: bool,
    /// `(channel, engine label, display name)` of the current run's speakers.
    pub speakers: Vec<(Channel, String, Option<String>)>,
    pub words: usize,
    /// What became of the names and corrections, once the new run is shown.
    pub switch: Option<SwitchReport>,
    /// The new transcription, if it is finished but could not be shown.
    pub waiting: Option<RunId>,
    /// What is left, for the user ([`JobEvent::Done`]).
    pub note: Option<String>,
    /// Where the playback track is; without bytes it is not stored yet.
    pub flac_path: PathBuf,
    pub flac_frames: u64,
    pub flac_bytes: u64,
    /// Both WAVs together, before they were deleted.
    pub wav_bytes: u64,
    /// Drift of each channel against QPC (diagnostics).
    pub drift_ppm: BTreeMap<String, f64>,
    pub transcribe_wall: Duration,
    pub wall: Duration,
}

fn wav_frames(p: &Path) -> Result<u64> {
    let r = hound::WavReader::open(p)
        .map_err(|e| CoreError::Decode(format!("open {}: {e}", p.display())))?;
    Ok(u64::from(r.duration()))
}

/// Runs one file job to completion; returns the latest revision of every
/// utterance's words, in order, and the languages the runtime detected.
fn transcribe(
    engine: &dyn Engine,
    job: FileJob,
    cancel: &CancelToken,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<(Vec<EngineWord>, Vec<String>)> {
    let job_id = job.job_id.clone();
    let rx = engine.transcribe_file(job)?;
    let mut utterances: BTreeMap<u32, (u32, Vec<EngineWord>)> = BTreeMap::new();
    let mut cancel_sent = false;
    let languages = loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(EngineEvent::Progress {
                done_ms, total_ms, ..
            }) => on_progress(done_ms, total_ms),
            Ok(EngineEvent::Utterance {
                utt, rev, words, ..
            }) => {
                let e = utterances.entry(utt).or_insert((rev, Vec::new()));
                if rev >= e.0 {
                    *e = (rev, words);
                }
            }
            Ok(EngineEvent::Done { stats, .. }) => break stats.languages,
            Ok(EngineEvent::Error { code, message, .. }) => {
                if cancel_sent || code == ErrorCode::Cancelled {
                    return Err(CoreError::Cancelled);
                }
                return Err(CoreError::Engine(format!("{code:?}: {message}")));
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                if cancel.is_cancelled() && !cancel_sent {
                    engine.cancel(job_id.clone());
                    cancel_sent = true;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(CoreError::Engine(
                    "engine stopped without Done or Error".into(),
                ))
            }
        }
    };
    Ok((
        utterances.into_values().flat_map(|(_, w)| w).collect(),
        languages,
    ))
}

/// Whether `run` is a transcription a post-pass finished: it is done or, if
/// not even that could be written, has its words, which are stored all at once.
/// Such a run is never deleted or made again.
pub(super) fn is_finished(store: &dyn RunStore, run: &TranscriptRun) -> Result<bool> {
    Ok(run.kind == RunKind::PostPass
        && !is_copy(&run.engine_info)
        && match run.status {
            RunStatus::Done => true,
            RunStatus::Running => !store.run_segments(run.id)?.is_empty(),
            _ => false,
        })
}

/// The newest finished transcription of `meeting`, on screen or not.
pub(super) fn finished_run(
    store: &dyn RunStore,
    meeting: MeetingId,
) -> Result<Option<TranscriptRun>> {
    for run in store.list_runs(meeting)?.into_iter().rev() {
        if is_finished(store, &run)? {
            return Ok(Some(run));
        }
    }
    Ok(None)
}

/// Whether the meeting shows `run` or a copy made of it (Restore, a
/// punctuation rebuild).
pub(super) fn is_shown(
    store: &dyn RunStore,
    meeting: MeetingId,
    run: &TranscriptRun,
) -> Result<bool> {
    let shown = store.get_meeting(meeting)?.current_run;
    Ok(shown.is_some_and(|shown| descends_from(store, &shown, run.id)))
}

/// Shows the finished transcription `run`, unless it [`is_shown`]. Whether it
/// is now. What keeps it from that is logged; it waits then, and the next
/// start tries again. Only a locked database is an error, because the same
/// works a little later.
pub(super) fn show_finished(
    store: &dyn RunStore,
    meeting: MeetingId,
    run: &TranscriptRun,
) -> Result<bool> {
    if is_shown(store, meeting, run)? {
        return Ok(true);
    }
    // Marked as done before: it waits, or another one was shown since.
    let shown = if run.status == RunStatus::Done {
        store
            .activate(meeting, run.id, Expect::Anything)
            .map(|done| match done {
                Activation::Shown(_) => true,
                Activation::Refused(why) => {
                    log::warn!("meeting {meeting}: run {} still waits: {why:?}", run.id);
                    false
                }
            })
    } else {
        mark_and_show(store, meeting, run.id).map(|switch| switch.is_some())
    };
    match shown {
        Err(e) if !e.is_locked() => {
            log::error!("meeting {meeting}: run {} cannot be shown: {e}", run.id);
            Ok(false)
        }
        shown => Ok(shown?),
    }
}

/// Marks a stored transcription as done and shows it. `None`: it waits
/// ([`RunStore::pending_run`]).
fn mark_and_show(
    store: &dyn RunStore,
    meeting: MeetingId,
    run: RunId,
) -> StoreResult<Option<SwitchReport>> {
    match complete(store, meeting, run, Expect::Anything)? {
        Completion::Shown(switch) => {
            log::info!(
                "meeting {meeting}: run {run} is shown; {} corrections, {} to check, {} wait, {} names without a speaker, shift_ms {:?}",
                switch.applied,
                switch.check,
                switch.waiting,
                switch.unresolved,
                switch.shift_ms
            );
            Ok(Some(switch))
        }
        Completion::Pending(why) | Completion::Deleted(why) => {
            log::warn!("meeting {meeting}: run {run} is finished and waits to be shown: {why:?}");
            Ok(None)
        }
    }
}

/// Whether nobody needs the live run any more now that a post-pass has made
/// `made` of the recording: `made` does not wait, and no name is left that only
/// the live run knows, nor a word the loop collapse took.
pub(super) fn live_run_is_spent(
    store: &dyn RunStore,
    live_run: RunId,
    made: &TranscriptRun,
) -> Result<bool> {
    // Earlier versions counted the names they could not place.
    let unplaced = made.engine_info["unplaced_names"].as_u64().unwrap_or(0);
    Ok(unplaced == 0
        && !promotion_collapsed(&made.engine_info)
        && store.pending_run(made.meeting_id)?.is_none()
        && !store.needed_as_evidence(live_run)?)
}

/// A finished transcription of this post-pass or of an earlier try.
struct Final {
    run: TranscriptRun,
    is_shown: bool,
    /// What became of names and corrections, when this post-pass showed it.
    switch: Option<SwitchReport>,
}

/// Stores `transcript` as a run of its own (`info`, made by `origin`, with the
/// words the echo gate `dropped`) and shows it. `on_run` gets the run before
/// anything is written to it. This fails only as long as the words are not
/// stored; from then on the run stays, whatever happens.
fn store_transcript(
    store: &dyn RunStore,
    job: &PostPassJob,
    origin: (Operation, Option<RunId>),
    info: &serde_json::Value,
    dropped: Option<&[EchoDroppedWord]>,
    transcript: &NewTranscript,
    on_run: impl FnOnce(RunId) -> Result<()>,
) -> Result<Final> {
    let m = job.meeting;
    let run = insist(|| store.create_run(m, RunKind::PostPass, info.clone()))?;
    let mut new = NewRun {
        store,
        run: run.id,
        is_stored: false,
    };
    insist(|| store.set_run_origin(run.id, origin.0, origin.1))?;
    on_run(run.id)?;
    if let Some(dropped) = dropped {
        insist(|| store.set_echo_dropped(run.id, dropped))?;
    }
    insist(|| store.insert_transcript(run.id, transcript))?;
    // One without words that is not marked cannot be told from half a run.
    new.is_stored = !transcript.words.is_empty();
    let shown = mark_and_show(store, m, run.id);
    new.is_stored |= shown.is_ok();
    let switch = match shown {
        Err(e) if new.is_stored => {
            log::error!("meeting {m}: run {} is stored but not marked: {e}", run.id);
            None
        }
        shown => shown?,
    };
    Ok(Final {
        run,
        is_shown: switch.is_some(),
        switch,
    })
}

/// `transcribe = false`: a `post_pass` run built from the live run's words,
/// each under the speaker row of its own segment, its repeated-token loops
/// collapsed (`collapse`, plan 16 section 12.3) and punctuated with
/// `loaded`. They are the words the models heard: what the user corrected goes
/// over with the switch. `Ok(None)` when the collapse removed no word and
/// no word's text changed (no punctuator, the model did not run, or it
/// marked nothing): nothing is made and the live run is promoted as it is.
fn promote_punctuated(
    store: &dyn RunStore,
    job: &PostPassJob,
    loaded: &mut crate::punct::Loaded,
    collapse: bool,
    cancel: &CancelToken,
) -> Result<Option<Final>> {
    if loaded.is_err() && !collapse {
        return Ok(None);
    }
    let source = source_run(store, job.live_run)?;
    let mut channels = source.channels.clone();
    let before = texts_of(&channels);
    let loops = loops::collapse_channels(&mut channels, collapse);
    if loaded.is_err() && loops.words_removed == 0 {
        // No punctuator and no loop: today's promotion.
        return Ok(None);
    }
    let punctuation = punctuate_loaded(
        loaded,
        &mut channels,
        &job.segment,
        &RunLanguage::new(&job.language),
        &|| cancel.is_cancelled(),
    );
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    if loops.words_removed == 0 && texts_of(&channels) == before {
        log::info!(
            "post-pass meeting {}: punctuation changed no word of the live run ({}); it is promoted as it is",
            job.meeting,
            punctuation.reason.as_str()
        );
        return Ok(None);
    }
    let transcript = rebuild_transcript(&source, channels, &job.segment);
    let mut info = source.run.engine_info.clone();
    if !info.is_object() {
        info = serde_json::json!({});
    }
    info["promoted_live"] = serde_json::json!(job.live_run.0);
    info["live_run"] = serde_json::json!(job.live_run.0);
    info["language"] = serde_json::json!(job.language);
    info["diarize_mic"] = serde_json::json!(job.diarize_mic);
    info["segmentation"] = serde_json::json!({
        "max_gap_ms": job.segment.max_gap_ms,
        "sentence_gap_ms": job.segment.sentence_gap_ms,
        "max_words": job.segment.max_words,
    });
    info["punctuation"] = punctuation.to_json();
    info["loops"] = loops.to_json();
    let dropped = store.echo_dropped(job.live_run)?;
    let made = store_transcript(
        store,
        job,
        (Operation::PromoteLive, Some(job.live_run)),
        &info,
        dropped.as_deref(),
        &transcript,
        |_| Ok(()),
    )?;
    log::info!(
        "post-pass meeting {}: live run {} promoted as punctuated run {} ({}, {} marks; {} loops, {} words collapsed)",
        job.meeting,
        job.live_run,
        made.run.id,
        punctuation.reason.as_str(),
        punctuation.marks_added.unwrap_or(0),
        loops.runs,
        loops.words_removed
    );
    Ok(Some(made))
}

/// Whether the live run must stay because the promoted run `info` (its
/// `engine_info`) collapsed repeated-token loops: the removed words exist
/// nowhere else (the live engine writes no words JSON, and a re-run needs
/// the live run).
fn promotion_collapsed(info: &serde_json::Value) -> bool {
    info["promoted_live"].is_i64()
        && loops::LoopReport::of_engine_info(info).is_some_and(|l| l.words_removed > 0)
}

/// Maps a channel's words from channel time to meeting time and clamps
/// them to the channel's end (Nemotron's last word can end after the audio).
pub fn map_words(words: &mut [TranscriptWord], map: &ClockMap, channel_end_ms: i64) {
    let end = map.meeting_ms(channel_end_ms);
    for w in words.iter_mut() {
        let s = w.start_ms.min(channel_end_ms);
        let e = w.end_ms.clamp(s, channel_end_ms);
        w.start_ms = map.meeting_ms(s).min(end);
        w.end_ms = map.meeting_ms(e).clamp(w.start_ms, end.max(w.start_ms));
    }
}

/// What the echo step did.
pub(super) struct EchoOutcome {
    /// `engine_info.echo`: counts and parameters only.
    pub(super) summary: serde_json::Value,
    /// For the run's `echo_dropped`.
    pub(super) dropped: Vec<EchoDroppedWord>,
    pub(super) gated: bool,
    /// The count-only log line.
    log: String,
}

/// The echo step's work before the mic is transcribed ([`prepare_echo`]).
pub(super) struct EchoPrep {
    profile: Result<EchoProfile>,
    scan_s: f64,
    /// The canceller, when it engaged.
    aec: Option<AecRun>,
    /// How long the mic's transcription waited for this after the
    /// loopback's (s).
    wait_s: f64,
}

/// One run of the canceller.
struct AecRun {
    /// Its report, or why it failed.
    result: Result<OfflineReport>,
    /// The return loss the engagement rule saw (dB; `None` with
    /// `echo.mode = always` on a recording without coupling).
    erl_db: Option<f32>,
    /// The loopback's AGC was replayed from its gain track (else the
    /// post-AGC loopback was the reference).
    gain_track: bool,
    /// The mic's AGC was undone and re-applied from its gain track.
    mic_gain_track: bool,
    wall_s: f64,
}

impl EchoPrep {
    /// The canceller ran: its output is the mic to transcribe.
    pub(super) fn cancelled(&self) -> bool {
        self.aec.as_ref().is_some_and(|a| a.result.is_ok())
    }
}

/// The median AGC gain (dB) over the 2 s blocks of `lb_wav` whose level is
/// at or above the echo detector's activity threshold: what the stored
/// levels carry on top of what the speakers played, for the return loss.
fn median_gain_db(lb_wav: &Path, track: &GainTrack) -> Result<Option<f32>> {
    let mut src = WavSamples::open(lb_wav)?;
    let mut buf = Vec::with_capacity(32_000);
    let mut gains = Vec::new();
    let mut at = 0u64;
    loop {
        buf.clear();
        let n = src.pull(&mut buf, 32_000);
        if n < 32_000 {
            break;
        }
        let e: f64 = buf.iter().map(|&v| (f64::from(v) / 32_768.0).powi(2)).sum();
        if 10.0 * (e / n as f64).max(1e-20).log10() >= f64::from(ACTIVE_DBFS) {
            let vals = &track.values()[(at / 160) as usize..];
            let k = vals.len().min(200);
            if k > 0 {
                gains.push(vals[..k].iter().sum::<f32>() / k as f32);
            }
        }
        at += n as u64;
    }
    gains.sort_by(f32::total_cmp);
    Ok((!gains.is_empty()).then(|| gains[gains.len() / 2]))
}

/// The echo step before the mic is transcribed: the scan, then the
/// canceller into `aec_wav` when it engages (see the module docs).
/// `cancelled` stops the canceller (the job was cancelled, or the loopback
/// failed meanwhile).
pub(super) fn prepare_echo(
    mic: &Path,
    lb: &Path,
    aec_wav: &Path,
    clocks: Option<ClockPair>,
    mode: EchoMode,
    live: &serde_json::Value,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> EchoPrep {
    let t0 = Instant::now();
    let profile = EchoProfile::scan(mic, lb, clocks);
    let scan_s = t0.elapsed().as_secs_f64();
    let user_off = live["user_off"].as_bool().unwrap_or(false);
    let Ok(p) = &profile else {
        return EchoPrep {
            profile,
            scan_s,
            aec: None,
            wait_s: 0.0,
        };
    };
    if user_off || mode == EchoMode::Off || !(p.coupled || mode == EchoMode::Always) {
        return EchoPrep {
            profile,
            scan_s,
            aec: None,
            wait_s: 0.0,
        };
    }
    let t1 = Instant::now();
    let read_track = |wav: &Path| match GainTrack::read(&gain_track::path_for(wav)) {
        Ok(t) => t.filter(|t| t.frames() > 0),
        Err(e) => {
            log::warn!("echo canceller: {e}; the stored levels are used as they are");
            None
        }
    };
    let (lb_gain, mic_gain) = (read_track(lb), read_track(mic));
    // The return loss on the levels the speakers played and the mic heard:
    // the WAVs are after the AGCs.
    let mut erl = p.erl_db;
    if let Some(e) = erl.as_mut() {
        for (track, sign) in [(&lb_gain, -1.0f32), (&mic_gain, 1.0)] {
            if let Some(t) = track {
                match median_gain_db(lb, t) {
                    Ok(Some(g)) => *e += sign * g,
                    Ok(None) => {}
                    Err(err) => log::warn!("echo canceller: gain track levels: {err}"),
                }
            }
        }
    }
    let engage = mode == EchoMode::Always || erl.is_some_and(|e| e < AEC_ERL_BELOW_DB);
    if !engage {
        log::info!(
            "echo canceller not engaged: return loss {erl:?} dB (at or over {AEC_ERL_BELOW_DB} dB)"
        );
        return EchoPrep {
            profile,
            scan_s,
            aec: None,
            wait_s: 0.0,
        };
    }
    let hint = |t: i64| p.lag_at(t);
    let mut opts = OfflineOptions::post_pass(p.clocks.as_ref().map(|c| (&c.mic, &c.loopback)));
    opts.lag_hint = Some(&hint);
    opts.loopback_gain = lb_gain.as_ref();
    opts.mic_gain = mic_gain.as_ref();
    opts.cancelled = cancelled;
    let result = cancel_wavs(mic, lb, aec_wav, &opts);
    let aec = AecRun {
        result,
        erl_db: erl,
        gain_track: lb_gain.is_some(),
        mic_gain_track: mic_gain.is_some(),
        wall_s: t1.elapsed().as_secs_f64(),
    };
    EchoPrep {
        profile,
        scan_s,
        aec: Some(aec),
        wait_s: 0.0,
    }
}

/// The mic words of the post-pass (in time order) with the loopback's.
pub(super) struct MicWords<'a> {
    pub(super) words: &'a [TranscriptWord],
    /// The loopback's words (meeting time), for the text layer.
    pub(super) far: &'a [TranscriptWord],
    /// After the canceller: the raw mic's words for the transfer gate
    /// ([`transfer`]), or why there are none (`None`: not asked for).
    pub(super) raw: Option<std::result::Result<RawMic, String>>,
}

/// Where the transfer gate's raw-mic words came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RawSource {
    /// The live run's mic words ([`live_mic_words`]).
    Live,
    /// The file engine over `mic.wav` (the live run has no mic words, or too
    /// few: [`live_words_cover`]).
    Transcribed,
}

impl RawSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Transcribed => "transcribed",
        }
    }
}

/// The raw (uncancelled) mic's words, on meeting time, in time order.
pub(super) struct RawMic {
    pub(super) words: Vec<TranscriptWord>,
    pub(super) source: RawSource,
    /// How long getting them took (s).
    pub(super) wall_s: f64,
}

/// The live run's mic words: every word of each mic utterance's latest
/// revision, on meeting time as the live run stored them (through its own
/// clock maps, from the anchors the post-pass maps with), in time order.
/// Empty when the run or its mic words are gone.
pub(super) fn live_mic_words(store: &dyn RunStore, run: RunId) -> Vec<TranscriptWord> {
    let rows = match store.list_live_utterances(run) {
        Ok(r) => r,
        Err(e) => {
            log::info!("post-pass: no live mic words for the echo transfer ({e})");
            return Vec::new();
        }
    };
    let mut latest: BTreeMap<u32, LiveUtterance> = BTreeMap::new();
    for u in rows.into_iter().filter(|u| u.channel == Channel::Mic) {
        if latest.get(&u.utt).is_none_or(|old| u.rev >= old.rev) {
            latest.insert(u.utt, u);
        }
    }
    let mut words: Vec<TranscriptWord> = latest
        .values()
        .flat_map(|u| words_from_engine(Channel::Mic, &u.words, ME_LABEL))
        .collect();
    words.sort_by_key(|w| (w.start_ms, w.end_ms));
    words
}

/// The share of the transcribed mic's words that may have no live word near
/// them for the live words to stand for the raw mic. On meeting 16 it is 6 and
/// 14 of 366 (docs/eval/2026-10-27-live-lookahead.md); a live session that
/// lost a tenth of the mic leaves as many words without evidence. A
/// needless extra pass takes 4 s for 8 minutes of mic, 45 s for 112
/// (docs/eval/2026-10-21-echo-round2.md).
///
/// A short word on its own that the live session stamped late (the runtime
/// does so by up to 0.7 s) is out of the gate's reach and counts here too: the
/// gate would find no evidence for it in the live words either. A mic with
/// little but such words gets the pass.
const MAX_UNCOVERED: f64 = 0.1;
/// The longest a live word counts as (ms). A partial that never became final
/// has its few words spread over all the sound since it began.
const LIVE_WORD_MS: i64 = 2_000;

/// Whether the live run's mic words can stand for the raw mic in the transfer
/// gate: all but [`MAX_UNCOVERED`] of `cancelled`, the words transcribed after
/// the canceller, have one near them, as the gate looks for it
/// ([`transfer::OVERLAP_MS`]). The raw mic has the owner's words and the echo,
/// so it has words wherever the cancelled one does; live words that do not
/// are from a session that lost some (a stalled server, a crash), and the
/// gate would take the missing ones for no echo. `live` is in time order.
pub(super) fn live_words_cover(live: &[TranscriptWord], cancelled: &[TranscriptWord]) -> bool {
    let overlap = transfer::OVERLAP_MS;
    // The latest end among each word and those before it.
    let ends: Vec<i64> = live
        .iter()
        .scan(i64::MIN, |last, w| {
            *last = (*last).max(w.end_ms.clamp(w.start_ms, w.start_ms + LIVE_WORD_MS));
            Some(*last)
        })
        .collect();
    let uncovered = cancelled
        .iter()
        .filter(|c| {
            let until = c.end_ms.max(c.start_ms) + overlap;
            let n = live.partition_point(|w| w.start_ms <= until);
            n == 0 || ends[n - 1] < c.start_ms - overlap
        })
        .count();
    uncovered as f64 <= cancelled.len() as f64 * MAX_UNCOVERED
}

/// The echo step of the post-pass for the mic words (meeting time) once
/// they are transcribed: the layered gate ([`layers::gate`]) unless the user
/// turned echo handling off for the recording (`user_off` in `live`, the
/// live run's `engine_info.echo`). The text and level layers run on every
/// recording, the canceller's attenuation where it ran, the correlation
/// layer (scored on the raw mic) where the recording correlates (coupled, a
/// canceller ran here or live, or `always`). Levels are taken on `heard`,
/// what was transcribed (the canceller's output when it ran). Returns the
/// drop flag of every word.
#[allow(clippy::too_many_arguments)]
fn gate_mic(
    mic: &Path,
    heard: &Path,
    lb: &Path,
    prep: EchoPrep,
    m: &MicWords,
    mode: EchoMode,
    threshold: f32,
    live: &serde_json::Value,
) -> Result<(Vec<bool>, EchoOutcome)> {
    let t0 = Instant::now();
    let words = m.words;
    let user_off = live["user_off"].as_bool().unwrap_or(false);
    let EchoPrep {
        profile,
        scan_s,
        aec: run,
        wait_s,
    } = prep;
    let profile = profile?;
    let ran = run.as_ref().is_some_and(|a| a.result.is_ok());
    let aec = ran || live["aec"].as_bool().unwrap_or(false);
    let correlation = !user_off && profile.gates(mode, aec);
    let fixed = if ran {
        band_after_canceller(threshold)
    } else {
        GateBand::with_threshold(threshold)
    };
    let before = words.len();
    let mut dropped = Vec::new();
    let mut report = None;
    let mut transfer_info: Option<serde_json::Value> = None;
    let mut transfer_log = String::new();
    let flags = if user_off {
        vec![false; words.len()]
    } else {
        // With clock maps the words are on meeting time, the profile's
        // timeline; without them both are channel time.
        let spans_of = |ws: &[TranscriptWord]| -> Vec<(i64, i64)> {
            ws.iter()
                .map(|w| (w.start_ms * 16, w.end_ms.max(w.start_ms) * 16))
                .collect()
        };
        let spans = spans_of(words);
        let score = |spans: &[(i64, i64)]| -> Result<Vec<WordScore>> {
            Ok(if correlation {
                score_sources(
                    spans,
                    WavSamples::open(mic)?,
                    WavSamples::open(lb)?,
                    &profile,
                    GatePad::DEFAULT,
                )
            } else {
                vec![WordScore::Undefined; spans.len()]
            })
        };
        let scores = score(&spans)?;
        // The canceller's attenuation, for the transfer's level guard (and
        // the attenuation layer, off: layers module).
        let raw: Option<Box<dyn PcmSource>> = if ran {
            Some(Box::new(WavSamples::open(mic)?))
        } else {
            None
        };
        let presence = presence_sources(
            &spans,
            WavSamples::open(heard)?,
            raw,
            WavSamples::open(lb)?,
            profile.clocks.clone(),
        );
        let floor = floor_sources(
            WavSamples::open(heard)?,
            WavSamples::open(lb)?,
            profile.clocks.clone(),
        )
        .floor_db();
        // The file engine's utterance is the whole undiarized mic: the
        // utterance rule's groups are its stretches with pauses up to
        // `POCKET_GAP_MS`.
        let gate_words =
            |ws: &[TranscriptWord], scores: &[WordScore], presence: &[Option<Presence>]| {
                let groups = layers::gap_groups(ws.iter().map(|w| (w.start_ms, w.end_ms)));
                ws.iter()
                    .enumerate()
                    .map(|(i, w)| GateWord {
                        start_ms: w.start_ms,
                        end_ms: w.end_ms,
                        norm: norm(&w.text),
                        group: groups[i],
                        score: scores[i],
                        presence: presence[i],
                    })
                    .collect::<Vec<GateWord>>()
            };
        let gw = gate_words(words, &scores, &presence);
        let far = FarIndex::new(m.far.iter().map(|w| (w.start_ms, norm(&w.text))));
        let opts = LayerOptions {
            correlation,
            canceller: ran,
            fixed,
            threshold,
            window: TextWindow::DEFAULT,
            calibrate: !ran,
        };
        let r = match m.raw.as_ref().filter(|_| ran) {
            // The transfer gate (plan 15 section 9.2): the layered gate on
            // the raw mic's words with the raw band, against the raw mic,
            // transferred onto the cancelled words.
            Some(Ok(raw_mic)) => {
                let t_gate = Instant::now();
                let rw = &raw_mic.words;
                let raw_spans = spans_of(rw);
                let raw_scores = score(&raw_spans)?;
                let raw_presence = presence_sources(
                    &raw_spans,
                    WavSamples::open(mic)?,
                    None,
                    WavSamples::open(lb)?,
                    profile.clocks.clone(),
                );
                let raw_floor = floor_sources(
                    WavSamples::open(mic)?,
                    WavSamples::open(lb)?,
                    profile.clocks.clone(),
                )
                .floor_db();
                let raw_gw = gate_words(rw, &raw_scores, &raw_presence);
                let raw_opts = LayerOptions {
                    canceller: false,
                    fixed: GateBand::with_threshold(threshold),
                    calibrate: true,
                    ..opts
                };
                let t = transfer::gate(
                    &raw_gw,
                    raw_floor,
                    &raw_opts,
                    &gw,
                    floor,
                    &opts,
                    &far,
                    transfer::GUARD,
                );
                let c = t.transfer;
                let rb = t.raw.calibration.band;
                let mut info = serde_json::json!({
                    "source": raw_mic.source.as_str(),
                    "raw_words": rw.len(),
                    "raw_dropped": t.raw.dropped(),
                    "raw_layers": t.raw.counts,
                    "raw_band": [super::round3(rb.keep_under), super::round3(rb.threshold), super::round3(rb.drop_at)],
                    "raw_band_calibrated": t.raw.calibration.calibrated,
                    "raw_wall_s": super::round3(raw_mic.wall_s as f32),
                    "guard": transfer::GUARD.as_str(),
                    "gate_s": super::round3(t_gate.elapsed().as_secs_f32()),
                    "removed": t.counts.transfer,
                });
                if let (Some(o), serde_json::Value::Object(cs)) =
                    (info.as_object_mut(), serde_json::json!(c))
                {
                    o.extend(cs);
                }
                // The raw gate's owner's level, floor and share of flagged
                // words, and the level guard's floor rule: its tier and
                // margin, null with the owner's level known (plan 16
                // sections 12.2.2 step 4 and 12.7).
                info["raw_owner_db"] = serde_json::json!(t.raw.owner_db.map(super::round3));
                info["raw_floor_db"] = serde_json::json!(t.raw.floor_db.map(super::round3));
                info["raw_echo_share"] =
                    serde_json::json!((t.raw_echo_share * 10_000.0).round() / 10_000.0);
                info["floor_rule"] = serde_json::json!({
                    "tier": t.floor_rule.map(|f| f.tier),
                    "f_db": t.floor_rule.map(|f| super::round3(f.f_db)),
                    "removed": c.floor,
                });
                transfer_info = Some(info);
                transfer_log = format!(
                    "; transfer from the {} mic words ({} of {} echo, {:.1} s): {} of {} candidates (text {}, level {}, plain {}), {} beyond the layers, {} without a raw word",
                    raw_mic.source.as_str(),
                    t.raw.dropped(),
                    rw.len(),
                    raw_mic.wall_s,
                    c.removed(),
                    c.candidates,
                    c.text,
                    c.level,
                    c.plain,
                    t.counts.transfer,
                    c.unmatched
                );
                if let Some(f) = t.floor_rule {
                    transfer_log.push_str(&format!(
                        " (floor rule, {} tier, at {} dB: {})",
                        f.tier.as_str(),
                        f.f_db,
                        c.floor
                    ));
                }
                let mut r = t.after;
                r.reasons = t.reasons;
                r.counts = t.counts;
                r
            }
            other => {
                if let Some(Err(e)) = other {
                    transfer_info = Some(serde_json::json!({ "error": e }));
                    transfer_log = format!("; no transfer ({e})");
                }
                layers::gate(&gw, &far, floor, &opts)
            }
        };
        for (i, w) in words.iter().enumerate() {
            if let Some(reason) = r.reasons[i] {
                dropped.push(EchoDroppedWord {
                    start_ms: w.start_ms,
                    end_ms: w.end_ms,
                    text: w.text.clone(),
                    coefficient: scores[i].coefficient().unwrap_or(0.0),
                    reason: Some(reason),
                });
            }
        }
        let flags = r.reasons.iter().map(Option::is_some).collect();
        report = Some(r);
        flags
    };
    let band = report.as_ref().map_or(fixed, |r| r.calibration.band);
    // The live monitor's return loss is on pre-AGC levels; the WAVs only
    // give the post-AGC one.
    let erl = live["erl_db"]
        .as_f64()
        .or(profile.erl_db.map(super::round3));
    let aec_report = run.as_ref().and_then(|a| a.result.as_ref().ok());
    let mut summary = serde_json::json!({
        "coupled": profile.coupled,
        "coupling": super::round3(profile.coupling),
        "lag_ms": profile.lag_ms.map(super::round3),
        "erl_db": erl,
        "mic_words_before": before,
        "dropped": dropped.len(),
        "threshold": super::round3(threshold),
        "band": [super::round3(band.keep_under), super::round3(band.threshold), super::round3(band.drop_at)],
        "aec": aec,
        "erle_db": aec_report.and_then(|r| r.erle_db).map(super::round3),
        "aec_wall_s": run.as_ref().map(|a| super::round3(a.wall_s as f32)),
        "aec_wait_s": run.as_ref().map(|_| super::round3(wait_s as f32)),
        "gain_track": run.as_ref().is_some_and(|a| a.gain_track),
        "mode": if user_off { super::ECHO_OFF_FOR_RECORDING } else { mode.as_str() },
        "user_off": user_off,
    });
    if let Some(r) = &report {
        layer_summary(&mut summary, r, correlation);
    }
    // Where the owner's level came from, and whether it is low (plan 16
    // sections 12.2.2 step 4 and 12.7).
    if let Some(r) = &report {
        summary["owner_source"] = serde_json::json!(r.owner_source);
        summary["owner_words"] = serde_json::json!(r.owner_words);
        summary["owner_low"] = serde_json::json!(r.owner_low);
        // The words the canceller left alone high over the floor, the
        // floor rule's talking-owner guard (plan 16 section 12.8).
        summary["owner_high"] = serde_json::json!(r.owner_high);
    }
    if let Some(t) = transfer_info {
        summary["transfer"] = t;
    }
    if let Some(a) = &run {
        summary["aec_erl_db"] = serde_json::json!(a.erl_db.map(super::round3));
        if a.mic_gain_track {
            summary["mic_gain_track"] = serde_json::json!(true);
        }
        if let Err(e) = &a.result {
            summary["aec_error"] = serde_json::json!(e.to_string());
        }
    }
    let canceller = match (&run, aec_report) {
        (Some(a), Some(r)) => format!(
            "; canceller: ERLE {:?} dB over {} far-end blocks, lag {:?} ms, {} jumps, {} resets, {:.1} s ({}gain track), the mic waited {wait_s:.1} s",
            r.erle_db,
            r.far_blocks,
            r.lag_ms,
            r.jumps,
            r.stats.resets,
            a.wall_s,
            if a.gain_track { "" } else { "no " }
        ),
        (Some(a), None) => format!(
            "; canceller failed after {:.1} s, the raw mic was transcribed",
            a.wall_s
        ),
        (None, _) => String::new(),
    };
    let layer_log = report.as_ref().map_or(String::new(), |r| {
        let c = &r.counts;
        format!(
            " (text {}, attenuation {}, level {}, correlation {}, utterance {}, transfer {}; band {:.2}/{:.2}/{:.2}{}{transfer_log})",
            c.text,
            c.attenuation,
            c.level,
            c.correlation,
            c.utterance,
            c.transfer,
            band.keep_under,
            band.threshold,
            band.drop_at,
            if r.calibration.calibrated { " calibrated" } else { "" }
        )
    });
    let log = format!(
        "{:?} (coupling {:.2}, lag {:?} ms, {} of {} blocks active), {} of {before} mic words dropped{}{layer_log}; scan {scan_s:.1} s, gate {:.1} s{canceller}",
        profile.status,
        profile.coupling,
        profile.lag_ms,
        profile.active_blocks,
        profile.blocks,
        dropped.len(),
        if user_off {
            " (not gated: turned off for this recording)"
        } else {
            ""
        },
        t0.elapsed().as_secs_f64()
    );
    if let Some(Err(e)) = run.as_ref().map(|a| &a.result) {
        log::warn!("echo canceller failed: {e}");
    }
    // `echo_dropped` as before for a correlated recording, and whenever a
    // layer removed something.
    let gated = !user_off && (correlation || !dropped.is_empty());
    Ok((
        flags,
        EchoOutcome {
            summary,
            dropped,
            gated,
            log,
        },
    ))
}

/// The layered gate's counts and parameters in `engine_info.echo`.
pub(super) fn layer_summary(
    summary: &mut serde_json::Value,
    r: &layers::LayerReport,
    correlation: bool,
) {
    summary["layers"] = serde_json::json!(r.counts);
    summary["band_calibrated"] = serde_json::json!(r.calibration.calibrated);
    summary["correlation"] = serde_json::json!(correlation);
    summary["text_matched"] = serde_json::json!(r.run3);
    summary["text_pairs"] = serde_json::json!(r.run2);
    summary["floor_db"] = serde_json::json!(r.floor_db.map(super::round3));
    summary["owner_db"] = serde_json::json!(r.owner_db.map(super::round3));
}

/// The echo step of the post-pass after the mic is transcribed
/// ([`gate_mic`]), which never fails it: on an error the mic words stay as
/// they are, `engine_info.echo` records `{"error": "<message>"}` and there
/// is no `echo_dropped`. Returns the kept words.
#[allow(clippy::too_many_arguments)]
pub(super) fn echo_step(
    meeting: MeetingId,
    mic: &Path,
    heard: &Path,
    lb: &Path,
    prep: EchoPrep,
    m: MicWords,
    mode: EchoMode,
    threshold: f32,
    live: &serde_json::Value,
) -> (Vec<TranscriptWord>, EchoOutcome) {
    match gate_mic(mic, heard, lb, prep, &m, mode, threshold, live) {
        Ok((flags, e)) => {
            log::info!("post-pass meeting {meeting}: echo {}", e.log);
            let kept = m
                .words
                .iter()
                .zip(flags)
                .filter(|(_, d)| !d)
                .map(|(w, _)| w.clone())
                .collect();
            (kept, e)
        }
        Err(err) => {
            log::warn!(
                "post-pass meeting {meeting}: the echo step failed ({err}); the mic words are not gated"
            );
            (
                m.words.to_vec(),
                EchoOutcome {
                    summary: serde_json::json!({ "error": err.to_string() }),
                    dropped: Vec::new(),
                    gated: false,
                    log: String::new(),
                },
            )
        }
    }
}

/// Runs the post-pass (see the module docs). Reports `Progress` events;
/// the caller sends the terminal `Done` / `Error` / `Cancelled`.
pub fn run_post_pass(
    store: &dyn RunStore,
    engine: &dyn Engine,
    job: &PostPassJob,
    cancel: &CancelToken,
    on_event: &dyn Fn(JobEvent),
) -> Result<PostPassReport> {
    let started = Instant::now();
    let progress = |stage: JobStage, done_ms: u64, total_ms: Option<u64>| {
        on_event(JobEvent::Progress {
            job_id: job.job_id.clone(),
            stage,
            done_ms,
            total_ms,
        })
    };
    let (mic, lb) = (job.mic_wav(), job.loopback_wav());
    if job.from_flac && !job.transcribe {
        return Err(StoreError::Invalid(
            "a run from the stored audio transcribes it (transcribe = true)".into(),
        )
        .into());
    }
    // Run again from the stored audio (plan 16 section 12.5 J): the WAVs
    // are decoded from `playback.flac` first and go when this returns,
    // whatever happens.
    let mut decoded = if job.from_flac {
        Some(super::rerun::decode_wavs(store, job, &|done, total| {
            progress(JobStage::Decoding, done, total)
        })?)
    } else {
        None
    };
    // The size of the FLAC, for a run from it.
    let mut flac_kept = None;
    let mic_frames = wav_frames(&mic)?;
    let lb_frames = wav_frames(&lb)?;
    let wav_bytes = std::fs::metadata(&mic)?.len() + std::fs::metadata(&lb)?.len();
    let audio_ms = mic_frames.max(lb_frames) * 1_000 / 16_000;
    let total_ms = Some(audio_ms);

    // Clock maps from the stored anchors.
    let mut anchors = store.clock_anchors(job.meeting, Channel::Mic)?;
    anchors.extend(store.clock_anchors(job.meeting, Channel::Loopback)?);
    let origin = origin_from_anchors(&anchors).unwrap_or(0);
    let map_of = |ch: Channel| ClockMap::from_anchors(origin, &channel_anchors(&anchors, ch));
    let mut drift_ppm = BTreeMap::new();
    for ch in [Channel::Mic, Channel::Loopback] {
        if let Some(d) = map_of(ch).drift_ppm() {
            drift_ppm.insert(ch.to_string(), d);
        }
    }

    // Echo: the settings now, and what the live run knew (a canceller).
    let stored = settings::effective(store)?;
    let echo_mode = settings::echo_mode(&stored);
    let echo_threshold = settings::echo_gate_threshold(&stored);
    let live_echo = store
        .get_run(job.live_run)
        .map(|r| r.engine_info["echo"].clone())
        .unwrap_or(serde_json::Value::Null);
    let mut echo: Option<EchoOutcome> = None;

    let mut transcribe_wall = Duration::ZERO;
    // The transcription that is the final one; `None`: the live run is.
    let mut made = if job.transcribe {
        let t0 = Instant::now();
        // The languages the runtime detected, per channel (its first job:
        // the raw mic's extra pass for the echo transfer adds nothing).
        let detected: std::cell::RefCell<BTreeMap<Channel, Vec<String>>> = Default::default();
        // One channel through the file engine, on meeting time; `part`:
        // the `k`-th of `n` equal parts of the progress.
        let transcribe_channel = |(k, n): (u64, u64),
                                  ch: Channel,
                                  wav: &Path,
                                  diarize: bool,
                                  frames: u64|
         -> Result<Vec<TranscriptWord>> {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let base = k * audio_ms;
            let (words, languages) = transcribe(
                engine,
                FileJob {
                    job_id: JobId::new(),
                    wav_path: wav.to_path_buf(),
                    diarize,
                    language: job.language.clone(),
                    diar_preset: DiarPreset::Streaming,
                },
                cancel,
                &|done, _| progress(JobStage::Transcribing, (base + done) / n, total_ms),
            )?;
            detected.borrow_mut().entry(ch).or_insert(languages);
            let default = if ch == Channel::Mic && !diarize {
                ME_LABEL
            } else {
                UNKNOWN_LABEL
            };
            let mut tw = words_from_engine(ch, &words, default);
            if ch == Channel::Mic && !diarize {
                for w in &mut tw {
                    w.speaker = ME_LABEL.to_owned();
                }
            }
            map_words(&mut tw, &map_of(ch), (frames * 1_000 / 16_000) as i64);
            tw.sort_by_key(|w| w.start_ms);
            Ok(tw)
        };
        // The echo scan and the canceller run while the loopback is
        // transcribed (the engine works on the GPU); the canceller's output
        // goes whatever happens.
        let aec_wav = job.mic_aec_wav();
        let _remove_aec = RemoveOnDrop(aec_wav.clone());
        let stop = AtomicBool::new(false);
        let clocks = ClockPair::usable(map_of(Channel::Mic), map_of(Channel::Loopback));
        let (lb_words, prep) = std::thread::scope(|s| {
            let prep = (echo_mode != EchoMode::Off).then(|| {
                let (mic, lb, aec_wav, live_echo, stop) = (&mic, &lb, &aec_wav, &live_echo, &stop);
                let clocks = clocks.clone();
                s.spawn(move || {
                    let halt = || stop.load(Ordering::Relaxed) || cancel.is_cancelled();
                    prepare_echo(mic, lb, aec_wav, clocks, echo_mode, live_echo, &halt)
                })
            });
            let lb_words = transcribe_channel((0, 2), Channel::Loopback, &lb, true, lb_frames);
            if lb_words.is_err() {
                stop.store(true, Ordering::Relaxed);
            }
            let waited = Instant::now();
            let prep = prep.map(|h| {
                let mut p = h.join().unwrap_or_else(|_| EchoPrep {
                    profile: Err(CoreError::Engine("the echo step panicked".into())),
                    scan_s: 0.0,
                    aec: None,
                    wait_s: 0.0,
                });
                p.wait_s = waited.elapsed().as_secs_f64();
                p
            });
            (lb_words, prep)
        });
        let lb_words = lb_words?;
        let cancelled = prep.as_ref().is_some_and(EchoPrep::cancelled);
        let mic_source = if cancelled { &aec_wav } else { &mic };
        // The transfer gate's raw-mic words (plan 15 section 9.2): the live
        // run's when they cover the mic, else one more pass of the file
        // engine over `mic.wav` (crash recovery and re-runs alike: the live
        // run is kept until the post-pass is done).
        let user_off = live_echo["user_off"].as_bool().unwrap_or(false);
        let t_live = Instant::now();
        let live_raw = (cancelled && !user_off).then(|| live_mic_words(store, job.live_run));
        let live_s = t_live.elapsed().as_secs_f64();
        let transcribe_raw = live_raw.as_ref().is_some_and(Vec::is_empty);
        let mic_part = if transcribe_raw { (2, 4) } else { (1, 2) };
        let mut mic_words = transcribe_channel(
            mic_part,
            Channel::Mic,
            mic_source,
            job.diarize_mic,
            mic_frames,
        )?;
        let raw = match live_raw {
            None => None,
            Some(words) if live_words_cover(&words, &mic_words) => Some(Ok(RawMic {
                words,
                source: RawSource::Live,
                wall_s: live_s,
            })),
            Some(words) => {
                if !words.is_empty() {
                    // Only known now: the progress goes back to 75 percent.
                    log::warn!(
                        "post-pass meeting {}: the live run's {} mic words miss parts of the mic ({} words after the canceller); the raw mic is transcribed for the echo transfer",
                        job.meeting,
                        words.len(),
                        mic_words.len()
                    );
                }
                let t_raw = Instant::now();
                match transcribe_channel((3, 4), Channel::Mic, &mic, false, mic_frames) {
                    Ok(words) => Some(Ok(RawMic {
                        words,
                        source: RawSource::Transcribed,
                        wall_s: t_raw.elapsed().as_secs_f64(),
                    })),
                    Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                    Err(e) => {
                        log::warn!(
                            "post-pass meeting {}: the raw mic's transcription for the echo transfer failed ({e}); the cancelled words are gated without it",
                            job.meeting
                        );
                        Some(Err(format!("raw mic transcription: {e}")))
                    }
                }
            }
        };
        if let Some(prep) = prep {
            // The levels are taken on what was transcribed: the canceller's
            // output while it is still there.
            let (kept, e) = echo_step(
                job.meeting,
                &mic,
                mic_source,
                &lb,
                prep,
                MicWords {
                    words: &mic_words,
                    far: &lb_words,
                    raw,
                },
                echo_mode,
                echo_threshold,
                &live_echo,
            );
            mic_words = kept;
            echo = Some(e);
        }
        let _ = std::fs::remove_file(&aec_wav);
        let mut channels: Vec<(Channel, Vec<TranscriptWord>)> =
            vec![(Channel::Loopback, lb_words), (Channel::Mic, mic_words)];
        transcribe_wall = t0.elapsed();
        // A language the model cannot transcribe: nothing is stored, and the
        // live transcript and the WAVs stay for a run with another model.
        if languages::unknown_token_output(
            channels
                .iter()
                .flat_map(|(_, ws)| ws.iter().map(|w| w.text.as_str())),
        ) {
            return Err(CoreError::UnknownTokens);
        }
        progress(JobStage::Saving, audio_ms, total_ms);
        // Mic first on equal start times.
        channels.reverse();
        // Repeated-token loops collapse after the echo gate and the
        // unknown-token check (both saw the raw words), before punctuation
        // (plan 16 section 12.3).
        let loops = loops::collapse_channels(&mut channels, loops::enabled(store));
        // Punctuation after the echo gate, before segmentation; the
        // session is dropped right after. In `auto` it takes the language
        // the runtime detected most often, the loopback's on a tie.
        let detected = {
            let d = detected.borrow();
            RunLanguage::most_detected(
                [Channel::Loopback, Channel::Mic]
                    .iter()
                    .filter_map(|c| d.get(c))
                    .flatten()
                    .map(String::as_str),
            )
        };
        let punctuation = {
            let mut loaded = job.punct.load(store);
            punctuate_loaded(
                &mut loaded,
                &mut channels,
                &job.segment,
                &RunLanguage::new(&job.language).with_detected(detected.clone()),
                &|| cancel.is_cancelled(),
            )
        };
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let transcript = build_transcript_channels(channels, &job.segment);
        let info = engine.info();
        let mut run_info = serde_json::json!({
                "runtime": info.runtime,
                "models": info.models,
                "device": info.device,
                "right_context": crate::protocol::lookahead_json(info.right_context),
                "diar_preset": crate::protocol::diar_preset_text(info.diar_preset.as_deref()),
                "language": job.language,
                "diarize_mic": job.diarize_mic,
                "live_run": job.live_run.0,
                "clock_drift_ppm": drift_ppm,
                "segmentation": {
                    "max_gap_ms": job.segment.max_gap_ms,
                    "sentence_gap_ms": job.segment.sentence_gap_ms,
                    "max_words": job.segment.max_words,
                },
                "punctuation": punctuation.to_json(),
                "loops": loops.to_json(),
        });
        if let Some(d) = detected {
            // For a later "Add punctuation" (`punct::rebuild::run_language`).
            run_info["detected_language"] = serde_json::Value::String(d);
        }
        if let Some(e) = &echo {
            run_info["echo"] = e.summary.clone();
        }
        if job.from_flac {
            // Whatever can fail comes before the new run, so that the meeting
            // keeps the transcript it had. WAV rows (none are registered for a
            // run from the FLAC) go.
            let bytes = std::fs::metadata(job.flac())
                .map_err(|e| {
                    CoreError::Io(std::io::Error::other(format!(
                        "cannot look at {}: {e}",
                        job.flac().display()
                    )))
                })?
                .len();
            delete_wav_rows(store, job.meeting)?;
            flac_kept = Some(bytes);
        }
        let operation = match job.from_flac {
            true => Operation::ProcessAgain,
            false => Operation::PostPass,
        };
        let gated = echo.as_ref().filter(|e| e.gated);
        let made = store_transcript(
            store,
            job,
            (operation, None),
            &run_info,
            gated.map(|e| e.dropped.as_slice()),
            &transcript,
            // A run from the FLAC names its run in its marker, for crash
            // recovery.
            |run| match decoded.as_mut() {
                Some(decoded) => decoded.record_run(run),
                None => Ok(()),
            },
        )?;
        Some(made)
    } else if let Some(run) = finished_run(store, job.meeting)? {
        // An earlier try finished it: only the audio work is left.
        Some(Final {
            is_shown: is_shown(store, job.meeting, &run)?,
            run,
            switch: None,
        })
    } else {
        store.set_current_run(job.meeting, job.live_run)?;
        // A `post_pass` run is built inline when a punctuator changes a word
        // or the loop collapse removes one (plan 16 sections 3.2 and 12.3).
        // No punctuator (or `off`) and no loop, or no word changed: the live
        // run is the final one.
        let mut loaded = job.punct.load(store);
        promote_punctuated(store, job, &mut loaded, loops::enabled(store), cancel)?
    };

    // From here on the transcript is final, and nothing that fails takes that
    // back: what is left over is said, and done by the next start.
    let mut left = Vec::new();
    let audio = match flac_kept {
        Some(bytes) => {
            // The decoded copies go (only those), then the marker.
            drop(decoded.take());
            Ok((mic_frames.max(lb_frames), bytes))
        }
        None => store_audio(store, job, mic_frames.max(lb_frames)),
    };
    let _ = std::fs::remove_file(job.mic_aec_wav());
    let (flac_frames, flac_bytes) = match audio {
        Err(e) if made.is_some() => {
            log::error!(
                "post-pass meeting {}: the audio is not stored: {e}",
                job.meeting
            );
            left.push(format!(
                "The transcript is final, but its audio could not be stored as playback.flac \
                 ({e}). The recorded WAVs are kept and can be played; the next start tries again."
            ));
            (0, 0)
        }
        audio => audio?,
    };
    let mut live_run_deleted = false;
    if let Some(made) = &mut made {
        if !made.is_shown {
            // Whatever kept it from being shown may be over.
            made.is_shown = show_finished(store, job.meeting, &made.run).unwrap_or(false);
        }
        if !made.is_shown {
            left.push(NOT_SHOWN.into());
        }
        // A run from the FLAC keeps every earlier one: the dialog promises it,
        // and the next run needs the live run.
        if !job.from_flac && !job.keep_live_runs && flac_bytes > 0 {
            let done = live_run_is_spent(store, job.live_run, &made.run).and_then(|is_spent| {
                if is_spent {
                    store.delete_run(job.live_run)?;
                }
                Ok(is_spent)
            });
            match done {
                Ok(true) => live_run_deleted = true,
                Ok(false) => log::info!(
                    "post-pass meeting {}: live run {} stays: something is only there",
                    job.meeting,
                    job.live_run
                ),
                Err(e) => log::warn!(
                    "post-pass meeting {}: live run {} is not deleted: {e}",
                    job.meeting,
                    job.live_run
                ),
            }
        }
    }
    if let Err(e) = insist(|| store.set_meeting_status(job.meeting, MeetingStatus::Done)) {
        // [`super::left_unfinished`] sees it, or the next start.
        log::error!(
            "post-pass meeting {}: it cannot be marked as done: {e}",
            job.meeting
        );
        left.push(format!(
            "The transcript is stored, but the meeting could not be marked as done ({e})."
        ));
    }
    let (new, switch) = match &made {
        Some(made) => (Some(made), made.switch.clone()),
        None => (None, None),
    };
    let current_run = match new {
        Some(made) if switch.is_some() => made.run.id,
        _ => store
            .get_meeting(job.meeting)
            .ok()
            .and_then(|m| m.current_run)
            .map_or(job.live_run, |run| run.id),
    };
    Ok(PostPassReport {
        meeting: job.meeting,
        current_run,
        promoted_live: match new {
            Some(made) => made.run.engine_info["promoted_live"].is_i64(),
            None => true,
        },
        live_run_deleted,
        speakers: speakers_of(store, current_run).unwrap_or_default(),
        words: store.run_words(current_run).map_or(0, |w| w.len()),
        waiting: new.filter(|made| !made.is_shown).map(|made| made.run.id),
        switch,
        note: (!left.is_empty()).then(|| left.join(" ")),
        flac_path: job.flac(),
        flac_frames,
        flac_bytes,
        wav_bytes,
        drift_ppm,
        transcribe_wall,
        wall: started.elapsed(),
    })
}

/// Encodes the two WAVs into `playback.flac` and registers it, in place of a row
/// whose file is gone. Gives its frames and bytes.
fn encode_track(store: &dyn RunStore, job: &PostPassJob) -> Result<(u64, u64)> {
    let flac = job.flac();
    // Under another name until it is whole: a FLAC that is there already may
    // be the one the WAVs came from.
    let part = part_path(&flac);
    let info = encode_stereo(&job.mic_wav(), &job.loopback_wav(), &part)
        .and_then(|info| {
            std::fs::rename(&part, &flac)?;
            Ok(info)
        })
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })?;
    sync_dir(flac.parent());
    for t in store.list_audio_tracks(job.meeting)? {
        if t.channel == TrackChannel::Playback {
            store.delete_audio_track(t.id)?;
        }
    }
    let path = flac.strip_prefix(&job.data_root).map_or_else(
        |_| flac.display().to_string(),
        |r| r.to_string_lossy().replace('\\', "/"),
    );
    store.add_audio_track(NewAudioTrack {
        meeting_id: job.meeting,
        channel: TrackChannel::Playback,
        path,
        format: AudioFormat::Flac,
        sample_rate: 16_000,
        channels: 2,
        duration_ms: Some((info.frames * 1_000 / 16_000) as i64),
        size_bytes: Some(info.bytes as i64),
        // Each channel's own length, for a run from the FLAC later.
        channel_frames: Some(info.channel_frames.to_vec()),
    })?;
    Ok((info.frames, info.bytes))
}

/// The playback track: stereo FLAC, then the WAVs (`frames` long) go. Gives its
/// frames and bytes. When it fails the WAVs are as they were.
///
/// They go only once the database is on the disk with the transcript and the
/// FLAC's row ([`RunStore::flush`]). When that cannot be had now they stay
/// beside the FLAC, and the next start deletes them.
///
/// A registered `playback.flac` is the meeting's audio and is never encoded
/// again (plan 16 section 12.5 J, review B4): a post-pass interrupted after
/// registering it had encoded it from these same WAVs, which then go only once
/// it is seen to hold them. Its row stays. A row whose file is gone (`NotFound`,
/// nothing else) is replaced; a FLAC that cannot be looked at is an error, the
/// WAVs kept.
fn store_audio(store: &dyn RunStore, job: &PostPassJob, frames: u64) -> Result<(u64, u64)> {
    let (mic, lb, flac) = (job.mic_wav(), job.loopback_wav(), job.flac());
    let kept = super::rerun::playback_flac(store, &job.data_root, job.meeting, &flac)?;
    let stored = if let Some(track) = kept {
        super::rerun::flac_holds(&flac, &track, [Some(&mic), Some(&lb)]).map_err(|why| {
            CoreError::Io(std::io::Error::other(format!(
                "{} is this meeting's registered audio and is kept, but it does not hold what \
                 mic.wav and loopback.wav hold ({why}), so they stay too",
                flac.display()
            )))
        })?;
        (frames, std::fs::metadata(&flac)?.len())
    } else {
        encode_track(store, job)?
    };
    delete_wav_rows(store, job.meeting)?;
    match store.flush() {
        Ok(()) => {
            let _ = std::fs::remove_file(&mic);
            let _ = std::fs::remove_file(&lb);
        }
        Err(e) => log::warn!("post-pass meeting {}: the WAVs stay ({e})", job.meeting),
    }
    Ok(stored)
}

#[cfg(test)]
mod loop_tests {
    //! The repeated-token loop collapse in the post-pass (plan 16 section
    //! 12.3): both channels of a transcribing post-pass, and the promoted
    //! live run without a punctuator.
    use std::sync::mpsc::{channel, Receiver};

    use super::*;
    use crate::engine::nemo_cli::file_events;
    use crate::engine::EngineInfo;
    use crate::store::{NewMeeting, SqliteStore, Store};
    use crate::types::Meeting;

    /// A file engine that answers a job on `mic.wav` with `mic` and every
    /// other with `lb`.
    struct Words {
        mic: Vec<EngineWord>,
        lb: Vec<EngineWord>,
    }

    impl Engine for Words {
        fn transcribe_file(&self, job: FileJob) -> Result<Receiver<EngineEvent>> {
            let (tx, rx) = channel();
            let mic = job.wav_path.file_name().is_some_and(|n| n == "mic.wav");
            let words = if mic { &self.mic } else { &self.lb };
            for ev in file_events(
                &job.job_id,
                Channel::Source,
                words.clone(),
                3_000_000,
                Duration::from_millis(1),
                Vec::new(),
            ) {
                tx.send(ev).unwrap();
            }
            Ok(rx)
        }
        fn cancel(&self, _: JobId) {}
        fn info(&self) -> EngineInfo {
            EngineInfo {
                runtime: "fake".into(),
                ..Default::default()
            }
        }
    }

    fn at(t_ms: u64, text: &str, spk: Option<&str>) -> EngineWord {
        EngineWord {
            t0_us: t_ms * 1_000,
            t1_us: t_ms * 1_000 + 80_000,
            text: text.into(),
            conf: None,
            spk: spk.map(str::to_owned),
        }
    }

    /// `n` copies of `text` in one frame at `t_ms`.
    fn burst(t_ms: u64, n: usize, text: &str, spk: Option<&str>) -> Vec<EngineWord> {
        (0..n).map(|_| at(t_ms, text, spk)).collect()
    }

    /// A meeting being finalized: a live run with `live` on the loopback,
    /// 3 s WAVs, echo handling off.
    fn meeting(store: &SqliteStore, dir: &Path, live: &[EngineWord]) -> (Meeting, RunId) {
        store.set_setting(settings::ECHO_MODE, "off").unwrap();
        let meeting = store
            .create_meeting(NewMeeting {
                title: "Loops".into(),
                source: crate::types::Source::Live,
                source_path: None,
                language: "en".into(),
                diarize_mic: false,
                started_at: 1_791_000_000_000,
                status: MeetingStatus::Processing,
            })
            .unwrap();
        store
            .finish_meeting(meeting.id, meeting.started_at + 3_000, 3_000)
            .unwrap();
        let run = store
            .create_run(
                meeting.id,
                RunKind::Live,
                serde_json::json!({"runtime": "fake live"}),
            )
            .unwrap();
        store
            .append_live_utterance(run.id, Channel::Loopback, 0, 0, live)
            .unwrap();
        store
            .materialise_live_run(run.id, &SegmentOptions::default())
            .unwrap();
        store.finish_run(run.id, RunStatus::Done).unwrap();
        store.set_current_run(meeting.id, run.id).unwrap();
        let folder = dir.join("audio").join(&meeting.uid);
        for ch in ["mic", "loopback"] {
            let mut w =
                crate::audio::wav::WavSink::create(&folder.join(format!("{ch}.wav"))).unwrap();
            w.write(&vec![100i16; 48_000]).unwrap();
            w.finalize().unwrap();
        }
        (meeting, run.id)
    }

    fn job(dir: &Path, meeting: &Meeting, live: RunId, transcribe: bool) -> PostPassJob {
        PostPassJob {
            job_id: JobId::new(),
            meeting: meeting.id,
            live_run: live,
            data_root: dir.to_path_buf(),
            folder: dir.join("audio").join(&meeting.uid),
            language: "en".into(),
            diarize_mic: false,
            transcribe,
            keep_live_runs: false,
            segment: SegmentOptions::default(),
            punct: PunctSource::None,
            from_flac: false,
        }
    }

    /// (channel, text) of the current run's words, in time order.
    fn words(store: &SqliteStore, m: MeetingId) -> Vec<(Channel, String)> {
        let run = store.get_meeting(m).unwrap().current_run.unwrap().id;
        let speakers: std::collections::HashMap<_, _> = store
            .run_speakers(run)
            .unwrap()
            .into_iter()
            .map(|s| (s.id, s.channel))
            .collect();
        let channel_of: std::collections::HashMap<_, _> = store
            .run_segments(run)
            .unwrap()
            .into_iter()
            .map(|s| (s.id, speakers[&s.speaker_id]))
            .collect();
        store
            .get_words(m, i64::MIN, i64::MAX)
            .unwrap()
            .into_iter()
            .map(|w| (channel_of[&w.segment_id], w.text))
            .collect()
    }

    #[test]
    fn the_post_pass_collapses_loops_on_both_channels() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("diarist.db")).unwrap();
        let mut lb = vec![at(0, "so", Some("spk_0"))];
        lb.extend(burst(500, 5, "the", Some("spk_0")));
        lb.push(at(1_500, "plan", Some("spk_0")));
        let mut mic = burst(1_000, 3, "I", None);
        mic.push(at(2_000, "yes", None));
        let engine = Words { mic, lb };
        let run = |store: &SqliteStore| {
            let (m, live) = meeting(store, dir.path(), &[at(500, "hello", Some("spk_0"))]);
            let report = run_post_pass(
                store,
                &engine,
                &job(dir.path(), &m, live, true),
                &CancelToken::default(),
                &|_| {},
            )
            .unwrap();
            (m.id, store.get_run(report.current_run).unwrap())
        };
        let (m, current) = run(&store);
        assert_eq!(current.kind, RunKind::PostPass);
        let mut got = words(&store, m);
        got.sort();
        assert_eq!(
            got,
            [
                (Channel::Mic, "I".to_owned()),
                (Channel::Mic, "yes".into()),
                (Channel::Loopback, "plan".into()),
                (Channel::Loopback, "so".into()),
                (Channel::Loopback, "the".into()),
            ]
        );
        let l = &current.engine_info["loops"];
        assert_eq!(l["applied"], true);
        assert_eq!(
            (l["runs"].as_u64(), l["words_removed"].as_u64()),
            (Some(2), Some(6))
        );
        assert_eq!(l["per_channel"]["loopback"]["words_removed"], 4);
        assert_eq!(l["per_channel"]["mic"]["words_removed"], 2);
        // Off: every word stays.
        store
            .set_setting(settings::TRANSCRIPT_COLLAPSE_LOOPS, "off")
            .unwrap();
        let (m, current) = run(&store);
        assert_eq!(words(&store, m).len(), 11);
        assert_eq!(current.engine_info["loops"]["applied"], false);
    }

    #[test]
    fn a_loop_in_a_promoted_live_run_builds_a_post_pass_run_without_a_punctuator() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("diarist.db")).unwrap();
        let engine = Words {
            mic: Vec::new(),
            lb: Vec::new(),
        };
        let mut live = burst(500, 4, "we", Some("spk_0"));
        live.push(at(1_500, "go", Some("spk_0")));
        let promote = |store: &SqliteStore| {
            let (m, live) = meeting(store, dir.path(), &live);
            let report = run_post_pass(
                store,
                &engine,
                &job(dir.path(), &m, live, false),
                &CancelToken::default(),
                &|_| {},
            )
            .unwrap();
            (m.id, live, report)
        };
        let (m, live_run, report) = promote(&store);
        assert!(report.promoted_live);
        assert_ne!(report.current_run, live_run);
        let run = store.get_run(report.current_run).unwrap();
        assert_eq!((run.kind, run.status), (RunKind::PostPass, RunStatus::Done));
        assert_eq!(run.engine_info["promoted_live"].as_i64(), Some(live_run.0));
        assert_eq!(run.engine_info["loops"]["words_removed"], 3);
        assert_eq!(
            run.engine_info["punctuation"],
            serde_json::json!({"applied": false, "reason": "no_model"})
        );
        assert_eq!(
            words(&store, m),
            [
                (Channel::Loopback, "we".to_owned()),
                (Channel::Loopback, "go".into())
            ]
        );
        // The live run stays with every word (keep_live_runs is off): the
        // three removed words exist nowhere else.
        assert!(!report.live_run_deleted);
        assert_eq!(store.get_run(live_run).unwrap().status, RunStatus::Done);
        assert_eq!(store.run_words(live_run).unwrap().len(), 5);
        assert!(promotion_collapsed(&run.engine_info));
        // With the collapse off (as without a loop) the live run is
        // promoted as it is.
        store
            .set_setting(settings::TRANSCRIPT_COLLAPSE_LOOPS, "off")
            .unwrap();
        let (m, live_run, report) = promote(&store);
        assert_eq!(report.current_run, live_run);
        assert!(!report.live_run_deleted);
        assert_eq!(store.list_runs(m).unwrap().len(), 1);
        assert_eq!(words(&store, m).len(), 5);
    }
}
