// An invented backend: meetings with made-up people and sentences, kept in memory. Corrections and names answer as
// crates/core/src/store does it; where this is kinder than the store, the checks see nothing. When a rule changes there,
// change it here: the names of its functions and tests stand beside the rules. A command that is not here fails and is
// noted (`unknown`).
import { emit } from "@tauri-apps/api/event";

type Channel = "mic" | "loopback";
type Args = Record<string, any>;
/** `owner`: the typed text it belongs to, or, if it was `heard`, the one that stands in its place; 0: none. */
interface MockWord { id: number; start: number; end: number; text: string; heard: boolean; owner: number }
interface MockLine { id: number; ch: Channel; spk: number; start: number; end: number; words: MockWord[] }
/** `into`: whom it is merged into. `guess`: whom it is taken for, until the user says. `made`: by the user, for a line. */
interface MockSpeaker {
  id: number; ch: Channel; name: string | null; color: string; review: boolean; into: number | null; guess: number | null; made: boolean;
}
/**
 * `pending`: a finished transcript that could not be shown. `undo`: the lines before the last correction. `unwritten`:
 * the words are there, but Stop failed before it made lines of them.
 */
interface MockMeeting {
  id: number; title: string; source: "live" | "file"; status: string; run: number | null; pending: number | null; rev: number;
  lines: MockLine[]; speakers: MockSpeaker[]; undo: { lines: MockLine[]; label: string; rev: number } | null; review: Args[]; names: Args[];
  unwritten?: boolean; kind?: "live";
}

const COLORS = ["#2f6fb7", "#c2571a", "#2e8540", "#8a3fa0", "#b0317a"];
const DAY = Date.UTC(2026, 10, 3, 9);
let ids = 100;
const newId = () => ++ids;
/** As the store does it: the id of a line that is gone comes again. */
const newLineId = () => 1 + Math.max(0, ...meetings.flatMap((m) => m.lines.map((l) => l.id)));

function wordsOf(text: string, start: number, end: number, owner = 0): MockWord[] {
  const parts = text.split(/\s+/).filter(Boolean);
  const step = (end - start) / Math.max(1, parts.length);
  const at = (n: number) => Math.round(start + n * step);
  return parts.map((part, n) => ({ id: newId(), start: at(n), end: at(n + 0.85), text: part, heard: owner === 0, owner }));
}

const onScreen = (l: MockLine) => l.words.filter((w) => !w.heard || w.owner === 0);
const textOf = (l: MockLine) => onScreen(l).map((w) => w.text).join(" ");
const isCorrected = (l: MockLine) => l.words.some((w) => w.owner !== 0);

/** Each line: who, when it starts in s, what. The first of `names` is on the microphone; null: not named yet. */
function meeting(title: string, names: (string | null)[], said: [number, number, string][], over: Partial<MockMeeting> = {}) {
  const speakers = names.map((name, n): MockSpeaker => {
    const no = { into: null, guess: null, made: false };
    return { id: newId(), ch: n === 0 ? "mic" : "loopback", name, color: COLORS[n % 5]!, review: name === null, ...no };
  });
  const first = newLineId();
  const lines = said.map(([who, at, text], n): MockLine => {
    const { id: spk, ch } = speakers[who]!;
    const [start, end] = [at * 1000, at * 1000 + text.split(" ").length * 330];
    return { id: first + n, ch, spk, start, end, words: wordsOf(text, start, end) };
  });
  const state = { source: "live", status: "done", run: newId(), pending: null, rev: 1 } as const;
  const m: MockMeeting = { id: newId(), title, ...state, lines, speakers, undo: null, review: [], names: [], ...over };
  meetings.push(m);
  return m;
}

const meetings: MockMeeting[] = [];

meeting("Exhibition stands", ["Alex", "Dana", "Tom", null], [
  [0, 1, "Good morning everybody, can you hear me?"],
  [1, 4, "Yes, loud and clear."],
  [1, 6, "Shall we start with the delivery dates?"],
  [0, 9, "Yes please."],
  [2, 11, "The first stand is ready, but the carpets for the second one are late."],
  [3, 28, "We rented some last year, that was not expensive."],
  [1, 32, "Do you still have the address?"],
  [2, 47, "Fine with me."],
  [0, 49, "One more thing: the lights."],
  [2, 56, "I can bring the long cables, the ones from the summer party."],
]);
meeting("Supplier call", ["Alex", "Robin"], [
  [1, 2, "Could you send me the list?"],
  [0, 5, "I will send it tomorrow."],
  [1, 9, "Thank you, that is early enough."],
]);
meeting("Budget talk", ["Alex", "Dana"], [[0, 1, "Let us look at the numbers."]], { status: "processing" });
// Longer than two pages of a transcript.
const SENTENCES = ["Good morning.", "The second quote is lower, but it has no installation.", "Who takes the notes today?"];
meeting("Two-day workshop", ["Alex", "Dana"], Array.from({ length: 2_600 }, (_, n) => [1 - (n % 2), n * 4, `${SENTENCES[n % 3]} (${n})`]));
// An import whose transcript is finished and waits to be shown.
meeting("Site visit", ["Alex"], [[0, 1, "This is the new hall."]], { source: "file", run: null, pending: newId() });

{
  const m = meeting("Kitchen plan", ["Alex", "Dana", "Tom", null], [
    [0, 1, "Hello, can everybody see the plan of the kitchen?"],
    [1, 5, "Yes, it is on my screen."],
    [3, 8, "Mine is still loading."],
    [0, 10, "The sink goes eighty two centimetres from the left corner."],
    [2, 18, "And which door did we choose for the cupboards?"],
    [1, 21, "I would take the oak one."],
    [2, 28, "We order the taps from hal forsen next week."],
    [2, 37, "How long do they need?"],
    [1, 40, "a bout ten days, then we start on Monday."],
  ]);
  const item = (n: number, edit: number, over: Args) => {
    const { id, ch, start, end } = m.lines[n]!;
    const place = { edit, line: over.state === "check" ? id : null, channel: ch, start_ms: start, end_ms: end };
    m.review.push({ kind: "text", speakers: [], to: null, before: "", after: "", old: "", mine: null, new: null, closes: [], ...place, ...over });
  };
  const typed = (n: number, text: string) => {
    m.lines = retyped(m, m.lines[n]!, text)!;
    return m.lines[n]!.words.find((w) => w.owner !== 0)!.owner;
  };
  const sink = typed(3, "The sink goes 82 centimetres from the left corner.");
  item(3, sink, { state: "check", reason: "wording", old: "eighty to", mine: "82", new: "eighty two" });
  item(6, 12, { state: "unplaced", reason: "words", old: "hal for sen", mine: "Halvorsen" });
  item(7, 13, { state: "unplaced", reason: "words", old: "how lung", mine: "How long" });
  const days = typed(8, "About ten days, then we start on Monday.");
  item(8, days, { state: "check", reason: "wording", old: "about", mine: "About", new: "a bout" });
  m.names.push({ person: 31, name: "Robin", channel: "loopback", start_ms: 5_100, end_ms: 6_800 });
}

// ---- as the screen gets it ---------------------------------------------------------

const find = (id: number) => meetings.find((m) => m.id === id)!;
const nameOf = (m: MockMeeting, s: MockSpeaker) => s.name ?? `Speaker ${m.speakers.indexOf(s)}`;
/** Who speaks a line of `spk`, after merges. */
const rootOf = (m: MockMeeting, spk: number) => {
  const s = m.speakers.find((s) => s.id === spk)!;
  return m.speakers.find((r) => r.id === s.into) ?? s;
};

function lineView(m: MockMeeting, l: MockLine, seq: number) {
  const s = rootOf(m, l.spk);
  const who = { speaker_id: s.id, speaker_name: nameOf(m, s), speaker_color: s.color, needs_review: s.review };
  return { id: l.id, seq, start_ms: l.start, end_ms: l.end, text: textOf(l), channel: l.ch, corrected: isCorrected(l), ...who };
}

const wordViews = (m: MockMeeting, l: MockLine) =>
  onScreen(l).map(({ id, start, end, text, heard }) => {
    const nothing = { confidence: null, raw_label: null, margin: null, overlap: false };
    return { id, segment_id: l.id, meeting_id: m.id, start_ms: start, end_ms: end, text, edited: !heard, ...nothing };
  });

/**
 * As the store: those who are merged come last, then by how long they talk. `isAll`: also whom the user made and who
 * has no line (`listed`).
 */
const speakerViews = (m: MockMeeting, isAll = false) => {
  const views = m.speakers.map((s) => {
    const own = m.lines.filter((l) => l.spk === s.id || rootOf(m, l.spk) === s);
    const talk = { segment_count: own.length, talk_ms: own.reduce((ms, l) => ms + l.end - l.start, 0) };
    const { id, ch, name, color, review } = s;
    const names = { engine_label: `${s.made ? "user" : "spk"}_${id}`, display_name: name, name: nameOf(m, s) };
    return { id, channel: ch, color, merged_into: s.into, needs_review: review, ...names, ...talk };
  });
  const listed = views.filter((s, n) => isAll || !m.speakers[n]!.made || s.segment_count > 0 || s.merged_into !== null);
  return listed.sort((a, b) => Number(a.merged_into !== null) - Number(b.merged_into !== null) || b.talk_ms - a.talk_ms || a.id - b.id);
};

const endOf = (m: MockMeeting) => Math.max(...m.lines.map((l) => l.end)) + 2_000;

function summary(m: MockMeeting) {
  const { id, title, source, status } = m;
  const times = { started_at: DAY - id * 60_000, created_at: DAY, duration_ms: endOf(m) };
  return { id, uid: `u${id}`, title, source, status, ...times, speaker_count: new Set(m.lines.map((l) => rootOf(m, l.spk).id)).size, preview: "", audio_keep: false };
}

const state = (m: MockMeeting) => ({ run_id: m.run, rev: m.rev });
/** Nothing is shown of a transcript that waits. */
const shownLines = (m: MockMeeting) => (m.run === null || m.unwritten ? [] : m.lines);

// ---- corrections ---------------------------------------------------------------------

/** What waits for the user. A text to check is one as long as it is in its line: typed over or restored, it is settled. */
const waiting = (m: MockMeeting) =>
  m.review.filter((x) => x.state !== "check" || m.lines.some((l) => l.words.some((w) => w.owner === x.edit)));

const refused = (why: string) => ({ answer: "refused", why });

/**
 * Puts `next` in the place of the lines, and says what changed. `line`: the one the user works on; if that is gone, or
 * null, he goes on at the first line that changed (`focus`).
 */
function apply(m: MockMeeting, next: MockLine[], line: number | null, undoSince: number) {
  const before = m.lines;
  const was = new Map(before.map((l, n) => [l.id, n]));
  const look = (l: MockLine) => JSON.stringify([l.spk, l.start, l.end, isCorrected(l), onScreen(l).map((w) => [w.text, w.start, w.end])]);
  const isSame = (l: MockLine) => {
    const old = before[was.get(l.id) ?? -1];
    return old === l || (old !== undefined && look(old) === look(l));
  };
  const changed: MockLine[] = [];
  m.lines = next.map((l) => {
    if (isSame(l)) return l;
    // The words of a line that is written get other ids (`write_line`).
    changed.push({ ...l, words: l.words.map((w) => ({ ...w, id: newId() })) });
    return changed.at(-1)!;
  });
  m.rev++;
  const removed = before.filter((l) => !m.lines.some((n) => n.id === l.id)).map((l) => l.id);
  const shifted = m.lines.flatMap((l, to) => {
    const from = was.get(l.id) ?? to;
    return from === to || changed.includes(l) ? [] : [{ from, to: from + 1, by: to - from }];
  });
  const lines = changed.map((l) => lineView(m, l, m.lines.indexOf(l)));
  const words = changed.flatMap((l) => wordViews(m, l));
  const focus = m.lines.find((l) => l.id === line)?.id ?? changed[0]?.id ?? null;
  const undo = { undo: m.undo && m.undo.rev > undoSince ? m.undo.label : null, undo_since: undoSince };
  return { answer: "applied", ...state(m), removed, shifted, lines, words, speakers: speakerViews(m), focus, ...undo, review: waiting(m).length };
}

/**
 * `text` over the words `from` to `to` of those on screen. A typed text that it touches becomes a part of it, with all
 * its words (corrections/effects.rs, `grow`).
 */
function typedOver(m: MockMeeting, l: MockLine, from: number, to: number, text: string): MockLine[] {
  const seen = onScreen(l);
  const [left, right] = [seen[from - 1], seen[to]];
  const [first, end] = [left ? l.words.indexOf(left) + 1 : 0, right ? l.words.indexOf(right) : l.words.length];
  const there = l.words.slice(first, end);
  const own = newId();
  const touched = new Set([left, ...there, right].flatMap((w) => w?.owner || []));
  const hidden = there.filter((w) => w.heard).map((w) => ({ ...w, owner: own }));
  // In the place of nothing they have the time between their neighbours, and at an end of the line none (view.rs, `time`).
  const start = hidden[0]?.start ?? left?.end ?? right?.start ?? there[0]!.start;
  const stop = hidden.at(-1)?.end ?? (left && right ? right.start : start);
  const words = [...l.words.slice(0, first), ...hidden, ...wordsOf(text, start, stop, own), ...l.words.slice(end)];
  return m.lines.map((x) => {
    if (x !== l && !x.words.some((w) => touched.has(w.owner))) return x;
    return { ...x, words: (x === l ? words : x.words).map((w) => (touched.has(w.owner) ? { ...w, owner: own } : w)) };
  });
}

/** The line reads `text` now; only what differs counts as typed. null: nothing does. */
function retyped(m: MockMeeting, l: MockLine, text: string): MockLine[] | null {
  const [was, now] = [onScreen(l).map((w) => w.text), text.split(/\s+/).filter(Boolean)];
  let [a, b] = [0, 0];
  while (a < Math.min(was.length, now.length) && was[a] === now[a]) a++;
  while (b < Math.min(was.length, now.length) - a && was.at(-1 - b) === now.at(-1 - b)) b++;
  if (a === was.length && a === now.length) return null;
  return typedOver(m, l, a, was.length - b, now.slice(a, now.length - b).join(" "));
}

/**
 * What was heard comes back in the place of these texts. A line that had nothing else is gone
 * (`a_restore_asks_before_it_changes_other_lines`).
 */
function restored(m: MockMeeting, texts: ReadonlySet<number>): MockLine[] {
  const back = m.lines.map((l) => {
    if (!l.words.some((w) => texts.has(w.owner))) return l;
    const words = l.words.filter((w) => w.heard || !texts.has(w.owner)).map((w) => (texts.has(w.owner) ? { ...w, owner: 0 } : w));
    return { ...l, words, end: Math.max(l.end, ...words.map((w) => w.end)) };
  });
  return back.filter((l) => onScreen(l).length > 0);
}

function correct({ at, change: c }: Args) {
  const m = find(at.meeting_id);
  if (!["done", "failed"].includes(m.status)) return refused("busy");
  if (at.run_id !== m.run || at.rev !== m.rev) return { answer: "stale", ...state(m) };
  const n = m.lines.findIndex((l) => l.id === c.line);
  const l = m.lines[n]!;
  if (c.line !== undefined && !l) return refused("not_there");
  const put = (...lines: MockLine[]) => [...m.lines.slice(0, n), ...lines, ...m.lines.slice(n + 1)];
  const done = (label: string, next: MockLine[], line = l.id) => {
    m.undo = { lines: m.lines, label, rev: m.rev + 1 };
    return apply(m, next, line, at.undo_since);
  };
  /** Undo does not reach over it, nor is there a second one (`only_what_was_done_since_the_meeting_was_opened_is_undone`). */
  const final = (next: MockLine[], line: number | null = null) => ((m.undo = null), apply(m, next, line, m.rev + 1));
  /** Whom a line goes to; null: it is theirs already. */
  const target = (to: Args): number | null => {
    if (to.new) return newSpeaker(m, l.ch, to.new.name);
    const root = rootOf(m, to.speaker).id;
    return root === rootOf(m, l.spk).id ? null : root;
  };
  switch (c.type) {
    case "edit_text": {
      if (c.text.trim() === "") return refused("blank");
      const next = retyped(m, l, c.text);
      return next ? done("Undo edit", next) : refused("no_change");
    }
    case "move": {
      const spk = target(c.to);
      return spk === null ? refused("same_person") : done("Undo move", put({ ...l, spk }));
    }
    case "split": {
      const cut = l.words.findIndex((w) => w.id === c.before);
      const [a, b] = [l.words.slice(0, cut), l.words.slice(cut)];
      if (cut < 0) return refused("not_there");
      if (onScreen({ ...l, words: a }).length === 0) return refused("edge");
      const spk = c.to ? target(c.to) : l.spk;
      if (spk === null) return refused("same_person");
      const second = { ...l, id: newLineId(), spk, start: b[0]!.start, words: b };
      const next = put({ ...l, end: Math.max(...onScreen({ ...l, words: a }).map((w) => w.end)), words: a });
      // Among the lines of the other channel it stands by its time (view.rs, `screen_order`).
      let to = n + 1;
      while (next[to] && next[to]!.ch !== l.ch && next[to]!.start < second.start) to++;
      return done("Undo split", next.toSpliced(to, 0, second), second.id);
    }
    case "join": {
      const next = m.lines.slice(n + 1).find((x) => x.ch === l.ch);
      if (!next) return refused("no_next_line");
      const joined = { ...l, end: Math.max(l.end, next.end), words: [...l.words, ...next.words] };
      return done("Undo join", put(joined).filter((x) => x !== next));
    }
    case "restore": {
      const texts = new Set(l.words.flatMap((w) => w.owner || []));
      if (texts.size === 0) return refused("no_change");
      const next = restored(m, texts);
      const others = m.lines.filter((x) => {
        const now = next.find((y) => y.id === x.id);
        return x !== l && (!now || textOf(now) !== textOf(x));
      });
      const isAgreed = others.length === c.also.length && others.every((x) => c.also.includes(x.id));
      return isAgreed ? final(next, l.id) : { answer: "also_restores", ...state(m), lines: others.map((x) => x.id) };
    }
    case "undo": {
      if (!m.undo || m.undo.rev <= at.undo_since) return refused("nothing_to_undo");
      // A line that was gone is a new one (corrections/patch.rs, `diff`).
      let id = newLineId();
      return final(m.undo.lines.map((x) => (m.lines.some((y) => y.id === x.id) ? x : { ...x, id: id++ })));
    }
  }
  // Review.
  const item = waiting(m).find((x) => x.edit === c.edit);
  if (!item || (item.state === "check") !== ["keep_mine", "use_model"].includes(c.type)) return refused("not_waiting");
  let next = m.lines;
  if (c.type === "use_model") next = restored(m, new Set([item.edit]));
  if (c.type === "place_here") {
    if (l.ch !== item.channel) return refused("other_channel");
    const number = (id: number) => onScreen(l).findIndex((w) => w.id === id);
    const { words, after } = c.spot;
    const [from, to] = words ? [number(words.from), number(words.to) + 1] : [number(after) + 1, number(after) + 1];
    if (from < 0 || to < from) return refused("not_there");
    next = typedOver(m, l, from, to, item.mine);
  }
  m.review = m.review.filter((x) => x !== item);
  return final(next);
}

// ---- speakers --------------------------------------------------------------------------

const speaker = (id: number) => {
  const m = meetings.find((m) => m.speakers.some((s) => s.id === id))!;
  return { m, s: m.speakers.find((s) => s.id === id)! };
};
const isSameName = (a: string | null, b: string | null) => a !== null && b !== null && a.toLowerCase() === b.toLowerCase();

function newSpeaker(m: MockMeeting, ch: Channel, name: string | null): number {
  const color = COLORS[m.speakers.length % 5]!;
  m.speakers.push({ id: newId(), ch, name: name?.trim() || null, color, review: false, into: null, guess: null, made: true });
  return m.speakers.at(-1)!.id;
}

/**
 * The user has said who this is. Taken for the right one, a voice that was merged before is merged again
 * (`a_voice_that_is_not_sure_is_not_merged_unseen`); else the name and the colour it had from that one go.
 */
function settle(m: MockMeeting, s: MockSpeaker, isRight: boolean) {
  const root = m.speakers.find((r) => r.id === s.guess);
  if (root && !isRight) Object.assign(s, { name: null, color: COLORS[m.speakers.indexOf(s) % 5] });
  if (root && isRight && isSameName(s.name, root.name) && !root.review) s.into = root.id;
  Object.assign(s, { guess: null, review: false });
}

/** Silence as long as the meeting. */
function silence(m: MockMeeting): string {
  const [rate, bytes] = [3_000, endOf(m) * 3];
  const head = new DataView(new ArrayBuffer(44));
  const text = (at: number, s: string) => [...s].forEach((c, n) => head.setUint8(at + n, c.charCodeAt(0)));
  text(0, "RIFF");
  text(8, "WAVEfmt ");
  text(36, "data");
  for (const [at, value] of [[4, 36 + bytes], [16, 16], [24, rate], [28, rate], [40, bytes]]) head.setUint32(at!, value!, true);
  for (const [at, value] of [[20, 1], [22, 1], [32, 1], [34, 8]]) head.setUint16(at!, value!, true);
  return URL.createObjectURL(new Blob([head, new Uint8Array(bytes).fill(128)], { type: "audio/wav" }));
}

/**
 * Another transcript of the same meeting: new ids, slightly other times. The last correction can still be undone there
 * (`last_action`). `isGuess`: who was merged is found by a guess.
 */
function renew(m: MockMeeting, run: number, isGuess = false) {
  for (const s of m.speakers.filter((s) => isGuess && s.into !== null)) {
    const { id, name, color } = rootOf(m, s.id);
    Object.assign(s, { name, color, guess: id, into: null, review: true });
  }
  const first = newLineId();
  const known = new Map(m.lines.map((l, n) => [l.id, first + n]));
  const later = <T extends { start: number; end: number }>(x: T) => ({ ...x, start: x.start + 40, end: x.end + 40 });
  // A line that is not shown now, but would be after Undo, has an id that nobody else has.
  const again = (l: MockLine) => ({ ...later(l), id: known.get(l.id) ?? -l.id, words: l.words.map((w) => ({ ...later(w), id: newId() })) });
  m.lines = m.lines.map(again);
  if (m.undo) m.undo = { ...m.undo, lines: m.undo.lines.map(again) };
  m.review = m.review.map((x) => ({ ...x, line: known.get(x.line) ?? null }));
  Object.assign(m, { run, rev: m.rev + 1, status: "done", pending: null, kind: undefined });
}

// ---- commands --------------------------------------------------------------------------

/** Why no update and no move begins. */
const NOT_SAVED = "A text you typed into a line is not saved yet.";

/** `/?theme=dark`: for pictures. */
const SETTINGS: Record<string, string> = { theme: new URLSearchParams(location.search).get("theme") ?? "light", "setup.later": "true" };
/** What the page is told of recordings and of what comes after them (`live:state`). */
let live = {
  phase: "idle", meeting_id: null as number | null, run_id: null, title: null as string | null, started_at: null as number | null,
  elapsed_ms: 0, devices: {}, degraded: {}, warnings: [], post_passes: [] as Args[], unfinished: [] as Args[],
  queue_paused: false, echo_off: false, error: null,
};
const setLive = (over: Partial<typeof live>) => emit("live:state", (live = { ...live, ...over }));

/** A post-pass of the meeting begins. */
async function queue(m: MockMeeting): Promise<string> {
  m.status = "processing";
  await setLive({ post_passes: [{ job_id: "job", meeting_id: m.id, title: m.title }] });
  await emit("job:progress", { type: "progress", job_id: "job", stage: "transcribing", done_ms: 0, total_ms: null });
  return "job";
}

const COMMANDS: Record<string, (a: Args) => unknown> = {
  list_meetings: () => meetings.map(summary),
  get_meeting: ({ id }) => {
    const m = find(id);
    const run = { id: m.run, meeting_id: id, kind: m.kind ?? "post_pass", engine_info: {}, started_at: DAY, finished_at: DAY, status: "done" };
    const more = { language: "en", retention: null, updated_at: DAY };
    return { meeting: { ...summary(m), ...more }, current_run: m.run === null ? null : run, speakers: speakerViews(m) };
  },
  transcript_page: ({ meeting_id, offset, limit }) => {
    const m = find(meeting_id);
    const lines = shownLines(m);
    return { ...state(m), total: lines.length, lines: lines.slice(offset, offset + limit).map((l, n) => lineView(m, l, offset + n)) };
  },
  transcript_words: ({ meeting_id, from, to }) => {
    const m = find(meeting_id);
    return { ...state(m), words: m.lines.slice(from, to).flatMap((l) => wordViews(m, l)) };
  },
  correct,
  review: ({ meeting_id }) => ({ ...state(find(meeting_id)), items: waiting(find(meeting_id)), names: find(meeting_id).names }),
  give_person: ({ meeting_id, person, to_speaker }) => {
    const [m, s] = [find(meeting_id), speaker(to_speaker).s];
    settle(m, s, false);
    s.name = m.names.find((x) => x.person === person)!.name;
    COMMANDS.dismiss_person!({ meeting_id, person });
  },
  dismiss_person: ({ meeting_id, person }) => {
    const m = find(meeting_id);
    m.names = m.names.filter((x) => x.person !== person);
    m.rev++;
  },
  pending_run: ({ meeting_id }) => find(meeting_id).pending,
  show_pending_run: ({ meeting_id }) => renew(find(meeting_id), find(meeting_id).pending!),
  mark_reviewed: ({ speaker_id }) => {
    const { m, s } = speaker(speaker_id);
    settle(m, s, true);
    m.rev++;
  },
  rename_speaker: ({ speaker_id, name }) => {
    const { m, s } = speaker(speaker_id);
    settle(m, s, isSameName(name.trim(), s.name));
    s.name = name.trim() || null;
    m.rev++;
  },
  merge_speakers: ({ from, into }) => {
    const { m, s } = speaker(from);
    const root = rootOf(m, into);
    if (root === s) throw `merging speaker ${from} into ${into} would create a cycle`;
    if (s.guess !== null) settle(m, s, isSameName(s.name, root.name));
    for (const x of m.speakers) if (x === s || x.into === from) x.into = root.id;
    m.rev++;
  },
  unmerge_speaker: ({ speaker_id }) => {
    const { m, s } = speaker(speaker_id);
    s.into = null;
    m.rev++;
  },
  search: ({ query }) =>
    meetings.flatMap((m) =>
      shownLines(m).filter((l) => textOf(l).includes(query)).slice(0, 5).map((l) => {
        const { speaker_name } = lineView(m, l, 0);
        const at = { meeting_id: m.id, meeting_title: m.title, meeting_started_at: DAY, segment_id: l.id, start_ms: l.start };
        return { ...at, speaker_name, snippet: [{ text: textOf(l), hit: false }] };
      }),
    ),
  all_speakers: ({ meeting_id }) => speakerViews(find(meeting_id), true),
  set_meeting_title: ({ id, title }) => void (find(id).title = title),
  delete_meeting: ({ id }) => void meetings.splice(meetings.indexOf(find(id)), 1),
  set_unsaved_text: ({ unsaved }) => void (mock.unsaved = unsaved),
  answer_closing: ({ answer }) => void mock.closing.push(answer),
  get_audio_url: ({ id }) => silence(find(id)),
  get_waveform: ({ id }) => ({ channels: 1, sample_rate: 16_000, duration_ms: endOf(find(id)), peaks: [[0, 90, 40, 0]] }),
  get_settings: () => SETTINGS,
  setup_status: () => ({ needs_setup: false, engine_ready: true, asr_ready: true, diarizer_ready: true, items: [], adapters: [], gpu: null }),
  startup_report: () => ({ ...REPORT, recovery_done: false }),
  recording_status: () => ({ state: live, recorder: null, server: null, queue_running: null, queue_waiting: [], shortcut: "", shortcut_error: null }),
  data_root_info: () => ({ root: "C:/Meetings", source: "default", default_root: "C:/Meetings", move_blocked: null }),
  move_data_root: ({ to }) => {
    if (mock.unsaved) throw NOT_SAVED;
    return { to, files: 3, bytes: 2_000_000 };
  },
  check_for_update: () => ({ configured: true, current: "0.1.0", available: "0.2.0", notes: null }),
  install_update: () => (mock.unsaved ? NOT_SAVED : null),
  process_again_check: () => ({ audio: mock.audio, blocked: null }),
  // One that is finished and waits is shown instead, without a job.
  rerun_post_pass: ({ meeting_id }) => {
    const m = find(meeting_id);
    if (m.pending === null) return queue(m);
    renew(m, m.pending);
    return null;
  },
  finish_recording: async ({ meeting_id }) => {
    await mock.stopFailed(find(meeting_id).title, { finishing: true });
    await new Promise((done) => setTimeout(done, 100));
    await mock.finished(find(meeting_id).title);
    return "The recording was saved (61 s); the transcript is being finalized.";
  },
  retention_preview: () => ({ days: 0, due: { items: [], bytes: 0 }, first_hold: false, held: [], upcoming: [], storage_prompt: false }),
};
for (const cmd of ["list_model_files", "language_table", "live_snapshot"]) COMMANDS[cmd] = () => [];
for (const cmd of ["crash_notice", "recommended_downloads_notice", "ui_log", "restart_app"]) COMMANDS[cmd] = () => null;

const REPORT = { recovered: [], recovery_done: true, recovery_error: null, moved_from: null, move_kept: [], legacy_root: null, autostart: false };

/** Settings and Diagnostics ask for these, whenever they open. They say that they fail, and nothing here needs them. */
const NOT_NEEDED = ["recommended_downloads", "list_audio_devices", "engine_status", "punctuation_status", "get_autostart",
  "health_check", "last_engine_stderr", "read_log_tail", "crash_reports"];

export const mock = {
  id: (title: string) => meetings.find((m) => m.title === title)!.id,
  /** Every command that was asked for, with its arguments. */
  calls: [] as [string, Args][],
  unknown: [] as string[],
  /** By command, `more_pages` for the later pages of a transcript: how long its answer takes, and with what it fails. */
  slow: {} as Record<string, number>,
  fail: {} as Record<string, string>,
  /** What "Process again" would read. */
  audio: null as "flac" | "wavs" | null,
  /** What the backend was told about closing. */
  unsaved: false,
  closing: [] as string[],
  /** Somebody else changes line `n`, and nobody says so. */
  behind(title: string, n: number, text: string) {
    const m = find(mock.id(title));
    m.lines = retyped(m, m.lines[n]!, text)!;
    m.rev++;
  },
  /** Somebody else deletes the meeting. */
  gone: (title: string) => void meetings.splice(meetings.indexOf(find(mock.id(title))), 1),
  /** A job finishes with another transcript. `note`: something is left all the same. */
  async job(title: string, isGuess = false, note?: string) {
    const m = find(mock.id(title));
    renew(m, newId(), isGuess);
    await mock.jobDone(m, note);
  },
  /** It finishes, but its transcript cannot be shown now (`Completion::Pending`). */
  async jobWaits(title: string, note?: string) {
    const m = find(mock.id(title));
    Object.assign(m, { pending: newId(), status: "done" });
    await mock.jobDone(m, note);
  },
  async jobDone({ id }: MockMeeting, note?: string) {
    if (live.post_passes.length > 0) await setLive({ post_passes: [] });
    await emit("job:done", { type: "done", job_id: "job", meeting_id: id, note });
  },
  /** It is cancelled, or fails with `message`: the transcript that is shown stays. */
  async jobEnds(title: string, message: string | null = null) {
    const m = find(mock.id(title));
    m.status = "failed";
    await setLive({ post_passes: [] });
    const end = { job_id: "job", meeting_id: m.id };
    if (message === null) await emit("job:cancelled", { type: "cancelled", ...end });
    else await emit("job:error", { type: "error", ...end, message });
  },
  /** What it made cannot be stored. Diarist tries again (`left_unfinished`), which is told before this end, or after it. */
  async jobFails(title: string, message: string, { isLate = false, retrying = true } = {}) {
    const error = { type: "error", job_id: "job", meeting_id: mock.id(title), message };
    if (isLate) await emit("job:error", error);
    await setLive({ post_passes: [] });
    await mock.stopFailed(title, { error: message, retrying }, "processing");
    if (!isLate) await emit("job:error", error);
  },
  record: (meeting_id: number | null) =>
    setLive({ phase: meeting_id === null ? "idle" : "recording", meeting_id, title: "Now", started_at: Date.now(), degraded: {} }),
  /** Words of a recording as they come in. */
  heard(title: string, who: string, said: string) {
    const m = find(mock.id(title));
    const { id: speaker_id, ch: channel } = m.speakers.find((s) => s.name === who)!;
    const words = wordsOf(said, 0, 900).map((w) => ({ start_ms: w.start, end_ms: w.end, text: w.text, label: "spk_0", speaker_id }));
    return emit("live:words", { meeting_id: m.id, run_id: m.run, channel, utt: 1, rev: 1, words });
  },
  /** Stop failed, or what comes after it (`FailedStops`). */
  async stopFailed(title: string, over: Args = {}, status = "recording") {
    const m = find(mock.id(title));
    m.status = status;
    const left = { meeting_id: m.id, title, error: "database is locked", finishing: false, retrying: true, ...over };
    await setLive({ phase: "idle", unfinished: [left] });
  },
  /** The recovery at launch is over (`finish_recovery`). Those that failed are only in the live state. */
  launched: (recovered: string[], was: "recording" | "post-pass" = "recording") =>
    emit("app:startup", {
      ...REPORT,
      recovered: recovered.map((title) => ({ meeting_id: mock.id(title), title, was, action: "The transcript is being finalized.", error: null })),
    }),
  /** A later try works: the lines are there, and the post-pass is queued (`recover_recording`). */
  async finished(title: string) {
    const m = find(mock.id(title));
    delete m.unwritten;
    live.unfinished = [];
    await queue(m);
  },
  /** Its live transcript is shown. */
  live: (title: string) => void (find(mock.id(title)).kind = "live"),
  /** Its lines are not written yet. */
  unwritten: (title: string) => void (find(mock.id(title)).unwritten = true),
  emit,
};

export async function answer(cmd: string, args: Args): Promise<unknown> {
  if (cmd.startsWith("plugin:")) return cmd === "plugin:dialog|open" ? "D:/Meetings" : null;
  mock.calls.push([cmd, args]);
  const name = cmd === "transcript_page" && args.offset > 0 ? "more_pages" : cmd;
  // What was found when it was asked, however late that comes.
  const found = cmd === "search" ? COMMANDS.search!(args) : null;
  await new Promise((done) => setTimeout(done, mock.slow[name] ?? 1));
  if (mock.fail[name]) throw mock.fail[name];
  const run = COMMANDS[cmd];
  if (!run) {
    if (!NOT_NEEDED.includes(cmd)) mock.unknown.push(cmd);
    throw `not in the invented backend: ${cmd}`;
  }
  // As over IPC: the page never gets the backend's own objects.
  return JSON.parse(JSON.stringify(found ?? (await run(args)) ?? null));
}
