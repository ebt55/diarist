//! Changing the run a meeting shows (docs/plans/22, section 5), written once
//! for both stores over a [`CorrectionBackend`]: the names and corrections of
//! the meeting are looked for on the new run, its lines are made from what the
//! models heard and what the user did, and it is shown, all in one
//! transaction.
//!
//! Where a correction belongs is decided in `crate::corrections`, who is who
//! in `store::names`. The errors and the log name ids, never what was said.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use super::commands::{
    count_also, count_wrong, is_idle, is_row_of, is_user_label, marked, merges, placed_on,
    review_counts, rewrite_lines, write_lines, write_others, write_states, Heard, Loaded, Made,
    People,
};
use super::corrections::{
    CorrectionBackend, EditRow, GivenName, Head, Identity, RunRow, SpeakerRow,
};
use super::names::{to_look_for, Cast, Seen, Voices};
use super::sqlite::now_ms;
use super::{StoreError, StoreResult};
use crate::corrections::format::{base_to_json, place_to_json};
use crate::corrections::people::{find_old_move, OldMove};
use crate::corrections::{
    build, diff, place_all, translate_people, Change, ClosedBy, Move, Person, Place, Places, Row,
    RowId, Rows, Screen, Shown, View,
};
use crate::types::{Channel, EditRun, EditState, MeetingId, ReassignTarget, RunId, SpeakerId};

// ---- what is asked and answered -------------------------------------------------

/// What a caller expects a meeting to show when it changes the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    Anything,
    Nothing,
    /// This run, on a meeting that is neither recorded nor processed.
    Run(RunId),
}

/// Why a run was not shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotShown {
    /// The meeting shows this, not what was expected.
    Other(Option<RunId>),
    /// The meeting is recorded or processed.
    Busy,
    /// The switch failed and was taken back. The text names ids only.
    Failed(String),
}

/// What [`super::RunStore::activate`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    Shown(SwitchReport),
    /// Nothing changed.
    Refused(NotShown),
}

/// What [`super::RunStore::complete_run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    Shown(SwitchReport),
    /// The transcription is finished and kept; the meeting shows what it
    /// showed.
    Pending(NotShown),
    /// A rebuild that came too late. It can be made again.
    Deleted(NotShown),
}

/// How a run is shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwitchReport {
    /// `meetings.correction_rev`.
    pub rev: i64,
    /// Corrections (rows of `edits`) that count.
    pub applied: usize,
    /// Of what Review lists: what counts, but should be looked at, and what
    /// waits.
    pub check: usize,
    pub waiting: usize,
    /// Names without a speaker ([`crate::views::ReviewList::names`]).
    pub unresolved: usize,
    /// (speaker of the run shown before, speaker of this one).
    pub matched: Vec<(SpeakerId, SpeakerId)>,
    /// Speakers with a name.
    pub named: Vec<(SpeakerId, String)>,
    /// Speakers the user should look at.
    pub needs_review: Vec<SpeakerId>,
    /// Speakers the transcript did not have.
    pub created: Vec<SpeakerId>,
    /// Per channel, this clock minus that of the run shown before.
    pub shift_ms: BTreeMap<Channel, i64>,
}

/// What [`super::RunStore::carry_over`] says of the speakers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CarryOverReport {
    /// (old speaker, new speaker).
    pub matched: Vec<(SpeakerId, SpeakerId)>,
    /// New speakers with a display name.
    pub named: Vec<(SpeakerId, String)>,
    /// New speakers flagged `needs_review`, ascending.
    pub needs_review: Vec<SpeakerId>,
    /// Speakers the new run did not have.
    pub created_speakers: Vec<SpeakerId>,
    /// Per channel, the new clock minus the old one.
    pub shift_ms: BTreeMap<Channel, i64>,
}

/// What made a run (`transcript_runs.operation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Import,
    Record,
    PostPass,
    ProcessAgain,
    PromoteLive,
    Punctuate,
    Unpunctuate,
    EchoRestore,
}

impl Operation {
    const ALL: [Operation; 8] = [
        Operation::Import,
        Operation::Record,
        Operation::PostPass,
        Operation::ProcessAgain,
        Operation::PromoteLive,
        Operation::Punctuate,
        Operation::Unpunctuate,
        Operation::EchoRestore,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Operation::Import => "import",
            Operation::Record => "record",
            Operation::PostPass => "post_pass",
            Operation::ProcessAgain => "process_again",
            Operation::PromoteLive => "promote_live",
            Operation::Punctuate => "punctuate",
            Operation::Unpunctuate => "unpunctuate",
            Operation::EchoRestore => "echo_restore",
        }
    }

    pub(super) fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.as_str() == s)
    }
}

// ---- which runs are of one transcription ------------------------------------------

/// The run a run was made from without transcribing again.
pub(super) fn made_from(runs: &[RunRow], run: &RunRow) -> Option<RunId> {
    let is_copy = match run.operation {
        Some(
            Operation::PromoteLive
            | Operation::Punctuate
            | Operation::Unpunctuate
            | Operation::EchoRestore,
        ) => true,
        Some(_) => false,
        // From before runs recorded it.
        None => true,
    };
    if !is_copy || run.parent.is_some() {
        return run.parent.filter(|_| is_copy);
    }
    // The parent is not recorded, or it was deleted. A copy also has what its
    // source says of itself, so the latest one that is left is the nearest.
    let info = &run.engine_info;
    let from = [
        &info["punctuation"]["rebuilt_from"],
        &info["echo"]["restored_from"],
        &info["promoted_live"],
    ];
    let from = || from.into_iter().filter_map(|v| v.as_i64()).map(RunId);
    let is_there = |id: &RunId| runs.iter().any(|r| r.id == *id);
    from().filter(is_there).max().or(from().max())
}

/// Made in seconds from the run shown: not worth keeping when that is not
/// shown any more. A promoted live run is the result of the post-pass.
fn is_rebuild(run: &RunRow) -> bool {
    match run.operation {
        Some(o) => matches!(
            o,
            Operation::Punctuate | Operation::Unpunctuate | Operation::EchoRestore
        ),
        None => {
            let info = &run.engine_info;
            info["punctuation"]["rebuilt_from"].is_i64() || info["echo"]["restored_from"].is_i64()
        }
    }
}

/// Names the transcription of a run: its first run, also if that is gone.
pub(super) fn transcription(runs: &[RunRow], run: RunId) -> RunId {
    let mut first = run;
    for _ in 0..runs.len() {
        let row = runs.iter().find(|r| r.id == first);
        match row.and_then(|row| made_from(runs, row)) {
            Some(from) => first = from,
            None => break,
        }
    }
    first
}

/// Whether `run` is a copy of `other`, or a copy of one.
fn is_copy_of(runs: &[RunRow], run: RunId, other: RunId) -> bool {
    let mut from = Some(run);
    for _ in 0..runs.len() {
        let row = runs.iter().find(|r| Some(r.id) == from);
        from = row.and_then(|row| made_from(runs, row));
        if from == Some(other) {
            return true;
        }
    }
    false
}

// ---- the switch ----------------------------------------------------------------------

fn run_of(b: &mut dyn CorrectionBackend, meeting: MeetingId, run: RunId) -> StoreResult<RunRow> {
    let row = b.run(run)?;
    if row.meeting != meeting {
        return Err(StoreError::Invalid(format!(
            "run {run} does not belong to meeting {meeting}"
        )));
    }
    Ok(row)
}

/// See [`super::RunStore::activate`]. Refuses before it writes anything.
pub(super) fn activate(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
    expect: Expect,
) -> StoreResult<Activation> {
    let head = b.head(meeting)?;
    run_of(b, meeting, run)?;
    if head.run == Some(run) {
        let (check, waiting) = to_review(b, meeting, run)?;
        return Ok(Activation::Shown(SwitchReport {
            check,
            waiting,
            ..report(b, meeting, run)?
        }));
    }
    let as_expected = match expect {
        Expect::Anything => true,
        Expect::Nothing => head.run.is_none(),
        Expect::Run(shown) => head.run == Some(shown),
    };
    if !as_expected {
        return Ok(Activation::Refused(NotShown::Other(head.run)));
    }
    if matches!(expect, Expect::Run(_)) && !is_idle(head.status) {
        return Ok(Activation::Refused(NotShown::Busy));
    }
    let done = switch(b, meeting, &head, run)?;
    Ok(Activation::Shown(SwitchReport {
        matched: done.matched,
        created: done.created,
        shift_ms: done.shift_ms,
        check: done.review.0,
        waiting: done.review.1,
        ..report(b, meeting, run)?
    }))
}

/// See [`super::RunStore::complete_run`].
pub(super) fn complete_run(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
    expect: Expect,
) -> StoreResult<Completion> {
    let row = run_of(b, meeting, run)?;
    b.finish_run(run)?;
    b.savepoint(meeting)?;
    let (why, failed) = match activate(b, meeting, run, expect) {
        Ok(Activation::Shown(report)) => {
            b.keep()?;
            return Ok(Completion::Shown(report));
        }
        Ok(Activation::Refused(why)) => (why, None),
        // Its caller makes it again, or says why not.
        Err(e) if is_rebuild(&row) => return Err(e),
        Err(e) => {
            log::error!("meeting {meeting}: run {run} is finished but cannot be shown: {e}");
            (NotShown::Failed(e.to_string()), Some(e))
        }
    };
    // A full disk can have ended the whole transaction. What happened first is
    // what the caller hears.
    let instead = b.take_back().and_then(|()| wait_or_go(b, &row, why));
    instead.map_err(|e| failed.unwrap_or(e))
}

/// What becomes of a finished run that is not shown.
fn wait_or_go(
    b: &mut dyn CorrectionBackend,
    row: &RunRow,
    why: NotShown,
) -> StoreResult<Completion> {
    if is_rebuild(row) {
        b.delete_run(row.id)?;
        return Ok(Completion::Deleted(why));
    }
    for older in b.runs(row.meeting)? {
        if older.pending && older.id != row.id {
            b.delete_run(older.id)?;
        }
    }
    b.set_pending(row.id, true)?;
    Ok(Completion::Pending(why))
}

/// After the transaction of [`complete_run`] failed as a whole: a finished
/// transcription is kept all the same. That needs next to no room, and is
/// tried in a transaction of its own.
pub(super) fn keep_finished(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
    why: &StoreError,
) -> StoreResult<Completion> {
    let row = run_of(b, meeting, run)?;
    if is_rebuild(&row) {
        return Err(why.clone());
    }
    b.finish_run(run)?;
    wait_or_go(b, &row, NotShown::Failed(why.to_string()))
}

/// See [`super::RunStore::carry_over`].
pub(super) fn rehearse(
    b: &mut dyn CorrectionBackend,
    from: RunId,
    to: RunId,
) -> StoreResult<CarryOverReport> {
    let meeting = b.run(to)?.meeting;
    if b.run(from)?.meeting != meeting || from == to {
        return Err(StoreError::Invalid(format!(
            "cannot carry over from run {from} to run {to}"
        )));
    }
    b.savepoint(meeting)?;
    let done = activate(b, meeting, to, Expect::Anything);
    b.take_back()?;
    let Activation::Shown(done) = done? else {
        return Ok(CarryOverReport::default());
    };
    Ok(CarryOverReport {
        matched: done.matched,
        named: done.named,
        needs_review: done.needs_review,
        created_speakers: done.created,
        shift_ms: done.shift_ms,
    })
}

/// What is stored of the run shown.
fn report(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
) -> StoreResult<SwitchReport> {
    let rows = b.edit_runs(run)?.into_iter();
    let people = People::load(b, meeting, Some(run))?;
    let speakers = || people.speakers.iter().map(|s| &s.speaker);
    let named = speakers().filter_map(|s| Some((s.id, s.display_name.clone()?)));
    let to_review = speakers().filter(|s| s.needs_review).map(|s| s.id);
    Ok(SwitchReport {
        rev: b.head(meeting)?.rev,
        applied: rows.filter(|r| r.state == EditState::Applied).count(),
        unresolved: super::names::unresolved_names(b, meeting, &people)?.len(),
        named: named.collect(),
        needs_review: to_review.collect(),
        ..SwitchReport::default()
    })
}

/// [`SwitchReport::check`] and [`SwitchReport::waiting`] of the run shown.
fn to_review(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    run: RunId,
) -> StoreResult<(usize, usize)> {
    let made = Made::of(b.edits(meeting)?);
    if made.rows.is_empty() {
        return Ok((0, 0));
    }
    let people = People::load(b, meeting, Some(run))?;
    let shown = match Loaded::read(b, run, made, &people) {
        // Review cannot list anything.
        Err(StoreError::Unreadable(_)) => return Ok((0, 0)),
        shown => shown?,
    };
    let run = shown.run()?;
    Ok(review_counts(&Screen {
        run,
        rows: &shown.rows,
        places: &shown.places,
        view: &build(&run, &shown.rows, &shown.places),
        rev: 0,
        next_id: people.next_id,
    }))
}

/// What only the switch knows.
#[derive(Default)]
struct Switched {
    matched: Vec<(SpeakerId, SpeakerId)>,
    created: Vec<SpeakerId>,
    shift_ms: BTreeMap<Channel, i64>,
    /// See [`review_counts`].
    review: (usize, usize),
}

/// Shows `run` instead of `head.run`. First all is read and decided, then
/// written.
fn switch(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    head: &Head,
    run: RunId,
) -> StoreResult<Switched> {
    let runs = b.runs(meeting)?;
    let is_same = |other: RunId| transcription(&runs, other) == transcription(&runs, run);
    // Where the people are looked for: on the run shown, or if that is gone on
    // the last one that has any.
    let mut from = head.run;
    if from.is_none() && !b.identities(meeting)?.is_empty() {
        for r in runs.iter().rev().filter(|r| r.id != run) {
            if from.is_none() && b.speakers(r.id)?.iter().any(|s| s.person.is_some()) {
                from = Some(r.id);
            }
        }
    }
    let edits = b.edits(meeting)?;
    if from.is_none() && edits.is_empty() {
        // The first run: there is nothing to look for.
        make_current(b, meeting, head, run, &runs)?;
        return Ok(Switched::default());
    }

    // What there is.
    let mut people = People::load(b, meeting, from)?;
    let old_rows = std::mem::take(&mut people.speakers);
    let mut old = from.map(|from| Heard::read(b, from, &old_rows)).transpose();
    let is_readable = !matches!(old, Err(StoreError::Unreadable(_)));
    if let Some(from) = from.filter(|_| !is_readable) {
        // Who talks when is in its lines, too, if not as surely.
        old = Heard::from_lines(b, from, &old_rows).map(Some);
    }
    let old = old?;
    people.speakers = b.speakers(run)?;
    let new = Heard::read(b, run, &people.speakers)?;
    let same = from.is_some_and(is_same);
    if !same {
        guess_anew(b, meeting, &mut people)?;
    }
    let mut made = Made::of(edits);
    let mut old_moves = OldMoves::default();
    if !head.run.is_some_and(|shown| is_copy_of(&runs, run, shown)) {
        // Without a run shown nothing says what they were about.
        let shown = old.as_ref().filter(|_| head.run.is_some());
        let has_them = (same && head.run.is_some()).then_some(&new);
        old_moves = place_old_moves(&mut people, &old_rows, shown, has_them, run, &mut made)?;
    }

    // Who is who.
    let mut cast = Cast::new(&people);
    if let Some(old) = &old {
        let seen = Seen {
            rows: &old_rows,
            heard: old,
            is_sure: is_readable,
        };
        if same {
            let earlier = runs.iter().rev();
            let earlier = earlier.filter(|r| r.id != run && r.id != old.run && is_same(r.id));
            let earlier = earlier.map(|r| b.speakers(r.id));
            let earlier = earlier.collect::<StoreResult<Vec<_>>>()?;
            cast.same(&mut people, run, &old_rows, &earlier);
        } else {
            let left_out = old_moves.words.clone();
            cast.other(&mut people, seen, left_out, &old_moves.times, &new.base);
        }
    }
    if !same {
        let earlier: Vec<RunRow> = runs.iter().filter(|r| r.id != run).cloned().collect();
        for (earlier, missing) in to_look_for(b, &people, &earlier, from)?.into_iter().rev() {
            let rows = b.speakers(earlier)?;
            look_again(
                b,
                earlier,
                &rows,
                &missing,
                &mut cast,
                &mut people,
                &made,
                &new,
            )?;
        }
        let mut voices = Voices::default();
        if let Some(old) = &old {
            voices.seen(&people, &old_rows, &old.base);
        }
        for r in earlier.iter().rev().filter(|r| Some(r.id) != from) {
            let rows = b.speakers(r.id)?;
            let lost = voices.lost(&people, &rows);
            if lost.is_empty() {
                continue;
            }
            let heard = look_again(b, r.id, &rows, &lost, &mut cast, &mut people, &made, &new)?;
            if let Some(heard) = heard {
                voices.seen(&people, &rows, &heard.base);
            }
        }
    }
    people.link_all();
    // These are written with all the rest of the run's speakers.
    people.linked.retain(|s| s.speaker.run_id != run);

    // Where the corrections belong.
    let mut rows = made.rows.clone();
    translate_people(&mut rows, |p| people.now(p.0));
    let mut rewritten = old_moves.made.clone();
    if !same {
        let more = count_wrong(b, head.run, &mut people, &mut made, &mut rows)?;
        rewritten.extend(more);
        // Also those who are merged only on the new run, or talk there as
        // somebody who was merged before.
        let merged = merges(b, meeting, &people, None)?;
        rewritten.extend(count_also(&mut made.rows, &mut rows, &merged));
    }
    let new_people = people.of_base(&people.speakers, &new)?;
    let new_run = new.with(&new_people)?;
    let old_people = match &old {
        Some(old) => people.of_base(&old_rows, old)?,
        None => Vec::new(),
    };
    let shown = match &old {
        Some(old) if head.run.is_some() && is_readable => match same {
            true => Shown::Same(old.with(&old_people)?),
            false => Shown::Other(old.with(&old_people)?),
        },
        _ => Shown::Nothing,
    };
    let stored = rows.iter().filter(|(id, _)| !old_moves.made.contains(id));
    let stored: Rows = stored.map(|(id, r)| (*id, r.clone())).collect();
    let mut here = match head.run {
        Some(shown) => placed_on(b, shown, &stored)?.0,
        None => Places::new(),
    };
    for id in &old_moves.made {
        here.extend(rows.get(id).map(|r| (*id, r.made.clone())));
    }
    let known = placed_on(b, run, &stored)?.0;
    let states = b.edit_runs(run)?.into_iter();
    let states: HashMap<RowId, EditRun> = states.map(|r| (r.edit_id, r)).collect();
    let places = place_all(&rows, &here, shown, &new_run, &known);
    let view = build(&new_run, &rows, &places);
    let review = review_counts(&Screen {
        run: new_run,
        rows: &rows,
        places: &places,
        view: &view,
        rev: head.rev,
        next_id: people.next_id,
    });

    // Everything is decided. What fails from here on takes all of it back.
    people.write(b)?;
    cast.write(b, &mut people)?;
    made.store(b, &rewritten)?;
    for e in &old_moves.replaced {
        b.put_edit(e)?;
    }
    if !rows.is_empty() {
        write_view(b, meeting, &new, &mut people, &view, &new_people)?;
    }
    let place = |id: RowId| {
        let place = places.get(&id).or_else(|| known.get(&id));
        place.map(place_to_json)
    };
    write_states(b, meeting, run, &view, place, &states)?;
    made.old_moves.append(&mut old_moves.replaced);
    write_others(b, meeting, run, &made.others(), &states)?;
    make_current(b, meeting, head, run, &runs)?;
    Ok(Switched {
        matched: cast.matched(&people),
        created: cast.created(&people),
        shift_ms: cast.shift_ms,
        review,
    })
}

/// Looks for `missing` on an earlier run with the speakers `rows`. `None`: it
/// cannot be read, and helps to find nobody.
#[allow(clippy::too_many_arguments)]
fn look_again(
    b: &mut dyn CorrectionBackend,
    earlier: RunId,
    rows: &[SpeakerRow],
    missing: &BTreeSet<Person>,
    cast: &mut Cast,
    people: &mut People,
    made: &Made,
    new: &Heard,
) -> StoreResult<Option<Heard>> {
    let heard = match Heard::read(b, earlier, rows) {
        Err(StoreError::Unreadable(_) | StoreError::Backend(_)) => return Ok(None),
        heard => heard?,
    };
    let seen = Seen {
        rows,
        heard: &heard,
        is_sure: false,
    };
    let moved = moved_before(&made.rows, earlier);
    cast.again(people, seen, missing, moved, &new.base);
    Ok(Some(heard))
}

/// A guess is about the transcription it was made on. On another one it is
/// made anew, with all that was heard and said since, or it turns out that the
/// person is heard there. `old` are the speakers of the run shown.
fn guess_anew(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    people: &mut People,
) -> StoreResult<()> {
    let guessed = people.all.values().filter(|p| p.is_guess);
    let guessed: BTreeSet<Person> = guessed.map(|p| people.now(p.id)).collect();
    for person in guessed {
        // Nobody asks about them on the runs they leave.
        let marked = marked(b, meeting, people, person)?;
        people.linked.extend(marked);
    }
    people.decide(|_| true, false);
    Ok(())
}

/// The lines of a run that has corrections. Its base is stored with the first
/// of them.
fn write_view(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    new: &Heard,
    people: &mut People,
    view: &View,
    new_people: &[Person],
) -> StoreResult<()> {
    if !new.is_new {
        // It was shown before, with what the corrections made then.
        return rewrite_lines(b, meeting, new, people, view);
    }
    b.put_base(new.run, &base_to_json(&new.base))?;
    let (rows, places) = (Rows::new(), Places::new());
    let run = new.with(new_people)?;
    let bare = build(&run, &rows, &places);
    if !new.fits(&bare, people) {
        return rewrite_lines(b, meeting, new, people, view);
    }
    write_lines(b, meeting, new, people, view, &diff(&bare, view))?;
    Ok(())
}

/// Shows the run. Another transcription that waits and is older is not needed
/// any more once this one is there.
fn make_current(
    b: &mut dyn CorrectionBackend,
    meeting: MeetingId,
    head: &Head,
    run: RunId,
    runs: &[RunRow],
) -> StoreResult<()> {
    let is_new = head
        .run
        .is_none_or(|shown| transcription(runs, shown) != transcription(runs, run));
    for r in runs.iter().filter(|r| r.pending) {
        if r.id == run {
            b.set_pending(run, false)?;
        } else if r.id < run && is_new {
            b.delete_run(r.id)?;
        }
    }
    b.show_run(meeting, run)?;
    if head.run.is_some() {
        b.set_rev(meeting, head.rev + 1)?;
    }
    Ok(())
}

// ---- moves from before corrections had places -------------------------------------

/// What a switch to another transcription makes of them.
#[derive(Default)]
struct OldMoves {
    /// They are rows now.
    made: BTreeSet<RowId>,
    /// Closed: later ones took all their words.
    replaced: Vec<EditRow>,
    /// The words of those that were found on the run shown.
    words: Vec<(Channel, Range<usize>)>,
    /// When each of them was.
    times: Vec<(Channel, i64, i64)>,
}

/// The words of moves that were made on `run` before anybody recorded who the
/// model had heard: its base has them under the speaker they were moved to.
fn moved_before(rows: &Rows, run: RunId) -> Vec<(Channel, Range<usize>)> {
    let old = rows.values().filter(|r| r.rev == 0);
    let words = old.filter_map(|r| match &r.made {
        Place::Move(p) if p.run == run && p.lo < p.hi => Some((r.channel, p.lo..p.hi)),
        _ => None,
    });
    words.collect()
}

/// Makes a row of each move that has only its times: with its words on the run
/// `shown`, whose base they are part of, or one that waits. Without a run
/// shown all of them wait. `has_them` is the new run, if it is an older one of
/// the same transcription: a move can be part of its base, too, and then stays
/// as it is.
fn place_old_moves(
    people: &mut People,
    speakers: &[SpeakerRow],
    shown: Option<&Heard>,
    has_them: Option<&Heard>,
    new: RunId,
    made: &mut Made,
) -> StoreResult<OldMoves> {
    let mut out = OldMoves::default();
    let mut moves = std::mem::take(&mut made.old_moves);
    let is_active = |e: &EditRow| e.undone_at.is_none();
    moves.sort_by_key(|e| (e.created_at, e.id));
    let active: Vec<EditRow> = moves.iter().filter(|e| is_active(e)).cloned().collect();
    made.old_moves = moves.into_iter().filter(|e| !is_active(e)).collect();
    let of_base = match shown {
        Some(shown) => people.of_base(speakers, shown)?,
        None => Vec::new(),
    };
    for (n, e) in active.iter().enumerate() {
        let Ok(target) = serde_json::from_str::<ReassignTarget>(&e.payload) else {
            log::warn!("correction {} cannot be read and is left out", e.id);
            made.unread.push(e.clone());
            continue;
        };
        let (channel, times) = (e.channel, (e.start_ms, e.end_ms));
        let later = active[n + 1..].iter().filter(|l| l.channel == channel);
        let later: Vec<(i64, i64)> = later.map(|l| (l.start_ms, l.end_ms)).collect();
        let find = |heard: &Heard, speakers: &[SpeakerRow], of_base: &[Person]| {
            let targets = targets_of(speakers, &target);
            let is_target = |s: usize| {
                let mut theirs = targets.iter();
                theirs.any(|t| is_row_of(t, &heard.base.speakers[s]))
            };
            let run = heard.with(of_base)?;
            StoreResult::Ok(find_old_move(&run, channel, times, &later, is_target))
        };
        if let Some(new) = has_them {
            // Who is who does not matter for that.
            let nobody = vec![Person(0); new.base.speakers.len()];
            if !matches!(find(new, &people.speakers, &nobody)?, OldMove::Lost(_)) {
                made.old_moves.push(e.clone());
                continue;
            }
        }
        let found = match shown {
            Some(shown) => find(shown, speakers, &of_base)?,
            None => OldMove::nowhere(new),
        };
        if has_them.is_some() && matches!(found, OldMove::Lost(_)) {
            // It was lost before, and this is no other transcription.
            made.old_moves.push(e.clone());
            continue;
        }
        out.times.push((channel, times.0, times.1));
        let mut on_channel: Vec<Person> = Vec::new();
        let base = shown.iter().flat_map(|shown| &shown.base.speakers);
        for (s, k) in base.enumerate() {
            let is_heard = k.channel == channel && !is_user_label(&k.label);
            if is_heard && !on_channel.contains(&of_base[s]) {
                on_channel.push(of_base[s]);
            }
        }
        let mut edit = e.clone();
        let (place, to, heard) = match found {
            OldMove::Found { place, to, heard } => {
                // Its times are on this clock.
                edit.source_run = shown.map(|shown| shown.run);
                out.words.push((channel, place.lo..place.hi));
                let heard = heard.into_iter().map(|s| of_base[s]).collect();
                (place, of_base[to], heard)
            }
            OldMove::Replaced => {
                out.replaced.push(EditRow {
                    undone_at: Some(now_ms()),
                    closed_by: Some(ClosedBy::Placed),
                    ..e.clone()
                });
                continue;
            }
            OldMove::Lost(place) => {
                let to = targets_of(speakers, &target);
                let to = to.first().and_then(|s| s.person).map(|p| people.now(p));
                let to = to.or_else(|| named_alone(people, &target));
                (
                    place,
                    to.unwrap_or_else(|| somebody(people, e, &target)),
                    Vec::new(),
                )
            }
        };
        // Whom it was taken from was not recorded. Where the words do not say
        // it, it can be anybody the model hears on the channel.
        let mut who: Vec<Person> = if heard.is_empty() { on_channel } else { heard };
        let from = who.first().copied().unwrap_or(to);
        who.sort_unstable();
        who.dedup();
        let row = Row {
            id: e.id,
            action: e.action_id,
            seq: e.seq,
            rev: e.rev,
            channel,
            closed: None,
            kept_over: Vec::new(),
            change: Change::Move(Move {
                typed: Vec::new(),
                from,
                to,
                who,
            }),
            made: Place::Move(place),
        };
        made.rows.insert(e.id, row);
        made.edits.insert(e.id, edit);
        out.made.insert(e.id);
    }
    Ok(out)
}

/// The speakers a move from before corrections had places can have meant: those
/// with the name it says, or if nobody has it, the one with the label. Lines
/// of somebody merged into them are theirs too.
fn targets_of<'s>(speakers: &'s [SpeakerRow], target: &ReassignTarget) -> Vec<&'s SpeakerRow> {
    let named = |s: &&SpeakerRow| {
        target.to_display_name.is_some() && s.speaker.display_name == target.to_display_name
    };
    let labelled =
        |s: &&SpeakerRow| Some(&s.speaker.engine_label) == target.to_engine_label.as_ref();
    let mut out: Vec<&SpeakerRow> = speakers.iter().filter(named).collect();
    if out.is_empty() {
        out = speakers.iter().filter(labelled).collect();
    }
    let ids: Vec<SpeakerId> = out.iter().map(|s| s.speaker.id).collect();
    let merged = |s: &&SpeakerRow| s.speaker.merged_into.is_some_and(|m| ids.contains(&m));
    out.extend(speakers.iter().filter(merged));
    out
}

/// The person with the name of a move's target, if there is one and no other.
/// No run has to be left on which they talk.
fn named_alone(people: &People, target: &ReassignTarget) -> Option<Person> {
    let name = GivenName::Set(target.to_display_name.clone()?);
    let all = people.all.values().filter(|p| p.name == name);
    let all: BTreeSet<Person> = all.map(|p| people.now(p.id)).collect();
    let is_only = all.len() == 1;
    all.into_iter().next().filter(|_| is_only)
}

/// The target of a move that is not on the run shown.
fn somebody(people: &mut People, e: &EditRow, target: &ReassignTarget) -> Person {
    let name = target.to_display_name.clone();
    Person(people.add(Identity {
        name: name.map_or(GivenName::None, GivenName::Set),
        ..Identity::new(e.meeting_id, true)
    }))
}
