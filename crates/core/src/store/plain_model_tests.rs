//! Names, merges and corrections over many runs, against a model that knows
//! nothing of persons and guesses. Every transcription hears the meeting without
//! a mistake, only the labels and the clock are others. So whatever the user
//! said must be on every run, and any difference is a fault. In
//! `names_model_tests` it is the other way round: the transcriptions make
//! mistakes, and the question is how many names are wrong after them.

use std::collections::{BTreeMap, BTreeSet};

use super::commands_tests::{Db, Dice};
use super::switch_tests::{add, is_shown, new_meeting, spoken_later, Talk};
use super::{Completion, Expect, Operation, RunStore};
use crate::types::{Channel::Loopback, MeetingId, RunId, Speaker, SpeakerId};
use crate::views::{Corrected, Correction, MoveTarget, SegmentView, ShownAt};

const LABELS: [&str; 4] = ["spk_0", "spk_1", "spk_2", "spk_3"];

#[derive(Debug, Clone, Copy, Default)]
struct Mode {
    /// Some say too little to be found for sure. Else nobody has a mark.
    short: bool,
    /// Every mark is looked at as soon as it is there.
    answers: bool,
    /// Some of the answers are "somebody else".
    denies: bool,
    /// There are also commands about a run that is not shown.
    late: bool,
    /// Earlier transcriptions are shown again, not only copies.
    back: bool,
    /// Merged voices can be heard as one.
    joins: bool,
}

/// Somebody who talks, or whom the user made.
#[derive(Clone, Default)]
struct Voice {
    name: Option<String>,
    color: Option<String>,
    /// Whom they are merged into, or themselves.
    root: usize,
    /// They were merged into somebody the user made when a new transcription
    /// came: the two have one speaker since then.
    is_made: bool,
}

/// A line of the transcript as it must be on screen.
struct Line {
    voice: usize,
    owner: usize,
    words: Vec<String>,
}

enum Undo {
    Words(usize, Vec<String>),
    Owner(usize, usize),
}

#[derive(Clone)]
struct Run {
    id: RunId,
    /// By voice.
    labels: Vec<&'static str>,
    later_ms: i64,
    /// The first run of its transcription.
    first: RunId,
}

struct Play {
    db: Db,
    m: MeetingId,
    mode: Mode,
    /// Who talks, and from which second to which.
    turns: Vec<(usize, i64, i64)>,
    /// Those who talk come first.
    voices: Vec<Voice>,
    talking: usize,
    lines: Vec<Line>,
    undo: Vec<Undo>,
    runs: Vec<Run>,
    shown: RunId,
    waits: Option<RunId>,
    given: usize,
    steps: Vec<String>,
}

/// What is wrong, with the kind of fault before the colon.
type Checked = Result<(), String>;

impl Play {
    fn new(seed: u64, db: Db, mode: Mode) -> Self {
        let mut dice = Dice(seed);
        let talking = 2 + dice.roll(3);
        let is_short: Vec<bool> = (0..talking)
            .map(|_| mode.short && dice.roll(2) == 0)
            .collect();
        let (mut turns, mut at) = (Vec::new(), 0);
        for (long, short) in [(9, 2), (5, 1), (3, 0)] {
            for (voice, is_short) in is_short.iter().enumerate() {
                let length = if *is_short { short } else { long };
                if length > 0 {
                    turns.push((voice, at, at + length));
                    at += length + dice.roll(2) as i64;
                }
            }
        }
        let line = |&(voice, from, to): &(usize, i64, i64)| Line {
            voice,
            owner: voice,
            words: (2 * from..2 * to).map(|n| format!("w{n}")).collect(),
        };
        let m = new_meeting(db.store());
        let mut play = Self {
            db,
            m,
            mode,
            voices: Vec::new(),
            talking,
            lines: turns.iter().map(line).collect(),
            steps: vec![format!("{turns:?}")],
            turns,
            undo: Vec::new(),
            runs: Vec::new(),
            shown: RunId(0),
            waits: None,
            given: 0,
        };
        for _ in 0..talking {
            play.add_voice(None);
        }
        play.shown = play.hear(&mut dice, Operation::PostPass, None);
        play.store().set_current_run(m, play.shown).unwrap();
        play
    }

    fn store(&self) -> &dyn RunStore {
        self.db.store()
    }

    /// A transcription with other labels and another clock, or a copy.
    fn hear(&mut self, dice: &mut Dice, by: Operation, copy_of: Option<RunId>) -> RunId {
        let copied = copy_of.map(|run| self.run(run).clone());
        let heard = copied.unwrap_or_else(|| {
            let mut labels = LABELS[..self.talking].to_vec();
            for i in (1..labels.len()).rev() {
                labels.swap(i, dice.roll(i + 1));
            }
            if by == Operation::ProcessAgain && self.mode.joins && dice.roll(2) == 0 {
                for voice in 0..self.talking {
                    let first = (0..voice).find(|v| self.root(*v) == self.root(voice));
                    labels[voice] = labels[first.unwrap_or(voice)];
                }
            }
            Run {
                id: RunId(0),
                labels,
                later_ms: 1_000 + [0, 0, 80, 160, -90][dice.roll(5)],
                first: RunId(0),
            }
        });
        let turns = self.turns.iter();
        let talk = turns.map(|&(voice, from, to)| (Loopback, heard.labels[voice], from, to));
        let said = spoken_later(&talk.collect::<Vec<Talk>>(), heard.later_ms);
        let id = add(self.store(), self.m, &said, (by, copy_of));
        let first = copy_of.map_or(id, |_| heard.first);
        self.runs.push(Run { id, first, ..heard });
        id
    }

    fn run(&self, id: RunId) -> &Run {
        self.runs.iter().find(|r| r.id == id).unwrap()
    }

    // ---- what must be there

    fn add_voice(&mut self, name: Option<String>) -> usize {
        let root = self.voices.len();
        self.voices.push(Voice {
            name,
            root,
            ..Voice::default()
        });
        root
    }

    fn root(&self, voice: usize) -> usize {
        self.voices[voice].root
    }

    /// All who are merged with each other.
    fn group(&self, root: usize) -> Vec<usize> {
        let all = 0..self.voices.len();
        all.filter(|&voice| self.root(voice) == root).collect()
    }

    fn a_name(&mut self) -> String {
        self.given += 1;
        format!("N{}", self.given)
    }

    // ---- what is there

    fn at(&self) -> ShownAt {
        let page = self.store().transcript_page(self.m, 0, 1).unwrap();
        ShownAt {
            meeting_id: self.m,
            run_id: page.run_id.unwrap(),
            rev: page.rev,
            undo_since: 0,
        }
    }

    fn screen(&self) -> Vec<SegmentView> {
        let page = self.store().transcript_page(self.m, 0, 1_000).unwrap();
        page.lines
    }

    fn rows(&self, run: RunId) -> Vec<Speaker> {
        self.store().run_speakers(run).unwrap()
    }

    /// The speakers who have the lines of a group.
    fn speakers_of(&self, root: usize) -> BTreeSet<SpeakerId> {
        let screen = self.screen();
        let lines = self.lines.iter().zip(&screen);
        let lines = lines.filter(|(line, _)| self.root(line.owner) == root);
        lines.map(|(_, on_screen)| on_screen.speaker_id).collect()
    }

    /// Those with a line whom the user is to look at.
    fn marked(&self) -> Vec<Speaker> {
        let screen = self.screen();
        let mut rows = self.rows(self.shown);
        rows.retain(|s| s.needs_review && screen.iter().any(|l| l.speaker_id == s.id));
        rows
    }

    /// The speaker of a group, if it is only one and there is nothing to look
    /// at.
    fn speaker_of(&self, root: usize) -> Option<SpeakerId> {
        let speakers = self.speakers_of(root);
        let id = *speakers.first().filter(|_| speakers.len() == 1)?;
        let is_marked = self.marked().iter().any(|s| s.id == id);
        (!is_marked).then_some(id)
    }

    fn check(&self) -> Checked {
        let screen = self.screen();
        if screen.len() != self.lines.len() {
            return Err(format!("number of lines: {}", screen.len()));
        }
        let rows = self.rows(self.shown);
        let mut speakers: BTreeMap<usize, BTreeSet<SpeakerId>> = BTreeMap::new();
        for (n, (line, on_screen)) in self.lines.iter().zip(&screen).enumerate() {
            let (is, want) = (&on_screen.text, line.words.join(" "));
            if *is != want {
                return Err(format!("text: line {n} is {is:?}, not {want:?}"));
            }
            let root = self.root(line.owner);
            let s = rows.iter().find(|s| s.id == on_screen.speaker_id).unwrap();
            let (is, want) = (&s.display_name, &self.voices[root].name);
            if is != want {
                return Err(format!("name: line {n} is {is:?}, not {want:?}"));
            }
            // Merged ones show the colour of another one if they have none.
            let is_alone = self.group(root).len() == 1;
            let (is, want) = (&s.color, &self.voices[root].color);
            if is != want && (want.is_some() || is_alone) {
                return Err(format!("colour: line {n} is {is:?}, not {want:?}"));
            }
            speakers.entry(root).or_default().insert(s.id);
        }
        let marked: BTreeSet<SpeakerId> = self.marked().iter().map(|s| s.id).collect();
        let mut seen = BTreeSet::new();
        for (root, theirs) in &speakers {
            if theirs.iter().any(|id| !seen.insert(*id)) {
                return Err(format!("two are one: {root} in {speakers:?}"));
            }
            if theirs.len() > 1 && theirs.is_disjoint(&marked) {
                return Err(format!("merged ones are two: {root} in {speakers:?}"));
            }
        }
        let review = self.store().review(self.m).unwrap();
        if !review.items.is_empty() || !review.names.is_empty() {
            return Err(format!("in Review: {review:?}"));
        }
        // Whoever has no line now can still have a mark.
        if !rows.iter().any(|s| s.needs_review) {
            for run in self.others() {
                if self.store().needed_as_evidence(run).unwrap() {
                    return Err(format!("needed for nothing: run {run}"));
                }
            }
        }
        Ok(())
    }

    /// The runs that are neither shown nor wait.
    fn others(&self) -> Vec<RunId> {
        let runs = self.runs.iter().map(|r| r.id);
        runs.filter(|run| *run != self.shown && Some(*run) != self.waits)
            .collect()
    }

    // ---- what the user does

    fn rename(&mut self, s: SpeakerId, root: usize, name: Option<String>, line: usize) {
        let line = line.is_multiple_of(2).then(|| self.screen()[line].id);
        let typed = name.as_deref().unwrap_or("");
        self.steps
            .push(format!("voice {root} is {typed:?}, {line:?}"));
        self.store().rename_speaker(s, typed, line).unwrap();
        self.voices[root].name = name;
    }

    fn merge(&mut self, (s, root): (SpeakerId, usize), (into, other): (SpeakerId, usize)) {
        self.steps.push(format!("merge voice {root} into {other}"));
        self.store().merge_speakers(s, into).unwrap();
        for voice in self.group(root) {
            self.voices[voice].root = other;
        }
    }

    fn correct(&mut self, change: &Correction) -> Checked {
        self.steps.push(format!("{change:?}"));
        match self.store().correct(&self.at(), change).unwrap() {
            Corrected::Applied(_) => Ok(()),
            other => Err(format!("refused: {other:?}")),
        }
    }

    fn step(&mut self, dice: &mut Dice) -> Checked {
        let n = dice.roll(self.lines.len());
        let root = self.root(self.lines[n].owner);
        let other = self.lines[dice.roll(self.lines.len())].owner;
        let other = self.root(other);
        // Merged speakers without a name come apart if one says little.
        let comes_apart = self.mode.short || self.mode.joins;
        let needs_name = |voice: usize| comes_apart && self.voices[voice].name.is_none();
        match dice.roll(22) {
            0..=3 => {
                let Some(s) = self.speaker_of(root) else {
                    return Ok(());
                };
                let can_clear = self.group(root).len() == 1 || !comes_apart;
                let name = match can_clear && dice.roll(6) == 0 {
                    true => None,
                    false => Some(self.a_name()),
                };
                self.rename(s, root, name, n);
            }
            4 => {
                if let Some(s) = self.speaker_of(root) {
                    self.given += 1;
                    let color = format!("#0000{:02x}", self.given);
                    self.steps.push(format!("voice {root} is {color}"));
                    self.store().set_speaker_color(s, &color).unwrap();
                    self.voices[root].color = Some(color);
                }
            }
            5..=7 if other != root && !needs_name(other) => {
                if let (Some(s), Some(into)) = (self.speaker_of(root), self.speaker_of(other)) {
                    self.merge((s, root), (into, other));
                }
            }
            8 | 9 => {
                let mut rows = self.rows(self.shown);
                rows.retain(|s| s.merged_into.is_some());
                if rows.is_empty() {
                    return Ok(());
                }
                let s = &rows[dice.roll(rows.len())];
                let labels = &self.run(self.shown).labels;
                let heard = labels.iter().position(|l| **l == *s.engine_label);
                let is_made =
                    |v: &usize| s.display_name.is_some() && self.voices[*v].name == s.display_name;
                let is_alone = labels.iter().filter(|l| ***l == *s.engine_label).count() < 2;
                let can_leave =
                    |v: &usize| is_alone && self.root(*v) != *v && !self.voices[*v].is_made;
                let made = || (self.talking..self.voices.len()).find(is_made);
                if let Some(voice) = heard.or_else(made).filter(can_leave) {
                    self.steps.push(format!("unmerge voice {voice}"));
                    self.store().unmerge_speaker(s.id).unwrap();
                    self.voices[voice].root = voice;
                }
            }
            10..=12 => {
                let line = self.screen()[n].id;
                let (owner, to) = if dice.roll(3) == 0 {
                    let name = Some(self.a_name());
                    (self.add_voice(name.clone()), MoveTarget::New { name })
                } else {
                    let speakers = self.speakers_of(other);
                    // Nor is it a move to give a line back to who said it.
                    let is_theirs = [root, self.root(self.lines[n].voice)].contains(&other);
                    if is_theirs || speakers.len() != 1 {
                        return Ok(());
                    }
                    (other, MoveTarget::Speaker(*speakers.first().unwrap()))
                };
                self.correct(&Correction::Move { line, to })?;
                let was = std::mem::replace(&mut self.lines[n].owner, owner);
                self.undo.push(Undo::Owner(n, was));
            }
            13..=15 => {
                let mut words = self.lines[n].words.clone();
                self.given += 1;
                let (at, typed) = (dice.roll(words.len()), format!("t{}", self.given));
                match dice.roll(3) {
                    0 => words.push(typed),
                    1 if words.len() > 2 => drop(words.remove(at)),
                    _ => words[at] = typed,
                }
                let (line, text) = (self.screen()[n].id, words.join(" "));
                self.correct(&Correction::EditText { line, text })?;
                let was = std::mem::replace(&mut self.lines[n].words, words);
                self.undo.push(Undo::Words(n, was));
            }
            16 => {
                let Some(last) = self.undo.pop() else {
                    return Ok(());
                };
                self.correct(&Correction::Undo)?;
                match last {
                    Undo::Words(n, words) => self.lines[n].words = words,
                    Undo::Owner(n, owner) => self.lines[n].owner = owner,
                }
            }
            17 => self.answer(dice),
            18 if self.waits.is_none() && !self.mode.joins => {
                let run = self.hear(dice, Operation::ProcessAgain, None);
                self.steps.push(format!("run {run} waits"));
                let done = self.store().complete_run(self.m, run, Expect::Nothing);
                assert!(matches!(done, Ok(Completion::Pending(_))));
                self.waits = Some(run);
            }
            // Heard as one, nothing asks for the run where they were two.
            19 if !self.mode.joins => {
                let others = self.others();
                let run = others.get(dice.roll(others.len().max(1))).copied();
                let is_needed = |run: &RunId| self.store().needed_as_evidence(*run).unwrap();
                if let Some(run) = run.filter(|run| !is_needed(run)) {
                    self.steps.push(format!("delete run {run}"));
                    self.store().delete_run(run).unwrap();
                    self.runs.retain(|r| r.id != run);
                }
            }
            20 | 21 if self.mode.late => self.late(dice),
            _ => {}
        }
        Ok(())
    }

    /// Looks at somebody with a mark.
    fn answer(&mut self, dice: &mut Dice) {
        let marked = self.marked();
        let Some(s) = marked.first() else {
            return;
        };
        let labels = &self.run(self.shown).labels;
        let voice = labels.iter().position(|l| **l == *s.engine_label);
        // A voice of its own. Not the one the others were merged into: which of
        // them has the name after that is not only the user's word.
        let is_apart = |v: &usize| {
            let root = self.root(*v);
            root != *v && self.group(root).len() == 2 && self.speakers_of(root).len() == 2
        };
        let is_denied = self.mode.denies && s.merged_into.is_none();
        if let Some(voice) = voice.filter(is_apart).filter(|_| is_denied) {
            let other = dice.roll(self.talking);
            let is_other = self.root(other) == other && other != self.root(voice);
            let is_other = is_other && self.voices[other].name.is_some();
            let into = self.speaker_of(other).filter(|_| is_other);
            match (dice.roll(5), into) {
                (n @ (0 | 1), _) => {
                    self.voices[voice].root = voice;
                    let name = (n == 0).then(|| self.a_name());
                    return self.rename(s.id, voice, name, 1);
                }
                (2, Some(into)) => {
                    self.voices[voice].root = voice;
                    return self.merge((s.id, voice), (into, other));
                }
                _ => {}
            }
        }
        self.steps.push(format!("{} is right", s.engine_label));
        match &s.display_name {
            Some(name) if dice.roll(3) == 0 => {
                self.store().rename_speaker(s.id, name, None).unwrap();
            }
            _ => self.store().mark_reviewed(s.id).unwrap(),
        }
    }

    /// A command about a run that is not shown.
    fn late(&mut self, dice: &mut Dice) {
        let others = self.others();
        if others.is_empty() || !self.marked().is_empty() {
            return;
        }
        let run = self.run(others[dice.roll(others.len())]).clone();
        let rows = self.rows(run.id);
        let of = |voice: usize| rows.iter().find(|s| *s.engine_label == *run.labels[voice]);
        let of = |voice: usize| of(voice).unwrap();
        let root_of = |voice: usize| {
            let mut roots = rows.iter();
            let root = roots.find(|r| Some(r.id) == of(voice).merged_into);
            root.unwrap_or(of(voice))
        };
        // Only about those who are the same there as here.
        let is_same = |voice: usize| {
            let is_one = |v: usize| self.root(v) == self.root(voice);
            let is_one_there = |v: usize| root_of(v).id == root_of(voice).id;
            let is_marked = root_of(voice).needs_review || of(voice).needs_review;
            let has_root = self.root(voice) < self.talking;
            has_root && !is_marked && (0..self.talking).all(|v| is_one(v) == is_one_there(v))
        };
        let (one, other) = (dice.roll(self.talking), dice.roll(self.talking));
        if !is_same(one) || !is_same(other) {
            return;
        }
        let (s, into) = (root_of(one).id, root_of(other).id);
        let (merged, root) = (of(one).clone(), self.root(one));
        let other = self.root(other);
        self.steps.push(format!("late, run {}", run.id));
        match dice.roll(3) {
            0 => {
                let name = self.a_name();
                self.rename(s, root, Some(name), 1);
            }
            1 if s != into && !(self.mode.short && self.voices[other].name.is_none()) => {
                self.merge((s, root), (into, other));
            }
            2 if merged.merged_into.is_some() && root != one && !self.voices[one].is_made => {
                self.steps.push(format!("unmerge voice {one}"));
                self.store().unmerge_speaker(merged.id).unwrap();
                self.voices[one].root = one;
            }
            _ => {}
        }
    }

    fn switch(&mut self, dice: &mut Dice) {
        let first = self.run(self.shown).first;
        let earlier = self.runs.iter().filter(|r| r.id != self.shown);
        let earlier = earlier.filter(|r| self.mode.back || r.first == first);
        let earlier: Vec<RunId> = earlier.map(|r| r.id).collect();
        let run = match (dice.roll(6), self.waits) {
            (0, _) => self.hear(dice, Operation::Punctuate, Some(self.shown)),
            (1 | 2, _) if !earlier.is_empty() => earlier[dice.roll(earlier.len())],
            (3, Some(run)) => run,
            _ => self.hear(dice, Operation::ProcessAgain, None),
        };
        let what = &self.run(run).labels;
        self.steps
            .push(format!("show run {run} after {}, {what:?}", self.shown));
        let done = self.store().activate(self.m, run, Expect::Run(self.shown));
        assert!(is_shown(done));
        if self.run(run).first != first {
            for voice in 0..self.talking {
                self.voices[voice].is_made |= self.root(voice) >= self.talking;
            }
        }
        self.shown = run;
        // One that waited can be gone by that.
        let left = self.store().list_runs(self.m).unwrap();
        self.runs.retain(|r| left.iter().any(|l| l.id == r.id));
        self.waits = self.waits.filter(|w| left.iter().any(|l| l.id == *w));
        self.waits.take_if(|w| *w == run);
    }

    /// Each number in `steps` is something that happens, so that a play is
    /// still one without some of them.
    fn of_steps(seed: u64, steps: &[u64], db: Db, mode: Mode) -> (Self, Checked) {
        let mut play = Self::new(seed, db, mode);
        let mut done = play.check();
        for step in steps {
            let dice = &mut Dice(*step);
            done = done.and_then(|()| {
                if dice.roll(4) == 0 {
                    play.switch(dice);
                } else {
                    play.step(dice)?;
                }
                play.check()?;
                for _ in 0..8 {
                    if !mode.answers || play.marked().is_empty() {
                        return Ok(());
                    }
                    play.answer(dice);
                    play.check()?;
                }
                Err("marked: still, after an answer".into())
            });
        }
        (play, done)
    }
}

/// Plays meetings on one kind of store. Gives the number of those with a fault,
/// and prints a short one with each kind of them.
fn play(name: &str, mode: Mode, seeds: std::ops::Range<u64>, sqlite: bool) -> usize {
    const THREADS: usize = 4;
    let one = |seed: u64, steps: &[u64]| {
        let [on_disk, in_memory] = Db::each();
        let db = if sqlite { on_disk } else { in_memory };
        let (play, done) = Play::of_steps(seed, steps, db, mode);
        let fault = done.err()?;
        let kind = fault.split(':').next().unwrap_or("").to_owned();
        Some((kind, format!("{fault}\n    {}", play.steps.join("\n    "))))
    };
    let each = |t: usize| {
        let seeds = seeds.clone().skip(t).step_by(THREADS);
        let play = move |seed| {
            let mut dice = Dice(seed);
            let steps = 4 + dice.roll(26);
            let mut steps: Vec<u64> = (0..steps).map(|_| dice.roll(1 << 30) as u64).collect();
            let (kind, mut text) = one(seed, &steps)?;
            // Without the steps that do not matter.
            for n in (0..steps.len()).rev() {
                let mut fewer = steps.clone();
                fewer.remove(n);
                if let Some((_, less)) = one(seed, &fewer).filter(|(k, _)| *k == kind) {
                    (steps, text) = (fewer, less);
                }
            }
            Some((kind, steps.len(), format!("seed {seed}: {text}")))
        };
        move || seeds.filter_map(play).collect::<Vec<_>>()
    };
    let mut faults: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS).map(|t| scope.spawn(each(t))).collect();
        for (kind, steps, text) in threads.into_iter().flat_map(|t| t.join().unwrap()) {
            faults.entry(kind).or_default().push((steps, text));
        }
    });
    let all = faults.values().map(Vec::len).sum();
    println!("{name}: {all} of {}", seeds.end - seeds.start);
    for (kind, of_kind) in &faults {
        let shortest = of_kind.iter().min().unwrap();
        println!("  {kind}, {} times. {}", of_kind.len(), shortest.1);
    }
    all
}

/// With the most plays of 3000 that end with a fault. A merge that ends on an
/// older run can give the two each other's names, if the one who goes on as the
/// two was another one of them: see "Merged speakers" in docs/02.
fn modes() -> [(&'static str, Mode, usize); 7] {
    let long = Mode::default();
    let short = Mode {
        short: true,
        ..long
    };
    let answered = Mode {
        answers: true,
        ..short
    };
    [
        ("all talk long", Mode { late: true, ..long }, 0),
        ("some say little, nobody looks", short, 0),
        (
            "everything is right",
            Mode {
                late: true,
                ..answered
            },
            3,
        ),
        (
            "some are somebody else",
            Mode {
                denies: true,
                ..answered
            },
            0,
        ),
        ("there and back", Mode { back: true, ..long }, 0),
        (
            "there and back, answered",
            Mode {
                back: true,
                ..answered
            },
            0,
        ),
        (
            "merged ones are heard as one",
            Mode {
                joins: true,
                answers: true,
                ..long
            },
            0,
        ),
    ]
}

#[test]
fn what_the_user_said_is_on_every_run() {
    for (name, mode, _) in modes() {
        assert_eq!(play(name, mode, 0..60, false), 0, "{name}");
        assert_eq!(play(name, mode, 0..3, true), 0, "{name}");
    }
}

/// For a change of the rules: many more, with what goes wrong.
#[test]
#[ignore = "takes long; for measuring"]
fn many_plays() {
    for (name, mode, faults) in modes() {
        let is = play(name, mode, 0..3_000, false);
        assert!(is <= faults, "{name}");
    }
}
