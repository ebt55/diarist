//! Names over many transcriptions of one meeting, by a model that knows who
//! really talks when. The other random tests compare the stores with each
//! other and the lines with the rules: a name at a wrong speaker is the same
//! mistake everywhere, and none of them sees it. `plain_model_tests` has
//! transcriptions without mistakes.
//!
//! Each transcription hears the meeting with mistakes: other labels, another
//! clock, two voices as one, a voice not at all, lines under a wrong speaker.
//! The user names whom they hear. After every switch two questions are asked:
//! is each name on a speaker or in Review, and is a name at a wrong speaker
//! marked as one to look at. A speaker who is merged with the wrong ones is the
//! same mistake: somebody's words are under another one's name.

use std::collections::{BTreeMap, BTreeSet};

use super::commands_tests::{Db, Dice};
use super::switch_tests::{add, new_meeting, spoken_later, Talk};
use super::{Expect, Operation, RunStore};
use crate::transcript::UNKNOWN_LABEL;
use crate::types::{Channel::Loopback, MeetingId, RunId, Speaker};
use crate::views::{Correction, MoveTarget, ShownAt};

use Operation::{PostPass, ProcessAgain, Punctuate};

const LABELS: [&str; 5] = ["spk_0", "spk_1", "spk_2", "spk_3", "spk_4"];

/// Who talks, and from which second to which.
type Turn = (usize, i64, i64);

/// What one run heard.
#[derive(Clone)]
struct Heard {
    lines: Vec<Talk>,
    /// Its clock.
    later_ms: i64,
    /// How long each voice talks under each label.
    voices: BTreeMap<&'static str, BTreeMap<usize, i64>>,
}

impl Heard {
    /// `can_split`: one voice can be two speakers.
    fn new(dice: &mut Dice, turns: &[Turn], voices: usize, can_split: bool) -> Self {
        let mut labels: Vec<&'static str> = LABELS[..voices].to_vec();
        for i in (1..voices).rev() {
            labels.swap(i, dice.roll(i + 1));
        }
        if voices > 2 && dice.roll(3) == 0 {
            // Two voices are one speaker, if the dice say two.
            labels[dice.roll(voices)] = labels[dice.roll(voices)];
        }
        let gone = (dice.roll(6) == 0).then(|| dice.roll(voices));
        let split = (can_split && dice.roll(4) == 0)
            .then(|| (dice.roll(voices), 20 + dice.roll(110) as i64));
        let mut heard = Self {
            lines: Vec::new(),
            later_ms: [0, 0, 80, 160, -90][dice.roll(5)] + 1_000,
            voices: BTreeMap::new(),
        };
        for &(voice, from, to) in turns.iter().filter(|t| Some(t.0) != gone) {
            let label = match dice.roll(40) {
                0 => UNKNOWN_LABEL,
                1 | 2 => LABELS[dice.roll(voices)],
                _ if split.is_some_and(|(v, at)| v == voice && from >= at) => "spk_5",
                _ => labels[voice],
            };
            let talk = heard.voices.entry(label).or_default();
            *talk.entry(voice).or_default() += to - from;
            heard.lines.push((Loopback, label, from, to));
        }
        heard
    }

    /// The voice that talks most under a label.
    fn mostly(&self, label: &str) -> Option<usize> {
        let voices = self.voices.get(label)?;
        voices.iter().max_by_key(|(_, s)| **s).map(|(v, _)| *v)
    }

    /// Whether a name for `voices`, who are one for the user, is right at this
    /// label: nobody talks more there, or it is where most of their talk is and
    /// a good part of it.
    fn is_right(&self, label: &str, voices: &BTreeSet<usize>) -> bool {
        let of = |label: &str| -> i64 {
            let talk = self.voices[label].iter();
            talk.filter(|(v, _)| voices.contains(v))
                .map(|(_, s)| s)
                .sum()
        };
        let own = of(label);
        let everywhere: i64 = self.voices.keys().map(|l| of(l)).sum();
        let all: i64 = self.voices[label].values().sum();
        self.mostly(label).is_some_and(|v| voices.contains(&v))
            || (own > 0 && 2 * own >= everywhere && 3 * own >= all)
    }
}

/// What the user of this meeting does beyond naming and moving lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum User {
    /// Never looks at a mark.
    Hasty,
    /// Looks: says that a name is right, or types another one.
    Careful,
    /// Careful, and shows earlier transcriptions again.
    Back,
    /// Careful, and merges speakers, also two voices, and takes them apart.
    Merges,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Count {
    meetings: usize,
    /// Names looked at after a switch, at a speaker who is that one.
    right: usize,
    /// Of them, marked all the same.
    right_marked: usize,
    wrong_marked: usize,
    /// Speakers who are merged after a switch.
    merged: usize,
    /// Meetings that ended with one of these.
    wrong: usize,
    merged_wrong: usize,
    lost: usize,
    twice: usize,
    /// Corrections that a name, a merge or a mark took out of the lines.
    gone: usize,
    /// Texts that a switch took out of a line whose speaker has the same name
    /// as before, the name of merged ones. Of others many wait: the words around
    /// them are somebody else's now.
    waiting: usize,
    /// How often the first run was not the one shown; was needed as evidence;
    /// was needed while Review listed no name, so for a guess.
    first: usize,
    needed: usize,
    needed_for_a_guess: usize,
}

struct Meeting {
    db: Db,
    m: MeetingId,
    turns: Vec<Turn>,
    voices: usize,
    can_split: bool,
    user: User,
    heard: BTreeMap<RunId, Heard>,
    /// The voice the user means by each name that must be somewhere.
    names: BTreeMap<String, usize>,
    /// By voice: those with the same number are one for the user.
    one: Vec<usize>,
    /// Names of which the user said that they are at a speaker: on another run
    /// that can be two.
    said: BTreeSet<String>,
    given: usize,
    steps: Vec<String>,
    count: Count,
    fault: Option<String>,
}

impl Meeting {
    fn new(seed: u64, db: Db, user: User, can_split: bool) -> (Self, Dice) {
        let mut dice = Dice(seed);
        let voices = 2 + dice.roll(4);
        // Some say little: too little to be found by their talk alone.
        let longest: Vec<usize> = (0..voices).map(|_| [1, 2, 6, 10][dice.roll(4)]).collect();
        let (mut turns, mut at) = (Vec::new(), 0);
        while at < 150 {
            let voice = dice.roll(voices);
            let to = at + 1 + dice.roll(longest[voice]) as i64;
            turns.push((voice, at, to));
            at = to + [0, 0, 1][dice.roll(3)];
        }
        let m = new_meeting(db.store());
        let mut meeting = Self {
            db,
            m,
            turns,
            voices,
            can_split,
            user,
            heard: BTreeMap::new(),
            names: BTreeMap::new(),
            one: (0..voices).collect(),
            said: BTreeSet::new(),
            given: 0,
            steps: Vec::new(),
            count: Count::default(),
            fault: None,
        };
        let heard = Heard::new(&mut dice, &meeting.turns, voices, can_split);
        let run = meeting.run(heard, PostPass, None);
        meeting.store().set_current_run(m, run).unwrap();
        (meeting, dice)
    }

    fn store(&self) -> &dyn RunStore {
        self.db.store()
    }

    fn run(&mut self, heard: Heard, by: Operation, from: Option<RunId>) -> RunId {
        let said = spoken_later(&heard.lines, heard.later_ms);
        let run = add(self.store(), self.m, &said, (by, from));
        let what = format!("{by:?} {run} {:?}", heard.voices);
        self.steps.push(what);
        self.heard.insert(run, heard);
        run
    }

    fn at(&self) -> ShownAt {
        let page = self.store().transcript_page(self.m, 0, 1).unwrap();
        ShownAt {
            meeting_id: self.m,
            run_id: page.run_id.unwrap(),
            rev: page.rev,
            undo_since: 0,
        }
    }

    fn rows(&self) -> Vec<Speaker> {
        self.store().run_speakers(self.at().run_id).unwrap()
    }

    fn lost(&self) -> Vec<(i64, String)> {
        let names = self.store().review(self.m).unwrap().names.into_iter();
        names.map(|n| (n.person, n.name)).collect()
    }

    /// All who are one with this voice for the user.
    fn one_with(&self, voice: usize) -> BTreeSet<usize> {
        let same = |v: &usize| self.one[*v] == self.one[voice];
        (0..self.voices).filter(same).collect()
    }

    /// A name nobody has yet.
    fn a_name(&mut self) -> String {
        self.given += 1;
        format!("N{}", self.given)
    }

    /// The user types a name for `s`, whom they know to be `voice`. The name
    /// that was there goes, unless a switch put it there and nobody had looked:
    /// then it is still a name for somebody.
    fn name(&mut self, s: &Speaker, voice: Option<usize>, from_line: bool) {
        let lines = self.store().run_segments(s.run_id).unwrap().into_iter();
        let mut line = lines.filter(|l| l.speaker_id == s.id);
        let line = line.next().filter(|_| from_line).map(|l| l.id);
        if let Some(old) = s.display_name.as_ref().filter(|_| !s.needs_review) {
            self.names.remove(old);
        }
        let name = voice.map_or(String::new(), |_| self.a_name());
        self.store().rename_speaker(s.id, &name, line).unwrap();
        self.steps.push(format!(
            "{} is {name:?} {voice:?} {from_line}",
            s.engine_label
        ));
        // One whose name was taken away in between has none that says so.
        let was = s.display_name.clone().unwrap_or_default();
        if self.said.contains(&was) {
            self.said.insert(name.clone());
        }
        self.names.extend(voice.map(|v| (name, v)));
    }

    /// Something the user does. Whoever they say somebody is, what they
    /// corrected stays in the lines.
    fn step(&mut self, dice: &mut Dice) {
        let what = dice.roll(13);
        let run = self.at().run_id;
        let before = self.db.counting(run);
        self.do_it(what, dice);
        let is_correction = matches!(what, 5..=8 | 12);
        if !is_correction && !self.db.counting(run).is_superset(&before) {
            self.count.gone += 1;
            let states = self.store().edit_runs(run).unwrap().into_iter();
            let states = states.map(|r| format!("{} {:?} {:?}", r.edit_id, r.state, r.reason));
            self.steps.extend(states);
            self.fault = Some("a correction is out of the lines by a name".into());
        }
    }

    fn do_it(&mut self, what: usize, dice: &mut Dice) {
        let rows = self.rows();
        let heard = self.heard[&self.at().run_id].clone();
        let s = rows[dice.roll(rows.len())].clone();
        // Whom the legend offers, and who the user takes them for.
        let voice = heard.mostly(&s.engine_label);
        let voice = voice.filter(|_| s.engine_label != UNKNOWN_LABEL && s.merged_into.is_none());
        let is_marked = s.needs_review && s.display_name.is_some();
        match what {
            0 | 1 => {
                if let Some(voice) = voice {
                    self.name(&s, Some(voice), false);
                }
            }
            2 | 3 => {
                // From the first line of theirs, if they are who talks there.
                let lines = self.store().run_segments(s.run_id).unwrap();
                let own = lines.iter().find(|l| l.speaker_id == s.id);
                let talks = own.and_then(|l| {
                    let second = (l.start_ms + l.end_ms - 2 * heard.later_ms) / 2_000;
                    let mut turns = self.turns.iter();
                    turns.find(|t| (t.1..t.2).contains(&second)).map(|t| t.0)
                });
                if let Some(voice) = voice.filter(|v| Some(*v) == talks) {
                    self.name(&s, Some(voice), true);
                }
            }
            4 if voice.is_some() && s.display_name.is_some() => self.name(&s, None, false),
            5..=7 => {
                let lines = self.store().run_segments(s.run_id).unwrap();
                let line = lines[dice.roll(lines.len())].id;
                let to = match dice.roll(5) {
                    0 => MoveTarget::New {
                        name: Some(self.a_name()),
                    },
                    _ => MoveTarget::Speaker(s.id),
                };
                self.steps
                    .push(format!("move {line} to {} {to:?}", s.engine_label));
                self.store()
                    .correct(&self.at(), &Correction::Move { line, to })
                    .unwrap();
            }
            8 => {
                self.steps.push("undo".into());
                self.store().correct(&self.at(), &Correction::Undo).unwrap();
            }
            9 => {
                // The user knows best whom they give a lost name to.
                let Some((person, name)) = self.lost().into_iter().next() else {
                    return;
                };
                let is_here = |v| heard.is_right(&s.engine_label, &self.one_with(v));
                let theirs = self.names.get(&name).copied();
                if voice.is_none() || !theirs.is_some_and(is_here) {
                    return;
                }
                self.steps
                    .push(format!("give {name} to {}", s.engine_label));
                self.store().give_person(self.m, person, s.id).unwrap();
                self.said.insert(name);
                if let Some(old) = s.display_name.as_ref().filter(|_| !is_marked) {
                    self.names.remove(old);
                }
            }
            10 if self.user == User::Merges && dice.roll(4) == 0 => self.unmerge(&rows, dice),
            10 if self.user == User::Merges => {
                let into = &rows[dice.roll(rows.len())];
                let root = rows.iter().find(|r| Some(r.id) == into.merged_into);
                let (Some(voice), Some(other)) =
                    (voice, heard.mostly(&root.unwrap_or(into).engine_label))
                else {
                    return;
                };
                if into.id == s.id || into.engine_label == UNKNOWN_LABEL {
                    return;
                }
                if self.store().merge_speakers(s.id, into.id).is_ok() {
                    self.steps.push(format!(
                        "merge {} into {}",
                        s.engine_label, into.engine_label
                    ));
                    let (from, to) = (self.one[voice], self.one[other]);
                    let theirs = self.one.iter_mut().filter(|one| **one == from);
                    theirs.for_each(|one| *one = to);
                    // Whatever they had goes by the name of the other one. A
                    // name nobody had looked at is still one for somebody.
                    if let Some(name) = s.display_name.as_ref().filter(|_| !is_marked) {
                        self.names.remove(name);
                    }
                }
            }
            12 => {
                let lines = self.store().run_segments(s.run_id).unwrap();
                let line = &lines[dice.roll(lines.len())];
                let mut words: Vec<&str> = line.text.split(' ').collect();
                let (at, typed) = (dice.roll(words.len()), format!("t{}", self.steps.len()));
                words[at] = &typed;
                let (line, text) = (line.id, words.join(" "));
                self.steps.push(format!("type {typed} in {line}"));
                self.store()
                    .correct(&self.at(), &Correction::EditText { line, text })
                    .unwrap();
            }
            _ if self.user != User::Hasty && is_marked => {
                let name = s.display_name.as_ref().unwrap();
                let theirs = self.names.get(name).copied();
                match (
                    theirs.is_some_and(|v| heard.is_right(&s.engine_label, &self.one_with(v))),
                    voice,
                ) {
                    (true, _) => {
                        self.steps.push(format!("{} is right", s.engine_label));
                        self.store().mark_reviewed(s.id).unwrap();
                        self.said.insert(name.clone());
                    }
                    (false, Some(voice)) if theirs.is_some() => {
                        self.name(&s, (dice.roll(3) > 0).then_some(voice), false);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Takes one of the merged speakers `rows` out again.
    fn unmerge(&mut self, rows: &[Speaker], dice: &mut Dice) {
        let merged: Vec<&Speaker> = rows.iter().filter(|s| s.merged_into.is_some()).collect();
        let Some(&s) = merged.get(dice.roll(merged.len().max(1))) else {
            return;
        };
        let heard = &self.heard[&s.run_id];
        let root = rows.iter().find(|r| Some(r.id) == s.merged_into).unwrap();
        let group = rows
            .iter()
            .filter(|r| r.id == root.id || r.merged_into == Some(root.id));
        let mut others = group
            .filter(|r| r.id != s.id)
            .map(|r| heard.mostly(&r.engine_label));
        // A voice that is two speakers stays one.
        let (Some(voice), Some(other)) = (
            heard.mostly(&s.engine_label),
            heard.mostly(&root.engine_label),
        ) else {
            return;
        };
        if others.any(|v| v == Some(voice)) {
            return;
        }
        self.steps.push(format!("unmerge {}", s.engine_label));
        self.store().unmerge_speaker(s.id).unwrap();
        // No other voice has this number.
        self.one[voice] = self.voices + self.steps.len();
        let theirs = root.display_name.as_ref();
        if let Some(name) = theirs.and_then(|name| self.names.get_mut(name)) {
            if *name == voice {
                *name = other;
            }
        }
        let own = self.rows().into_iter().find(|r| r.id == s.id).unwrap();
        if let Some(name) = own.display_name {
            if Some(&name) == theirs && !own.needs_review {
                self.fault = Some(format!("{name} is still at one taken apart"));
            }
            self.names.entry(name).or_insert(voice);
        }
    }

    /// Every word on screen, with the name that is shown there. One the user
    /// typed goes with the number of the word it stands for.
    fn words(&self) -> BTreeMap<String, (i64, String)> {
        let later_ms = self.heard[&self.at().run_id].later_ms;
        let page = self.store().transcript_page(self.m, 0, 1_000).unwrap();
        let mut out = BTreeMap::new();
        for l in page.lines {
            let mut number = (l.start_ms - later_ms + 250) / 500 - 1;
            for word in l.text.split(' ') {
                let heard = word.strip_prefix('w').and_then(|n| n.parse().ok());
                number = heard.unwrap_or(number + 1);
                out.insert(word.to_owned(), (number, l.speaker_name.clone()));
            }
        }
        out
    }

    /// Another transcription, the one shown with punctuation, or an earlier
    /// one again.
    fn switch(&mut self, dice: &mut Dice) {
        let before = self.words();
        self.show(dice);
        let after = self.words();
        for (word, (number, name)) in before {
            let is_typed = word.starts_with('t') && !after.contains_key(&word);
            let heard = after.get(&format!("w{number}")).filter(|_| is_typed);
            let is_merged = |v: &usize| self.one_with(*v).len() > 1;
            let is_merged = self.names.get(&name).is_some_and(is_merged);
            if is_merged && heard.is_some_and(|h| h.1 == name) {
                self.count.waiting += 1;
                self.steps.push(format!("{word} of {name} waits"));
            }
        }
    }

    fn show(&mut self, dice: &mut Dice) {
        let shown = self.at().run_id;
        let run = match dice.roll(5) {
            0 => self.run(self.heard[&shown].clone(), Punctuate, Some(shown)),
            1 if self.user == User::Back => {
                let runs: Vec<RunId> = self.heard.keys().copied().collect();
                let run = runs[dice.roll(runs.len())];
                self.steps.push(format!("back to {run}"));
                run
            }
            _ => {
                let heard = Heard::new(dice, &self.turns, self.voices, self.can_split);
                self.run(heard, ProcessAgain, None)
            }
        };
        self.store()
            .activate(self.m, run, Expect::Anything)
            .unwrap();
    }

    /// The two questions.
    fn look(&mut self) {
        let rows = self.rows();
        let heard = &self.heard[&self.at().run_id];
        let lost: BTreeSet<String> = self.lost().into_iter().map(|(_, name)| name).collect();
        // A name on screen: at a speaker with talk, or at one others are
        // merged into.
        let on_screen = |s: &&Speaker| {
            s.merged_into.is_none()
                && (heard.voices.contains_key(&*s.engine_label)
                    || rows.iter().any(|r| r.merged_into == Some(s.id)))
        };
        let first = *self.heard.keys().next().unwrap();
        if first != self.at().run_id {
            let is_needed = self.store().needed_as_evidence(first).unwrap();
            self.count.first += 1;
            self.count.needed += usize::from(is_needed);
            self.count.needed_for_a_guess += usize::from(is_needed && lost.is_empty());
        }
        for (name, &voice) in &self.names {
            let theirs = rows.iter().filter(on_screen);
            let here: Vec<&Speaker> = theirs
                .filter(|s| s.display_name.as_ref() == Some(name))
                .collect();
            let mut fault = None;
            if here.is_empty() && !lost.contains(name) {
                self.count.lost += 1;
                fault = Some("on no speaker and not in Review");
            }
            let sure = here.iter().filter(|s| !s.needs_review);
            let is_one = self.user != User::Merges && !self.said.contains(name);
            if is_one && sure.count() > 1 {
                self.count.twice += 1;
                fault = Some("at two speakers");
            }
            for s in here {
                if !heard.voices.contains_key(&*s.engine_label) {
                    continue;
                }
                let voices = self.one_with(voice);
                match (heard.is_right(&s.engine_label, &voices), s.needs_review) {
                    (true, false) => self.count.right += 1,
                    (true, true) => {
                        self.count.right += 1;
                        self.count.right_marked += 1;
                    }
                    (false, true) => self.count.wrong_marked += 1,
                    (false, false) => {
                        self.count.wrong += 1;
                        fault = Some("at a wrong speaker, without a mark");
                    }
                }
            }
            if let Some(fault) = fault {
                self.fault = Some(format!("{name} (voice {voice}) is {fault}"));
                return;
            }
        }
        for s in rows
            .iter()
            .filter(|s| heard.voices.contains_key(&*s.engine_label))
        {
            let Some(root) = rows.iter().find(|r| Some(r.id) == s.merged_into) else {
                continue;
            };
            // Whose name it is, or who talks there.
            let named = root.display_name.as_ref().filter(|_| !root.needs_review);
            let named = named.and_then(|name| self.names.get(name).copied());
            let Some(voice) = named.or_else(|| heard.mostly(&root.engine_label)) else {
                continue;
            };
            self.count.merged += 1;
            if !heard.is_right(&s.engine_label, &self.one_with(voice)) {
                self.count.merged_wrong += 1;
                let label = &s.engine_label;
                self.fault = Some(format!(
                    "{label} (voice {voice}) is merged with a wrong one"
                ));
                return;
            }
        }
    }

    /// Five switches, with commands between them. Ends at the first fault.
    fn play(seed: u64, db: Db, user: User, can_split: bool) -> Self {
        let (mut meeting, mut dice) = Self::new(seed, db, user, can_split);
        meeting.count.meetings = 1;
        for _ in 0..5 {
            for _ in 0..6 {
                meeting.step(&mut dice);
            }
            if meeting.fault.is_some() {
                break;
            }
            meeting.switch(&mut dice);
            meeting.look();
            if meeting.fault.is_some() {
                break;
            }
        }
        meeting
    }
}

/// Plays meetings on one kind of store, and prints the shortest one with each
/// fault.
fn play(user: User, seeds: std::ops::Range<u64>, can_split: bool, sqlite: bool) -> Count {
    const THREADS: usize = 4;
    let mut all = Count::default();
    let mut faults: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let each = |t: usize| {
        let seeds = seeds.clone().skip(t).step_by(THREADS);
        move || {
            let one = |seed| {
                let [on_disk, in_memory] = Db::each();
                let db = if sqlite { on_disk } else { in_memory };
                let done = Meeting::play(seed, db, user, can_split);
                let steps = done.steps.join("\n    ");
                let fault = done.fault.map(|what| {
                    let kind = what.split(" is ").last().unwrap_or("").to_owned();
                    (
                        kind,
                        done.steps.len(),
                        format!("seed {seed}: {what}\n    {steps}"),
                    )
                });
                (done.count, fault)
            };
            seeds.map(one).collect::<Vec<_>>()
        }
    };
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS).map(|t| scope.spawn(each(t))).collect();
        for (count, fault) in threads.into_iter().flat_map(|t| t.join().unwrap()) {
            all.meetings += count.meetings;
            all.right += count.right;
            all.right_marked += count.right_marked;
            all.wrong_marked += count.wrong_marked;
            all.wrong += count.wrong;
            all.merged += count.merged;
            all.merged_wrong += count.merged_wrong;
            all.lost += count.lost;
            all.twice += count.twice;
            all.gone += count.gone;
            all.waiting += count.waiting;
            all.first += count.first;
            all.needed += count.needed;
            all.needed_for_a_guess += count.needed_for_a_guess;
            if let Some((kind, steps, text)) = fault {
                let shortest = faults.entry(kind).or_insert((usize::MAX, String::new()));
                if steps < shortest.0 {
                    *shortest = (steps, text);
                }
            }
        }
    });
    println!("{user:?}: {all:?}");
    for (_, text) in faults.values() {
        println!("  {text}");
    }
    all
}

#[test]
fn names_are_somewhere_and_wrong_ones_are_marked() {
    // The most wrong names without a mark that any user of these 200 meetings
    // ends with; 3000 others had 14 to 32. Each time one speaker of a
    // transcription is two voices, and the name was for the one who says less
    // than the other. By their talk both are found well.
    const WRONG: usize = 2;
    // The most texts that wait with somebody who is merged: what is said around
    // them is another one's now.
    const WAITING: usize = 4;
    for user in [User::Hasty, User::Careful, User::Back, User::Merges] {
        let count = play(user, 0..200, false, false);
        let faults = (count.lost, count.twice, count.gone);
        assert_eq!(faults, (0, 0, 0), "{user:?}");
        assert!(count.wrong <= WRONG, "{user:?}: {count:?}");
        assert!(count.merged_wrong <= WRONG, "{user:?}: {count:?}");
        assert!(count.right > 1_000, "{count:?}");
        assert!(user != User::Merges || count.merged > 100, "{count:?}");
        assert!(count.waiting <= WAITING, "{user:?}: {count:?}");
        // The same on SQLite.
        assert_eq!(
            play(user, 0..8, false, true),
            play(user, 0..8, false, false)
        );
    }
    for user in [User::Careful, User::Merges] {
        let count = play(user, 0..200, true, false);
        let faults = (count.lost, count.twice, count.gone);
        assert_eq!(faults, (0, 0, 0), "a voice is two speakers, {user:?}");
        assert!(
            count.wrong.max(count.merged_wrong) <= WRONG,
            "{user:?}: {count:?}"
        );
    }
}

/// For a change of the rules: many more, with what goes wrong.
#[test]
#[ignore = "takes long; for measuring"]
fn many_meetings() {
    for user in [User::Hasty, User::Careful, User::Back, User::Merges] {
        play(user, 0..3_000, false, false);
        play(user, 0..3_000, true, false);
    }
}
