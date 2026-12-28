// Which messages stay when there are too many to show (state.svelte.ts). One
// with a button can be the only way to something, so those without go first,
// and one that waits for the user never goes for another. Free of Svelte and
// Tauri so `bun test` can run it (tests/toasts.test.ts).

export interface Message {
  action?: unknown;
  /** Until it is dismissed: it goes neither by itself nor for others. */
  stays?: boolean;
}

/** At most `most` of them, if those that stay leave the room. The two newest are always shown: one often comes right after another. */
export function kept<T extends Message>(messages: readonly T[], most = 4): T[] {
  const left = [...messages];
  const newest = messages.slice(-2);
  for (const isFirst of [(m: T) => !m.action, () => true]) {
    while (left.length > most) {
      const n = left.findIndex((m) => !newest.includes(m) && !m.stays && isFirst(m));
      if (n < 0) break;
      left.splice(n, 1);
    }
  }
  return left;
}
