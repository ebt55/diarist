//! The stall monitor on synthetic speech and noise with made-up engines and,
//! `#[ignore]`d, on the public AMI meeting its numbers come from.

use super::*;
use crate::audio::echo::synth::{add_noise, db, talk, Rng};
use crate::audio::gain::{Agc, AgcConfig};
use crate::audio::pipeline::Level;
use crate::engine::live_ws::{Seen, TimeMap, Translator};
use crate::engine::{EngineWord, JobStats};
use crate::types::{Channel, JobId};

use serde_json::json;

const SEC: usize = 16_000;

/// A word: `(start, end)` in seconds.
type W = (f64, f64);

/// Plays audio and an engine's events to a monitor in real time (made-up
/// clock) and keeps what it reported, with the audio time in seconds.
struct Play {
    m: StallMonitor,
    base: Instant,
    seen: Vec<(f64, Stall)>,
    utt: u32,
}

impl Play {
    fn new() -> Self {
        Self {
            m: StallMonitor::new(StallLimits::default()),
            base: Instant::now(),
            seen: Vec::new(),
            utt: 0,
        }
    }

    fn at(&self, s: f64) -> Instant {
        self.base + Duration::from_secs_f64(s)
    }

    fn check(&mut self, s: f64) {
        while let Some(c) = self.m.check(self.at(s)) {
            self.seen.push((s, c));
        }
    }

    /// The whole of `x`; `events` arrive at their times (seconds).
    fn run(&mut self, x: &[f32], gain_db: &[f32], events: &[(f64, EngineEvent)]) {
        let mut next = events.iter().peekable();
        for (i, pcm) in x.as_chunks::<1_600>().0.iter().enumerate() {
            let s = i as f64 / 10.0;
            let gain = gain_db.get(i).copied().unwrap_or(0.0);
            self.m.frame(self.at(s + 0.1), &frame(i, pcm, gain));
            while let Some((_, ev)) = next.next_if(|(t, _)| *t <= s + 0.1) {
                self.m.event(ev);
            }
            self.check(s + 0.1);
        }
        // What the engine still sends when it is closed.
        next.for_each(|(_, ev)| self.m.event(ev));
    }

    /// An engine that returns `words` 0.6 s after each was said, a new
    /// utterance (with its final mark) after every pause of 0.4 s.
    fn speech(&mut self, x: &[f32], words: &[W]) {
        let events = answers(&mut self.utt, words);
        self.run(x, &[], &events);
    }

    fn kinds(&self) -> Vec<&'static str> {
        self.seen
            .iter()
            .map(|(_, c)| match c {
                Stall::Missing => "missing",
                Stall::Noticed => "notice",
                Stall::Fine => "back",
            })
            .collect()
    }

    fn assert_quiet(&self, what: &str) {
        assert!(self.seen.is_empty(), "{what}: {:?}", self.seen);
        assert_eq!(self.m.finish(), StallEnd::default(), "{what}");
    }
}

fn frame(i: usize, pcm: &[f32], gain_db: f32) -> Frame {
    let pcm: Vec<i16> = pcm.iter().map(|v| (v * 32_768.0).round() as i16).collect();
    Frame {
        channel: Channel::Mic,
        start_sample: (i * 1_600) as u64,
        pts_us: i as u64 * FRAME_US,
        level: Level::of(&pcm),
        pcm,
        gain_db,
        raw_peak_dbfs: -100.0,
    }
}

fn utterance(utt: u32, rev: u32, words: &[(W, &str)]) -> EngineEvent {
    EngineEvent::Utterance {
        job_id: JobId("j".into()),
        channel: Channel::Mic,
        utt,
        rev,
        words: words
            .iter()
            .map(|((a, b), text)| EngineWord {
                t0_us: (a * 1e6) as u64,
                t1_us: (b * 1e6) as u64,
                text: (*text).into(),
                conf: None,
                spk: None,
            })
            .collect(),
    }
}

fn final_until(s: f64) -> EngineEvent {
    EngineEvent::TextFinalUntil {
        job_id: JobId("j".into()),
        channel: Channel::Mic,
        t_us: (s * 1e6) as u64,
    }
}

fn answers(utt: &mut u32, words: &[W]) -> Vec<(f64, EngineEvent)> {
    let mut out = Vec::new();
    let mut open: Vec<(W, &str)> = Vec::new();
    for (i, &w) in words.iter().enumerate() {
        open.push((w, "word"));
        out.push((w.1 + 0.6, utterance(*utt, open.len() as u32 - 1, &open)));
        if words.get(i + 1).is_none_or(|n| n.0 - w.1 >= 0.4) {
            out.push((w.1 + 0.6, final_until(w.1)));
            *utt += 1;
            open.clear();
        }
    }
    out
}

/// `len` seconds with speech-like sound at -28 dBFS in `turns`; the words.
fn speech(seed: u64, len: f64, turns: &[W]) -> (Vec<f32>, Vec<W>) {
    let mut rng = Rng::new(seed);
    let mut x = vec![0.0f32; (len * SEC as f64) as usize];
    let mut words = Vec::new();
    for &(a, b) in turns {
        let (from, to) = ((a * SEC as f64) as usize, (b * SEC as f64) as usize);
        words.extend(talk(&mut rng, &mut x, from, to, db(-28.0)));
    }
    add_noise(&mut x, seed, db(-70.0));
    let s = |n: usize| n as f64 / SEC as f64;
    (x, words.iter().map(|&(a, b)| (s(a), s(b))).collect())
}

/// The changes, with their times, of a session that was given `said` words
/// per 5 s (0.3 s each) and returned what `heard` makes of them.
pub(crate) fn replay(
    seed: u64,
    said: &[usize],
    heard: impl FnOnce(Vec<W>) -> Vec<W>,
) -> Vec<(f64, Stall)> {
    let turn = |(i, n): (usize, &usize)| {
        let from = i as f64 * 5.0;
        (from, from + (*n as f64 * 0.3).min(4.5))
    };
    let turns: Vec<W> = said.iter().enumerate().map(turn).collect();
    let (x, words) = speech(seed, said.len() as f64 * 5.0, &turns);
    let mut p = Play::new();
    p.speech(&x, &heard(words));
    p.seen
}

/// Turns of 8 s with 1 s between them.
fn turns(len: f64) -> Vec<W> {
    (0..(len / 9.0) as usize)
        .map(|k| (k as f64 * 9.0, k as f64 * 9.0 + 8.0))
        .collect()
}

#[test]
fn speech_with_its_words_is_quiet_also_when_a_third_of_them_are_lost() {
    let (x, words) = speech(1, 126.0, &turns(126.0));
    let mut p = Play::new();
    p.speech(&x, &words);
    p.assert_quiet("every word");
    let mut rng = Rng::new(5);
    let heard: Vec<W> = words.into_iter().filter(|_| rng.unit() < 0.67).collect();
    let mut p = Play::new();
    p.speech(&x, &heard);
    p.assert_quiet("two words of three");
}

#[test]
fn speech_without_words_is_missing_text_and_then_a_notice() {
    let (x, _) = speech(2, 63.0, &turns(63.0));
    let mut p = Play::new();
    // The runtime's empty finals and final marks are not text.
    let empty: Vec<(f64, EngineEvent)> = (1..60)
        .flat_map(|s| {
            let s = f64::from(s);
            [(s, utterance(0, 0, &[])), (s, final_until(s))]
        })
        .collect();
    p.run(&x, &[], &empty);
    assert_eq!(p.kinds(), ["missing", "notice"], "{:?}", p.seen);
    // 4 s of voiced sound and 5 s to answer it; 15 s of it for the notice.
    assert!((9.0..15.0).contains(&p.seen[0].0), "{:?}", p.seen);
    assert!((20.0..40.0).contains(&p.seen[1].0), "{:?}", p.seen);
    // It was reported: the end adds nothing.
    assert_eq!(p.m.finish(), StallEnd::default());
}

#[test]
fn a_few_stray_words_do_not_hide_a_stall() {
    // What two sessions on one batching Vulkan server returned: two or three
    // words every 10 to 20 s.
    let (x, words) = speech(3, 90.0, &turns(90.0));
    let stray: Vec<W> = (0..6)
        .flat_map(|k| {
            let from = f64::from(k) * 15.0;
            words.iter().filter(move |w| w.0 >= from).take(3).copied()
        })
        .collect();
    let mut p = Play::new();
    p.speech(&x, &stray);
    assert_eq!(p.kinds(), ["missing", "notice"], "{:?}", p.seen);
    assert!(p.seen[1].0 < 60.0, "{:?}", p.seen);
}

/// The WebSocket adapter spreads a partial's words evenly from its start to
/// now, so stray words in one partial account for all the sound in between.
#[test]
fn stray_words_in_one_partial_hide_a_stall_until_the_final_at_most() {
    let (x, words) = speech(15, 72.0, &turns(72.0));
    let delta = |text: &str, at: f64| {
        json!({"type": "conversation.item.input_audio_transcription.delta",
               "delta": text, "audio_processed": at})
    };
    let events = |server: &[(f64, serde_json::Value)]| -> Vec<(f64, EngineEvent)> {
        let mut tr = Translator::new(JobId("j".into()), Channel::Mic, false);
        let mut map = TimeMap::default();
        map.record(0, 72 * 16_000);
        let mut seen = Seen::default();
        server
            .iter()
            .flat_map(|(at, v)| {
                let evs = tr.on_server_event(v, &map, &mut seen);
                evs.into_iter().map(|e| (*at, e)).collect::<Vec<_>>()
            })
            .collect()
    };
    // `n` words, one every `step` seconds.
    let said = "well it's the make sure that we were designing now";
    let stray = |n: usize, step: f64| -> Vec<(f64, serde_json::Value)> {
        let heard = said.split(' ').take(n).enumerate();
        heard
            .map(|(k, word)| (k as f64 * step + 2.0, word))
            .map(|(at, word)| (at, delta(&format!(" {word}"), at - 0.2)))
            .collect()
    };
    // 15 s apart: found before the second.
    let mut p = Play::new();
    p.run(&x, &[], &events(&stray(5, 15.0)));
    assert_eq!(p.kinds().first(), Some(&"missing"), "{:?}", p.seen);
    assert!(p.seen[0].0 < 17.0, "{:?}", p.seen);
    // 7 s apart: nothing while the partial grows ...
    let mut server = stray(10, 7.0);
    let mut p = Play::new();
    p.run(&x, &[], &events(&server));
    assert!(p.seen.is_empty(), "{:?}", p.seen);
    // ... and without a final the session is unfinished.
    assert!(p.m.finish().open);
    // The final has the words' real times.
    let real: Vec<_> = (said.split(' ').enumerate())
        .map(|(k, word)| (k as f64 * 7.0 + 1.3, word))
        .map(|(t, word)| json!({"word": word, "start": t, "end": t + 0.3}))
        .collect();
    server.push((
        70.0,
        json!({"type": "conversation.item.input_audio_transcription.completed",
               "audio_processed": 69.8, "transcript": said, "words": real}),
    ));
    let mut p = Play::new();
    p.run(&x, &[], &events(&server));
    assert_eq!(p.kinds().first(), Some(&"missing"), "{:?}", p.seen);
    assert!(p.seen[0].0 > 69.0, "{:?}", p.seen);
    assert!(!p.m.finish().open);
    // A partial that grows with the speech is text all along.
    let mut said = 0;
    let server: Vec<_> = (0..70)
        .filter_map(|s| {
            let at = f64::from(s) + 0.9;
            let n = words.iter().filter(|w| w.1 <= at - 0.5).count();
            let new = " word".repeat(n - said);
            said = n;
            (!new.is_empty()).then(|| (at, delta(&new, at)))
        })
        .collect();
    let mut p = Play::new();
    p.run(&x, &[], &events(&server));
    assert!(p.seen.is_empty(), "{:?}", p.seen);
    let end = p.m.finish();
    assert!(!end.missing && end.open, "{end:?}");
}

#[test]
fn silence_noise_hum_and_typing_are_quiet() {
    let n = 60 * SEC;
    let noise = |level: f32| {
        let mut x = vec![0.0f32; n];
        add_noise(&mut x, 9, db(level));
        x
    };
    let hum = |hz: f32| -> Vec<f32> {
        (0..n)
            .map(|i| 0.05 * (i as f32 / SEC as f32 * hz * std::f32::consts::TAU).sin())
            .collect()
    };
    // Six 10 ms clicks a second at -10 dBFS over a quiet room.
    let mut typing = noise(-75.0);
    let mut rng = Rng::new(4);
    for k in 0..360 {
        for v in &mut typing[k * SEC / 6..][..160] {
            *v += 0.5 * rng.noise();
        }
    }
    for (what, x) in [
        ("digital silence", vec![0.0; n]),
        ("a quiet room", noise(-65.0)),
        ("a loud fan", noise(-30.0)),
        ("mains hum", hum(100.0)),
        ("a tone", hum(1_000.0)),
        ("typing", typing),
    ] {
        let mut p = Play::new();
        p.run(&x, &[], &[]);
        p.assert_quiet(what);
    }
    // A noise that sets in is the floor before it could show a notice.
    let mut onset = vec![0.0f32; n];
    add_noise(&mut onset[20 * SEC..], 9, db(-30.0));
    let mut p = Play::new();
    p.run(&onset, &[], &[]);
    assert!(!p.kinds().contains(&"notice"), "{:?}", p.seen);
}

#[test]
fn a_room_the_automatic_gain_raises_is_not_speech() {
    // Speech, then 40 s of the room at -75 dBFS, which the gain lifts to
    // -35 over a few seconds.
    let (mut x, words) = speech(6, 60.0, &turns(18.0));
    add_noise(&mut x, 7, db(-75.0));
    let mut agc = Agc::new(AgcConfig::default());
    let mut gain = Vec::new();
    for f in x.chunks_mut(1_600) {
        agc.process_f32(f);
        gain.push(agc.gain_db());
    }
    assert!(gain.last().is_some_and(|g| *g > 35.0), "{:?}", gain.last());
    let mut p = Play::new();
    let events = answers(&mut 0, &words);
    p.run(&x, &gain, &events);
    p.assert_quiet("a raised room");
}

#[test]
fn audio_handed_over_at_once_gets_time_to_be_answered() {
    // The server took 10 s to start: the feed's queue arrives in one go and
    // the engine works through it in 3 s, then keeps up.
    let (x, words) = speech(8, 27.0, &turns(27.0));
    let mut p = Play::new();
    let events = answers(&mut 0, &words);
    let mut next = events.iter().peekable();
    for (i, pcm) in x.as_chunks::<1_600>().0.iter().enumerate() {
        let s = i as f64 / 10.0;
        let wall = s.max(10.0);
        p.m.frame(p.at(wall), &frame(i, pcm, 0.0));
        // The answer to audio of time t comes at 10 + 0.3 t, then live.
        while let Some((_, ev)) = next.next_if(|(t, _)| t.max(10.0 + 0.3 * t) <= wall) {
            p.m.event(ev);
        }
        p.check(wall);
    }
    next.for_each(|(_, ev)| p.m.event(ev));
    p.assert_quiet("a late start");
}

#[test]
fn returning_words_end_the_notice_and_a_second_stall_counts_again() {
    let (x, words) = speech(10, 162.0, &turns(162.0));
    let heard: Vec<W> = words
        .into_iter()
        .filter(|w| (45.0..90.0).contains(&w.0))
        .collect();
    let mut p = Play::new();
    p.speech(&x, &heard);
    assert_eq!(
        p.kinds(),
        ["missing", "notice", "back", "missing", "notice"],
        "{:?}",
        p.seen
    );
    // The words returned at 45 s; 8 s of sound with them ends the notice.
    assert!((52.0..60.0).contains(&p.seen[2].0), "{:?}", p.seen);
    // The healthy minute before the second stall does not hide it.
    assert!((99.0..110.0).contains(&p.seen[3].0), "{:?}", p.seen);
}

#[test]
fn a_notice_ends_when_the_sound_is_gone() {
    let (x, _) = speech(11, 120.0, &turns(45.0));
    let mut p = Play::new();
    p.run(&x, &[], &[]);
    assert_eq!(p.kinds(), ["missing", "notice", "back"], "{:?}", p.seen);
}

#[test]
fn words_that_are_taken_back_or_unknown_are_not_text() {
    let (x, words) = speech(12, 45.0, &turns(45.0));
    // Each turn: a partial with its words, then an empty final.
    let mut events = Vec::new();
    for (k, turn) in turns(45.0).iter().enumerate() {
        let said: Vec<(W, &str)> = words
            .iter()
            .filter(|w| (turn.0..turn.1).contains(&w.0))
            .map(|w| (*w, "word"))
            .collect();
        events.push((turn.1 + 0.5, utterance(k as u32, 0, &said)));
        events.push((turn.1 + 0.9, utterance(k as u32, 1, &[])));
        events.push((turn.1 + 0.9, final_until(turn.1)));
    }
    let mut p = Play::new();
    p.run(&x, &[], &events);
    assert!(p.kinds().contains(&"missing"), "{:?}", p.seen);
    assert!(!p.m.finish().open);

    let unknown: Vec<(W, &str)> = words.iter().map(|w| (*w, "<unk><unk>e<unk>")).collect();
    let events: Vec<_> = unknown
        .iter()
        .enumerate()
        .map(|(i, w)| (w.0 .1 + 0.6, utterance(i as u32, 0, &[*w])))
        .collect();
    let mut p = Play::new();
    p.run(&x, &[], &events);
    assert!(p.kinds().contains(&"missing"), "{:?}", p.seen);
}

#[test]
fn a_last_phrase_without_words_is_missing_at_the_end() {
    // "... and that is all." - a pause - "See you all next week."
    let (x, words) = speech(13, 32.0, &[(0.0, 24.0), (26.0, 29.6)]);
    let mut p = Play::new();
    p.speech(&x, &words);
    p.assert_quiet("the phrase has its words");
    let heard: Vec<W> = words.iter().filter(|w| w.0 < 25.0).copied().collect();
    let mut p = Play::new();
    p.speech(&x, &heard);
    assert!(p.seen.is_empty(), "{:?}", p.seen);
    assert_eq!(
        p.m.finish(),
        StallEnd {
            missing: true,
            open: false
        }
    );
    // The same phrase a minute before the end is one of the words any engine
    // drops now and then.
    let (x, words) = speech(13, 90.0, &[(0.0, 24.0), (26.0, 29.6)]);
    let heard: Vec<W> = words.into_iter().filter(|w| w.0 < 25.0).collect();
    let mut p = Play::new();
    p.speech(&x, &heard);
    p.assert_quiet("one phrase of many");
}

#[test]
fn a_short_stall_is_reported_when_it_ends() {
    // 9 s of speech get no words, too few for a notice; then they are back.
    let (x, words) = speech(17, 60.0, &[(0.0, 9.0), (14.0, 44.0)]);
    let heard: Vec<W> = words.into_iter().filter(|w| w.0 > 12.0).collect();
    let mut p = Play::new();
    p.speech(&x, &heard);
    assert_eq!(p.kinds(), ["missing", "back"], "{:?}", p.seen);
}

#[test]
fn a_short_sound_after_the_last_word_is_not_a_lost_phrase() {
    // A chair, a breath, the chime of the call that ends.
    let (x, words) = speech(16, 30.0, &[(0.0, 24.0), (26.0, 27.8)]);
    let heard: Vec<W> = words.into_iter().filter(|w| w.0 < 25.0).collect();
    let missing = |limits: StallLimits| {
        let mut p = Play::new();
        p.m = StallMonitor::new(limits);
        p.speech(&x, &heard);
        assert!(p.seen.is_empty(), "{:?}", p.seen);
        p.m.finish().missing
    };
    assert!(!missing(StallLimits::default()));
    // The sound counts: a limit of 1 s takes it for a phrase.
    assert!(missing(StallLimits {
        tail: Duration::from_secs(1),
        ..StallLimits::default()
    }));
}

#[test]
fn short_remarks_without_any_words_add_up_over_the_session() {
    // A listener's six remarks of 1.5 s, one every 80 s: no minute holds 4 s.
    let remarks: Vec<W> = (0..6)
        .map(|k| (f64::from(k) * 80.0, f64::from(k) * 80.0 + 1.5))
        .collect();
    let (x, words) = speech(14, 480.0, &remarks);
    let mut p = Play::new();
    p.speech(&x, &words);
    p.assert_quiet("remarks with their words");
    let mut p = Play::new();
    p.run(&x, &[], &[]);
    assert!(p.seen.is_empty(), "{:?}", p.seen);
    assert!(p.m.finish().missing);
}

#[test]
fn words_after_the_last_final_mark_are_open() {
    let open = |events: &[EngineEvent]| {
        let mut m = StallMonitor::new(StallLimits::default());
        events.iter().for_each(|e| m.event(e));
        m.finish().open
    };
    let word = |utt, rev, b: f64| utterance(utt, rev, &[((b - 0.5, b), "word")]);
    let done = EngineEvent::Done {
        job_id: JobId("j".into()),
        stats: JobStats::default(),
    };
    assert!(!open(std::slice::from_ref(&done)));
    assert!(open(&[word(0, 0, 1.0), done.clone()]));
    assert!(!open(&[word(0, 0, 1.0), final_until(1.0), done.clone()]));
    assert!(open(&[word(0, 0, 1.0), final_until(1.0), word(1, 0, 2.0)]));
    // A mark that does not reach the words leaves them open.
    assert!(open(&[word(0, 0, 2.0), final_until(1.0)]));
    // A partial that came to nothing leaves nothing open.
    assert!(!open(&[word(0, 0, 1.0), utterance(0, 1, &[]), done]));
}

/// The engine events of a real session (`nemo-speech serve` 0.2.0 on CUDA, 60 s
/// of AMI, then a commit), at the times they came.
fn recorded() -> Vec<(f64, EngineEvent)> {
    let mut tr = Translator::new(JobId("j".into()), Channel::Loopback, true);
    let mut map = TimeMap::default();
    map.record(0, 60 * 16_000);
    let mut seen = Seen::default();
    let mut events = Vec::new();
    let text = include_str!("../../../tests/fixtures/ws_session_events.jsonl");
    for l in text.lines() {
        let v: serde_json::Value = serde_json::from_str(l).unwrap();
        if v["dir"] == "server" {
            for e in tr.on_server_event(&v["event"], &map, &mut seen) {
                events.push((v["t"].as_f64().unwrap(), e));
            }
        }
    }
    // The server confirms the commit, after the final of what was being said.
    assert!(seen.committed);
    events
}

#[test]
fn a_normal_stop_in_the_middle_of_speech_leaves_nothing_open() {
    let mut m = StallMonitor::new(StallLimits::default());
    let events = recorded();
    let commit = 59.911;
    events
        .iter()
        .filter(|(t, _)| *t < commit)
        .for_each(|(_, e)| m.event(e));
    assert!(
        m.finish().open,
        "the commit came in the middle of a sentence"
    );
    events
        .iter()
        .filter(|(t, _)| *t >= commit)
        .for_each(|(_, e)| m.event(e));
    assert!(!m.finish().open);
}

/// The numbers in the module docs: AMI ES2002a (CC BY 4.0) as the mic records
/// it and through the loopback's automatic gain, with its manual word times
/// as a healthy engine, thinned as a failing one, and with the 60 s of real
/// engine events in the repository. Needs `DIARIST_AMI_WAV` (the 16 kHz
/// Mix-Headset) and `DIARIST_AMI_REF` (the reference `tools/eval/ami_fetch.py`
/// writes, `ES2002a.ref.seglst.jsonl`); CPU only: `cargo test --release -p
/// diarist-core --lib stall::tests::ami -- --ignored --nocapture`.
#[test]
#[ignore = "needs DIARIST_AMI_WAV and DIARIST_AMI_REF"]
fn ami() {
    let path = |k: &str| std::env::var_os(k).unwrap_or_else(|| panic!("{k} is not set"));
    let mut wav = hound::WavReader::open(path("DIARIST_AMI_WAV")).unwrap();
    assert_eq!((wav.spec().sample_rate, wav.spec().channels), (16_000, 1));
    let mic: Vec<f32> = wav
        .samples::<i16>()
        .map(|s| f32::from(s.unwrap()) / 32_768.0)
        .collect();
    let mut words: Vec<W> = std::fs::read_to_string(path("DIARIST_AMI_REF"))
        .unwrap()
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            (
                v["start_time"].as_f64().unwrap(),
                v["end_time"].as_f64().unwrap(),
            )
        })
        .collect();
    words.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut loopback = mic.clone();
    let mut agc = Agc::new(AgcConfig::default());
    let mut gain = Vec::new();
    for f in loopback.chunks_mut(1_600) {
        agc.process_f32(f);
        gain.push(agc.gain_db());
    }
    // The meeting: before it people settle, after it they fill in papers.
    let (first, last) = (50.0, 1_110.0);
    let cut = |x: &[f32], a: f64, b: f64| -> Vec<f32> {
        let n = |s: f64| ((s * SEC as f64) as usize).min(x.len());
        x[n(a)..n(b)].to_vec()
    };
    let shift = |ws: &[W], a: f64, b: f64| -> Vec<W> {
        ws.iter()
            .filter(|w| w.0 >= a && w.1 < b)
            .map(|w| (w.0 - a, w.1 - a))
            .collect()
    };
    let mut rng = Rng::new(21);
    let thinned: Vec<W> = words.iter().filter(|_| rng.unit() < 0.7).copied().collect();
    let mut stray = Vec::new();
    let (mut from, mut left) = (f64::MIN, 0);
    for w in &words {
        if w.0 - from > 15.0 {
            (from, left) = (w.0, 3);
        }
        if left > 0 {
            left -= 1;
            stray.push(*w);
        }
    }
    let end = mic.len() as f64 / SEC as f64;
    let show = |what: &str, x: &[f32], gain: &[f32], ws: &[W], a: f64, b: f64| -> Play {
        let mut p = Play::new();
        let events = answers(&mut 0, &shift(ws, a, b));
        let k = (a * 10.0) as usize;
        p.run(&cut(x, a, b), gain.get(k..).unwrap_or(&[]), &events);
        eprintln!("{what}, {a} to {b} s: {:?}, end {:?}", p.seen, p.m.finish());
        p
    };
    for (name, x, gain) in [("mic", &mic, &[][..]), ("loopback", &loopback, &gain[..])] {
        let healthy = show(&format!("{name}, every word"), x, gain, &words, first, last);
        healthy.assert_quiet(name);
        let thin = show(
            &format!("{name}, 70 % of the words"),
            x,
            gain,
            &thinned,
            first,
            last,
        );
        thin.assert_quiet(name);
        let bad = show(
            &format!("{name}, stray words"),
            x,
            gain,
            &stray,
            first,
            last,
        );
        assert!(bad.kinds().starts_with(&["missing", "notice"]));
        assert!(bad.seen[0].0 < 60.0);
        show(&format!("{name}, no words"), x, gain, &[], first, last);
        // Losing words evenly, which leaves something near most sounds.
        for share in [0.5, 0.3, 0.2, 0.1] {
            let mut rng = Rng::new(22);
            let some: Vec<W> = words
                .iter()
                .filter(|_| rng.unit() < share)
                .copied()
                .collect();
            let what = format!("{name}, {:.0} % of the words", share * 100.0);
            show(&what, x, gain, &some, first, last);
        }
        show(
            &format!("{name}, before the meeting"),
            x,
            gain,
            &words,
            0.0,
            first,
        );
        show(
            &format!("{name}, after the meeting"),
            x,
            gain,
            &words,
            last,
            end,
        );
        show(&format!("{name}, all of it"), x, gain, &words, 0.0, end);
    }
    // The recorded engine events over the same 60 s, at their times.
    let events = recorded();
    for (name, x, gain) in [("mic", &mic, &[][..]), ("loopback", &loopback, &gain[..])] {
        let mut p = Play::new();
        p.run(
            &cut(x, 56.0, 116.0),
            gain.get(560..).unwrap_or(&[]),
            &events,
        );
        eprintln!(
            "{name}, real engine events: {:?}, end {:?}",
            p.seen,
            p.m.finish()
        );
        p.assert_quiet(name);
    }
}
