//! The two-channel fixture `tools/live_fixture/make.py` writes: a folder
//! with `system.wav`, `mic.wav` and `fixture.json` (what is said on each
//! channel, by whom and when), and the checks that it can tell the
//! failures apart it is there for ([`Fixture::problems`]).

use std::collections::BTreeSet;
use std::path::Path;

use diarist_core::types::Channel;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::score::{distinctive, tokens};

pub const RATE: usize = 16_000;
/// Samples per frame (100 ms), as the app sends them.
pub const FRAME: usize = RATE / 10;

/// A channel of a recording: other people's sound (diarized) or the owner's
/// microphone (not).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    System,
    Mic,
}

impl Side {
    pub const BOTH: [Side; 2] = [Side::System, Side::Mic];

    pub fn name(self) -> &'static str {
        match self {
            Side::System => "system",
            Side::Mic => "mic",
        }
    }

    pub fn channel(self) -> Channel {
        match self {
            Side::System => Channel::Loopback,
            Side::Mic => Channel::Mic,
        }
    }

    pub fn other(self) -> Side {
        match self {
            Side::System => Side::Mic,
            Side::Mic => Side::System,
        }
    }
}

/// Something one person says on one channel.
#[derive(Debug, Clone, Deserialize)]
pub struct Phrase {
    #[serde(rename = "channel")]
    pub side: Side,
    pub speaker: String,
    /// Counts for recall, latency and speaker tags. The rest is heard and
    /// known, but too short or too overlapped to expect of an engine.
    pub scored: bool,
    /// Seconds of the fixture.
    pub t0: f64,
    pub t1: f64,
    pub text: String,
    /// When the middle of each word of `text` is, split at spaces.
    pub at: Vec<f64>,
}

#[derive(Deserialize)]
struct Doc {
    schema: u32,
    seconds: usize,
    source: String,
    phrases: Vec<Phrase>,
}

pub struct Fixture {
    pub name: String,
    pub seconds: usize,
    pub source: String,
    /// Of the three files, so two results can be told to be of one input.
    pub sha256: String,
    pub phrases: Vec<Phrase>,
    system: Vec<i16>,
    mic: Vec<i16>,
}

impl Fixture {
    pub fn new(seconds: usize, phrases: Vec<Phrase>, system: Vec<i16>, mic: Vec<i16>) -> Self {
        Self {
            name: String::new(),
            seconds,
            source: String::new(),
            sha256: String::new(),
            phrases,
            system,
            mic,
        }
    }

    /// Reads a fixture folder; the error names the file at fault.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let mut hash = Sha256::new();
        let mut read = |name: &str| {
            let p = dir.join(name);
            let bytes = std::fs::read(&p).map_err(|e| {
                format!(
                    "DIARIST_LIVE_FIXTURE: {}: {e} (make the folder with tools/live_fixture/make.py)",
                    p.display()
                )
            })?;
            hash.update(&bytes);
            Ok::<_, String>(bytes)
        };
        let doc: Doc = serde_json::from_slice(&read("fixture.json")?)
            .map_err(|e| format!("fixture.json: {e}"))?;
        if doc.schema != 2 {
            return Err(format!(
                "fixture.json: schema {}, not 2: make it again with tools/live_fixture/make.py",
                doc.schema
            ));
        }
        let wav = |bytes: Vec<u8>, name: &str| {
            let r = hound::WavReader::new(&bytes[..]).map_err(|e| format!("{name}: {e}"))?;
            let s = r.spec();
            if (s.sample_rate, s.channels, s.bits_per_sample) != (RATE as u32, 1, 16) {
                return Err(format!("{name}: not 16 kHz mono PCM16"));
            }
            r.into_samples::<i16>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("{name}: {e}"))
        };
        let system = wav(read("system.wav")?, "system.wav")?;
        let mic = wav(read("mic.wav")?, "mic.wav")?;
        Ok(Self {
            name: dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            source: doc.source,
            sha256: hash.finalize().iter().map(|b| format!("{b:02x}")).collect(),
            ..Self::new(doc.seconds, doc.phrases, system, mic)
        })
    }

    pub fn pcm(&self, side: Side) -> &[i16] {
        match side {
            Side::System => &self.system,
            Side::Mic => &self.mic,
        }
    }

    pub fn of(&self, side: Side) -> impl Iterator<Item = &Phrase> + Clone {
        self.phrases.iter().filter(move |p| p.side == side)
    }

    pub fn scored(&self, side: Side) -> impl Iterator<Item = &Phrase> + Clone {
        self.of(side).filter(|p| p.scored)
    }

    /// Per 100 ms frame of `side`: speech is heard. That is, one of `phrases`
    /// is said there and the frame is at most 15 dB under that phrase's
    /// level, so the pauses inside a phrase do not count.
    pub fn voiced<'a>(&self, side: Side, phrases: impl Iterator<Item = &'a Phrase>) -> Vec<bool> {
        let pcm = self.pcm(side);
        let mut out = vec![false; pcm.len().div_ceil(FRAME)];
        for p in phrases {
            let level = dbfs(clip(pcm, p.t0, p.t1));
            let frames = (p.t0 * 10.0) as usize..((p.t1 * 10.0).ceil() as usize).min(out.len());
            for i in frames {
                let end = ((i + 1) * FRAME).min(pcm.len());
                out[i] |= dbfs(&pcm[i * FRAME..end]) >= level - 15.0;
            }
        }
        out
    }

    /// Everything that would make a result from this fixture mean less than
    /// it says. Empty: sound.
    pub fn problems(&self) -> Vec<String> {
        let mut bad = Vec::new();
        for side in Side::BOTH {
            self.channel_problems(side, &mut bad);
        }
        let voiced = Side::BOTH.map(|s| self.voiced(s, self.of(s)));
        let both = (0..voiced[0].len().min(voiced[1].len()))
            .filter(|&i| voiced[0][i] && voiced[1][i])
            .count() as f64
            / 10.0;
        if both < 3.0 {
            bad.push(format!(
                "both channels speak at once for {both:.1} s, under 3 s"
            ));
        }
        let first = |side| self.of(side).map(|p| p.t0).fold(f64::MAX, f64::min);
        let stagger = (first(Side::System) - first(Side::Mic)).abs();
        if stagger < 2.0 {
            bad.push(format!(
                "the channels start speaking {stagger:.1} s apart, under 2 s"
            ));
        }
        bad
    }

    fn channel_problems(&self, side: Side, bad: &mut Vec<String>) {
        let name = side.name();
        let pcm = self.pcm(side);
        if pcm.len() != self.seconds * RATE {
            bad.push(format!(
                "{name}.wav is {:.2} s, fixture.json says {} s",
                pcm.len() as f64 / RATE as f64,
                self.seconds
            ));
            return;
        }
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        if peak > 32_000 {
            bad.push(format!("{name}.wav clips (peak {peak})"));
        }
        for p in self.of(side) {
            if !(p.t0 >= 0.0 && p.t0 < p.t1 && p.t1 <= self.seconds as f64) {
                bad.push(format!("{name}: {:?} is at {} to {} s", p.text, p.t0, p.t1));
                return;
            }
            let timed = p.at.iter().all(|t| (p.t0..=p.t1).contains(t)) && p.at.is_sorted();
            if !timed || p.at.len() != p.text.split_whitespace().count() {
                bad.push(format!("{name}: {:?} has word times {:?}", p.text, p.at));
            }
        }
        for (a, b) in self.scored(side).zip(self.scored(side).skip(1)) {
            if b.t0 < a.t1 - 0.05 {
                bad.push(format!(
                    "{name}: scored phrases at {:.1} and {:.1} s overlap or are out of order",
                    a.t0, b.t0
                ));
            }
        }
        let mut seen = BTreeSet::new();
        for p in self.scored(side) {
            let level = dbfs(clip(pcm, p.t0, p.t1));
            // The quietest AMI phrase, recognised by every file run, is at -61.
            if !(-65.0..=-10.0).contains(&level) {
                bad.push(format!(
                    "{name}: {:?} at {:.1} s is at {level:.0} dBFS, outside -65 to -10",
                    p.text, p.t0
                ));
            }
            if !seen.insert(tokens(&p.text)) {
                bad.push(format!("{name}: {:?} is said twice", p.text));
            }
        }
        if seen.len() < 3 {
            bad.push(format!("{name}: {} scored phrases, under 3", seen.len()));
        }
        let speakers: BTreeSet<&str> = self.scored(side).map(|p| p.speaker.as_str()).collect();
        if side == Side::System && speakers.len() < 2 {
            bad.push(format!("{name}: one speaker, so speaker tags mean nothing"));
        }
        // The last words must still be under way when the audio stops.
        match self.of(side).max_by(|a, b| a.t1.total_cmp(&b.t1)) {
            Some(p) if p.scored && p.t1 >= self.seconds as f64 - 1.5 => {}
            last => bad.push(format!(
                "{name}: no scored phrase ends in the last 1.5 s (last speech ends at {:.1} s)",
                last.map_or(0.0, |p| p.t1)
            )),
        }
        // Words of this channel that show up nowhere else, in most phrases.
        let own = distinctive(self, side);
        let marked = self
            .scored(side)
            .filter(|p| tokens(&p.text).iter().any(|w| own.contains(w)))
            .count();
        if marked * 2 < seen.len() {
            bad.push(format!(
                "{name}: only {marked} of {} scored phrases have a word the other channel cannot be mistaken for",
                seen.len()
            ));
        }
        // Digital silence here while the other channel speaks.
        let other = self.voiced(side.other(), self.of(side.other()));
        let (mut best, mut start) = (0.0f64, 0);
        for i in 0..=pcm.len() / FRAME {
            let quiet = pcm
                .get(i * FRAME..(i + 1) * FRAME)
                .is_some_and(|f| f.iter().all(|&s| s == 0));
            if !quiet {
                let spoken = other[start.min(other.len())..i.min(other.len())]
                    .iter()
                    .filter(|&&v| v)
                    .count();
                best = best.max(spoken as f64 / 10.0);
                start = i + 1;
            }
        }
        if best < 3.0 {
            bad.push(format!(
                "{name}: silent through {best:.1} s of the other channel's speech at most, under 3 s"
            ));
        }
    }
}

/// The samples of `t0` to `t1` seconds.
fn clip(pcm: &[i16], t0: f64, t1: f64) -> &[i16] {
    let at = |t: f64| ((t.max(0.0) * RATE as f64) as usize).min(pcm.len());
    &pcm[at(t0)..at(t1).max(at(t0))]
}

/// RMS level (-100 for silence).
fn dbfs(pcm: &[i16]) -> f64 {
    let sum: f64 = pcm.iter().map(|&s| (s as f64).powi(2)).sum();
    let rms = (sum / pcm.len().max(1) as f64).sqrt() / 32_768.0;
    20.0 * rms.max(1e-5).log10()
}
