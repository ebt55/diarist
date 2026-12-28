//! Orchestration: file import ([`import_file`]), live post-pass and
//! carry-over (Phase 3), and the [`JobQueue`] that keeps GPU work to one job
//! at a time.
//!
//! A job is a closure submitted to the queue with a [`JobId`]; it receives a
//! [`CancelToken`] and reports through [`crate::views::JobEvent`]s, ending
//! with exactly one of `Done`, `Error` or `Cancelled`. A job dequeued before
//! it ran never reports; whoever cancelled it emits `Cancelled`.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use crate::store::{Completion, Expect};
use crate::types::{JobId, MeetingStatus, RunKind, RunStatus, Source};

mod import;

pub(crate) use import::{complete, insist, NOT_SHOWN};
pub use import::{import_file, ImportOptions, MIN_FREE_BYTES};

/// What the user asked to import. Language, retention of intermediates and
/// the data root come from [`ImportOptions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRequest {
    pub job_id: JobId,
    /// The original file; kept as the playback source.
    pub path: PathBuf,
    /// Defaults to the file stem.
    pub title: Option<String>,
    pub diarize: bool,
}

/// Imports a crash or a forced quit interrupted: file meetings still in
/// `processing` when the app starts (no import job can be running yet)
/// become `failed`, so the library stops showing them as busy. Returns
/// their ids and titles. Call it before the first import is queued.
///
/// An import that had its transcript stored is `done`, whatever its status
/// says, and is shown if it is not. If that cannot be done now it waits for
/// the next start. It is not returned: nobody has to import a file again
/// whose transcript is there.
///
/// Also deletes the runs an interrupted punctuation rebuild or Restore left
/// half-built ([`crate::punct::rebuild::sweep_interrupted_rebuilds`]; only
/// logged, nothing for the user to do), because this runs at every launch
/// before any job or command can start one.
pub fn recover_interrupted_imports(
    store: &dyn crate::store::RunStore,
) -> crate::Result<Vec<(crate::types::MeetingId, String)>> {
    match crate::punct::rebuild::sweep_interrupted_rebuilds(store) {
        Ok(gone) if !gone.is_empty() => {
            log::warn!("deleted {} half-built rebuilt runs: {gone:?}", gone.len())
        }
        Ok(_) => {}
        Err(e) => log::warn!("checking for half-built rebuilt runs failed: {e}"),
    }
    let mut out = Vec::new();
    for m in store.list_meetings()? {
        if m.source != Source::File {
            continue;
        }
        let is_busy = m.status == MeetingStatus::Processing;
        let status = match has_transcript(store, m.id) {
            Ok(true) => MeetingStatus::Done,
            Ok(false) if is_busy => MeetingStatus::Failed,
            Ok(false) => continue,
            Err(e) => {
                log::error!("checking the import of meeting {} failed: {e}", m.id);
                continue;
            }
        };
        if m.status != status {
            store.set_meeting_status(m.id, status)?;
        }
        if status == MeetingStatus::Failed {
            out.push((m.id, m.title));
        }
    }
    Ok(out)
}

/// Whether an import has its transcript; one that is not shown yet is shown,
/// if possible. It is written in one transaction, so a run with words has
/// all of them; without words it can still be a recording in which nobody
/// spoke, if the run is marked as done.
fn has_transcript(
    store: &dyn crate::store::RunStore,
    meeting: crate::types::MeetingId,
) -> crate::Result<bool> {
    if store.get_meeting(meeting)?.current_run.is_some() {
        return Ok(true);
    }
    let mut finished = None;
    for run in store.list_runs(meeting)? {
        // The words of a live run arrive bit by bit.
        if run.kind == RunKind::File
            && (run.status == RunStatus::Done || !store.run_segments(run.id)?.is_empty())
        {
            finished = Some(run);
        }
    }
    let Some(run) = finished else {
        return Ok(false);
    };
    match store.complete_run(meeting, run.id, Expect::Nothing) {
        Ok(Completion::Shown(_)) => log::info!(
            "meeting {meeting}: the finished run {} is shown now",
            run.id
        ),
        Ok(Completion::Pending(why) | Completion::Deleted(why)) => {
            log::warn!("meeting {meeting}: run {} waits: {why:?}", run.id)
        }
        Err(e) => log::error!("meeting {meeting}: run {} cannot be shown: {e}", run.id),
    }
    Ok(true)
}

/// The log of the most recent engine job under `audio_root`
/// (`audio/<uid>/engine.log`, newest by modification time) and its last
/// `max_bytes` (cut at a line start). `None` when no job has run.
pub fn last_engine_log(
    audio_root: &std::path::Path,
    max_bytes: usize,
) -> Option<(PathBuf, String)> {
    let newest = std::fs::read_dir(audio_root)
        .ok()?
        .flatten()
        .map(|e| e.path().join("engine.log"))
        .filter_map(|p| {
            let modified = std::fs::metadata(&p).ok()?.modified().ok()?;
            Some((modified, p))
        })
        .max_by_key(|(m, _)| *m)?
        .1;
    let bytes = std::fs::read(&newest).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    let tail = match (start > 0, tail.find('\n')) {
        (true, Some(i)) => &tail[i + 1..],
        _ => tail,
    };
    Some((newest, tail.trim().to_owned()))
}

/// Cooperative cancellation flag handed to each queued job.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Sets the flag ([`JobQueue::cancel`] does this for queued jobs).
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Result of [`JobQueue::cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The job was still queued and has been dropped without running.
    Dequeued,
    /// The job is running; its [`CancelToken`] is now set.
    Signalled,
    /// No queued or running job has this id.
    NotFound,
}

type JobFn = Box<dyn FnOnce(&CancelToken) + Send + 'static>;

/// A queued job.
struct Queued {
    id: JobId,
    token: CancelToken,
    job: JobFn,
    /// Submitted with [`JobQueue::submit_front`].
    front: bool,
}

#[derive(Default)]
struct QueueState {
    queue: VecDeque<Queued>,
    running: Option<(JobId, CancelToken)>,
    paused: bool,
    shutdown: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<QueueState>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        // A job panicking cannot poison this lock (jobs run outside it), so
        // recovering the guard is safe.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Runs GPU jobs one at a time, in submission order, on a dedicated worker
/// thread. Jobs are closures that receive a [`CancelToken`].
///
/// [`JobQueue::set_paused`] stops new jobs from starting (Phase 3: file jobs
/// wait while a live recording holds the GPU). [`JobQueue::submit_front`]
/// queues a job ahead of everything [`JobQueue::submit`] queued (the
/// post-pass of a recording goes before imports queued while it recorded).
/// Dropping the queue waits for the running job and drops the queued ones.
pub struct JobQueue {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl JobQueue {
    pub fn new() -> Self {
        let shared = Arc::new(Shared::default());
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("meet-job-queue".into())
            .spawn(move || worker_loop(&worker_shared))
            .expect("spawn job queue worker");
        Self {
            shared,
            worker: Some(worker),
        }
    }

    /// Enqueues a job at the end.
    pub fn submit(&self, job_id: JobId, job: impl FnOnce(&CancelToken) + Send + 'static) {
        let mut st = self.shared.lock();
        st.queue.push_back(Queued {
            id: job_id,
            token: CancelToken::default(),
            job: Box::new(job),
            front: false,
        });
        self.shared.changed.notify_all();
    }

    /// Enqueues a job ahead of every job queued with [`Self::submit`], after
    /// the ones queued with `submit_front` before it (those keep their
    /// order). A running job is never interrupted.
    pub fn submit_front(&self, job_id: JobId, job: impl FnOnce(&CancelToken) + Send + 'static) {
        let mut st = self.shared.lock();
        let at = st.queue.iter().take_while(|q| q.front).count();
        st.queue.insert(
            at,
            Queued {
                id: job_id,
                token: CancelToken::default(),
                job: Box::new(job),
                front: true,
            },
        );
        self.shared.changed.notify_all();
    }

    /// Cancels a queued job (it never runs) or signals a running one.
    pub fn cancel(&self, job_id: &JobId) -> CancelOutcome {
        let mut st = self.shared.lock();
        if let Some((id, token)) = &st.running {
            if id == job_id {
                token.cancel();
                return CancelOutcome::Signalled;
            }
        }
        if let Some(pos) = st.queue.iter().position(|q| &q.id == job_id) {
            st.queue.remove(pos);
            self.shared.changed.notify_all();
            return CancelOutcome::Dequeued;
        }
        CancelOutcome::NotFound
    }

    /// The running job, if any.
    pub fn running(&self) -> Option<JobId> {
        self.shared
            .lock()
            .running
            .as_ref()
            .map(|(id, _)| id.clone())
    }

    /// Queued (not yet running) jobs in order.
    pub fn queued(&self) -> Vec<JobId> {
        self.shared
            .lock()
            .queue
            .iter()
            .map(|q| q.id.clone())
            .collect()
    }

    /// While paused, the running job finishes but no new job starts.
    pub fn set_paused(&self, paused: bool) {
        self.shared.lock().paused = paused;
        self.shared.changed.notify_all();
    }

    /// New jobs wait (a recording holds the GPU).
    pub fn is_paused(&self) -> bool {
        self.shared.lock().paused
    }

    /// Blocks until nothing is running and, unless paused, nothing is queued.
    pub fn wait_idle(&self) {
        let mut st = self.shared.lock();
        while st.running.is_some() || (!st.paused && !st.queue.is_empty()) {
            st = self
                .shared
                .changed
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Default for JobQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for JobQueue {
    fn drop(&mut self) {
        {
            let mut st = self.shared.lock();
            st.shutdown = true;
            st.queue.clear();
            self.shared.changed.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn worker_loop(shared: &Shared) {
    loop {
        let (token, job) = {
            let mut st = shared.lock();
            loop {
                if st.shutdown {
                    return;
                }
                if !st.paused {
                    if let Some(q) = st.queue.pop_front() {
                        // Mark running in the same critical section as the pop,
                        // so observers never see the job in neither place.
                        st.running = Some((q.id, q.token.clone()));
                        break (q.token, q.job);
                    }
                }
                st = shared.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        shared.changed.notify_all();
        // A panicking job must not kill the worker; the job is responsible for
        // reporting its own failure through its event callback.
        let _ = catch_unwind(AssertUnwindSafe(|| job(&token)));
        shared.lock().running = None;
        shared.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::watched::Watched;
    use crate::store::{MemoryStore, NewMeeting, RunStore, SqliteStore, StoreError};
    use crate::transcript::{build_transcript, SegmentOptions, TranscriptWord};
    use crate::types::Channel;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    fn id(s: &str) -> JobId {
        JobId(s.to_owned())
    }

    #[test]
    fn interrupted_imports_become_failed() {
        use crate::store::Store;
        let store = MemoryStore::new();
        let new = |title: &str, source: Source, status: MeetingStatus| {
            store
                .create_meeting(NewMeeting {
                    title: title.into(),
                    source,
                    source_path: None,
                    language: "en".into(),
                    diarize_mic: false,
                    started_at: 1,
                    status,
                })
                .unwrap()
                .id
        };
        let stuck = new("stuck import", Source::File, MeetingStatus::Processing);
        let live = new("live", Source::Live, MeetingStatus::Processing);
        let done = new("done", Source::File, MeetingStatus::Done);
        let r = recover_interrupted_imports(&store).unwrap();
        assert_eq!(r, vec![(stuck, "stuck import".to_owned())]);
        let status = |id| store.get_meeting(id).unwrap().meeting.status;
        assert_eq!(status(stuck), MeetingStatus::Failed);
        assert_eq!(
            status(live),
            MeetingStatus::Processing,
            "live recovery owns it"
        );
        assert_eq!(status(done), MeetingStatus::Done);
        assert!(recover_interrupted_imports(&store).unwrap().is_empty());
    }

    /// Imports as a crash can leave them, and what the next start makes of
    /// them. The transcript is stored whole or not at all.
    fn after_a_crash(store: &dyn RunStore) {
        let run = |m, kind, words: bool, status| {
            let run = store.create_run(m, kind, serde_json::json!({})).unwrap().id;
            let said = TranscriptWord {
                channel: Channel::Source,
                start_ms: 0,
                end_ms: 300,
                text: "hello".into(),
                confidence: None,
                speaker: "spk_0".into(),
                raw_label: None,
                raw_text: None,
                margin: None,
                overlap: false,
            };
            let said = if words { vec![said] } else { vec![] };
            let said = build_transcript(&said, &SegmentOptions::default());
            store.insert_transcript(run, &said).unwrap();
            if status != RunStatus::Running {
                store.finish_run(run, status).unwrap();
            }
            run
        };
        let meeting = |title: &str, source, status| {
            let new = NewMeeting {
                title: title.into(),
                source,
                source_path: None,
                language: "en".into(),
                diarize_mic: false,
                started_at: 1,
                status,
            };
            store.create_meeting(new).unwrap().id
        };
        use MeetingStatus::{Done, Failed, Processing};
        let busy = |title: &str| meeting(title, Source::File, Processing);

        // Finished, and shown now.
        let not_marked = busy("before it was marked as finished");
        run(not_marked, RunKind::File, true, RunStatus::Running);
        let not_shown = busy("before it was shown");
        run(not_shown, RunKind::File, true, RunStatus::Done);
        let silent = busy("nobody said anything");
        run(silent, RunKind::File, false, RunStatus::Done);
        let shown = busy("shown, but the meeting was not marked");
        let of_shown = run(shown, RunKind::File, true, RunStatus::Done);
        store.set_current_run(shown, of_shown).unwrap();
        let told = meeting("could not be shown", Source::File, Failed);
        run(told, RunKind::File, true, RunStatus::Done);
        // Not finished.
        let no_words = busy("before the transcript was stored");
        run(no_words, RunKind::File, false, RunStatus::Running);
        let no_run = busy("before the engine ran");
        let failed = meeting("the engine failed", Source::File, Failed);
        run(failed, RunKind::File, false, RunStatus::Failed);
        // No import: the words of a live run arrive bit by bit.
        let live = meeting("live", Source::Live, Processing);
        run(live, RunKind::Live, true, RunStatus::Running);
        let of_live = busy("a live run");
        run(of_live, RunKind::Live, true, RunStatus::Running);

        let mut again = recover_interrupted_imports(store).unwrap();
        again.sort();
        let again: Vec<_> = again.into_iter().map(|(m, _)| m).collect();
        assert_eq!(again, [no_words, no_run, of_live]);
        let now = |m| {
            let d = store.get_meeting(m).unwrap();
            let words = store.get_words(m, i64::MIN, i64::MAX).unwrap().len();
            let run = d.current_run.map(|r| r.status);
            (d.meeting.status, run, words)
        };
        for m in [not_marked, not_shown, shown, told] {
            assert_eq!(now(m), (Done, Some(RunStatus::Done), 1), "meeting {m}");
        }
        assert_eq!(now(silent), (Done, Some(RunStatus::Done), 0));
        for m in [no_words, no_run, failed, of_live] {
            assert_eq!(now(m), (Failed, None, 0), "meeting {m}");
        }
        assert_eq!(now(live), (Processing, None, 0));

        let all = || {
            let meetings = store.list_meetings().unwrap();
            let all = meetings
                .iter()
                .map(|m| (store.get_meeting(m.id), store.list_runs(m.id)));
            format!("{:?}", all.collect::<Vec<_>>())
        };
        let before = all();
        assert!(recover_interrupted_imports(store).unwrap().is_empty());
        assert_eq!(all(), before);
    }

    #[test]
    fn a_finished_import_is_shown_at_the_next_start() {
        after_a_crash(&SqliteStore::open_in_memory().unwrap());
        after_a_crash(&MemoryStore::new());
    }

    /// The switch fails at the next start, too. The import is done all the
    /// same, nobody is told to do it again, and the start after it shows the
    /// transcript. Other meetings are not held up.
    fn cannot_be_shown_yet(store: &dyn RunStore) {
        let new = |title: &str| {
            let new = NewMeeting {
                title: title.into(),
                source: Source::File,
                source_path: None,
                language: "en".into(),
                diarize_mic: false,
                started_at: 1,
                status: MeetingStatus::Processing,
            };
            let m = store.create_meeting(new).unwrap().id;
            let run = store.create_run(m, RunKind::File, serde_json::json!({}));
            (m, run.unwrap().id)
        };
        let (kept, run) = new("kept");
        store.finish_run(run, RunStatus::Done).unwrap();
        let (gone, _) = new("not finished");
        let writes = Mutex::new(Vec::new());
        let full = Watched::new(store, |write| {
            writes.lock().unwrap().push(write);
            match write {
                "complete_run" => Err(StoreError::Backend("the disk is full".into())),
                _ => Ok(()),
            }
        });
        let status = |m| store.get_meeting(m).unwrap().meeting.status;
        let failed = recover_interrupted_imports(&full).unwrap();
        assert_eq!(failed, [(gone, "not finished".to_owned())]);
        let statuses = [MeetingStatus::Done, MeetingStatus::Failed];
        assert_eq!([status(kept), status(gone)], statuses);
        let shown = || store.get_meeting(kept).unwrap().current_run.map(|r| r.id);
        assert_eq!(shown(), None);
        writes.lock().unwrap().clear();
        assert!(recover_interrupted_imports(&full).unwrap().is_empty());
        assert_eq!(*writes.lock().unwrap(), ["complete_run"]);
        assert!(recover_interrupted_imports(store).unwrap().is_empty());
        assert_eq!(shown(), Some(run));
        assert_eq!([status(kept), status(gone)], statuses);
    }

    #[test]
    fn a_finished_import_that_cannot_be_shown_waits_for_the_start_after() {
        cannot_be_shown_yet(&SqliteStore::open_in_memory().unwrap());
        cannot_be_shown_yet(&MemoryStore::new());
    }

    #[test]
    fn last_engine_log_is_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        assert!(last_engine_log(dir.path(), 100).is_none());
        for (uid, text) in [("A", "old run\n"), ("B", "first line\nsecond line\n")] {
            std::fs::create_dir_all(dir.path().join(uid)).unwrap();
            std::fs::write(dir.path().join(uid).join("engine.log"), text).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let (path, tail) = last_engine_log(dir.path(), 100).unwrap();
        assert!(path.ends_with("B/engine.log") || path.ends_with("B\\engine.log"));
        assert_eq!(tail, "first line\nsecond line");
        assert_eq!(last_engine_log(dir.path(), 14).unwrap().1, "second line");
    }

    #[test]
    fn runs_jobs_one_at_a_time_in_order() {
        let q = JobQueue::new();
        let active = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::new()));
        for n in 0..5 {
            let active = Arc::clone(&active);
            let order = Arc::clone(&order);
            q.submit(id(&n.to_string()), move |_| {
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0, "overlapping jobs");
                std::thread::sleep(Duration::from_millis(5));
                order.lock().unwrap().push(n);
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
        q.wait_idle();
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn cancel_queued_and_running() {
        let q = JobQueue::new();
        let (started_tx, started_rx) = mpsc::channel();
        let (saw_cancel_tx, saw_cancel_rx) = mpsc::channel();
        q.submit(id("a"), move |token| {
            started_tx.send(()).unwrap();
            while !token.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            saw_cancel_tx.send(()).unwrap();
        });
        let ran_b = Arc::new(AtomicBool::new(false));
        let ran_b2 = Arc::clone(&ran_b);
        q.submit(id("b"), move |_| ran_b2.store(true, Ordering::SeqCst));

        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(q.running(), Some(id("a")));
        assert_eq!(q.queued(), vec![id("b")]);
        assert_eq!(q.cancel(&id("b")), CancelOutcome::Dequeued);
        assert_eq!(q.cancel(&id("a")), CancelOutcome::Signalled);
        saw_cancel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        q.wait_idle();
        assert!(!ran_b.load(Ordering::SeqCst));
        assert_eq!(q.cancel(&id("zzz")), CancelOutcome::NotFound);
    }

    #[test]
    fn submit_front_goes_ahead_of_submitted_jobs_in_order() {
        let q = JobQueue::new();
        q.set_paused(true);
        assert!(q.is_paused());
        let order = Arc::new(Mutex::new(Vec::new()));
        let job = |name: &'static str| {
            let order = Arc::clone(&order);
            move |_: &CancelToken| order.lock().unwrap().push(name)
        };
        q.submit(id("import-1"), job("import-1"));
        q.submit(id("import-2"), job("import-2"));
        q.submit_front(id("post-pass-1"), job("post-pass-1"));
        q.submit_front(id("post-pass-2"), job("post-pass-2"));
        q.submit(id("import-3"), job("import-3"));
        assert_eq!(
            q.queued(),
            [
                "post-pass-1",
                "post-pass-2",
                "import-1",
                "import-2",
                "import-3"
            ]
            .map(id)
        );
        assert_eq!(q.cancel(&id("post-pass-2")), CancelOutcome::Dequeued);
        q.set_paused(false);
        assert!(!q.is_paused());
        q.wait_idle();
        assert_eq!(
            *order.lock().unwrap(),
            ["post-pass-1", "import-1", "import-2", "import-3"]
        );
    }

    #[test]
    fn paused_queue_holds_jobs_and_panics_do_not_kill_the_worker() {
        let q = JobQueue::new();
        q.set_paused(true);
        let ran = Arc::new(AtomicUsize::new(0));
        q.submit(id("boom"), |_| panic!("job failure"));
        let r = Arc::clone(&ran);
        q.submit(id("after"), move |_| {
            r.fetch_add(1, Ordering::SeqCst);
        });
        q.wait_idle();
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(q.queued().len(), 2);
        q.set_paused(false);
        q.wait_idle();
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }
}
