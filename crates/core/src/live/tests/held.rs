//! Another program has the database while a recording runs. Whoever takes the
//! sound never waits for it; the live clock is stored by the event thread,
//! with or without live text.

use std::collections::BTreeSet;

use super::finished::{both, forever, Shared};
use super::*;
use crate::store::watched::Watched;
use crate::store::StoreError;

/// Another program takes the database and gives it back after `ms`.
fn hold(db: rusqlite::Connection, ms: u64) {
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        db.execute_batch("ROLLBACK").unwrap();
    });
}

/// Noise in which every sample tells the next one.
fn sample(n: i64) -> i16 {
    ((n * STEP).rem_euclid(PERIOD) - 10_000) as i16
}
fn next(s: i16) -> i16 {
    ((i64::from(s) + 10_000 + STEP) % PERIOD - 10_000) as i16
}
const STEP: i64 = 7_919;
const PERIOD: i64 = 20_001;

/// That noise on both channels, four times faster than real time: the buffer
/// of a capture is full after 5 s.
fn noise(ctx: &mut LiveContext) {
    let epoch = qpc_now_100ns();
    ctx.sources = Arc::new(move |_, ring| {
        let source = SignalSource::start(epoch, 4.0, Arc::new(sample), ring);
        Ok(Box::new(source) as Box<dyn PacketSource>)
    });
}

/// Both clocks are stored from the first sample to the last, without a hole.
fn assert_clock(db: &dyn RunStore, m: MeetingId, samples: [u64; 2]) {
    for (channel, samples) in [Channel::Mic, Channel::Loopback].into_iter().zip(samples) {
        let anchors = db.clock_anchors(m, channel).unwrap();
        let at: Vec<i64> = anchors.iter().map(|a| a.sample_index).collect();
        assert!(!at.is_empty(), "{channel}: no clock");
        assert_eq!((at[0], at[at.len() - 1]), (0, samples as i64), "{channel}");
        let holes = at.windows(2).filter(|w| w[1] - w[0] > 17_000);
        assert_eq!(holes.count(), 0, "{channel}: {at:?}");
    }
}

#[test]
fn a_database_held_for_half_a_minute_costs_no_sound() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, store, _) = context(dir.path(), None);
    // Both channels play the same.
    store.set_setting(settings::ECHO_MODE, "off").unwrap();
    noise(&mut ctx);
    let sink = Arc::new(WarnSink::default());
    let rec = Recorder::start(ctx.clone(), StartOptions::default(), sink.clone()).unwrap();
    let (m, folder) = (rec.meeting_id(), rec.folder().to_path_buf());
    let wait = Duration::from_secs(10);
    wait_until(wait, || rec.status().revisions.len() == 2);

    let db = rusqlite::Connection::open(dir.path().join("diarist.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let held = Instant::now();
    // The user goes on with something else meanwhile.
    while held.elapsed() < Duration::from_secs(30) {
        let refused = store.set_setting("something", "else").unwrap_err();
        assert!(refused.is_locked(), "{refused}");
        std::thread::sleep(Duration::from_millis(100));
    }
    db.execute_batch("ROLLBACK").unwrap();

    // Words are stored again.
    let revisions = || rec.status().revisions.clone();
    let before = revisions();
    wait_until(wait, || revisions().iter().all(|(c, n)| *n > before[c]));
    assert!(revisions().iter().all(|(c, n)| *n > before[c]));
    let out = rec.stop().unwrap();
    let i = &out.issues;
    assert_eq!((i.gaps, i.gap_ms, i.jumps), (0, 0, 0));
    assert!(i.unsaved > 0, "words were refused: they are made again");
    // The clock is a matter for the log.
    let warnings = format!("{:?}", sink.warnings.lock().unwrap());
    assert!(!warnings.contains("clock"), "{warnings}");
    let report = out.post_pass.wait(Duration::from_secs(60)).unwrap();
    let report = report.unwrap();

    // Not one sample is missing or changed.
    let (pcm, _) = crate::audio::flac::decode_i16(&folder.join("playback.flac")).unwrap();
    for channel in 0..2 {
        let all: Vec<i16> = pcm.iter().skip(channel).step_by(2).copied().collect();
        let from = all.iter().position(|&s| s != 0).unwrap();
        let to = all.iter().rposition(|&s| s != 0).unwrap();
        let sound = &all[from..=to];
        assert!(sound.len() > 4 * 30 * 16_000, "{}", sound.len());
        let wrong = sound.windows(2).position(|w| w[1] != next(w[0]));
        assert_eq!(wrong, None, "channel {channel} of {}", sound.len());
    }
    assert_clock(&*store, m, [out.mic_samples, out.loopback_samples]);
    let words = store.run_words(report.current_run).unwrap();
    for (channel, samples) in [('p', out.mic_samples), ('q', out.loopback_samples)] {
        let said = words.iter().filter(|w| w.text.starts_with(channel));
        assert_eq!(said.count() as u64, samples / 16_000, "{channel}");
    }
}

/// Stop finishes the live run, which is on the screen already.
#[test]
fn a_database_held_at_stop_does_not_make_the_live_transcript_wait() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, store, _) = context(dir.path(), None);
    store.set_setting(settings::ECHO_MODE, "off").unwrap();
    store.set_setting(settings::KEEP_LIVE_RUNS, "true").unwrap();
    let db: Shared = store;
    let other = rusqlite::Connection::open(dir.path().join("diarist.db")).unwrap();
    let other = Mutex::new(Some(other));
    ctx.store = Arc::new(Watched::new(forever(&db), move |write| {
        if write == "complete_run" {
            // The store waits once in vain, and then not for long.
            if let Some(other) = other.lock().unwrap().take() {
                hold(other, 6_500);
            }
        }
        Ok(())
    }));
    let sink = Arc::new(Sink::default());
    let rec = Recorder::start(ctx.clone(), StartOptions::default(), sink).unwrap();
    let (m, live) = (rec.meeting_id(), rec.run_id());
    std::thread::sleep(Duration::from_millis(2_300));
    ctx.queue.set_paused(true);
    let out = rec.stop().unwrap();
    assert_eq!(db.pending_run(m).unwrap(), None);
    assert_eq!(db.get_run(live).unwrap().status, RunStatus::Done);
    ctx.queue.set_paused(false);
    let report = out.post_pass.wait(Duration::from_secs(60)).unwrap();
    assert_ne!(report.unwrap().current_run, live);
    // "Keep the live transcript" is on.
    assert!(db.get_run(live).is_ok());
}

/// There is no engine for live text.
struct NoEngine;
impl LiveEngine for NoEngine {
    fn open(
        &self,
        _: JobId,
        _: Channel,
        _: LiveOpts,
    ) -> crate::error::Result<Box<dyn LiveSession>> {
        Err(CoreError::Engine("no engine".into()))
    }
}

/// `db` behind one that keeps in `asked` which thread that takes sound asked
/// it for something, and refuses to finish a meeting while `fails`.
fn asked_by(db: &Shared, asked: &Arc<Mutex<BTreeSet<String>>>, fails: &Arc<AtomicBool>) -> Shared {
    let listen = |asked: &Arc<Mutex<BTreeSet<String>>>| {
        let asked = Arc::clone(asked);
        move |what: &str| {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or_default();
            if name.starts_with("pipeline-") {
                asked.lock().unwrap().insert(format!("{name}: {what}"));
            }
        }
    };
    let (write, read, fails) = (listen(asked), listen(asked), Arc::clone(fails));
    let writes: Shared = Arc::new(Watched::new(forever(db), move |what| {
        write(what);
        if what == "finish_meeting" && fails.load(Ordering::SeqCst) {
            return Err(StoreError::Backend("disk full".into()));
        }
        Ok(())
    }));
    Arc::new(Watched::reads(forever(&writes), move |what| {
        read(what);
        Ok(())
    }))
}

#[test]
fn the_clock_is_stored_without_live_text_and_when_stop_fails() {
    both(|db| {
        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, _, _) = context(dir.path(), None);
        db.set_setting(settings::ECHO_MODE, "off").unwrap();
        let asked = Arc::default();
        let fails = Arc::new(AtomicBool::new(true));
        ctx.store = asked_by(&db, &asked, &fails);
        ctx.live_engine = Arc::new(NoEngine);
        noise(&mut ctx);
        let sink = Arc::new(Sink::default());
        let rec = Recorder::start(ctx.clone(), StartOptions::default(), sink).unwrap();
        let (m, folder) = (rec.meeting_id(), rec.folder().to_path_buf());
        // A crash costs the last seconds of it at most.
        let stored = |c| db.clock_anchors(m, c).unwrap().len() >= 18;
        let both = || stored(Channel::Mic) && stored(Channel::Loopback);
        wait_until(Duration::from_secs(20), both);
        assert!(both());

        let failed = rec.stop().err().unwrap();
        assert_eq!(*asked.lock().unwrap(), BTreeSet::new());
        let samples = ["mic", "loopback"].map(|c| {
            let wav = hound::WavReader::open(folder.join(format!("{c}.wav"))).unwrap();
            u64::from(wav.duration())
        });
        assert_clock(&*db, m, samples);

        // The meeting is finished with it.
        fails.store(false, Ordering::SeqCst);
        let done = recover_stopped(&ctx, failed).ok().unwrap().unwrap();
        let report = done.post_pass.unwrap().wait(Duration::from_secs(60));
        report.unwrap().unwrap();
        assert_eq!(
            db.get_meeting(m).unwrap().meeting.status,
            MeetingStatus::Done
        );
    });
}

/// Another program has the database whenever the event thread wants to store the
/// clock, up to the last time at Stop. What Stop itself writes goes through.
#[test]
fn stop_stores_the_clock_that_is_missing() {
    both(|db| {
        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, _, _) = context(dir.path(), None);
        db.set_setting(settings::ECHO_MODE, "off").unwrap();
        ctx.store = Arc::new(Watched::new(forever(&db), |write| {
            let thread = std::thread::current();
            if write == "add_clock_anchors" && thread.name() == Some("live-events") {
                return Err(StoreError::Backend("database is locked".into()));
            }
            Ok(())
        }));
        noise(&mut ctx);
        let sink = Arc::new(Sink::default());
        let rec = Recorder::start(ctx.clone(), StartOptions::default(), sink).unwrap();
        let m = rec.meeting_id();
        std::thread::sleep(Duration::from_secs(2));
        let out = rec.stop().unwrap();
        assert_clock(&*db, m, [out.mic_samples, out.loopback_samples]);
        let report = out.post_pass.wait(Duration::from_secs(60)).unwrap();
        report.unwrap();
    });
}

/// Fails at the first word.
struct Broken;
impl LiveSink for Broken {
    fn words(&self, _: &WordsUpdate) {
        panic!("the window is gone")
    }
}

#[test]
fn the_clock_is_stored_when_the_event_thread_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, store, _) = context(dir.path(), None);
    store.set_setting(settings::ECHO_MODE, "off").unwrap();
    noise(&mut ctx);
    let rec = Recorder::start(ctx.clone(), StartOptions::default(), Arc::new(Broken)).unwrap();
    let m = rec.meeting_id();
    std::thread::sleep(Duration::from_secs(2));
    let out = rec.stop().unwrap();
    assert_eq!(out.issues.unfinished, 1);
    assert_clock(&*store, m, [out.mic_samples, out.loopback_samples]);
    let report = out.post_pass.wait(Duration::from_secs(60)).unwrap();
    report.unwrap();
}
