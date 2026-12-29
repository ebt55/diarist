// `bun test` (apps/desktop): an answer moves the focus only where the user has not gone on.
import { expect, test } from "bun:test";
import { focusMark, isUnfocused } from "../src/lib/focus";

/** An element in `area`. */
const el = (area = "") => ({ closest: (selector: string) => (selector === area ? {} : null) }) as unknown as Element;

function page() {
  const body = el() as HTMLElement;
  return { body, activeElement: body as Element | null };
}

test("still on the button, or on nothing because that is gone", () => {
  const [p, button] = [page(), el()];
  p.activeElement = button;
  const mayMove = focusMark(undefined, p);
  expect(mayMove()).toBe(true);
  for (const nothing of [p.body, null]) {
    p.activeElement = nothing;
    expect([isUnfocused(p), mayMove()]).toEqual([true, true]);
  }
});

test("not from what the user has gone on to", () => {
  const p = page();
  p.activeElement = el();
  const mayMove = focusMark(undefined, p);
  p.activeElement = el();
  expect(mayMove()).toBe(false);
});

test("anywhere in the panel it was given in", () => {
  const p = page();
  p.activeElement = el("#review");
  const mayMove = focusMark("#review", p);
  p.activeElement = el("#review");
  expect(mayMove()).toBe(true);
  p.activeElement = el("#transcript");
  expect(mayMove()).toBe(false);
});
