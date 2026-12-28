// Reading a transcript in pages (`transcript_page`, docs/plans/22, section 5).
// Each page says which run and revision its lines are from. Lines of two
// states never go together: when a page is of another one than the first,
// everything is read again, now in one page, which is always of one state.
// Only the last reading counts, however late the pages of an earlier one
// come. Free of Svelte and Tauri so `bun test` can run it
// (tests/transcriptPages.test.ts).
import type { TranscriptPage } from "./generated/TranscriptPage";
import type { Line, ReadLines } from "./transcript";

/** Enough to fill the window, and quick. */
const FIRST_PAGE = 300;
const PAGE = 2_000;
/** More lines than a transcript has. */
const ALL = 1_000_000;

export interface PageRequest {
  /** Which reading it belongs to. */
  turn: number;
  offset: number;
  limit: number;
}

export interface PageStep {
  /** To show now; null: nothing new. */
  read: ReadLines | null;
  /** The page to ask for next; null: none. */
  next: PageRequest | null;
}

export class TranscriptReader {
  #turn = 0;
  #first: TranscriptPage | null = null;
  #lines: Line[] = [];

  /** The meeting is opened: a short page first, then the rest. */
  open(): PageRequest {
    return this.#start(FIRST_PAGE);
  }

  /** The transcript changed, or may have. */
  again(): PageRequest {
    return this.#start(ALL);
  }

  #start(limit: number): PageRequest {
    this.#first = null;
    this.#lines = [];
    return { turn: ++this.#turn, offset: 0, limit };
  }

  /** Whether an answer to `asked` still counts, also when it is an error. */
  isWanted(asked: PageRequest): boolean {
    return asked.turn === this.#turn;
  }

  /** The page asked for with `asked` is here. */
  take(asked: PageRequest, page: TranscriptPage): PageStep {
    if (!this.isWanted(asked)) return { read: null, next: null };
    const first = (this.#first ??= page);
    const { run_id, rev, total } = page;
    if (asked.limit !== ALL) {
      const isSame = run_id === first.run_id && rev === first.rev && total === first.total;
      const isWhole = page.lines.length === Math.min(asked.limit, total - asked.offset);
      if (!isSame || !isWhole) return { read: null, next: this.again() };
    }
    this.#lines = this.#lines.concat(page.lines);
    const complete = asked.limit === ALL || this.#lines.length >= total;
    // Pages in between are not shown: the list would grow under the user twice.
    const isShown = complete || asked.offset === 0;
    return {
      read: isShown ? { run_id, rev, lines: this.#lines, complete } : null,
      next: complete ? null : { turn: asked.turn, offset: asked.offset + asked.limit, limit: PAGE },
    };
  }
}

/** Where the pages come from and where they go. `M`: the meeting they are of. */
export interface TranscriptSource<M> {
  /** Asked for together with the first page. */
  meeting: () => Promise<M>;
  page: (offset: number, limit: number) => Promise<TranscriptPage>;
  /** `meeting` is null when only more lines of the same reading came in. */
  show: (read: ReadLines, meeting: M | null) => void;
}

/** Reads a transcript whenever it is asked to. Of readings that overlap, only the last one is shown. */
export class TranscriptLoader<M> {
  #reader = new TranscriptReader();
  #newest: Promise<void> | null = null;
  #source: TranscriptSource<M>;

  constructor(source: TranscriptSource<M>) {
    this.#source = source;
  }

  get isReading(): boolean {
    return this.#newest !== null;
  }

  /** `TranscriptReader.open`; done when all lines are shown. */
  open(): Promise<void> {
    return this.#start(this.#reader.open());
  }

  /** `TranscriptReader.again`; done when the lines are shown. */
  again(): Promise<void> {
    return this.#start(this.#reader.again());
  }

  #start(ask: PageRequest): Promise<void> {
    const mine = this.#read(ask).finally(() => {
      if (this.#newest === mine) this.#newest = null;
    });
    this.#newest = mine;
    return mine;
  }

  async #read(ask: PageRequest): Promise<void> {
    const { meeting, page, show } = this.#source;
    let next: PageRequest | null = ask;
    while (next) {
      const asked: PageRequest = next;
      const isWanted = () => this.#reader.isWanted(asked);
      const answers = await Promise.all([
        asked.offset === 0 ? meeting() : null,
        page(asked.offset, asked.limit),
      ]).catch((e: unknown) => {
        if (isWanted()) throw e;
      });
      // Overtaken: done with the reading that did it, so whoever waits for this one finds its lines.
      if (!answers || !isWanted()) return this.#newest ?? undefined;
      const step = this.#reader.take(asked, answers[1]);
      if (step.read) show(step.read, answers[0]);
      next = step.next;
    }
  }
}
