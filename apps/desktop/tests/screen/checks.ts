// What only the real screen can show: which edit box is open in which meeting, where the focus is, what a held key
// or a double-click does, and that every command was given on what the user saw. The rules themselves have their
// tests in tests/*.test.ts. Each check begins with a new page.
import { deepStrictEqual, ok } from "node:assert";
import { sleep, type Screen } from "./browser";

export const CHECKS: [name: string, run: (s: Screen) => Promise<void>][] = [];
const check = (name: string, run: (s: Screen) => Promise<void>) => CHECKS.push([name, run]);

// ---- what is on screen ---------------------------------------------------------------

const text = (s: Screen, selector: string) => () =>
  s.js<string | null>(`document.querySelector(${JSON.stringify(selector)})?.textContent.trim().replace(/\\s+/g, " ") ?? null`);
const dialog = (s: Screen) => text(s, "dialog[open]");
const said = (s: Screen) => () => s.js<string>(`[...document.querySelectorAll(".toast .msg")].map((t) => t.textContent).join(" / ")`);
const box = (s: Screen) => () => s.js<string | null>(`document.querySelector(".line-edit textarea")?.value ?? null`);
const cursor = (s: Screen) => () =>
  s.js<string | null>(`(() => { const row = document.querySelector(".seg.cursor");
    return row && row.querySelector(".chip").textContent + ": " + (row.querySelector(".text")?.textContent ?? "[box]"); })()`);
const focus = (s: Screen) => () =>
  s.js<string>(`(() => { const e = document.activeElement;
    if (e === document.body) return "nothing";
    return e.matches(".line-edit textarea") ? "box" : e.id || (e.classList.contains("card") ? "Review" : e.textContent.trim()); })()`);
/** The corrections that were sent, and the changes of names. */
const sent = (s: Screen) => () =>
  s.js<string[]>(`mock.calls.flatMap(([cmd, a]) => cmd === "correct" ? [a.change.type] : cmd.endsWith("_person") ? [cmd] : [])`);
const lines = (s: Screen, from: number, to: number) => () =>
  s.js<string[]>(`[...document.querySelectorAll("#transcript .seg")].slice(${from}, ${to}).map((e) => e.querySelector(".text")?.textContent ?? "[box]")`);
/** The mark at a meeting in the list. */
const mark = (s: Screen) => text(s, ".row-top .badge-new");
const count = (s: Screen, cmd: string) => () => s.js<number>(`mock.calls.filter(([c]) => c === "${cmd}").length`);

// ---- what the user does ----------------------------------------------------------------

/** Clicks the meeting, and is done when its lines are there. */
async function open(s: Screen, title: string) {
  await s.click("#meeting-list .row-title", title);
  await s.sees(() => s.js(`document.querySelector("input.title")?.value`), title);
  await s.sees(() => s.js(`!!document.querySelector("#transcript .seg")`), true);
}

/** Puts the cursor on the line that begins like this. */
async function at(s: Screen, line: string) {
  await s.click("#transcript .seg .text", line);
  await s.key("Ctrl+2");
  await s.sees(focus(s), "transcript");
}

/** E on the line, and types at the end of it. */
async function edit(s: Screen, line: string, typed: string) {
  await at(s, line);
  await s.key("E");
  await s.sees(focus(s), "box");
  await s.type(typed);
}

/** The line reads `typed` now, and nothing else. */
async function typeOver(s: Screen, line: string, typed: string) {
  await edit(s, line, "");
  await s.key("Ctrl+A");
  await s.type(typed);
  await s.key("Enter");
  await s.sees(cursor(s), new RegExp(`: ${typed}$`));
}

/** S at the word, and the second part is a line. */
async function splitAt(s: Screen, word: string) {
  await s.click("[data-w]", word);
  await s.key("Ctrl+2");
  await s.key("S");
  await s.sees(dialog(s), /Split this line/);
  await s.key("Enter");
  await s.sees(cursor(s), new RegExp(`: ${word}`));
}

/** Enter on a text while saving does not work, and out of the box before the answer. */
async function failedText(s: Screen, line: string, typed: string) {
  await slow(s, "correct", 150);
  await fail(s, "correct", "disk full");
  await edit(s, line, typed);
  await s.key("Enter");
  await s.key("Escape");
  await s.sees(() => s.js("mock.unsaved"), true);
  await sleep(200);
}

const slow = (s: Screen, cmd: string, ms: number) => s.js(`void (mock.slow.${cmd} = ${ms})`);
const fail = (s: Screen, cmd: string, why: string | null) => s.js(`void (mock.fail.${cmd} = ${JSON.stringify(why)})`);

/** Presses the key and keeps it down for a while. */
async function hold(s: Screen, key: string) {
  await s.key(key, { down: true });
  await sleep(250);
  for (let n = 0; n < 4; n++) await s.key(key, { repeat: true });
  await sleep(80);
}

/** Tab, until the button with this text has the focus. */
async function tabTo(s: Screen, button: string) {
  for (let n = 0; n < 8 && (await focus(s)()) !== button; n++) await s.key("Tab");
  deepStrictEqual(await focus(s)(), button);
}

/** An entry of the line menu. */
async function choose(s: Screen, entry: string) {
  await s.key("Shift+F10");
  await s.click("[role=menu] .menu-item", entry);
}

const openReview = async (s: Screen, item: string) => {
  await open(s, "Kitchen plan");
  await s.click(".waits");
  await s.js(`(() => { const list = document.querySelector("#review select");
    list.value = [...list.options].find((o) => o.textContent.includes(${JSON.stringify(item)})).value;
    list.dispatchEvent(new Event("change", { bubbles: true })); })()`);
};

// ---- the edit box ------------------------------------------------------------------------

check("a text is saved, the list has the focus, and Review is read again", async (s) => {
  await open(s, "Exhibition stands");
  await sleep(100);
  const reviews = await count(s, "review")();
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
  await s.sees(focus(s), "transcript");
  await s.sees(count(s, "review"), reviews + 1);
});

check("while a save is slow, nothing can be typed that would be lost", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 400);
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  await s.type(" and more");
  deepStrictEqual(await box(s)(), "Fine with me. Yes");
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
});

check("Save with the keyboard keeps the focus, and gives it to the list", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 200);
  await edit(s, "Fine with me.", " Yes");
  await tabTo(s, "Save");
  await s.key("Enter");
  await sleep(50);
  deepStrictEqual(await focus(s)(), "Save");
  await s.sees(focus(s), "transcript");
  await s.key("ArrowDown");
  await s.sees(cursor(s), "Alex: One more thing: the lights.");
});

check("so do Start over and Use my text", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.key("Escape");
  await s.key("E");
  await tabTo(s, "Start over");
  await s.key("Enter");
  await s.sees(focus(s), "box");
  await s.type(" Yes");
  await s.js(`mock.behind("Exhibition stands", 7, "Fine by me.")`);
  await s.key("Enter");
  await s.sees(text(s, ".line-edit .now"), "The line now reads: Fine by me.");
  await slow(s, "correct", 200);
  await tabTo(s, "Use my text");
  await s.key("Enter");
  await sleep(50);
  ok(["Use my text", "Save"].includes(await focus(s)()));
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
  await s.sees(focus(s), "transcript");
});

check("while a save is slow, E on another line opens that one, and both are saved", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 400);
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  await edit(s, "Yes, loud and clear.", " Very");
  await s.key("Enter");
  await s.sees(cursor(s), "Dana: Yes, loud and clear. Very");
  await at(s, "Fine with me. Yes");
  deepStrictEqual([await sent(s)(), await said(s)()], [["edit_text", "edit_text"], ""]);
});

check("a double-click on Save does not put the text over what the line reads by then", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.js(`mock.behind("Exhibition stands", 7, "Fine by me.")`);
  await s.click(".line-edit .btn-primary", "Save");
  await s.sees(text(s, ".line-edit .btn-primary"), "Use my text");
  await s.click(".line-edit .btn-primary", "Use my text", { count: 2 });
  await sleep(100);
  deepStrictEqual([await sent(s)(), await box(s)()], [["edit_text"], "Fine with me. Yes"]);
  await s.click(".line-edit .btn-primary", "Use my text");
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
});

check("back from Settings the edit box has the focus again", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.click("[aria-label=Settings]");
  await s.sees(text(s, ".row-top .badge-new"), "unsaved text");
  await s.js("document.activeElement.blur()");
  await s.key("Escape");
  await s.sees(focus(s), "box");
  await s.type(" yes");
  deepStrictEqual(await box(s)(), "Fine with me. Yes yes");
});

check("a late answer does not take the focus out of the edit box", async (s) => {
  await open(s, "Exhibition stands");
  await at(s, "One more thing");
  // To the other channel's speaker: it reads the same.
  await s.key("2");
  await s.sees(cursor(s), "Dana: One more thing: the lights.");
  await slow(s, "correct", 500);
  await s.click(".actions .btn", "Undo move");
  await edit(s, "Fine with me.", " Yes");
  await s.sees(sent(s), ["move", "undo"]);
  await sleep(700);
  deepStrictEqual([await focus(s)(), await box(s)()], ["box", "Fine with me. Yes"]);
});

check("nothing reloads the page while a text is not saved", async (s) => {
  await open(s, "Exhibition stands");
  await s.js(`["keydown", "contextmenu"].forEach((type) =>
    window.addEventListener(type, (e) => setTimeout(() => (window[type] = e.defaultPrevented)), true))`);
  const isKept = async (event: string, wanted: boolean) => {
    await s.sees(() => s.js(`window.${event}`), wanted);
    await s.js(`void (window.${event} = null)`);
  };
  await edit(s, "Fine with me.", " Yes");
  await s.js(`document.getElementById("meeting-list").focus()`);
  await s.key("Ctrl+F5");
  await isKept("keydown", true);
  await s.key("Ctrl+к", { code: "KeyR" });
  await isKept("keydown", true);
  // The browser's own menu has it too. It is there where it copies and pastes.
  await s.click(".list-meta", "", { button: "right" });
  await isKept("contextmenu", true);
  await s.click(".line-edit textarea", "", { button: "right" });
  await isKept("contextmenu", false);
  await s.js(`getSelection().selectAllChildren(document.querySelector(".list-meta"))`);
  await s.click(".list-meta", "", { button: "right" });
  await isKept("contextmenu", false);
  // What reloads it all the same.
  s.leaving.isAllowed = false;
  await s.js("location.reload()");
  await s.sees(async () => s.leaving.asked, 1);
  deepStrictEqual(await box(s)(), "Fine with me. Yes");
  await s.click(".line-edit .btn-primary", "Save");
  await s.sees(() => s.js("mock.unsaved"), false);
  // Now nothing would be lost.
  ok(await s.js(`window.dispatchEvent(new Event("beforeunload", { cancelable: true }))`));
  // Not behind a question either.
  await s.click("[aria-label='Delete meeting']");
  await s.key("Ctrl+R");
  await isKept("keydown", true);
  ok((await dialog(s)())?.startsWith("Delete meeting?"));
});

check("in the box Ctrl+Z is the text field's, on a Russian keyboard as well", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.js(`window.addEventListener("keydown", (e) => setTimeout(() => (window.last = [e.key, e.defaultPrevented])), true)`);
  for (const [key, code, isOurs] of [["я", "KeyZ", false], ["с", "KeyC", false], ["к", "KeyR", true]] as const) {
    await s.key(`Ctrl+${key}`, { code });
    await s.sees(() => s.js("window.last"), [key, isOurs]);
  }
  deepStrictEqual(await sent(s)(), []);
});

check("playback does not scroll the edit box away", async (s) => {
  await open(s, "Two-day workshop");
  await edit(s, "Good morning.", " Yes");
  await s.js(`void (document.querySelector("audio").currentTime = 4_000)`);
  await sleep(3_200);
  await s.key("F8");
  await sleep(500);
  await s.js(`document.querySelector("audio").play()`);
  await s.js(`void (document.querySelector("audio").currentTime = 4_000)`);
  await sleep(500);
  const isSeen = `(() => { const [a, b] = [".line-edit", "#transcript"].map((q) => document.querySelector(q).getBoundingClientRect());
    return a.top >= b.top && a.bottom <= b.bottom; })()`;
  ok(await s.js(isSeen));
});

check("a line cut again after Undo has the id it had, and a new text on it is saved", async (s) => {
  await open(s, "Exhibition stands");
  const cut = async (before: string) => {
    await s.click("[data-w]", before);
    await s.key("Ctrl+2");
    await s.key("S");
    await s.sees(dialog(s), /Split this line/);
    await s.key("Enter");
    await s.sees(sent(s), /split$/);
  };
  await cut("carpets");
  await s.sees(cursor(s), "Tom: carpets for the second one are late.");
  await s.key("E");
  await s.sees(focus(s), "box");
  await s.type(" Sorry.");
  await s.key("Escape");
  await s.key("Ctrl+Z");
  await at(s, "The first stand is ready, but the carpets");
  await cut("but");
  await s.sees(cursor(s), "Tom: but the carpets for the second one are late.");
  await s.key("E");
  await s.sees(focus(s), "box");
  await s.type(" Really.");
  await s.key("Enter");
  await s.sees(cursor(s), /^Tom: .* late\..* Really\.$/);
  deepStrictEqual([await box(s)(), await s.js("mock.calls.filter(([cmd, a]) => a.change?.type === 'edit_text').length")], [null, 1]);
});

// ---- two meetings -----------------------------------------------------------------------------

check("a save under way when the meeting is left closes its own box, and no other", async (s) => {
  await open(s, "Supplier call");
  await edit(s, "I will send it", " MINE");
  await open(s, "Exhibition stands");
  await slow(s, "correct", 600);
  await edit(s, "Fine with me.", " SAVED");
  await s.key("Enter");
  await open(s, "Supplier call");
  await sleep(800);
  deepStrictEqual([await box(s)(), await text(s, ".lost")()], ["I will send it tomorrow. MINE", null]);
  await open(s, "Exhibition stands");
  await sleep(100);
  deepStrictEqual(await box(s)(), null);
  await at(s, "Fine with me. SAVED");
});

check("left and opened again before the answer: the line reads as it was saved", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 900);
  await edit(s, "Fine with me.", " SAVED");
  await s.key("Enter");
  await open(s, "Supplier call");
  await open(s, "Exhibition stands");
  deepStrictEqual(await box(s)(), "Fine with me. SAVED");
  await s.sees(box(s), null);
  await at(s, "Fine with me. SAVED");
});

check("a meeting that is still being read when it is left does not take a text with it", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " MINE");
  await open(s, "Supplier call");
  await slow(s, "transcript_page", 400);
  await s.key("F5");
  await sleep(50);
  await slow(s, "transcript_page", 1);
  await s.click("#meeting-list .row-title", "Exhibition stands");
  await sleep(800);
  deepStrictEqual([await box(s)(), await text(s, ".lost")()], ["Fine with me. MINE", null]);
  ok((await text(s, ".seg.edited .ts")())?.startsWith("0:47"));
});

check("a text that could not be saved says so where the user is, and Open it brings it back", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 200);
  await fail(s, "correct", "disk full");
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  await s.key("Escape");
  await s.sees(said(s), "Your text for the line at 0:47 is not saved (disk full).");
  await s.click(".toast .link", "Open it");
  await s.sees(focus(s), "box");
  // Now from another meeting.
  await s.key("Enter");
  await open(s, "Supplier call");
  await s.sees(said(s), /^"Exhibition stands": Your text for the line at 0:47 is not saved/);
  await fail(s, "correct", null);
  await s.click(".toast .link", "Open it");
  await s.sees(focus(s), "box");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
  // The message goes with it, also when E brought the text back.
  await fail(s, "correct", "disk full");
  await edit(s, "Yes, loud and clear.", " Very");
  await s.key("Enter");
  await s.key("Escape");
  await s.sees(said(s), /0:04 is not saved/);
  await s.key("E");
  await s.sees(said(s), "");
});

check("a text that could not be saved is still asked about when its message is gone", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 200);
  await fail(s, "correct", "disk full");
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  await s.key("Escape");
  await s.sees(said(s), /0:47 is not saved/);
  await s.click(".toast .x");
  await s.sees(said(s), "");
  // The mark is there too, though the meeting is on screen: no edit box shows the text.
  deepStrictEqual([await s.js("mock.unsaved"), await text(s, ".row-top .badge-new")()], [true, "unsaved text"]);
  await open(s, "Supplier call");
  await s.click("#search-input");
  await s.type("address");
  await s.sees(text(s, ".hit .badge-new"), "unsaved text");
  await s.key("Escape");
  // Opened again it is in the edit box.
  await open(s, "Exhibition stands");
  await s.sees(box(s), "Fine with me. Yes");
  await fail(s, "correct", null);
  await s.sees(focus(s), "box");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
  deepStrictEqual([await s.js("mock.unsaved"), await text(s, ".badge-new.chip:not(.legend *)")()], [false, null]);
});

check("a search hit is shown, and the text that is not saved waits at its mark", async (s) => {
  const hit = async () => {
    await s.click("#search-input");
    await s.key("Ctrl+A");
    await s.type("address");
    await s.click(".hit", "");
    await s.sees(cursor(s), "Dana: Do you still have the address?");
    await sleep(150);
    deepStrictEqual([await cursor(s)(), await focus(s)(), await box(s)()], ["Dana: Do you still have the address?", "search-results", null]);
  };
  // One whose edit box was open when the meeting was left.
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await open(s, "Supplier call");
  await hit();
  deepStrictEqual(await text(s, ".hit .badge-new")(), "unsaved text");
  await s.click(".hit .badge-new");
  await s.sees(focus(s), "box");
  deepStrictEqual([await box(s)(), await cursor(s)()], ["Fine with me. Yes", "Tom: [box]"]);
  // One that could not be saved.
  await fail(s, "correct", "disk full");
  await s.key("Enter");
  await s.key("Escape");
  await s.key("Escape");
  await s.click("#search-input");
  await s.key("Escape");
  await open(s, "Supplier call");
  await hit();
  // The mark is not the hit: the playhead stays where it is.
  await s.key("Ctrl+K");
  await s.key("Escape");
  await open(s, "Supplier call");
  await s.key("Ctrl+K");
  await s.type("address");
  await s.click(".hit .badge-new", "");
  await s.sees(focus(s), "box");
  await sleep(250);
  deepStrictEqual([await box(s)(), await s.js(`document.querySelector("audio").currentTime`)], ["Fine with me. Yes", 0]);
});

check("a search hit on the very line with the text leaves its edit box open", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Do you still have the address?", " The one in the old town.");
  await open(s, "Supplier call");
  await s.click("#search-input");
  await s.type("address");
  await s.click(".hit", "");
  await s.sees(box(s), "Do you still have the address? The one in the old town.");
  await sleep(250);
  deepStrictEqual([await box(s)(), await cursor(s)()], ["Do you still have the address? The one in the old town.", "Dana: [box]"]);
});

check("a line that has only typed words can be typed over", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Decide on Friday.");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. Decide on Friday.");
  await splitAt(s, "Decide");
  await typeOver(s, "Decide on Friday.", "We meet on Monday.");
});

check("a save that fails behind a search hit says so, and its text waits at the mark", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 1_200);
  await fail(s, "correct", "disk full");
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  await open(s, "Supplier call");
  await s.click("#search-input");
  await s.type("address");
  await s.click(".hit", "");
  await s.sees(cursor(s), "Dana: Do you still have the address?");
  await s.sees(said(s), /0:47 is not saved \(disk full\)/);
  await sleep(100);
  deepStrictEqual([await cursor(s)(), await box(s)(), await text(s, ".hit .badge-new")()], ["Dana: Do you still have the address?", null, "unsaved text"]);
});

check("a hit that is clicked while its meeting is still being read is shown as well", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await open(s, "Supplier call");
  await slow(s, "transcript_page", 1_000);
  await s.click("#meeting-list .row-title", "Exhibition stands");
  await s.key("Ctrl+K");
  await s.type("address");
  await s.click(".hit", "");
  await sleep(1_200);
  deepStrictEqual([await cursor(s)(), await box(s)()], ["Dana: Do you still have the address?", null]);
});

check("a text that could not be saved does not take the user away from what he does meanwhile", async (s) => {
  await open(s, "Exhibition stands");
  await failedText(s, "Fine with me.", " Yes");
  await s.click(".toast .x");
  const comeBack = async () => {
    await slow(s, "transcript_page", 400);
    await s.click("#meeting-list .row-title", "Exhibition stands");
    await sleep(50);
  };
  // In Settings.
  await open(s, "Supplier call");
  await comeBack();
  await s.click("[aria-label=Settings]");
  await sleep(600);
  const isSettings = () => s.js(`[...document.querySelectorAll("h1")].some((h) => h.textContent.includes("Settings") && h.checkVisibility())`);
  ok(await isSettings());
  await notOfInterest(s);
  // In the search.
  await slow(s, "transcript_page", 1);
  await open(s, "Supplier call");
  await comeBack();
  await s.key("Ctrl+K");
  await s.type("car");
  await sleep(600);
  await s.type("pet");
  deepStrictEqual([await focus(s)(), await s.js(`document.getElementById("search-input").value`)], ["search-input", "carpet"]);
  // Nowhere else: it opens by itself.
  await s.key("Escape");
  await slow(s, "transcript_page", 1);
  await open(s, "Supplier call");
  await comeBack();
  await s.sees(focus(s), "box");
});

check("the mark opens its text, with a click and with the keyboard", async (s) => {
  await open(s, "Exhibition stands");
  await failedText(s, "Fine with me.", " Yes");
  await s.click(".toast .x");
  await at(s, "Good morning everybody");
  deepStrictEqual(await mark(s)(), "unsaved text");
  await s.click(".row-top .badge-new");
  await s.sees(focus(s), "box");
  deepStrictEqual([await box(s)(), await mark(s)()], ["Fine with me. Yes", null]);
  await s.key("Enter");
  await s.key("Escape");
  await s.sees(mark(s), "unsaved text");
  await s.click(".toast .x");
  // Said to a screen reader with the row, which is what the list has the focus on.
  ok((await text(s, "[role=option]:has(.badge-new)")())?.includes("unsaved text Shift F10, then Open unsaved text, shows it"));
  await s.key("Ctrl+1");
  await s.sees(focus(s), "meeting-list");
  await s.key("Shift+F10");
  await s.key("ArrowDown");
  await s.sees(text(s, ".menu-item.active"), "Open unsaved text");
  await s.key("Enter");
  await s.sees(focus(s), "box");
  deepStrictEqual(await box(s)(), "Fine with me. Yes");
});

check("three texts that could not be saved have one message, and each can be opened", async (s) => {
  await open(s, "Exhibition stands");
  await failedText(s, "Fine with me.", " One");
  await failedText(s, "Yes please.", " Two");
  await s.sees(said(s), /^Your text for the line at 0:47 .* \/ Your text for the line at 0:09 [^/]*$/);
  await failedText(s, "Yes, loud and clear.", " Three");
  const many = (n: number) => `${n} texts you typed are not saved. The mark “unsaved text” in the list shows where they are.`;
  deepStrictEqual(await said(s)(), many(3));
  await failedText(s, "Do you still have", " Four");
  deepStrictEqual(await said(s)(), many(4));
  await fail(s, "correct", null);
  await s.click(".toast .link", "Open the first one");
  await s.sees(focus(s), "box");
  deepStrictEqual([await box(s)(), await said(s)()], ["Fine with me. One", many(3)]);
  await s.key("Enter");
  await s.sees(box(s), null);
  await s.click(".row-top .badge-new");
  await s.sees(box(s), "Yes please. Two");
  await s.sees(said(s), /^Your text for the line at 0:04 .* \/ Your text for the line at 0:32 [^/]*$/);
  // Closed, it does not come again with the next one.
  await s.key("Enter");
  await s.sees(box(s), null);
  await failedText(s, "Good morning everybody", " Five");
  deepStrictEqual(await said(s)(), many(3));
  await s.click(".toast .x");
  await failedText(s, "One more thing", " Six");
  await s.sees(said(s), /^Your text for the line at 0:49 [^/]*$/);
  deepStrictEqual(await mark(s)(), "unsaved text");
});

check("an answer to a meeting that was left names it, and not in the log", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 300);
  await fail(s, "correct", "disk full");
  await at(s, "Fine with me.");
  await s.key("2");
  await open(s, "Supplier call");
  await s.sees(said(s), /^"Exhibition stands": \S.* failed \(disk full\)/);
  const logged = await s.js<string[]>(`mock.calls.flatMap(([cmd, a]) => (cmd === "ui_log" && a.level === "error" ? [a.message] : []))`);
  deepStrictEqual(logged.map((m) => /^\S.* failed \(disk full\)/.test(m) && !m.includes("Exhibition")), [true]);
});

// ---- commands ----------------------------------------------------------------------------------

check("Shift+J twice: the second one is judged on the new lines, and asks; so is a move after Undo", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 150);
  await at(s, "Yes, loud and clear.");
  await s.key("Shift+J");
  await s.key("Shift+J");
  await s.sees(dialog(s), /^Join these lines\? Tom's line at 0:11/);
  deepStrictEqual(await sent(s)(), ["join"]);
  await s.key("Escape");
  await s.sees(cursor(s), "Dana: Yes, loud and clear. Shall we start with the delivery dates?");
  // So is a move: Undo makes two lines of the one it was meant for.
  await s.key("Ctrl+Z");
  await s.key("3");
  await s.sees(said(s), /The transcript had changed, so nothing was done/);
  deepStrictEqual(await sent(s)(), ["join", "undo"]);
});

check("Shift+J on the last line that is here, while the rest is still loading", async (s) => {
  await slow(s, "more_pages", 1_500);
  await open(s, "Two-day workshop");
  await s.key("Ctrl+2");
  await s.key("End");
  await s.key("Shift+J");
  await s.sees(said(s), "The rest of the transcript is still loading");
});

check("Ctrl+Z with nothing to undo says so, once; not while this meeting is recorded", async (s) => {
  await open(s, "Exhibition stands");
  await at(s, "Fine with me.");
  await hold(s, "Ctrl+Z");
  ok(/^There is nothing to undo: [^/]*$/.test(await said(s)()));
  await s.click(".toast .x");
  await s.js(`mock.record(mock.id("Exhibition stands"))`);
  await sleep(100);
  await s.key("Ctrl+Z");
  await sleep(100);
  deepStrictEqual(await said(s)(), "");
});

check("while a speaker is being renamed, the keys are the name's", async (s) => {
  await open(s, "Exhibition stands");
  await at(s, "Fine with me.");
  await s.key("R");
  await s.type("Robin");
  await s.key("Ctrl+E");
  await sleep(100);
  deepStrictEqual(await text(s, "[role=menu]")(), null);
});

check("Undo takes back what its button meant, and gives the focus to the list", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "One more thing", " Both.");
  await s.key("Enter");
  await s.sees(cursor(s), "Alex: One more thing: the lights. Both.");
  await slow(s, "correct", 250);
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  // The one that is being saved will have the same name.
  await s.click(".actions .btn", "Undo edit");
  await s.sees(said(s), /The transcript had changed, so nothing was done/);
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
  await s.click(".actions .btn", "Undo edit");
  await s.sees(cursor(s), "Tom: Fine with me.");
  await s.sees(focus(s), "transcript");
  await at(s, "One more thing: the lights. Both.");
});

check("Undo still takes back the last correction when another transcript has come", async (s) => {
  await open(s, "Exhibition stands");
  await at(s, "Yes, loud and clear.");
  await s.key("Shift+J");
  await s.sees(lines(s, 1, 2), ["Yes, loud and clear. Shall we start with the delivery dates?"]);
  await again(s, "Exhibition stands");
  await s.click(".actions .btn", "Undo join");
  await s.sees(lines(s, 1, 3), ["Yes, loud and clear.", "Shall we start with the delivery dates?"]);
  await s.sees(focus(s), "transcript");
  // One step, not two.
  await s.sees(() => s.js(`[...document.querySelectorAll(".actions .btn")].some((b) => b.textContent.includes("Undo"))`), false);
});

check("check who this is: left as it is, and the list has the focus", async (s) => {
  await open(s, "Exhibition stands");
  deepStrictEqual(await text(s, ".seg .chip.review")(), "Speaker 3, check who this is");
  deepStrictEqual(await s.js(`document.querySelector(".legend .badge-new").title`), "Check who this is. Click: Leave as Speaker 3.");
  await s.click(".legend .badge-new");
  await s.sees(text(s, ".legend .badge-new"), null);
  await s.sees(focus(s), "transcript");
});

/** "Merge … into Dana" in the menu of `chip`. */
async function mergeIntoDana(s: Screen, chip: string) {
  await s.click(chip);
  await s.click("[role=menu] .menu-item", "Dana");
}
const merged = (s: Screen) => text(s, ".legend .merged");
/** Process again, and its transcript is on screen. */
async function again(s: Screen, title: string, isGuess = false) {
  const first = () => s.js<string>(`document.querySelector("#transcript .seg").id`);
  const was = await first();
  await s.js(`mock.job(${JSON.stringify(title)}, ${isGuess})`);
  await s.sees(async () => (await first()) !== was, true);
}

check("merged speakers stay merged after Process again, and the list shows and separates them", async (s) => {
  await open(s, "Exhibition stands");
  await mergeIntoDana(s, ".legend .item:has(.badge-new) .spk-chip");
  await s.sees(merged(s), "Speaker 3 → Dana Unmerge");
  await s.sees(focus(s), "transcript");
  await again(s, "Exhibition stands");
  deepStrictEqual(await merged(s)(), "Speaker 3 → Dana Unmerge");
  await at(s, "We rented some last year");
  await s.sees(cursor(s), "Dana: We rented some last year, that was not expensive.");
  deepStrictEqual(await s.js(`document.querySelector(".merged .link").ariaLabel`), "Unmerge Speaker 3 from Dana");
  await s.js(`document.querySelector(".merged .link").focus()`);
  await s.key("Enter");
  await s.sees(cursor(s), "Speaker 3, check who this is: We rented some last year, that was not expensive.");
  await s.sees(focus(s), "transcript");
  deepStrictEqual(await merged(s)(), null);
  // The menu in which speakers are merged has the way back, too.
  await mergeIntoDana(s, ".legend .item:has(.badge-new) .spk-chip");
  await s.sees(merged(s), "Speaker 3 → Dana Unmerge");
  await s.click(".spk-chip", "Dana");
  await s.click("[role=menu] .menu-item", "Unmerge Speaker 3");
  await s.sees(merged(s), null);
});

const names = (s: Screen) => () => s.js<string[]>(`[...document.querySelectorAll(".spk-chip .name")].map((e) => e.textContent)`);
/** Speaker 3 was merged into Dana, and Process again is not sure about that voice. */
async function guessed(s: Screen) {
  await open(s, "Exhibition stands");
  await mergeIntoDana(s, ".legend .item:has(.badge-new) .spk-chip");
  await s.sees(merged(s), "Speaker 3 → Dana Unmerge");
  await again(s, "Exhibition stands", true);
  await s.sees(names(s), ["Tom", "Dana", "Alex", "Dana"]);
}

check("a merged voice that was found by a guess comes back by itself, with the name and the question", async (s) => {
  await guessed(s);
  deepStrictEqual(await merged(s)(), null);
  deepStrictEqual(await s.js(`document.querySelector(".legend .badge-new").title`), "Check who this is. Click: The name is right.");
  // It is the same one: the answer merges them again, and the list says who of the two is meant.
  await s.click(".legend .badge-new");
  await s.sees(names(s), ["Tom", "Dana", "Alex"]);
  deepStrictEqual([await merged(s)(), await text(s, ".legend .badge-new")()], ["another voice of Dana (0:02) Unmerge", null]);
  const link = "document.querySelector('.merged .link')";
  deepStrictEqual(await s.js(`[${link}.ariaLabel, ${link}.title]`), [
    "Unmerge another voice of Dana (0:02)", "Make this voice a speaker again, with its own lines",
  ]);
  await s.click(".spk-chip", "Dana");
  await s.click("[role=menu] .menu-item", "Unmerge another voice of Dana (0:02)");
  await s.sees(names(s), ["Tom", "Dana", "Alex", "Dana"]);
  deepStrictEqual(await merged(s)(), null);
});

check("the ordinary Merge says the same about a guess", async (s) => {
  await guessed(s);
  await mergeIntoDana(s, ".legend .item:has(.badge-new) .spk-chip");
  await s.sees(merged(s), "another voice of Dana (0:02) Unmerge");
  deepStrictEqual(await names(s)(), ["Tom", "Dana", "Alex"]);
});

check("the same name typed and Enter is an answer to check who this is; leaving the box is none", async (s) => {
  await guessed(s);
  const rename = async () => {
    await s.js(`document.querySelector(".legend .item:has(.badge-new) .spk-chip").focus()`);
    await s.key("R");
    await s.sees(() => s.js(`document.activeElement.matches(".legend .rename")`), true);
  };
  await rename();
  await s.click("#transcript .seg .text", "Good morning everybody");
  await rename();
  await s.key("Escape");
  await sleep(100);
  deepStrictEqual([await count(s, "rename_speaker")(), await text(s, ".legend .badge-new")()], [0, "check who this is"]);
  await rename();
  await s.key("Enter");
  await s.sees(merged(s), "another voice of Dana (0:02) Unmerge");
  deepStrictEqual([await count(s, "rename_speaker")(), await text(s, ".legend .badge-new")()], [1, null]);
  // Without a name there is none to agree with.
  await open(s, "Kitchen plan");
  await rename();
  await s.key("Enter");
  await sleep(100);
  deepStrictEqual([await count(s, "rename_speaker")(), await text(s, ".legend .badge-new")()], [1, "check who this is"]);
});

check("S cuts at the playhead, also when the words were not read before", async (s) => {
  await fail(s, "transcript_words", "locked");
  await open(s, "Exhibition stands");
  await at(s, "The first stand");
  await sleep(200);
  await fail(s, "transcript_words", null);
  await s.key("S");
  await s.sees(dialog(s), /Split this line.*The first stand is ready/);
  await s.key("Escape");
  // Not the word in the middle, where it cuts without a playhead.
  await s.click("[data-w]", "second");
  await s.key("Ctrl+2");
  await s.key("S");
  await s.sees(text(s, "dialog [role=status]"), "The second part begins with “second”.");
  await hold(s, "Enter");
  await s.sees(cursor(s), "Tom: second one are late.");
  deepStrictEqual(await s.js(`mock.calls.findLast(([cmd]) => cmd === "correct")[1].change.to`), null);
});

check("S, then E before the dialog is there: only the edit box opens", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "all_speakers", 200);
  await at(s, "Fine with me.");
  await s.key("S");
  await s.key("E");
  await sleep(350);
  deepStrictEqual([await box(s)(), await dialog(s)()], ["Fine with me.", null]);
});

check("the line menu: no split before the first word, and a held Enter does not answer its dialog", async (s) => {
  await open(s, "Exhibition stands");
  await s.click("[data-w]", "Fine", { button: "right" });
  await s.sees(text(s, "[role=menu] .menu-item:nth-of-type(2)"), /^Split…/);
  await s.key("Escape");
  await s.key("Shift+F10");
  for (let n = 0; n < 12 && !(await text(s, ".menu-item.active")())?.startsWith("Move to another speaker"); n++) await s.key("ArrowDown");
  await hold(s, "Enter");
  ok((await dialog(s)())?.startsWith("Move to another speaker"));
  deepStrictEqual(await sent(s)(), []);
});

check("nothing is corrected while the meeting is finalized", async (s) => {
  await open(s, "Budget talk");
  await at(s, "Let us look");
  for (const key of ["E", "2", "S", "Shift+J"]) await s.key(key);
  await sleep(150);
  deepStrictEqual([await box(s)(), await dialog(s)(), await sent(s)()], [null, null, []]);
  ok((await said(s)()).startsWith("This meeting is still being recorded or finalized."));
});

check("Restore: the message has a way back to the user's words, and E alone has not", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " That is what he said.");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. That is what he said.");
  await choose(s, "Restore original text");
  await s.sees(cursor(s), "Tom: Fine with me.");
  await s.sees(said(s), "Original text restored at 0:47.");
  await at(s, "Fine with me.");
  await s.key("E");
  await s.sees(box(s), "Fine with me.");
  await s.key("Escape");
  await s.click(".toast .link", "Edit my text again");
  await s.sees(focus(s), "box");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. That is what he said.");
  // The message goes with the meeting.
  await choose(s, "Restore original text");
  await s.sees(said(s), "Original text restored at 0:47.");
  await open(s, "Supplier call");
  await s.sees(said(s), "");
});

check("Restore: the way back is there until it was used, also while another text is open", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " My careful words.");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. My careful words.");
  await choose(s, "Restore original text");
  await s.sees(said(s), "Original text restored at 0:47.");
  await edit(s, "Yes, loud and clear.", " Very");
  await s.click(".toast .link", "Edit my text again");
  await s.sees(said(s), /Original text restored at 0:47.*0:04/);
  deepStrictEqual([await box(s)(), await focus(s)()], ["Yes, loud and clear. Very", "box"]);
  await s.click(".line-edit .btn-primary");
  await s.sees(cursor(s), "Dana: Yes, loud and clear. Very");
  await s.click(".toast .link", "Edit my text again");
  await s.sees(box(s), "Fine with me. My careful words.");
  ok(!(await said(s)()).includes("restored"));
});

check("Restore that reaches into another line shows it and asks, and both texts can come back", async (s) => {
  await open(s, "Exhibition stands");
  await typeOver(s, "I can bring the long cables", "I can take all cables, the ones from the summer party.");
  await splitAt(s, "all");
  await choose(s, "Restore original text");
  await s.sees(dialog(s), new RegExp(
    "^Restore original text\\? What you typed at 0:57 reaches into this line, too: 0:56 Tom: “I can take” " +
    "Both go back to the original text together\\. If they were one line before, they are one again\\. ",
  ));
  await s.key("Escape");
  await s.sees(cursor(s), "Tom: all cables, the ones from the summer party.");
  await choose(s, "Restore original text");
  await s.sees(focus(s), "Restore original text");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: cables, the ones from the summer party.");
  deepStrictEqual(await lines(s, 9, 11)(), ["I can bring the long", "cables, the ones from the summer party."]);
  await s.sees(said(s), "Original text restored at 0:57 and in 1 more line.");
  // The line he was on first, then the other one.
  await s.click(".toast .link", "Edit my text again");
  await s.sees(box(s), "all cables, the ones from the summer party.");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: all cables, the ones from the summer party.");
  await s.sees(said(s), "Original text restored at 0:56.");
  await s.click(".toast .link", "Edit my text again");
  await s.sees(box(s), "I can take");
  await s.sees(said(s), "");
});

check("Restore makes one line of two that were cut inside a text, and the words come back in one piece", async (s) => {
  await open(s, "Exhibition stands");
  // Over what was heard, and behind it: then the second line has no time of its own.
  for (const [typed, word, first] of [["Good for us. Decide on Friday.", "Decide", "Good for us."], ["Fine with me. We go on Friday.", "go", "Fine with me. We"]] as const) {
    await typeOver(s, "Fine with me.", typed);
    await splitAt(s, word);
    deepStrictEqual((await lines(s, 7, 9)())[0], first);
    await choose(s, "Restore original text");
    await s.sees(focus(s), "Restore original text");
    await s.key("Enter");
    await s.sees(lines(s, 7, 9), ["Fine with me.", "One more thing: the lights."]);
    await s.sees(said(s), "Original text restored at 0:47.");
    await s.click(".toast .link", "Edit my text again");
    await s.sees(box(s), typed);
    await s.key("Enter");
    await s.sees(lines(s, 7, 9), [typed, "One more thing: the lights."]);
    deepStrictEqual([await said(s)(), await box(s)()], ["", null]);
    await choose(s, "Restore original text");
    await s.sees(lines(s, 7, 8), ["Fine with me."]);
    await s.click(".toast .x");
  }
});

check("Restore on a line that was only typed: it is gone, and its text says so", async (s) => {
  await open(s, "Exhibition stands");
  await typeOver(s, "Fine with me.", "Fine with me. Decide on Friday.");
  await splitAt(s, "Decide");
  await choose(s, "Restore original text");
  await s.sees(lines(s, 7, 9), ["Fine with me.", "One more thing: the lights."]);
  deepStrictEqual(await dialog(s)(), null);
  await s.click(".toast .link", "Edit my text again");
  await s.sees(text(s, ".lost"), /^There is no line any more where you typed this\. .* Decide on Friday\./);
});

check("Restore on a line whose text reaches into the one in the edit box says which one that is", async (s) => {
  await open(s, "Exhibition stands");
  await typeOver(s, "I can bring the long cables", "I can take all cables, the ones from the summer party.");
  await splitAt(s, "all");
  await edit(s, "I can take", " no");
  await at(s, "all cables");
  await choose(s, "Restore original text");
  await s.sees(said(s), "The line at 0:56 is being edited. Press Enter there to save your text, or Esc to leave it, then try again.");
});

// ---- reading ---------------------------------------------------------------------------------------

check("a transcript that was changed elsewhere is read again", async (s) => {
  await open(s, "Two-day workshop");
  await sleep(300);
  await s.js(`mock.behind("Two-day workshop", 2_599, "changed elsewhere")`);
  await s.key("Ctrl+2");
  await s.key("End");
  await s.sees(cursor(s), "Alex: changed elsewhere");
});

check("the end of a long transcript cannot be read: F5 tries again", async (s) => {
  await fail(s, "more_pages", "database is locked");
  await s.click("#meeting-list .row-title", "Two-day workshop");
  await s.sees(text(s, ".state.error"), /database is locked/);
  await fail(s, "more_pages", null);
  await s.key("F5");
  await s.sees(() => s.js(`document.querySelectorAll("#transcript .seg").length > 5`), true);
  await s.sees(text(s, ".state.error"), null);
});

check("the end of a long transcript cannot be read: gone when a new transcript is here", async (s) => {
  await fail(s, "more_pages", "database is locked");
  await s.click("#meeting-list .row-title", "Two-day workshop");
  await s.sees(text(s, ".state.error"), /database is locked/);
  await fail(s, "more_pages", null);
  await s.js(`mock.job("Two-day workshop")`);
  await s.sees(text(s, ".state.error"), null);
});

check("an import whose transcript could not be shown: no failure, no empty meeting", async (s) => {
  const error = `{ type: "error", job_id: "job", message: "The transcript is finished and kept, but it could not be shown (locked)." }`;
  await s.js(`mock.emit("job:error", { ...${error}, meeting_id: mock.id("Site visit") })`);
  await s.sees(said(s), `"Site visit" is transcribed, but the transcript could not be shown yet`);
  await s.click(".toast .link", "Open");
  await s.sees(text(s, ".banner"), /^The transcript is finished\. .* Show the new transcript$/);
  deepStrictEqual(await text(s, ".transcript-wrap")(), null);
  await s.click(".banner .btn", "Show the new transcript");
  await s.sees(cursor(s), "Alex: This is the new hall.");
  await s.sees(focus(s), "transcript");
});

// ---- Review -------------------------------------------------------------------------------------------

check("Review: a decision about an older list is not sent", async (s) => {
  await openReview(s, "“82”");
  await slow(s, "review", 1_000);
  await s.js(`mock.job("Kitchen plan")`);
  await sleep(200);
  await s.click("#review .btn", "Keep mine");
  await s.sees(said(s), /The transcript had changed, so nothing was done/);
  deepStrictEqual(await sent(s)(), []);
});

check("Review: the second click of a double-click decides nothing", async (s) => {
  await openReview(s, "“82”");
  await s.click("#review .btn", "Use the new text");
  await s.sees(text(s, "#review-what"), /^0:28/);
  await s.click("#review .btn", "Discard", { count: 2 });
  await sleep(100);
  deepStrictEqual([await sent(s)(), await dialog(s)()], [["use_model"], null]);
  await s.sees(said(s), "The new text is used at 0:10.");
  await s.click(".toast .link", "Edit my text again");
  await s.sees(box(s), "The sink goes 82 centimetres from the left corner.");
});

check("Review: a held Enter plays once, and does not answer the question it opened", async (s) => {
  await openReview(s, "“Halvorsen”");
  await s.js(`void (document.querySelector("audio").onseeking = () => (window.seeks = (window.seeks ?? 0) + 1))`);
  await s.js(`document.querySelector("#review .card").focus()`);
  await hold(s, "Enter");
  deepStrictEqual(await s.js("window.seeks"), 1);
  await s.js(`[...document.querySelectorAll("#review .btn")].find((b) => b.textContent.startsWith("Discard")).focus()`);
  await hold(s, "Enter");
  ok((await dialog(s)())?.startsWith("Discard this correction?"));
  deepStrictEqual(await sent(s)(), []);
  await s.key("Enter");
  await s.sees(sent(s), ["discard"]);
});

check("Review: while a place is chosen, letters do nothing else, and it is put there once", async (s) => {
  await openReview(s, "“Halvorsen”");
  await s.click("#review .btn", "Choose its place");
  await s.sees(focus(s), "transcript");
  for (const key of ["R", "V", "M", "E"]) await s.key(key);
  await sleep(100);
  deepStrictEqual([await dialog(s)(), await text(s, "#review-what")()], [null, "Choose where it belongs"]);
  await slow(s, "correct", 200);
  await s.key("Enter");
  await s.key("Enter");
  await sleep(500);
  deepStrictEqual([await sent(s)(), await said(s)()], [["place_here"], "Your correction is in its new place"]);
});

check("Review: while a place is chosen and the focus is on the player, letters do nothing", async (s) => {
  await openReview(s, "“Halvorsen”");
  await s.click("#review .btn", "Choose its place");
  await s.sees(focus(s), "transcript");
  await s.js(`document.querySelector(".audiobar [role=slider]").focus()`);
  for (const key of ["V", "R", "G"]) await s.key(key);
  await sleep(100);
  deepStrictEqual([await text(s, "#review-what")(), await dialog(s)()], ["Choose where it belongs", null]);
});

check("Review: other lines while the words are read: the place is one of the new lines", async (s) => {
  await fail(s, "transcript_words", "locked");
  await openReview(s, "“Halvorsen”");
  await sleep(200);
  await fail(s, "transcript_words", null);
  await slow(s, "transcript_words", 300);
  await s.click("#review .btn", "Choose its place");
  await s.js(`mock.job("Kitchen plan")`);
  await s.sees(text(s, "#review-what"), "Choose where it belongs");
  const picked = () => s.js(`[...document.querySelectorAll("#transcript .w.picked")].map((w) => w.textContent).join(" ")`);
  await s.sees(picked, "We order the taps from hal forsen next week.");
});

check("Review: gone on to the next one before the words were there, no place is chosen", async (s) => {
  await fail(s, "transcript_words", "locked");
  await openReview(s, "“Halvorsen”");
  await sleep(200);
  await fail(s, "transcript_words", null);
  await slow(s, "transcript_words", 300);
  await s.click("#review .btn", "Choose its place");
  await s.click("#review .btn", "Next");
  await sleep(500);
  ok((await text(s, "#review-what")())?.startsWith("0:37"));
});

check("Review: another text on its line settles a correction, and Undo brings it back", async (s) => {
  await open(s, "Kitchen plan");
  await s.sees(text(s, ".waits"), /5/);
  await typeOver(s, "The sink goes 82", "The sink goes 84 centimetres from the left corner.");
  await s.sees(text(s, ".waits"), /4/);
  await s.key("Ctrl+Z");
  await s.sees(cursor(s), "Alex: The sink goes 82 centimetres from the left corner.");
  await s.sees(text(s, ".waits"), /5/);
});

check("Review: a name that waits", async (s) => {
  await openReview(s, "Who is Robin?");
  await s.sees(text(s, "#review .buttons"), /Do not ask about Robin again/);
  await s.click("#review .btn", "Dana");
  await s.sees(dialog(s), /^Is Dana Robin\?/);
  await s.key("Enter");
  await s.sees(sent(s), ["give_person"]);
});

// ---- closing and moving --------------------------------------------------------------------------------

/** Settings asks for much that has nothing to do with this. */
const notOfInterest = (s: Screen) => s.js("void (mock.unknown.length = 0)");
const answers = (s: Screen) => () => s.js<string[]>("mock.closing");

check("closing with texts: Enter keeps them and saves the one on screen, and asked again there is one question", async (s) => {
  await open(s, "Supplier call");
  await edit(s, "I will send it", " Today");
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.click("[aria-label=Settings]");
  await s.js(`mock.emit("app:closing")`);
  await s.sees(focus(s), "Cancel");
  await s.js(`mock.emit("app:closing")`);
  await s.sees(answers(s), ["asking", "asking"]);
  await s.key("Enter");
  await s.sees(answers(s), ["asking", "asking", "stay"]);
  // As the question says: Enter saves it now.
  await s.sees(focus(s), "box");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
  // The other one is in another meeting: it opens there.
  await s.js(`mock.emit("app:closing")`);
  await s.sees(dialog(s), /^Close without saving\?.*"Supplier call" at 0:05/);
  await s.key("Enter");
  await s.sees(focus(s), "box");
  await s.key("Enter");
  await s.sees(cursor(s), "Alex: I will send it tomorrow. Today");
  await s.js(`mock.emit("app:closing")`);
  await s.sees(async () => (await answers(s)()).at(-1), "close");
  await notOfInterest(s);
});

check("closing while a text is on its way waits for it, and asks only if it is not saved", async (s) => {
  await open(s, "Exhibition stands");
  await slow(s, "correct", 500);
  await edit(s, "Fine with me.", " Yes");
  await s.key("Enter");
  await s.js(`mock.emit("app:closing")`);
  await sleep(200);
  deepStrictEqual(await dialog(s)(), null);
  await s.sees(answers(s), ["asking", "close"]);
  await fail(s, "correct", "disk full");
  await edit(s, "Yes, loud and clear.", " Very");
  await s.key("Enter");
  await s.js(`mock.emit("app:closing")`);
  await s.sees(dialog(s), /^Close without saving\?.*"Exhibition stands" at 0:04/);
});

check("a question about closing that breaks is no answer, and the next one is asked", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.js(`(() => { const real = window.setTimeout;
    window.setTimeout = (run, ms, ...more) => {
      if (ms !== 2_000) return real(run, ms, ...more);
      window.setTimeout = real;
      throw new Error("broken"); }; })()`);
  await s.js(`mock.emit("app:closing")`);
  await s.sees(answers(s), ["asking", "stay"]);
  await s.sees(async () => s.problems.length, 1);
  s.problems.length = 0;
  await s.js(`mock.emit("app:closing")`);
  await s.sees(dialog(s), /^Close without saving\?/);
});

check("the text of a deleted meeting does not hold up closing", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await open(s, "Supplier call");
  await s.sees(text(s, ".row-top .badge-new"), "unsaved text");
  await open(s, "Exhibition stands");
  await s.click("[aria-label='Delete meeting']");
  await s.click("dialog .confirm");
  await s.sees(() => s.js("mock.unsaved"), false);
});

check("Stop recording can still be asked after the question about closing took its place", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.js(`mock.record(mock.id("Supplier call"))`);
  await sleep(100);
  await s.key("Ctrl+.");
  await s.sees(dialog(s), /^Stop recording\?/);
  await s.js(`mock.emit("app:closing")`);
  await s.sees(dialog(s), /^Close without saving\?/);
  await s.sees(focus(s), "Cancel");
  await s.key("Escape");
  await s.sees(answers(s), ["asking", "stay"]);
  await s.sees(dialog(s), null);
  await s.key("Ctrl+.");
  await s.sees(dialog(s), /^Stop recording\?/);
});

check("while the data folder is moved nothing else can be done", async (s) => {
  await open(s, "Exhibition stands");
  await at(s, "Fine with me.");
  await s.key("Ctrl+,");
  await slow(s, "move_data_root", 800);
  await s.click("button", "Move…");
  await s.click("dialog .confirm");
  await s.sees(dialog(s), /^Moving the data folder/);
  await s.js(`mock.emit("data:move_progress", { done_bytes: 500_000, total_bytes: 2_000_000 })`);
  await s.sees(() => s.js(`document.querySelector("dialog [role=progressbar]").ariaValueNow`), "25");
  for (const key of ["Escape", "Escape", "Ctrl+1", "Ctrl+,", "R", "F1"]) await s.key(key);
  deepStrictEqual(await s.js(`document.querySelectorAll("dialog[open]").length`), 1);
  // Quit in the tray.
  await s.js(`mock.emit("app:closing")`);
  await s.sees(dialog(s), /^Stop moving the data folder\?/);
  await s.sees(focus(s), "Keep moving");
  await s.key("Enter");
  await s.sees(answers(s), ["asking", "stay"]);
  await s.js(`mock.emit("app:closing")`);
  await s.click("dialog .btn", "Quit");
  await s.sees(answers(s), ["asking", "stay", "asking", "close"]);
  await s.sees(dialog(s), /^Everything is in the new folder/);
  await s.sees(focus(s), "Restart now");
  await s.sees(count(s, "restart_app"), 1);
  await s.click("dialog .btn", "Restart now");
  await s.sees(count(s, "restart_app"), 2);
  await notOfInterest(s);
});

check("a move that fails says why, and the user goes on where he was", async (s) => {
  await s.click("[aria-label=Settings]");
  await fail(s, "move_data_root", "D:/Meetings is not empty; choose an empty or new folder");
  await slow(s, "move_data_root", 300);
  await s.click("button", "Move…");
  await s.click("dialog .confirm");
  await s.sees(dialog(s), /^Moving the data folder/);
  await s.sees(said(s), /The data folder was not moved \(D:\/Meetings is not empty; choose an empty or new folder\)\. Nothing changed/);
  await s.sees(focus(s), "Move…");
  await notOfInterest(s);
});

check("a text that is not saved: no move and no update, and both say which one it is", async (s) => {
  await open(s, "Exhibition stands");
  await edit(s, "Fine with me.", " Yes");
  await s.click("[aria-label=Settings]");
  const why = /The text you typed in "Exhibition stands" at 0:47 is not saved yet/;
  await s.click("button", "Check for updates");
  await s.sees(() => s.js(`[...document.querySelectorAll("button")].find((b) => b.textContent.includes("Install and restart"))?.disabled`), true);
  await s.sees(() => s.js(`[...document.querySelectorAll("p.help")].map((p) => p.textContent).join(" ")`), why);
  await s.click("button", "Move…");
  await s.sees(said(s), why);
  deepStrictEqual([await dialog(s)(), await count(s, "move_data_root")()], [null, 0]);
  await s.click(".toast .link", "Open it");
  await s.sees(focus(s), "box");
  await s.key("Enter");
  await s.sees(cursor(s), "Tom: Fine with me. Yes");
  await s.click("[aria-label=Settings]");
  await s.click("button", "Check for updates");
  await s.click("button", "Install and restart");
  await s.sees(count(s, "install_update"), 1);
  await notOfInterest(s);
});
