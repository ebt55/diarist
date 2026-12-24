//! Speech-like sound a live session got and gave no words for.
//!
//! A live server can take a channel's audio and lose its words without an
//! error: two sessions on one batching Vulkan server (runtime 0.2.0, both fed
//! the same 60 s of AMI speech) returned 5 and 9 words in 2 and 4 utterances
//! where the same audio with batching off gives 143, then a normal close.
//! [`StallMonitor`] sits in the feed worker, one per session, and compares the
//! frames the session accepted with the words it returned, before the echo
//! gate: a word the gate hides is still a word.
//!
//! It measures coverage, not the time since the last word, because a stray
//! word every 15 s would reset such a clock for ever:
//!
//! - A 100 ms frame is *voiced* when the median of its five 20 ms levels in
//!   the speech band ([`SpeechBand`]) is at or above [`VOICED_DBFS`] and, with
//!   the automatic gain taken off, [`VOICED_OVER_FLOOR_DB`] over the channel's
//!   floor (the 10th percentile of the last 15 s). The median drops short dry
//!   clicks, the floor drops steady noise and hum. Only runs of [`RUN_FRAMES`]
//!   voiced frames count, so most knocks and coughs do not. Typing in a room,
//!   breathing into the mic, music and ringtones stay voiced: nothing here
//!   tells them from speech.
//! - A voiced frame is *without text* when no word of the session's current
//!   text lies within [`REACH_US`] of it. The newest revision of an utterance
//!   replaces its earlier ones, so words an engine takes back stop counting.
//!   While recording, a frame is judged once the session has had it for
//!   [`StallLimits::grace`]. That is wall time: after a slow start the feed
//!   hands over up to 10 s of audio at once, which no engine answers at once.
//! - Text is *missing* when at least [`StallLimits::missing`] of voiced
//!   frames, and a third of them, are without text, over the last
//!   [`WINDOW_US`] of audio. The third keeps the words any engine drops from
//!   adding up in a dense conversation; twice the amount is missing text
//!   whatever the share.
//! - At the end, with every event seen, three things are judged: that window
//!   once more, by the same rules; the whole session, by the amount and the
//!   third alone, unless a stall was reported before; and the sound after the
//!   last word, within the last [`TAIL_US`], on its own
//!   ([`StallLimits::tail`]), because a lost last phrase is short.
//!
//! Missing text costs another pass after Stop, which the post-pass mode
//! "Always" makes anyway, and a new server for the next recording. That one
//! was ready after 1.0 to 3.2 s in every measured start (RTX 3080, the files in
//! the disk cache), and the feed holds 10 s. A notice takes
//! [`StallLimits::notice`] of it on one channel, and makes no claim about the
//! cause; with one, what is missing on the other channel shows as well
//! (`live::Feeds`).
//!
//! Measured on AMI ES2002a (the `ami` test: four people, 21 min, the mix as a
//! mic records it and through the loopback's automatic gain; its manual word
//! times stand in for an engine's). The 18 minutes of meeting report nothing
//! with every word and with 30 percent of them removed at random, and neither
//! do the 60 s of it that have real engine events. With three words left every
//! 15 s text is missing after 26 s at the latest.
//!
//! Replays of engine output (24 Dec 2026, a review): about 2 h of distinct
//! audio, of which FLEURS and a synthesised voice are held out. Of 28 replays
//! of healthy speech the two Japanese ones raised an issue and none a notice.
//! All 360 channels that died at a random time raised one: 40 in each of nine
//! recordings, the median 17 to 36 s after the last word.
//!
//! What it cannot do:
//!
//! - Tell speech from other uneven sound. Typing with the room's echo, breath
//!   on the mic, music and ringtones raise an issue, and most of them a notice.
//! - Show a notice soon when the channel's speaker says little. The sound has
//!   to add up: of 80 dead channels with a single participant 12 showed none
//!   within four minutes.
//! - Hear through steady noise near the voice's level: white noise 11 dB under
//!   the words' median level leaves half of the voiced frames, 6 dB under a
//!   fifth, and at their level nearly none (a model of these rules, not this
//!   code).
//! - Notice at once an engine that loses words evenly. With 40 percent of the
//!   words left every replay was found, with half 6 of 10, with 70 percent 2
//!   of 10.
//! - See through a partial. The WebSocket adapter spreads its words over all
//!   the sound since it began, so a stray word every few seconds in one long
//!   partial hides a stall until the final brings the words' real times. At
//!   the end it has one, or the session does not end cleanly.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::audio::echo::presence::{frame_levels, percentile};
use crate::audio::echo::SpeechBand;
use crate::audio::pipeline::Frame;
use crate::engine::EngineEvent;
use crate::models::languages::is_text;

/// Speech-band level (after the automatic gain) a voiced frame has.
pub const VOICED_DBFS: f32 = -60.0;
/// ... and how far over the channel's floor it is.
pub const VOICED_OVER_FLOOR_DB: f32 = 12.0;
/// Frames the floor is taken over (15 s): a noise that sets in is the floor
/// after 13.5 s.
const FLOOR_FRAMES: usize = 150;
/// Voiced frames in a row (gaps of up to [`RUN_GAP`] frames bridged) that
/// count as speech-like (0.5 s).
pub const RUN_FRAMES: usize = 5;
const RUN_GAP: u64 = 2;
/// Audio one frame stands for.
const FRAME_US: u64 = 100_000;
/// How far around a word its text accounts for sound. The runtime stamps
/// words up to 0.7 s late, and a partial's word times are an estimate.
pub const REACH_US: u64 = 1_000_000;
/// The stretch of audio judged while recording.
pub const WINDOW_US: u64 = 60_000_000;
/// The stretch before the end judged on its own.
pub const TAIL_US: u64 = 10_000_000;

/// How much voiced sound without text is too much.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StallLimits {
    /// Marks an issue.
    pub missing: Duration,
    /// Shows a notice.
    pub notice: Duration,
    /// Voiced sound that must have its words (all but an eighth) before the
    /// text counts as back.
    pub back: Duration,
    /// Marks an issue at the end of the recording, after the last word.
    pub tail: Duration,
    /// How long the session may take to answer.
    pub grace: Duration,
}

impl Default for StallLimits {
    fn default() -> Self {
        Self {
            // A sentence. At 6 s the same two of 28 healthy replays are
            // flagged (less often), a session that keeps 40 percent of its
            // words is found in 7 of 10 replays instead of all, and a dead one
            // 4 s later.
            missing: Duration::from_secs(4),
            // A noise that sets in counts for up to 13.5 s before it is the
            // floor. That covers one onset: noise that comes and goes adds up.
            notice: Duration::from_secs(15),
            // More than a stray phrase accounts for (three words with their
            // reach: about 3 s).
            back: Duration::from_secs(8),
            // At 1 s a chair, a breath or a chime after the last word flagged
            // 10 of 12 recordings, at 2 s 3; of 214 lost last phrases 1 s finds
            // 154, 2 s 127.
            tail: Duration::from_secs(2),
            // The first word takes 0.8 s at most at lookahead 6 on CUDA
            // (docs/eval/2026-10-27-live-lookahead.md).
            grace: Duration::from_secs(5),
        }
    }
}

/// How far a session's stall has come.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Stall {
    /// The sound has its text, or there is none (any more).
    #[default]
    Fine,
    /// Text is missing for part of the last minute's sound.
    Missing,
    /// So much is missing that the user should know.
    Noticed,
}

/// What [`StallMonitor::finish`] found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StallEnd {
    /// Text is missing that no [`Stall::Missing`] reported.
    pub missing: bool,
    /// The session ended with words it never marked final.
    pub open: bool,
}

/// A voiced frame.
#[derive(Debug, Clone, Copy)]
struct Voiced {
    pts_us: u64,
    /// When the session got it.
    at: Instant,
}

/// Watches one live session (see the module docs).
pub struct StallMonitor {
    limits: StallLimits,
    band: SpeechBand,
    filtered: Vec<f32>,
    /// Speech-band levels before the automatic gain, [`FLOOR_FRAMES`] back.
    floor: VecDeque<f32>,
    /// Voiced frames of a run that is not yet long enough.
    run: Vec<Voiced>,
    /// The voiced frames of the window, by time.
    voiced: VecDeque<Voiced>,
    /// The stretches the words of each utterance account for (a word's time
    /// and [`REACH_US`]), by end, as far as the window needs them.
    text: BTreeMap<u32, Vec<(u64, u64)>>,
    /// The utterance whose words are not final yet, and their end.
    open: Option<(u32, u64)>,
    last_word_us: u64,
    end_us: u64,
    /// Sound before this is settled (an earlier stall that ended).
    from_us: u64,
    state: Stall,
    ever_missing: bool,
    /// Voiced frames that left the window: all, and those without text.
    past: (u64, u64),
}

impl StallMonitor {
    pub fn new(limits: StallLimits) -> Self {
        Self {
            limits,
            band: SpeechBand::default(),
            filtered: Vec::new(),
            floor: VecDeque::with_capacity(FLOOR_FRAMES + 1),
            run: Vec::new(),
            voiced: VecDeque::new(),
            text: BTreeMap::new(),
            open: None,
            last_word_us: 0,
            end_us: 0,
            from_us: 0,
            state: Stall::Fine,
            ever_missing: false,
            past: (0, 0),
        }
    }

    /// A frame the session accepted at `now`.
    pub fn frame(&mut self, now: Instant, frame: &Frame) {
        self.end_us = frame.pts_us + FRAME_US;
        self.slide();
        if !self.is_voiced(frame) {
            return;
        }
        let v = Voiced {
            pts_us: frame.pts_us,
            at: now,
        };
        let follows = |last: Option<&Voiced>| {
            last.is_some_and(|l| v.pts_us.saturating_sub(l.pts_us) <= (RUN_GAP + 1) * FRAME_US)
        };
        if follows(self.voiced.back()) {
            // The run was long enough already.
            self.voiced.push_back(v);
            return;
        }
        if !follows(self.run.last()) {
            self.run.clear();
        }
        self.run.push(v);
        if self.run.len() >= RUN_FRAMES {
            self.voiced.extend(self.run.drain(..));
        }
    }

    fn is_voiced(&mut self, frame: &Frame) -> bool {
        self.filtered.clear();
        self.band.extend(&frame.pcm, &mut self.filtered);
        let mut levels: Vec<f32> = frame_levels(&self.filtered).collect();
        let Some(level) = percentile(&mut levels, 0.5) else {
            return false;
        };
        let raw = level - frame.gain_db;
        self.floor.push_back(raw);
        if self.floor.len() > FLOOR_FRAMES {
            self.floor.pop_front();
        }
        let mut recent: Vec<f32> = self.floor.iter().copied().collect();
        let floor = percentile(&mut recent, 0.1).unwrap_or(raw);
        level >= VOICED_DBFS && raw >= floor + VOICED_OVER_FLOOR_DB
    }

    /// Moves what is older than the window to the session's totals.
    fn slide(&mut self) {
        let from = self.end_us.saturating_sub(WINDOW_US);
        if self.voiced.front().is_some_and(|v| v.pts_us < from) {
            let spans = self.spans();
            while let Some(v) = self.voiced.front().filter(|v| v.pts_us < from) {
                self.past.0 += 1;
                self.past.1 += u64::from(!has_text(&spans, v.pts_us));
                self.voiced.pop_front();
            }
        }
        self.text
            .retain(|_, words| words.last().is_some_and(|w| w.1 >= from));
    }

    /// An event of the session. Only words are text: an empty final, a final
    /// mark or a word of unknown tokens accounts for no sound.
    pub fn event(&mut self, ev: &EngineEvent) {
        match ev {
            EngineEvent::Utterance { utt, words, .. } => {
                let from = self.end_us.saturating_sub(WINDOW_US);
                let mut text: Vec<(u64, u64)> = words
                    .iter()
                    .filter(|w| is_text(&w.text))
                    .map(|w| {
                        let end = w.t1_us.max(w.t0_us);
                        (w.t0_us.saturating_sub(REACH_US), end + REACH_US)
                    })
                    .collect();
                text.sort_unstable_by_key(|w| w.1);
                match text.last() {
                    Some(w) => self.open = Some((*utt, w.1 - REACH_US)),
                    None => self.open = self.open.filter(|(open, _)| open != utt),
                }
                text.retain(|w| w.1 >= from);
                if text.is_empty() {
                    self.text.remove(utt);
                } else {
                    self.text.insert(*utt, text);
                }
                let ends = self.text.values().filter_map(|t| t.last());
                self.last_word_us = ends.map(|w| w.1 - REACH_US).max().unwrap_or(0);
            }
            EngineEvent::TextFinalUntil { t_us, .. } => {
                // A frame of slack for rounded times.
                self.open = self.open.filter(|(_, end)| *end > t_us + FRAME_US);
            }
            _ => {}
        }
    }

    /// The stretches with text, merged and in order.
    fn spans(&self) -> Vec<(u64, u64)> {
        let mut all: Vec<(u64, u64)> = self.text.values().flatten().copied().collect();
        all.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(all.len());
        for (a, b) in all {
            match out.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        out
    }

    /// The state, when it changed; call until it returns `None`.
    pub fn check(&mut self, now: Instant) -> Option<Stall> {
        let spans = self.spans();
        // `(time, has text)` of the frames with text and of those that had
        // their time and got none.
        let judged: Vec<(u64, bool)> = self
            .voiced
            .iter()
            .filter(|v| v.pts_us >= self.from_us)
            .map(|v| (v, has_text(&spans, v.pts_us)))
            .filter(|(v, text)| *text || now.saturating_duration_since(v.at) >= self.limits.grace)
            .map(|(v, text)| (v.pts_us, text))
            .collect();
        let voiced = judged.len() as u64;
        let without = judged.iter().filter(|(_, text)| !text).count() as u64;
        self.state = match self.state {
            Stall::Fine => {
                if !self.missing(without, voiced) {
                    return None;
                }
                self.ever_missing = true;
                Stall::Missing
            }
            state => {
                if let Some(from_us) = self.over(&judged, without) {
                    self.from_us = from_us;
                    Stall::Fine
                } else if state == Stall::Missing && without >= frames(self.limits.notice) {
                    Stall::Noticed
                } else {
                    return None;
                }
            }
        };
        Some(self.state)
    }

    /// Of `voiced` frames of the window, `without` have no text.
    fn missing(&self, without: u64, voiced: u64) -> bool {
        self.a_third(without, voiced) || without >= 2 * frames(self.limits.missing)
    }

    fn a_third(&self, without: u64, voiced: u64) -> bool {
        without >= frames(self.limits.missing) && 3 * without >= voiced
    }

    /// Whether the stall is over, and from which channel time on to look for
    /// the next one: the newest sound has its text again, or the sound
    /// without text has left the window.
    fn over(&self, judged: &[(u64, bool)], without: u64) -> Option<u64> {
        let n = frames(self.limits.back) as usize;
        if let Some(newest) = judged.len().checked_sub(n).map(|i| &judged[i..]) {
            let bare = newest.iter().filter(|(_, text)| !text).count();
            if bare * 8 <= n {
                return Some(newest[0].0);
            }
        }
        (2 * without < frames(self.limits.missing)).then_some(self.from_us)
    }

    /// The session is over and every event was seen: judges what is left of
    /// the window, the whole session and its end.
    pub fn finish(&self) -> StallEnd {
        let spans = self.spans();
        let count = |from_us: u64| {
            let mut n = (0u64, 0u64);
            for v in self.voiced.iter().filter(|v| v.pts_us >= from_us) {
                n.0 += 1;
                n.1 += u64::from(!has_text(&spans, v.pts_us));
            }
            n
        };
        let (voiced, bare) = count(self.from_us);
        let window = self.missing(bare, voiced);
        let (voiced, bare) = count(0);
        let (voiced, bare) = (self.past.0 + voiced, self.past.1 + bare);
        // An earlier stall was reported when it happened.
        let session = !self.ever_missing && self.a_third(bare, voiced);
        let (_, tail) = count(self.last_word_us.max(self.end_us.saturating_sub(TAIL_US)));
        let tail = tail >= frames(self.limits.tail);
        StallEnd {
            missing: self.state == Stall::Fine && (window || session || tail),
            open: self.open.is_some(),
        }
    }
}

fn has_text(spans: &[(u64, u64)], pts_us: u64) -> bool {
    let i = spans.partition_point(|s| s.1 < pts_us);
    spans.get(i).is_some_and(|s| s.0 <= pts_us)
}

/// Frames in `d` (at least one).
fn frames(d: Duration) -> u64 {
    (d.as_micros() as u64 / FRAME_US).max(1)
}

#[cfg(test)]
pub(crate) mod tests;
