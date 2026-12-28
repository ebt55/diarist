# Plan 22: corrections that survive every rebuild (migration 0006)

Status: built, ships in 0.1.0-beta.8; owner decisions of 24 Dec 2026 included. Covers text editing (#18), joining lines (#15), undo, review of uncertain corrections, and names on Process again. The schema is `crates/core/src/store/sqlite/migrations/0006_corrections.sql`; that file is the source of truth, this page explains it.

## 1. In plain words

You select a line, press E, fix the text and press Enter. Shift+J joins a line with the next one on the same recorded channel. Ctrl+Z takes back the last correction. "Restore original text" puts the model's words back, also weeks later.

The promise: **a new version of the transcript is shown only when every correction you made is on it, or is waiting for you in Review.** A correction is edited text, a split, a join, a line moved to another speaker, or a name.

**Decided by the owner:**

1. **Your text wins where the passage is surely the same one**, also with another model. If the model heard something else there, the line shows your text with "Check wording" and keeps the model's reading to compare.
2. **If the place or the speaker is uncertain, nothing is overwritten.** The new words stay as they are and the correction waits in Review. It is tried again on every later run.
3. E, Shift+J and Ctrl+Z, plus visible Edit, Move, Split and Join controls. Typing undo, IME composition and Caps Lock behave as in any text field.
4. One level of undo, for corrections made since the meeting was opened. A split or join with its speaker change is one correction.
5. Names and colours follow the person, not the label. A cleared name stays cleared, and two people may have the same name.

## 2. What loses corrections today

| Gap | Where |
|---|---|
| A split that keeps the speaker is not stored, and lines are cut again on every rebuild | `store` `split_segment`, `transcript::segment` |
| Every rebuild starts from the model's text | `punct::apply::restore_asr_text`, `transcript::loops` |
| Process again places every edit with the live transcript's clock, labels and names, though it was made on the finished one | `live::postpass::carry_source`, `store::carry_over::replay_edits`, `resolve_target` |
| A line moved while punctuation is being added is missing from the result | `RunStore::set_current_run_if` checks only the run id |
| "Remove echo words again" goes back to a run without the later corrections and names | `live::restore::remove_restored_echo` |
| Names given on a re-transcribed transcript stay behind on Process again | `carry_source` |
| Split and move are two commands; if the second fails, half of it stays | `Transcript.svelte` `split` |

## 3. The model's transcript and your corrections are kept apart

The first draft changed words in place and stored how to reverse each edit. Every rebuild step then had to know about edited words, and undo was only as good as each stored inverse.

**Chosen: layers.** Each run keeps its transcript as the pipeline made it, the *base*, and never changes it. What the screen, search and exports read is the *view*: the base with the active corrections applied in the order they were made. So:

- undo and restore are "build the view without that correction", and exact, because the base is still there;
- punctuation, loop collapse and echo restore work on the base only and never see typed words;
- both stores and all paths share one pure function: `view and states = build(base, corrections, places)`.

The base is stored (`run_base`, compact JSON with a format version) in the same transaction as the first change that puts a correction on the run, made by hand or by a switch. A run without corrections has no copy: its rows are its base. A run from before this migration takes its rows as they are for its base, so older moves and splits stay visible.

### Words have names

Per recorded channel, the base holds the words in explicit order with every stored field, and the lines as ranges of words with their speaker (channel and label), start, end and place in the order of lines.

A base word's name is its number in its channel. A typed word's name is its edit and its number there, and a stored edit never changes its words. It keeps that name while it is on screen, also when a later edit rewrites the words beside it. Corrections refer to names, never to counted positions or times. So a later edit cannot shift an earlier split, and words that share a start time cannot swap.

A base word that was replaced or deleted is *hidden*, not gone. It stays in its line, beside the first word typed for it, and follows that line's splits, joins and moves. So when it is restored it is where it belongs.

### The corrections

One command of the user is one **action**: one or more rows in `edits` with the same `action_id`. The order is `rev`, then `action_id`, then `seq`.

| Kind | Stores |
|---|---|
| `text` | the base range it replaces (empty when typed between two words); the active text rows it replaces; its words with exact separators, those it keeps by name; the persons heard or shown there; the text corrections that waited then, out of the user's sight; and the *lead*: the first replaced word of the stretch the user changed, else the neighbour in the line it was typed beside |
| `reassign` | the line's base words from first to last, hidden ones too, and its typed words; the persons the model heard there, the person shown before, the person they go to |
| `split`, `join` | the words on both sides of the boundary, hidden or not; the two base words it lies between, hidden ones counted, or the channel's start or end; whether both sides are in one passage, and which base word that passage kept to; for a join, whether each base word was in its line |

Editing a line keeps as many words as possible; of equal ways, the one with the fewest changed stretches, then the one that keeps earlier words. Words are what stands between blanks. Without blanks, whole old words are first taken off both ends of a changed piece. A line's first word takes over the separator that stood there.

Each stretch becomes its own `text` row. It *touches* an earlier typed stretch if it overlaps it, stands directly beside it in the same line, or if that one's hidden words stand there. It then grows to cover it whole and names it as replaced; stretches of one save that touch the same one become one row. Only words typed into the same gap on the same side touch across the end of a line. Rows that replace one another make one **passage**.

`payload` holds what the user did and the place it was made at. A stored place says which run its names belong to and can be read without that run: it holds the text, the model's own text and the times of the covered words and of six words on either side.

### Building the view

One pass over the active rows, in order, each applied to the result so far. Every word has a line and a speaker.

1. **Text.** The words of the range and of the replaced rows go or are hidden, the row's words come in. New words take the lead's line, but stay between the lines of the words beside them.
2. **Move.** The named words get the new speaker.
3. **Split** divides a line before its word. **Join** puts the lines of its two words together, with any line between, if all have one speaker; a line that lost its last word does not count. The newest wins.
4. After every row, a line is divided where the speaker changes inside it, and stays divided.

The rows of an action with a split, join or move count together or not at all. A line without visible words is not shown; its words can be restored from the next line on that channel, or the previous one, and if there is none, from Review.

If a word beside a boundary is gone because its row was closed, the boundary lies between its two base words, beside the one its passage kept to. A join then does nothing if one of its lines had typed words only, if the model itself cut there, or if another split inside those words still counts. If the row found no place on this run, a boundary inside its words waits with it. A split at the edge of a line has no effect. A move with none of its words there is `unplaced`.

Typed words share the time of the base words they hide, but end before the next base word starts. If they hide none, they share the time between the words before and after, where both are in their line; without time they have no length and stand at `min(end of the left neighbour, start of the right one)`. They have no confidence and `edited = 1`, unless they equal the model's. The times of a line change only by split and join, and a split stays inside those of the line it divides. `segments.channel` keeps the recorded channel whoever the line belongs to.

Untouched lines keep the base's order and their ids. Only changed lines are written. A new line follows the line before it on its channel, and stands among the other channel's lines by start time. Reading by line orders words by `ord, start_ms, id`; the existing reads by time keep their contract.

## 4. Finding a passage on another run

Placement stores only places, one row at a time. The states `applied`, `check` and `unplaced`, and the view, are computed from the base, the active rows and their places, always by the same function. The `state` column is its stored result; no state is carried from run to run.

A *reading* is what the model has at a place, without case and punctuation. It is **known** if it is my words, if a row of the passage replaced it where it was made, or if I kept mine over it (`kept_over`). A word three or more times in a row counts as the same reading any number of times.

### On a run of the same transcription

Punctuation, echo restore and removal, promotion. Same recording, same clock, so **the covered words decide**, without a search.

- A row that already has a place on that run keeps it. One without a place on the run shown is searched as on a new transcription.
- Else base words pair in order by start time and the model's own text without marks. A word of a collapsed loop pairs with the word that was kept, but if a word outside the passage pairs with the same one, it belongs to that.
- The place runs from the first to the last covered word that has a partner. A word gained at the edge stays outside. If none has a partner, a deletion stands in the gap; any other passage is `unplaced`.
- A passage that covers no word stands beside the neighbour it was typed beside, else beside the other one.
- A split stands before its word, or if that is gone after the word before it. A join needs both words, but not as neighbours.

### On a new transcription

The passage is searched on the recorded channel, up to 5 s around the old time moved by the channel's measured shift: the median over sequences of three words that occur once within 5 s, or 0 with fewer than eight. Words are compared by the model's own text, without case and punctuation, in order. A place is **sure** only if all of this holds:

1. The neighbours found, and the passage's first word if it is the same, start within 500 ms of the expected time.
2. Both direct neighbours are found. The start or end of the channel's speech counts as one. With a known reading both may be such an edge, or one may be missing if the next word out matches.
3. If the passage or a direct neighbour is part of a repeated word or phrase of up to four words ("yes yes", "thank you thank you"), it is repeated equally often on both runs. With a known reading, the passage counts with its old words.
4. If the model's reading is new, at least two more words of context match beyond the direct neighbours.
5. No other place whose neighbours fit matches within one word as well. Of places that overlap, the one with a known reading is taken.

If the passage's own words (the model's or mine) and both neighbours are found, those words alone are the place: up to two new words may stand between them and each neighbour, and stay on screen. New means neither one of its words nor a neighbour. For the search, what the run shown has at the place is known too.

An older row of a passage is placed from its own place. It takes part only inside the places of the rows that replace it. So undo after a switch still gives the earlier wording.

### The result, on both kinds of run

The passage counts or waits as a whole, by its newest row.

| Found, the first row that fits counts | Result |
|---|---|
| Not sure | `unplaced` |
| The model hears a person in the passage who was neither heard nor shown there before, and to whom I did not move it while it was on screen (for a deletion: did not move the words it hides) | `unplaced` |
| The model has no words there, but my newest wording replaced some, or I deleted some | `applied` if I deleted them, else `unplaced` |
| The reading is known | `applied` |
| The passage would cover more than two words beyond the number it replaced where it was made, typed text or deletion | `unplaced`, reason `new_speech`: my text never hides a stretch of new speech |
| I deleted the words and the model has a word there that I did not delete | `unplaced` |
| The model says something else | `check`: my text shown, the model's reading kept (it is in the base) |

If two passages find the same words, or the same gap on the same side, the newer counts. A row that a newer one of its passage replaced counts here only for the time it was on screen. The newer passage also counts if my older words would stand directly beside it in one line and its newest row was made while they waited: that is one mistake, corrected on two runs. The older is `unplaced`, reason `covered`, and is listed only if its wording differs. A deletion that finds no words, and words typed into a gap and all taken back, have no effect and are in no other correction's way.

**Moves** take all words between their two ends where the model hears a person it heard there when the move was made, the person shown then, or the target. Words of others stay. Each end is looked for as a passage of that one word would be; if only one is found, the move reaches to its last word that aligns. It is `check`, until I keep that reading, if words between the ends stay with others, if fewer than half of its words are there, or if more than two new words stand next to each other. A word more or less is no reason: most long lines have one, and it says nothing about who speaks. No end or no word is `unplaced`, but typed words it moved stay moved, as `check`.

**Splits and joins** need the words on both sides, with at most two new ones between them. One of the two may be missing if the next word out is there and was spoken within a second of it. For a join it is enough if one of them is within 500 ms of its time, because models do not agree when a line after a pause begins. New words stay before a split and inside a joined line. Where the lines are already as they should be, there is no effect. A join also needs one speaker after its action's own move.

`unplaced` leaves the model's words as they are. The row keeps its last sure place, moved to the new clock, and is tried again on every later run. A passage whose words are gone also keeps the last place that had some, and is looked for there first. A move keeps its oldest place until its first and its last word are both there again, and each end is looked for from there first. With no run shown to start from, the place in `payload` is used.

The limits above were checked on real recordings that were transcribed again with the same model and with another one; in doubt a correction waits. In languages written without spaces, models cut words differently, so more corrections will wait there.

### Moves from before this migration

They have no place and are marked `unplaced`, reason `legacy`. They are part of the old run's base. On a rebuild of that run they are neither applied again nor listed. For a new transcription each is looked for on the run shown: every word recorded on the edit's channel between its two times belongs to its target. If so it gets its place from those words. If not, it is listed in Review, unless a later move replaced it. A name anchor from before the migration that overlaps an old move is not used, and is removed. If the new run is of the same transcription but was not made from the run shown, an old move is looked for by its times. Without a run shown all are listed.

## 5. Changing the run shown

One store operation is the only way to change `meetings.current_run_id`. It does everything in **one transaction**: check, read the corrections and people, place, match, build, write, switch. A correction made at the same moment comes either before it, and is placed, or after it, and is refused as stale. Engine and punctuation work is finished before it starts.

`activate(meeting, run, expect)` takes what the caller expects to be shown: anything, nothing, or a certain run on a meeting that is not busy. `complete_run` marks a run done and, in a savepoint of the same transaction, activates it. If the switch is refused only the switch is taken back; the answer is "shown" or "pending", not an error, so no caller treats a finished run as failed. If the whole transaction fails, on a full disk for example, a second small one marks the run done and pending; that changes existing rows only. Activation clears `pending` and removes an older pending run. `set_current_run` stays as the simple form, and still shows the empty run of a recording that starts. A trigger in the database refuses a run of another meeting or one without a fitting `edit_runs` row for every edit. It is a backstop; the store checks the same first, and more.

**Finished work is not thrown away.**

- A finished **transcription** whose switch fails is `pending`: kept, and offered as "Finish the switch", which needs neither the engine nor the recording. The post-pass finishes its audio work either way. A meeting has at most one pending run, a newer one replaces it, and it is dropped when another transcription is shown.
- A **rebuild** (punctuation, echo) is made from the run shown. If another run was shown meanwhile it is out of date, so it is deleted and can be made again in seconds.
- One transcript whose stored words cannot be read never blocks the meeting: Process again still works, and says what it could not carry over.
- Clean-up asks the store. It never deletes a run that is shown, pending, or the only evidence for an unresolved name. Crash recovery finishes the switch of a pending run, keeps a run that is shown, completes only the audio, and goes on with the next meeting if one cannot be recovered.

**Corrections from the screen** name the meeting, run and revision it was showing. The lines, the run and the revision are read together, so an old line cannot travel with a new revision. If the revision moved on, the answer is "stale" (not an error), nothing is written, and the editor keeps the typed text. Names, colours, merges and "reviewed" raise the revision but are not refused by it: they are given by person, also while recording and from the command line.

## 6. Names

Each person of a meeting has one `speaker_identities` row. `speakers` rows in different runs that are the same person share it. The identity holds the latest name and colour, and whether the name was never given, set, or cleared.

- Activation writes every field from the identities, empty ones too, so a name given at the last moment is not missed and a cleared one does not come back.
- On a new transcription, people are matched from the **run shown** by overlapping talk, as after Stop, with the same fallback for someone who said too little to match: a speaker without a name who covers most of their talk. The match uses the base, so a line moved by hand counts for the person the model heard, and speakers made by the user take no part. Moves from before this migration that are found on the run shown are left out of the match.
- A name given from a line follows that line: the person goes to the speaker who talks there, and overlap decides only without one. No such anchor is kept if the model heard somebody else on the line, whether or not the move is undone later. So naming a moved line "Anna" cannot rename Bob.
- **A guess stays a guess.** A name is marked "check who this is" if the line and the talk disagree, if the speaker matches somebody else better, if it was found by the fallback or on an earlier run. The mark goes along to later transcriptions until the user looked: "The name is right", or typing or clearing the name. A name given with a mark is always a guessed join (`same_as_guess`): the speaker has an identity of their own, and the guessed person is `same_as` it. It belongs to the run it was made on; when an earlier run is shown again its guesses are made anew, but what the user settled stays. Typing another name, clearing it, giving the speaker to another person, or merging the speaker into one with another name takes the guess back: the guessed person keeps name and colour and is listed again, and lines that were moved to them earlier stay theirs. Corrections that count on that speaker's lines stay on screen. A line the user moves to a speaker with a mark belongs to that speaker, whoever it turns out to be. The line a name was given from does not stay with a speaker who turned out to be somebody else. Typing the same name (upper and lower case do not matter) or "The name is right" makes it final. While a guess stands, the run it came from is not cleaned up.
- Moves are stored by identity. Bob renamed Robert keeps the line; two Alexes stay two. If a move goes to a person the new run did not find, that person gets a speaker row for it, but still counts as not found. A move that waits in Review makes no row.
- A named person the model heard before and nobody matches is **unresolved**: listed one by one in Review, even when two share a name, and tried again on the next transcription from the last run whose base has words of theirs, only on a speaker without a name. On a rebuild they are also looked for by channel and label on earlier runs of the same transcription. "Give to a speaker" makes the unresolved identity `same_as` the chosen speaker's, always the end of the chain, and gives that one the name and colour. Two identities with the same end are one person: their moves go to the row with words the model heard, and a row that existed only for moves is left without lines. The automatic retry does the same. "Dismiss" sets `dismissed_at`. A name given while recording to somebody who ended without words is listed too, without a time. On a meeting from before the migration, names that only its live transcript has are taken in with the first identities.
- Merges are kept, also on a new transcription. If it hears the merged voices apart again, their speakers are merged again, under the merged name, and can be separated as before. Only if both were found for certain: a speaker found by a guess is not merged unseen, because somebody else's words could disappear under the name. That speaker comes back separately, with the merged name and "check who this is". A rebuild and echo removal keep merges, and unmerges, exactly. Somebody merged is never listed as unresolved.

## 7. Undo, restore, review

- **Undo** closes the last action on this meeting made since it was opened. The screen names it ("Undo join"). A failed save does not use it up. Every applied answer says from which revision undo counts, whether there is something to undo and what it is called, and the screen gives that revision back with its next command: the current one when the meeting is opened, then the new one after an undo, a restore or a Review decision; corrections, names, merges and a switch of the run leave it as it is. After a restore or a review decision there is nothing to undo. Names, merges and older edits are not undone. A speaker made by the user is hidden while it has no lines and no merge, also if it has a name; the Move dialog still offers it.
- **Restore original text** shows the model's words for the line first, then closes every row of each passage in it. A passage that reaches beyond the line is shown whole before it is restored, and the screen asks first. Each line says whether there is something to restore, hidden words of a line that is gone beside it included.
- **Review** lists `check` and `unplaced` corrections and unresolved names. For each: time, speaker, old text, mine, the new reading with the words around it, and a button to play that moment.

| Decision | Effect |
|---|---|
| Keep mine | for `check` only. `applied`; that reading is added to `kept_over` and is not asked about again, on any run |
| Use the model's | for `check`, and for a deletion on a channel without any line. The whole passage is closed and does not come back |
| Place here | for `unplaced` only. The same is done at the chosen place as by hand, as the newest correction, and the old one is closed as `placed`. A text goes over the selected words, or between two words if none is selected, and grows over typed words as typing does. A move takes the chosen line. A split stands before the chosen word; at the start of a line only its move is made. A join takes the chosen line and the next one. The new correction knows the readings and the persons the old one knew. Splits that wait inside the words are made again before the same word, with their moves, each with its own `rev`; joins there are closed. Refused, and nothing changes: a deletion that would leave the line blank, a split at the start of a line without a move, a join without a next line |
| Discard | for `unplaced` only. The whole passage or action is closed, after a confirmation |

Closing a passage also closes the older passages it covers. Moves, splits and joins stay, with two exceptions, each closed with its whole action: splits and joins that wait inside the closed words, not on screen, and moves of typed words only, once none of these words is left. The confirmation names them.

Leaving an item is always possible; it stays listed after a restart and is mentioned when exporting. Exports show what the screen shows. The JSON export marks typed words and adds the model's reading.

## 8. On screen

| Control | Rule |
|---|---|
| E, or Edit | Opens the selected finished line in place and pauses follow. Enter saves, Esc leaves. A blank line is refused with an explanation. Focus returns to the line |
| Shift+J, or Join | Next line on the same recorded channel. If it skips a visible line or changes a speaker, the text, time and resulting speaker are shown first |
| S, or Split; 0, or Move | S opens the split with the word at the playhead chosen; the arrow keys choose another. One dialog for the speaker, an existing or a new one; split and move are one command |
| Ctrl+Z | As in section 7; only outside text fields |

The draft is kept outside the list, by meeting, run, revision and line, so scrolling, a finished job, a refused save or another meeting on screen cannot lose it; it is there again on return, and closing the app asks first. After Esc, E on the same line brings the dropped text back. If a save is stale but the line still reads as it did, it is sent once more by itself. If the line reads differently now, both texts are shown, and only a button of its own puts the typed text over it, never Enter. While a line is being edited, Split, Join and Move on it wait until it is saved or left. A saved correction changes only the lines it touched, and the cursor follows its line, not its number. Shift is read from the event, not from the letter's case. Keys do nothing while typing, composing, or with a menu or dialog open, and ignore auto-repeat. J, Ctrl+E and the number keys keep their meaning. The key that stops a recording works in the edit box too. Ctrl with a letter goes by the letter, and on a keyboard without Latin letters by the key's place.

Commands given quickly one after another wait for each other. Each is checked again when its turn comes: a join is judged on the lines of that moment, an undo runs only if it is still the one the button named, Enter saves only the text it was pressed on, and a decision in Review only if the list belongs to the transcript shown. After "Restore original text" and "Use the new text" the message has a button that opens the box with the words the user had. While the data folder is being moved nothing can be corrected; closing the window only shows it again, and Quit asks. Reloading the page is off, because it would drop what was typed. A save that fails after the box was closed says so, with the line's time.

## 9. Limits of this release

Process again still needs the kept live transcript, for the echo step; where it is missing, the app says so. No edits while recording, no change of times, no edit over several lines, no empty line. Splits from before this migration are part of the old run's base, but were never logged, so a rebuild still loses them. A typed word gets no automatic punctuation. The first start of the new version keeps a copy of the database as the version you came from wrote it (`diarist.db.bak-5` from the last release); that version opens the copy, without anything recorded or corrected since.

## 10. Done when

Every case runs on `SqliteStore` and `MemoryStore`, and the incremental view always equals `build(base, corrections)`.

- Text, split, join, move, split with move and join with move each survive Add and Remove punctuation, echo Restore, removal and Restore again, a promoted live run, and Process again twice.
- `build` agrees with a plain word-by-word model of what the user did, over many thousand random sequences of edits, splits, joins, moves, undos, restores and switches. Closing all text rows gives the model's words, once each, in the lines and with the speakers they have by then. Rust gives the same results as the reference model on its stored examples.
- A word added at a line's end or start, a split inside typed words that later go, an edit across a joined seam, a split after a join at one place, a line that has no words left on another run.
- Identical start times, typed repetitions, deletions, insertions between touching words, two edits in one line, an edit across a later split, overlapping channels, mixed scripts and exact separators.
- A passage that is not surely the same is never overwritten: repeated phrases, a changed speaker, a missing passage. One that returns gets its correction.
- A, B, C: undo gives B, restore gives this run's model wording. Undo returns the exact words, times, speakers and lines.
- An edit, a rename, a clear, a split and an undo racing a rebuild and Process again. A stale write after a switch changes nothing. A failure at each step of an action or an activation leaves everything as it was, and a pending run can still be activated. The failure is injected at every write.
- Two people with one name, a short speaker, a speaker with only moved lines, Anna and Bob, Robert after a rename, a cleared name, an unresolved live name, a name on restored echo words, a person given to a speaker, a name anchor whose move was undone.
- A crash between the switch and the end of the audio work keeps the run shown and its corrections.
- With 60,000 words and 200 corrections a later correction, a merge and reading Review each hold the store for at most 100 ms, and an activation for at most 750 ms, measured in Rust. With 1000 waiting corrections Review takes at most 200 ms, and at most 500 ms if a waiting split is among them.
- The ten readiness combinations, by query and by trigger. Rows across meetings are refused.
- A schema 5 file upgrades through the real store, `bak-5` exists, a schema 5 build opens it, and a failed backup stops the upgrade.
- Search finds the new text and not the old. Exports match the screen.

Build order: the schema in both stores, and beside it the pure functions (`build`, text comparison, placement, people); the store commands; `activate`; the paths that change the run shown; then the screen. Each step starts with failing tests and leaves the whole suite green.
