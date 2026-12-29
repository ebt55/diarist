// `bun test` (apps/desktop): keys for corrections by hand, and all the times they are none.
import { describe, expect, test } from "bun:test";
import { editKey, isPlainLetter, isReloadKey, type KeyContext } from "../src/lib/editKeys";

type KeyEvent = Parameters<typeof editKey>[0];

const NONE: KeyEvent = {
  key: "",
  code: "",
  keyCode: 0,
  ctrlKey: false,
  shiftKey: false,
  altKey: false,
  metaKey: false,
  repeat: false,
  isComposing: false,
};
const LIST: KeyContext = {
  focus: "transcript",
  overlay: false,
  recording: false,
  line: true,
  opening: false,
};

const list = (key: string, event: Partial<KeyEvent> = {}, ctx: Partial<KeyContext> = {}) =>
  editKey({ ...NONE, key, ...event }, { ...LIST, ...ctx });
const box = (key: string, event: Partial<KeyEvent> = {}, ctx: Partial<KeyContext> = {}) =>
  list(key, event, { focus: "editor", ...ctx });

const ctrl = { ctrlKey: true };
const shift = { shiftKey: true };
const alt = { altKey: true };

describe("on the transcript", () => {
  test("E, S, Shift+J and Ctrl+Z", () => {
    expect(list("e")).toBe("edit");
    expect(list("s")).toBe("split");
    expect(list("J", shift)).toBe("join");
    expect(list("z", ctrl)).toBe("undo");
  });

  test("Caps Lock changes the letter, not the key", () => {
    // With Caps Lock, J types "J" and Shift+J types "j".
    expect(list("J")).toBeNull();
    expect(list("j", shift)).toBe("join");
    expect(list("E")).toBe("edit");
    expect(list("S")).toBe("split");
    // Shift alone does not matter for these two.
    expect(list("E", shift)).toBe("edit");
    expect(list("s", shift)).toBe("split");
    expect(list("Z", ctrl)).toBe("undo");
  });

  test("the keys of before keep their meaning", () => {
    const keys = ["j", "k", "r", "l", "h", "f", "g", "m", "p", ".", " ", "Enter", "Escape", "Delete", "F2", "1", "9"];
    for (const key of [...keys, "ArrowDown", "Home", "PageUp", "ContextMenu"]) expect(list(key)).toBeNull();
    for (const key of ["e", "E", "s", "2", "k", "o", ".", "Delete", "j", "y"]) expect(list(key, ctrl)).toBeNull();
    expect(list("F10", shift)).toBeNull();
    // Redo, and chords with Alt or the Windows key.
    expect(list("Z", { ...ctrl, ...shift })).toBeNull();
    expect(list("z", { ...ctrl, ...alt })).toBeNull();
    expect(list("e", alt)).toBeNull();
    expect(list("e", { metaKey: true })).toBeNull();
  });

  test("a held key counts once, and does not become another one", () => {
    const repeat = { repeat: true };
    expect(list("e", repeat)).toBe("block");
    expect(list("z", { ...ctrl, ...repeat })).toBe("block");
    // With Caps Lock on this is "j": it must not move the cursor.
    expect(list("j", { ...shift, ...repeat })).toBe("block");
    // Moving with a held J still does.
    expect(list("j", repeat)).toBeNull();
  });

  test("nothing without a line, but Undo: with nothing to undo that is said", () => {
    for (const key of ["e", "s"]) expect(list(key, {}, { line: false })).toBeNull();
    expect(list("J", shift, { line: false })).toBeNull();
    expect(list("z", ctrl, { line: false })).toBe("undo");
  });

  test("nothing while composing, recording, or with a menu or dialog open", () => {
    const off: [Partial<KeyEvent>, Partial<KeyContext>][] = [
      [{ isComposing: true }, {}],
      [{ keyCode: 229 }, {}],
      [{}, { recording: true }],
      [{}, { overlay: true }],
    ];
    for (const [event, ctx] of off) {
      expect(list("e", event, ctx)).toBeNull();
      expect(list("s", event, ctx)).toBeNull();
      expect(list("J", { ...shift, ...event }, ctx)).toBeNull();
      expect(list("z", { ...ctrl, ...event }, ctx)).toBeNull();
    }
  });
});

describe("F8", () => {
  test("plays or pauses, also while typing", () => {
    for (const focus of ["transcript", "editor", "field", "meeting", "elsewhere"] as const) {
      expect(list("F8", {}, { focus, line: false })).toBe("play");
      expect(list("F8", { repeat: true }, { focus })).toBe("block");
    }
  });

  test("not with Ctrl or Alt, over a dialog, or while recording", () => {
    for (const mods of [ctrl, alt]) expect(list("F8", mods)).toBeNull();
    expect(list("F8", {}, { overlay: true })).toBeNull();
    expect(list("F8", {}, { recording: true })).toBeNull();
  });
});

describe("elsewhere", () => {
  test("a text field keeps its keys, Ctrl+Z too", () => {
    for (const focus of ["field", "elsewhere"] as const) {
      expect(list("e", {}, { focus })).toBeNull();
      expect(list("J", shift, { focus })).toBeNull();
      expect(list("z", ctrl, { focus })).toBeNull();
    }
  });

  test("beside the list only Undo works", () => {
    expect(list("z", ctrl, { focus: "meeting" })).toBe("undo");
    expect(list("e", {}, { focus: "meeting" })).toBeNull();
    expect(list("s", {}, { focus: "meeting" })).toBeNull();
    expect(list("J", shift, { focus: "meeting" })).toBeNull();
  });
});

describe("in the edit box", () => {
  test("Enter saves and Esc leaves", () => {
    expect(box("Enter")).toBe("save");
    // There are no line breaks in a line.
    expect(box("Enter", shift)).toBe("save");
    expect(box("Escape")).toBe("leave");
  });

  test("an input method keeps Enter and Esc", () => {
    for (const event of [{ isComposing: true }, { keyCode: 229 }]) {
      expect(box("Enter", event)).toBe("text");
      expect(box("Escape", event)).toBe("text");
      expect(box("Process", event)).toBe("text");
    }
  });

  test("everything typed is text, also the keys of the app", () => {
    const keys = ["e", "s", "J", "j", "1", "r", "p", ".", "[", "?", " ", "ArrowUp", "Home", "Delete", "Tab", "F1", "F2"];
    for (const key of keys) expect(box(key)).toBe("text");
    // Without a line as well.
    expect(box("e", {}, { line: false })).toBe("text");
  });

  test("Ctrl keys a text field has are its own", () => {
    for (const key of ["a", "c", "v", "x", "y", "z", "Delete", "Backspace", "ArrowLeft", "Home", "Control"]) {
      expect(box(key, ctrl)).toBe("text");
    }
    expect(box("Z", { ...ctrl, ...shift })).toBe("text");
    expect(box("F10", shift)).toBe("text");
  });

  // Ctrl with the C key gives "с" where the keyboard types Cyrillic, and so on.
  const LAYOUTS: Record<string, string> = {
    Russian: "KeyA ф KeyC с KeyV м KeyX ч KeyY н KeyZ я",
    Greek: "KeyA α KeyC ψ KeyV ω KeyX χ KeyY υ KeyZ ζ",
    Hebrew: "KeyA ש KeyC ב KeyV ה KeyX ס KeyY ט KeyZ ז",
    Arabic: "KeyA ش KeyC ؤ KeyV ر KeyX ء KeyY غ KeyZ ئ",
    Thai: "KeyA ฟ KeyC แ KeyV อ KeyX ป KeyY ั KeyZ ผ",
  };
  for (const [name, row] of Object.entries(LAYOUTS)) {
    test(`they work on a ${name} keyboard, and Ctrl+Z on the list as well`, () => {
      const keys = row.split(" ");
      for (let n = 0; n < keys.length; n += 2) expect(box(keys[n + 1]!, { ...ctrl, code: keys[n] })).toBe("text");
      const z = keys.at(-1)!;
      expect(list(z, { ...ctrl, code: "KeyZ" })).toBe("undo");
      expect(list(z, { ...ctrl, ...shift, code: "KeyZ" })).toBeNull();
      expect(list(z, { ...ctrl, code: "KeyZ", repeat: true })).toBe("block");
      // The others stay with the app, whatever they type.
      expect(box("к", { ...ctrl, code: "KeyR" })).toBe("block");
    });
  }

  test("on a French or German keyboard the letter counts, not where it is", () => {
    expect(list("z", { ...ctrl, code: "KeyW" })).toBe("undo");
    expect(list("w", { ...ctrl, code: "KeyZ" })).toBeNull();
    expect(list("z", { ...ctrl, code: "KeyY" })).toBe("undo");
    expect(list("y", { ...ctrl, code: "KeyZ" })).toBeNull();
    expect(box("q", { ...ctrl, code: "KeyA" })).toBe("block");
    // A Latin letter with an accent is itself.
    expect(box("ä", { ...ctrl, code: "KeyA" })).toBe("block");
    // Dvorak has "." on the E key: it still stops a recording.
    expect(box(".", { ...ctrl, code: "KeyE" })).toBeNull();
  });

  test("the others do nothing: they would leave the line or reload the window", () => {
    for (const key of ["e", "k", "f", "o", "r", "R", "p", "1", "2", ","]) expect(box(key, ctrl)).toBe("block");
    for (const key of ["F3", "F5", "F7"]) expect(box(key)).toBe("block");
    expect(box("F5", ctrl)).toBe("block");
  });

  test("but Ctrl+. still stops a recording of another meeting", () => {
    expect(box(".", ctrl)).toBeNull();
    expect(box(".", { ...ctrl, ...shift })).toBe("block");
    expect(box(".", { ...ctrl, isComposing: true })).toBe("text");
  });

  test("AltGr is Ctrl and Alt, and types a character", () => {
    expect(box("@", { ...ctrl, ...alt })).toBe("text");
    expect(box("\u20ac", { ...ctrl, ...alt })).toBe("text");
  });

  test("a held key repeats, but not Enter and Esc", () => {
    const repeat = { repeat: true };
    expect(box("a", repeat)).toBe("text");
    expect(box("Backspace", repeat)).toBe("text");
    expect(box("Enter", repeat)).toBe("block");
    expect(box("Escape", repeat)).toBe("block");
  });

  test("the E that opened it is not typed while it is still down", () => {
    expect(box("e", { repeat: true }, { opening: true })).toBe("block");
    expect(box("e", {}, { opening: true })).toBe("text");
  });

  test("a dialog on top takes the keys", () => {
    expect(box("Enter", {}, { overlay: true })).toBeNull();
    expect(box("a", {}, { overlay: true })).toBeNull();
  });
});

test("while a place is chosen, letters are nobody's shortcut", () => {
  const plain = (key: string, event: Partial<KeyEvent> = {}) => isPlainLetter({ ...NONE, key, ...event });
  for (const key of ["r", "R", "v", "m", "ф", "é"]) expect(plain(key)).toBe(true);
  for (const key of ["1", "?", "Enter", "ArrowLeft", "F1", " "]) expect(plain(key)).toBe(false);
  expect(plain("k", ctrl)).toBe(false);
});

test("what reloads the page, whatever is held down with it and on any keyboard", () => {
  const is = (key: string, over: Partial<KeyEvent> = {}) => isReloadKey({ ...NONE, key, ...over });
  for (const over of [{}, { ctrlKey: true }, { shiftKey: true }, { altKey: true }]) expect(is("F5", over)).toBe(true);
  for (const over of [{}, { shiftKey: true }, { repeat: true }]) expect(is("r", { ctrlKey: true, ...over })).toBe(true);
  // Caps Lock, and a Cyrillic layout.
  expect(is("R", { ctrlKey: true })).toBe(true);
  expect(is("\u043a", { ctrlKey: true, code: "KeyR" })).toBe(true);
  // A plain R renames or records, AltGr with R types a character.
  expect(is("r")).toBe(false);
  expect(is("\u00ae", { ctrlKey: true, altKey: true, code: "KeyR" })).toBe(false);
  expect(is("e", { ctrlKey: true, code: "KeyD" })).toBe(false);
});
