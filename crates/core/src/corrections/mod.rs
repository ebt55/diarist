//! Corrections by hand, as pure functions (docs/plans/22, sections 3, 4 and
//! 7): no store, no clock, no lock, and nothing here logs a word.
//!
//! A run's transcript as the pipeline made it, the [`Base`], never changes.
//! What the user did is a list of [`Row`]s; where each one sits on a run is a
//! [`Place`]. [`build`] puts the rows on the base, in the order they were
//! made, and gives the [`View`] (what the screen, search and exports read)
//! and the state of every row. It reads nothing else, so undo is "close the
//! row and build again", and a stored state can always be checked.
//!
//! - [`Screen`] is a run as the user sees it. Each command and each decision
//!   of Review gives [`Effects`]: the rows to write and to close, and their
//!   places. A store writes them, or asks for them only to say what would
//!   happen. Or it says why not ([`Refused`]), and nothing changes.
//! - [`place_all`] finds the place of every row on another run.
//! - [`diff`] says which lines a change touched, as a [`Patch`].
//! - [`people`] says who is who on another run.
//! - [`format`](mod@format) reads and writes the base, the rows and the places as JSON.
//!
//! Recorded channels never touch each other: a row belongs to one, and only
//! the order of the lines on screen looks at both.
//!
//! Who is who is decided before [`place_all`]: a [`Run`] carries the person of
//! each speaker of its base, and [`translate_people`] tells the rows when the
//! user has said that one person is another. Moves from before the migration
//! have no place, so they are not [`Row`]s ([`FormatError::NoVersion`]);
//! whoever finds one of them on the run shown makes a [`Row`] of it.

mod compare;
mod effects;
pub mod format;
mod model;
mod patch;
pub mod people;
mod place;
mod view;

pub use compare::{stretches, tokens, NewWord, Stretch, Token};
pub use effects::{Effects, Refused, Screen};
pub use format::FormatError;
pub use model::{
    translate_people, Around, AroundWord, Base, BaseChannel, BaseLine, BaseWord, Change, ClosedBy,
    Cut, CutPlace, Move, MovePlace, Name, NoPlace, Person, Place, Places, Reading, Reason, Row,
    RowId, Rows, Run, Side, SpeakerKey, State, Text, TextPlace, TypedWord,
};
pub use patch::{diff, Patch, Shifted, Written};
pub use place::{place_all, Shown};
pub use view::{build, ChannelView, LineRef, View, ViewLine, ViewWord};
