//! Finishing a recording that was left unfinished, without a restart.
//!
//! [`super::Recorder::stop`] needs the store. When that fails (another
//! program holds the database locked through all of Stop), the recorder is
//! gone and both WAVs are complete, but the meeting stays in `recording`, or
//! in `processing` with no post-pass queued. Crash recovery finishes such a
//! meeting at the next launch; [`recover_stopped`] does the same for that one
//! meeting now, and [`FailedStops`] keeps the ones that wait for it.
//!
//! A post-pass that cannot even write that it has ended leaves its meeting in
//! `processing` in the same way ([`left_unfinished`]), and so does a recovery
//! that fails at launch ([`super::Recovery::failed`]). Both are a [`StopFailed`],
//! too.
//!
//! Recovery must never touch a recording that runs, nor run twice for one
//! meeting (a second one would delete what the first one's post-pass writes).
//! [`StopFailed`] sees to both: only a recorder that is gone and a post-pass
//! that is over leave one, it cannot be copied, and [`recover_stopped`] takes it
//! and gives it back only when it failed, before a post-pass was queued.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use super::recover::{recover_processing, recover_recording};
use super::{LiveContext, RecoveredMeeting, UnfinishedView};
use crate::audio::capture::audio_err;
use crate::error::{CoreError, Result};
use crate::store::{RunStore, StoreError};
use crate::types::{MeetingId, MeetingStatus};
use crate::views::JobEvent;

/// How often [`FailedStops::retry`] looks whether it may go on.
const HOLD_POLL: Duration = Duration::from_millis(500);

/// A Stop that failed: the recorder is gone, its meeting is not finished
/// (see the module docs).
#[derive(Debug)]
pub struct StopFailed {
    meeting: MeetingId,
    /// Why Stop, or the latest try at finishing its meeting, failed.
    pub error: CoreError,
}

impl StopFailed {
    /// For a recorder that writes nothing more.
    pub(super) fn new(meeting: MeetingId, error: CoreError) -> Self {
        Self { meeting, error }
    }

    pub fn meeting_id(&self) -> MeetingId {
        self.meeting
    }
}

impl std::fmt::Display for StopFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl From<StopFailed> for CoreError {
    fn from(f: StopFailed) -> Self {
        f.error
    }
}

/// The meeting of a post-pass that has `ended` but could not write that it did:
/// it is still `processing`, and nobody works on it any more. What was
/// transcribed is stored or, if that failed, made again from the audio.
pub fn left_unfinished(store: &dyn RunStore, ended: &JobEvent) -> Option<StopFailed> {
    let (meeting, why) = match ended {
        JobEvent::Done {
            meeting_id, note, ..
        } => (*meeting_id, note.clone()),
        JobEvent::Error {
            meeting_id: Some(id),
            message,
            ..
        } => (*id, Some(message.clone())),
        JobEvent::Cancelled {
            meeting_id: Some(id),
            ..
        } => (*id, None),
        _ => return None,
    };
    match store.get_meeting(meeting) {
        Ok(d) if d.meeting.status != MeetingStatus::Processing => None,
        Err(StoreError::NotFound { .. }) => None,
        _ => {
            let why = why.unwrap_or_else(|| "the database could not be written".into());
            Some(StopFailed::new(meeting, StoreError::Backend(why).into()))
        }
    }
}

/// Finishes the meeting of a failed Stop as crash recovery does, and looks at
/// no other meeting, so another recording may run meanwhile (the post-pass
/// then waits in the paused queue). `None`: the meeting was deleted, or is
/// finished. After an error nothing is queued, and another try goes on where
/// this one stopped.
pub fn recover_stopped(
    ctx: &LiveContext,
    failed: StopFailed,
) -> std::result::Result<Option<RecoveredMeeting>, StopFailed> {
    let id = failed.meeting;
    let recovered = || -> Result<Option<RecoveredMeeting>> {
        let meeting = match ctx.store.get_meeting(id) {
            Ok(d) => d.meeting,
            Err(StoreError::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // Stop can fail after it made the meeting `processing`.
        match meeting.status {
            MeetingStatus::Recording => {
                audio_in_reach(ctx, &meeting.uid)?;
                recover_recording(ctx, id).map(Some)
            }
            MeetingStatus::Processing => {
                audio_in_reach(ctx, &meeting.uid)?;
                recover_processing(ctx, id).map(Some)
            }
            MeetingStatus::Done | MeetingStatus::Failed => Ok(None),
        }
    };
    recovered().map_err(|error| StopFailed::new(id, error))
}

/// An error while another program holds one of the WAVs, as one that had the
/// database a moment ago may. Recovery would take the audio for gone, and the
/// live transcript would become the final one.
fn audio_in_reach(ctx: &LiveContext, uid: &str) -> Result<()> {
    let folder = ctx.data_root.join("audio").join(uid);
    for wav in ["mic.wav", "loopback.wav"] {
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .open(folder.join(wav));
        match opened {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(audio_err(format!("cannot open {wav}: {e}")));
            }
            _ => {}
        }
    }
    Ok(())
}

/// How a try at finishing a meeting ended.
pub enum Attempt {
    /// It is finished as far as recovery goes; `None`: it was already, or
    /// it was deleted.
    Finished(Option<RecoveredMeeting>),
    /// Why not. It can be tried again.
    Failed(String),
    /// Another try is under way.
    Busy,
    /// The meeting is not one whose Stop failed, or not any more.
    Unknown,
}

struct Entry {
    title: String,
    /// `None` while a try has it.
    failed: Option<StopFailed>,
    error: String,
    retrying: bool,
}

/// The failed Stops whose meetings are not finished yet.
#[derive(Default)]
pub struct FailedStops {
    entries: Mutex<BTreeMap<MeetingId, Entry>>,
    /// Meetings that were taken up again once. If their post-pass ends like
    /// that as well, only the user tries it once more: each try can cost a
    /// whole transcription.
    tried: Mutex<BTreeSet<MeetingId>>,
}

impl FailedStops {
    fn entries(&self) -> MutexGuard<'_, BTreeMap<MeetingId, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `meeting` is taken up again, at launch for example: from now on
    /// [`Self::add`] leaves it to the user.
    pub fn tried(&self, meeting: MeetingId) {
        let mut tried = self.tried.lock().unwrap_or_else(|e| e.into_inner());
        tried.insert(meeting);
    }

    /// Takes a failed Stop in. Whether [`Self::retry`] is to follow.
    pub fn add(&self, failed: StopFailed, title: &str) -> bool {
        let (meeting, error) = (failed.meeting, failed.to_string());
        let tried = self.tried.lock().unwrap_or_else(|e| e.into_inner());
        let retrying = !tried.contains(&meeting);
        drop(tried);
        let entry = Entry {
            title: title.to_owned(),
            failed: Some(failed),
            error,
            retrying,
        };
        self.entries().insert(meeting, entry);
        retrying
    }

    /// Tries once to finish `meeting`, with the context `context` makes for
    /// its title. One try at a time: a second one is [`Attempt::Busy`].
    pub fn finish(
        &self,
        meeting: MeetingId,
        context: impl FnOnce(&str) -> std::result::Result<LiveContext, String>,
    ) -> Attempt {
        let (failed, title) = {
            let mut entries = self.entries();
            let Some(entry) = entries.get_mut(&meeting) else {
                return Attempt::Unknown;
            };
            let Some(failed) = entry.failed.take() else {
                return Attempt::Busy;
            };
            (failed, entry.title.clone())
        };
        // Before its post-pass can end.
        self.tried(meeting);
        // A panic must not leave the meeting taken for ever.
        let tried = catch_unwind(AssertUnwindSafe(|| match context(&title) {
            Ok(ctx) => recover_stopped(&ctx, failed).map_err(|f| {
                let why = match &f.error {
                    CoreError::Store(StoreError::Invalid(m) | StoreError::Conflict(m)) => m.clone(),
                    other => other.to_string(),
                };
                (f, why)
            }),
            Err(why) => Err((failed, why)),
        }))
        .unwrap_or_else(|_| {
            let why = "finishing it ended unexpectedly (the log says more)".to_owned();
            let error = CoreError::Engine(why.clone());
            Err((StopFailed::new(meeting, error), why))
        });
        let mut entries = self.entries();
        match tried {
            Ok(done) => {
                entries.remove(&meeting);
                Attempt::Finished(done)
            }
            Err((failed, why)) => {
                if let Some(entry) = entries.get_mut(&meeting) {
                    entry.failed = Some(failed);
                    entry.error = why.clone();
                }
                Attempt::Failed(why)
            }
        }
    }

    /// Runs `attempt` after each of `waits`, but not while `hold` (another
    /// recording runs: a try at a database that is still locked holds the
    /// store for seconds), until the meeting is finished. Returns how the
    /// last one ended; after [`Attempt::Failed`] the meeting stays in the
    /// list for a try by hand.
    pub fn retry(
        &self,
        meeting: MeetingId,
        waits: &[Duration],
        hold: impl Fn() -> bool,
        mut attempt: impl FnMut() -> Attempt,
    ) -> Attempt {
        let mut last = Attempt::Unknown;
        for wait in waits {
            std::thread::sleep(*wait);
            while hold() {
                std::thread::sleep(HOLD_POLL);
            }
            last = attempt();
            if matches!(last, Attempt::Finished(_) | Attempt::Unknown) {
                break;
            }
        }
        self.give_up(meeting);
        last
    }

    /// Nothing tries `meeting` again by itself.
    pub fn give_up(&self, meeting: MeetingId) {
        if let Some(entry) = self.entries().get_mut(&meeting) {
            entry.retrying = false;
        }
    }

    /// `meeting` was deleted: nothing is left to finish. Returns whether it
    /// was in the list.
    pub fn forget(&self, meeting: MeetingId) -> bool {
        self.entries().remove(&meeting).is_some()
    }

    /// Whether `meeting` waits to be finished.
    pub fn contains(&self, meeting: MeetingId) -> bool {
        self.entries().contains_key(&meeting)
    }

    /// Whether a try at `meeting` is under way.
    pub fn finishing(&self, meeting: MeetingId) -> bool {
        let entries = self.entries();
        entries.get(&meeting).is_some_and(|e| e.failed.is_none())
    }

    /// Whether a try is under way or one will start by itself.
    pub fn active(&self) -> bool {
        let entries = self.entries();
        entries.values().any(|e| e.retrying || e.failed.is_none())
    }

    pub fn views(&self) -> Vec<UnfinishedView> {
        let entries = self.entries();
        let view = |(id, e): (&MeetingId, &Entry)| UnfinishedView {
            meeting_id: *id,
            title: e.title.clone(),
            error: e.error.clone(),
            finishing: e.failed.is_none(),
            retrying: e.retrying,
        };
        entries.iter().map(view).collect()
    }
}
