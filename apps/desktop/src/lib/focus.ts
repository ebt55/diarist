// Where the focus goes when a command is answered. The button it was given
// with may be gone by then, and a page without a focus takes letters for
// shortcuts; but a user who has gone on to something else, an edit box for
// example, keeps it. Free of Svelte and Tauri so `bun test` can run it
// (tests/focus.test.ts).

type Page = Pick<Document, "activeElement" | "body">;

/** Nothing has the focus. */
export function isUnfocused(page: Page = document): boolean {
  return page.activeElement === null || page.activeElement === page.body;
}

/**
 * Asked when a command is given; the function it returns, when the answer is
 * there: whether the focus may be moved, because it is on nothing or still
 * where it was. `area`: anywhere in it counts as where it was.
 */
export function focusMark(area?: string, page: Page = document): () => boolean {
  const from = page.activeElement;
  return () => {
    const now = page.activeElement;
    return isUnfocused(page) || now === from || (area !== undefined && !!now?.closest(area));
  };
}
