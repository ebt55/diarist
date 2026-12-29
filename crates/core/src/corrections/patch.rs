//! The difference between two views, line by line, so that a store writes
//! only what a correction touched.

use std::collections::HashMap;
use std::ops::Range;

use super::model::Name;
use super::view::{ChannelView, LineRef, View};

/// What to do with the lines on screen before a change to have those after
/// it. Lines are numbered as in [`View::shown`]; what a written line holds is
/// in the view after the change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Patch {
    /// Lines that go, ascending.
    pub removed: Vec<usize>,
    /// Lines that are new or changed, ascending.
    pub written: Vec<Written>,
    /// Lines that stay as they are, but have another number now.
    pub shifted: Vec<Shifted>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    /// Its number after the change.
    pub line: usize,
    /// The line before the change whose id it keeps; `None`: a new one.
    pub was: Option<usize>,
}

/// These lines are `by` further down (up, if negative).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shifted {
    pub lines: Range<usize>,
    pub by: isize,
}

impl Patch {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.written.is_empty() && self.shifted.is_empty()
    }
}

/// The patch from `before` to `after`: two views of one run. A line keeps the
/// id of the line that had its first word, so the first part of a split line
/// and the first of two joined ones stay who they are.
pub fn diff(before: &View, after: &View) -> Patch {
    let lines = lines_by_word(before);
    let mut taken = vec![false; before.shown.len()];
    let mut patch = Patch::default();
    for (n, &at) in after.shown.iter().enumerate() {
        let mut words = after.words(at).iter();
        let was = lines
            .get(at.channel)
            .and_then(|lines| words.find_map(|w| lines.of(w.name).filter(|&l| !taken[l])));
        if let Some(l) = was {
            taken[l] = true;
        }
        match was {
            Some(l) if same_line(before, before.shown[l], after, at) => {
                let by = n as isize - l as isize;
                match patch.shifted.last_mut() {
                    Some(s) if s.by == by && s.lines.end == l => s.lines.end = l + 1,
                    _ if by != 0 => patch.shifted.push(Shifted {
                        lines: l..l + 1,
                        by,
                    }),
                    _ => {}
                }
            }
            _ => patch.written.push(Written { line: n, was }),
        }
    }
    patch.removed = (0..taken.len()).filter(|&l| !taken[l]).collect();
    patch
}

/// The line on screen of each word of a channel, by its name.
struct Lines {
    base: Vec<Option<usize>>,
    typed: HashMap<Name, usize>,
}

impl Lines {
    fn of(&self, word: Name) -> Option<usize> {
        match word {
            Name::Base(i) => self.base.get(i).copied().flatten(),
            Name::Typed { .. } => self.typed.get(&word).copied(),
        }
    }
}

fn lines_by_word(view: &View) -> Vec<Lines> {
    let none = |c: &ChannelView| Lines {
        base: vec![None; c.words.len()],
        typed: HashMap::new(),
    };
    let mut out: Vec<Lines> = view.channels.iter().map(none).collect();
    for (n, &at) in view.shown.iter().enumerate() {
        let lines = &mut out[at.channel];
        for w in view.words(at) {
            match w.name {
                Name::Base(i) => lines.base[i] = Some(n),
                name => {
                    lines.typed.insert(name, n);
                }
            }
        }
    }
    out
}

/// Whether a line shows the same, and can be restored as before. Words may
/// have changed hands behind it.
fn same_line(before: &View, a: LineRef, after: &View, b: LineRef) -> bool {
    let (x, y) = (before.line(a), after.line(b));
    (x.person, x.start_ms, x.end_ms, x.corrected) == (y.person, y.start_ms, y.end_ms, y.corrected)
        && before
            .shown_words(a)
            .map(|w| (w.name, w.text, w.sep, w.start_ms, w.end_ms, w.edited))
            .eq(after
                .shown_words(b)
                .map(|w| (w.name, w.text, w.sep, w.start_ms, w.end_ms, w.edited)))
}
