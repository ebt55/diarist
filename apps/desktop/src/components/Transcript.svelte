<script lang="ts">
  import { tick, untrack } from "svelte";
  import { VList, type VListHandle } from "virtua/svelte";
  import { api, errorText } from "../lib/api";
  import { formatClock } from "../lib/format";
  import { STILL_LOADING } from "../lib/correctionText";
  import { isPlainLetter } from "../lib/editKeys";
  import { isUnfocused } from "../lib/focus";
  import type { SegmentId } from "../lib/generated/SegmentId";
  import type { SpeakerId } from "../lib/generated/SpeakerId";
  import type { SpeakerView } from "../lib/generated/SpeakerView";
  import type { TranscriptWords } from "../lib/generated/TranscriptWords";
  import type { Word } from "../lib/generated/Word";
  import { cursorAfter, joinsWith, lineNear, playingLine } from "../lib/lineCursor";
  import { splitWord } from "../lib/lineDialog";
  import type { Draft } from "../lib/lineDraft";
  import type { Player } from "../lib/player.svelte";
  import { gapTarget, keyTarget, lineTarget, wordsTarget, type Target } from "../lib/placing";
  import type { ReviewState } from "../lib/review.svelte";
  import { playheadFrom, speakerLine, type JumpDir } from "../lib/speakerJump";
  import { app, isTyping } from "../lib/state.svelte";
  import type { Line, Shown } from "../lib/transcript";
  import Icon, { type IconName } from "./Icon.svelte";
  import LineEditor, { type LineActions } from "./LineEditor.svelte";
  import Menu, { type MenuItem } from "./Menu.svelte";

  interface Props {
    shown: Shown;
    roots: SpeakerView[];
    player: Player;
    /** The text in the edit box, if one is open, and what came of saving it. */
    draft: Draft | null;
    note: string | null;
    actions: LineActions;
    /** Which lines have something to look at, and the place the user is choosing. */
    review: ReviewState;
    /** The words of the lines `from` up to, not including, `to`. */
    onwords: (from: number, to: number, words: TranscriptWords) => void;
    onrename: (speaker: SpeakerId, anchor: SegmentId) => void;
  }
  let { shown, roots, player, draft, note, actions, review, onwords, onrename }: Props = $props();

  // Words come in while scrolling: the lines stay the same list then.
  const lines = $derived(shown.lines);
  const words = $derived(shown.words);

  let vlist: VListHandle | undefined = $state();
  /** The line the cursor is on; null: it was not put anywhere yet, and shows on the first one. */
  let cursor = $state<SegmentId | null>(null);
  /** The line under the mouse. */
  let hovered = $state<SegmentId | null>(null);
  let flashId = $state<SegmentId | null>(null);
  let menu = $state.raw<{ items: MenuItem[]; x: number; y: number; label: string } | null>(null);
  let follow = $state(true);
  let lastUserScroll = 0;
  let loadTimer: ReturnType<typeof setTimeout> | undefined;

  const cursorIndex = $derived(cursor === null ? 0 : lines.findIndex((l) => l.id === cursor));
  const cursorSeg = $derived(lines[cursorIndex]);
  const long = $derived((lines[lines.length - 1]?.end_ms ?? 0) >= 3_600_000);

  /** The number of the line under the playhead. */
  const activeIndex = $derived(playingLine(lines, player.currentMs));

  /** The word that was clicked last. Words typed at an end of a line all have the same time. */
  let clicked = $state.raw<Word["id"] | null>(null);
  const activeWord = $derived.by((): Word | null => {
    const seg = lines[activeIndex];
    const ws = seg ? words.get(seg.id) : undefined;
    if (!ws) return null;
    const t = player.currentMs;
    let hit: Word | null = null;
    for (const w of ws) {
      if (w.start_ms <= t) hit = w;
      else break;
    }
    if (!hit || t >= hit.end_ms + 250) return null;
    const at = hit.start_ms;
    return ws.find((w) => w.id === clicked && w.start_ms === at) ?? hit;
  });
  const activeWordId = $derived(activeWord?.id ?? null);

  // Other lines (opened, edited, a new transcript): the cursor stays with its
  // line, and the lines on screen need their words.
  let linesBefore: readonly Line[] = [];
  $effect(() => {
    const now = lines;
    untrack(() => {
      if (cursor !== null) cursor = cursorAfter(linesBefore, now, cursor);
      linesBefore = now;
      scheduleWords(0);
    });
  });

  // ---- The edit box ----------------------------------------------------------

  const boxLine = $derived(draft?.line);
  // Its row stays while it is scrolled away, with the focus in it.
  const boxIndex = $derived(boxLine == null ? -1 : lines.findIndex((l) => l.id === boxLine));
  type Place = [from: number, to: number];

  /**
   * Puts the focus into the edit box, at `place` or the end of the text. A row
   * that is new in the list cannot take it before the list has measured it.
   */
  export function focusBox(place?: Place, tries = 30) {
    const el = document.querySelector<HTMLTextAreaElement>(`#seg-${boxLine} .line-edit textarea`);
    el?.focus();
    if (el && el === document.activeElement) el.setSelectionRange(...(place ?? [el.value.length, el.value.length]));
    else if (tries > 0) requestAnimationFrame(() => focusBox(place, tries - 1));
  }

  // It keeps the focus, and the place in the text, when its line is another
  // row now (a finished job), and gives the focus to the list when it closes.
  // Keys typed on would be commands.
  let had: { row: Element | null; place: Place } | null = null;
  $effect.pre(() => {
    void [boxLine, lines];
    const focused = document.activeElement?.closest(".line-edit");
    const el = focused?.querySelector("textarea");
    had = focused && el ? { row: focused.closest(".seg"), place: [el.selectionStart, el.selectionEnd] } : null;
  });
  let wasOpen = false;
  $effect(() => {
    void [boxLine, lines];
    const isClosed = wasOpen && boxIndex < 0;
    wasOpen = boxIndex >= 0;
    if (isClosed) {
      if (had || isUnfocused()) focus();
    } else if (had && had.row?.id !== `seg-${boxLine}`) focusBox(had.place);
  });

  // Follow the playhead unless the user scrolled or moved the pointer over the
  // transcript in the last 3 s (so a row being aimed at stays put), edits, or
  // chooses a place.
  $effect(() => {
    const i = activeIndex;
    if (i < 0 || !player.playing || !follow || !vlist || draft || placing) return;
    if (performance.now() - lastUserScroll < 3000) return;
    const top = vlist.getScrollOffset();
    const bottom = top + vlist.getViewportSize();
    const y = vlist.getItemOffset(i);
    if (y < top || y + vlist.getItemSize(i) > bottom) {
      vlist.scrollToIndex(i, { align: "center" });
    }
  });

  // ---- Choosing where a waiting correction goes ---------------------------------

  const placing = $derived(review.placing);
  /** For a join: the line that would be joined to the chosen one. */
  const joined = $derived.by(() => {
    if (placing?.item.kind !== "join") return null;
    return lines[joinsWith(lines, lines.findIndex((l) => l.id === placing.target.line))]?.id ?? null;
  });
  const isPlaceable = (seg: Line) => seg.channel === placing?.item.channel;

  $effect(() => {
    const id = placing?.target.line;
    if (id !== undefined) untrack(() => select(id));
  });

  /** The word a selection with the mouse began with. */
  let dragFrom: number | null = null;

  function onPlacePointer(e: PointerEvent, seg: Line, isDown: boolean) {
    // The mouse in an open edit box is the box's.
    if (!placing || !isPlaceable(seg) || draft?.line === seg.id) return;
    if (isDown ? e.button !== 0 : !(e.buttons & 1) || placing.target.line !== seg.id) return;
    const { what } = placing.mode;
    const el = (e.target as HTMLElement).closest<HTMLElement>("[data-n], [data-gap]");
    const word = el?.dataset.n === undefined ? null : Number(el.dataset.n);
    let to: Target | null = null;
    if (isDown) {
      // Not a selection of text, and the keys go on from here.
      e.preventDefault();
      dragFrom = word;
      if (el?.dataset.gap !== undefined) to = gapTarget(seg.id, Number(el.dataset.gap));
      else if (word !== null && what !== "line") to = wordsTarget(seg.id, word, word);
      else if (what === "line" || placing.target.line !== seg.id) to = lineTarget(seg.id);
    } else if (word !== null && what === "words") {
      dragFrom ??= word;
      to = wordsTarget(seg.id, dragFrom, word);
    }
    if (to) review.choose(to);
    if (isDown) focus();
  }

  /** Whether the key was one for choosing a place. */
  function placeKey(e: KeyboardEvent): boolean {
    if (!placing || e.ctrlKey || e.altKey || e.metaKey) return false;
    const { target, mode } = placing;
    if (e.key === "Escape" || e.key === "Enter") {
      if (e.repeat) return true;
      if (e.key === "Escape") review.stopPlacing();
      else void review.put();
      return true;
    }
    const by = { ArrowDown: 1, j: 1, ArrowUp: -1, k: -1, PageDown: 10, PageUp: -10 }[e.key];
    if (by === undefined) {
      const to = keyTarget(target, e.key, e.shiftKey, words.get(target.line)?.length ?? 0, mode);
      if (to) review.choose(to);
      return to !== null || isPlainLetter(e);
    }
    const own = lines.filter(isPlaceable);
    const n = own.findIndex((l) => l.id === target.line) + by;
    const line = own[Math.max(0, Math.min(own.length - 1, n))];
    lastUserScroll = performance.now();
    if (line && line.id !== target.line) review.choose(lineTarget(line.id));
    return true;
  }

  function scheduleWords(delay = 80) {
    clearTimeout(loadTimer);
    loadTimer = setTimeout(() => void loadVisibleWords(), delay);
  }

  async function loadVisibleWords() {
    if (!vlist || lines.length === 0) return;
    const off = vlist.getScrollOffset();
    const a = Math.max(0, vlist.findItemIndex(off) - 8);
    const b = Math.min(lines.length, vlist.findItemIndex(off + vlist.getViewportSize()) + 9);
    if (lines.slice(a, b).every((l) => words.has(l.id))) return;
    const asked = lines;
    try {
      const read = await api.transcriptWords(shown.meetingId, a, b);
      // Other lines came meanwhile, and asked for their own words.
      if (asked === lines) onwords(a, b, read);
    } catch (e) {
      void api.log("warn", `transcript_words failed: ${errorText(e)}`);
    }
  }

  export function focus() {
    document.getElementById("transcript")?.focus();
  }

  /**
   * Scrolls to a search hit, puts the cursor on it and flashes it. If its line
   * is gone since the search (joined, a new transcript), the one at its time.
   */
  export function reveal(id: SegmentId, ms: number) {
    const seg = lines.find((l) => l.id === id) ?? lineNear(lines, { start_ms: ms, end_ms: ms, channel: null });
    if (!seg) return;
    cursor = seg.id;
    lastUserScroll = performance.now();
    vlist?.scrollToIndex(lines.indexOf(seg), { align: "center" });
    flashId = seg.id;
    setTimeout(() => {
      if (flashId === seg.id) flashId = null;
    }, 1600);
    scheduleWords(30);
  }

  /** Puts the cursor on a line and brings it into view. */
  export function select(id: SegmentId) {
    const i = lines.findIndex((l) => l.id === id);
    if (i < 0) return;
    cursor = id;
    void tick().then(() => vlist?.scrollToIndex(i, { align: "nearest" }));
  }

  /**
   * Moves the cursor to `speaker`'s next (`dir` 1) or previous line and
   * seeks there (H and L, the speaker menu). It starts at the cursor line,
   * or with `fromPlayhead` at the playhead once it has moved from 0:00.
   */
  export function jumpSpeaker(speaker: SpeakerId, name: string, dir: JumpDir, fromPlayhead = false) {
    if (lines.length === 0) return;
    const atPlayhead = fromPlayhead && (player.playing || player.currentMs > 0);
    const from = atPlayhead ? playheadFrom(lines, player.currentMs, dir) : cursorIndex;
    const i = speakerLine(lines, from, speaker, dir);
    const seg = lines[i];
    if (!seg) {
      const loading = dir === 1 && !shown.complete;
      app.toast("info", loading ? STILL_LOADING : `No more lines from ${name}`);
      return;
    }
    cursor = seg.id;
    lastUserScroll = performance.now();
    vlist?.scrollToIndex(i, { align: "nearest" });
    flashId = seg.id;
    setTimeout(() => {
      if (flashId === seg.id) flashId = null;
    }, 1600);
    seekTo(seg.start_ms);
    scheduleWords(30);
  }

  /** The line of the cursor, for a key. */
  export function current(): Line | null {
    return cursorSeg ?? null;
  }

  /** The word under the playhead, if it is in this line. */
  export function playheadWord(line: Line): Word | null {
    return activeWord?.segment_id === line.id ? activeWord : null;
  }

  function moveCursor(i: number) {
    if (lines.length === 0) return;
    const to = Math.max(0, Math.min(lines.length - 1, i));
    cursor = lines[to]?.id ?? null;
    lastUserScroll = performance.now();
    vlist?.scrollToIndex(to, { align: "nearest" });
  }

  function seekTo(ms: number) {
    if (player.durationMs > 0 && ms > player.durationMs) {
      app.toast("info", `The audio ends at ${formatClock(player.durationMs)}; this point is past its end.`);
    }
    player.seek(ms);
  }

  function openMenu(seg: Line, word: Word | null, x: number, y: number) {
    const before = splitWord(words.get(seg.id), word);
    const items: MenuItem[] = [
      { kind: "item", label: "Edit text", hint: "E", run: () => actions.edit(seg) },
      {
        kind: "item",
        label: before ? `Split before "${before.text}"…` : "Split…",
        hint: "S",
        run: () => actions.split(seg, before),
      },
      { kind: "item", label: "Join with the next line", hint: "Shift J", run: () => actions.join(seg) },
    ];
    if (seg.corrected) items.push({ kind: "item", label: "Restore original text", run: () => actions.restore(seg) });
    const mark = review.marks.get(seg.id);
    if (mark) items.push({ kind: "item", label: "Open in Review", hint: "V", run: () => review.open(mark) });
    items.push({ kind: "header", label: "Move to" });
    roots.forEach((sp, k) =>
      items.push({
        kind: "item",
        label: sp.name,
        color: sp.color,
        hint: k < 9 ? String(k + 1) : undefined,
        disabled: sp.id === seg.speaker_id,
        run: () => actions.moveTo(seg, sp.id),
      }),
    );
    items.push({ kind: "item", label: "Move to another speaker…", hint: "0", run: () => actions.move(seg) });
    items.push(
      { kind: "separator" },
      { kind: "item", label: `Rename ${seg.speaker_name}…`, hint: "R", run: () => onrename(seg.speaker_id, seg.id) },
      {
        kind: "item",
        label: `Next line by ${seg.speaker_name}`,
        hint: "L",
        run: () => jumpSpeaker(seg.speaker_id, seg.speaker_name, 1),
      },
      {
        kind: "item",
        label: `Previous line by ${seg.speaker_name}`,
        hint: "H",
        run: () => jumpSpeaker(seg.speaker_id, seg.speaker_name, -1),
      },
      {
        kind: "item",
        label: "Play from here",
        hint: "Enter",
        disabled: !player.ready,
        run: () => {
          seekTo(word?.start_ms ?? seg.start_ms);
          player.play();
        },
      },
      {
        kind: "item",
        label: "Copy text",
        run: () =>
          void navigator.clipboard
            .writeText(`[${formatClock(seg.start_ms, true)}] ${seg.speaker_name}: ${seg.text}`)
            .then(() => app.toast("info", "Copied the text of the line")),
      },
    );
    menu = { items, x, y, label: "Line actions" };
  }

  function wordFromEvent(e: Event, seg: Line): Word | null {
    const el = (e.target as HTMLElement).closest<HTMLElement>("[data-w]");
    const id = el ? Number(el.dataset.w) : NaN;
    return words.get(seg.id)?.find((w) => w.id === id) ?? null;
  }

  function onRowClick(e: MouseEvent, seg: Line) {
    if (placing) return;
    cursor = seg.id;
    if (!window.getSelection()?.isCollapsed) return;
    const w = wordFromEvent(e, seg);
    if (w) {
      clicked = w.id;
      seekTo(w.start_ms);
    } else if (!words.get(seg.id)?.length) {
      // Plain text, its words not loaded yet: play from the segment's start.
      seekTo(seg.start_ms);
      if (!words.has(seg.id)) scheduleWords(0);
    }
  }

  function onRowContext(e: MouseEvent, seg: Line) {
    e.preventDefault();
    if (placing) return;
    cursor = seg.id;
    openMenu(seg, wordFromEvent(e, seg), e.clientX, e.clientY);
  }

  function onkeydown(e: KeyboardEvent) {
    if ((e.target as HTMLElement).closest(".line-edit")) {
      // Of the buttons below the text only Esc is ours, and no key of theirs is the page's.
      if (isTyping(e) || e.key === "Escape") actions.key(e, "editor");
      else if (!e.ctrlKey) e.stopPropagation();
      return;
    }
    if (placing) {
      if (!placeKey(e)) return;
      e.preventDefault();
      e.stopPropagation();
      return;
    }
    if (actions.key(e, "transcript")) return;
    if (e.ctrlKey || e.altKey || e.metaKey) return;
    const seg = cursorSeg;
    const k = e.key;
    if (k === "ArrowDown" || k === "j") moveCursor(cursorIndex + 1);
    else if (k === "ArrowUp" || k === "k") moveCursor(cursorIndex - 1);
    else if (k === "PageDown") moveCursor(cursorIndex + 10);
    else if (k === "PageUp") moveCursor(cursorIndex - 10);
    else if (k === "Home") moveCursor(0);
    else if (k === "End") moveCursor(lines.length - 1);
    else if (k === "Enter" && seg) {
      // Held down it would start the line over and over.
      if (!e.repeat) {
        seekTo(seg.start_ms);
        player.play();
      }
    } else if ((k === "r" || k === "R") && seg) onrename(seg.speaker_id, seg.id);
    else if ((k === "l" || k === "L") && seg) jumpSpeaker(seg.speaker_id, seg.speaker_name, 1);
    else if ((k === "h" || k === "H") && seg) jumpSpeaker(seg.speaker_id, seg.speaker_name, -1);
    else if (/^[1-9]$/.test(k) && seg) {
      const sp = roots[Number(k) - 1];
      if (sp && sp.id !== seg.speaker_id && !e.repeat) actions.moveTo(seg, sp.id);
    } else if (k === "0" && seg) {
      if (!e.repeat) actions.move(seg);
    } else if ((k === "ContextMenu" || (k === "F10" && e.shiftKey)) && seg) {
      const row = document.getElementById(`seg-${seg.id}`)?.getBoundingClientRect();
      openMenu(seg, playheadWord(seg), (row?.left ?? 200) + 80, (row?.top ?? 200) + 20);
    } else if (k === "f" || k === "F") {
      follow = !follow;
      app.toast("info", follow ? "Transcript follows playback" : "Transcript stays put during playback");
    } else return;
    e.preventDefault();
  }

  // Exposed for MeetingView's "." (jump to playhead).
  export function revealPlayhead() {
    if (activeIndex >= 0) {
      lastUserScroll = 0;
      moveCursor(activeIndex);
    }
  }

  /** Meeting time of the first visible segment (to come back to after a reload). */
  export function anchorMs(): number | null {
    if (!vlist || lines.length === 0) return null;
    return lines[vlist.findItemIndex(vlist.getScrollOffset())]?.start_ms ?? null;
  }

  /** Scrolls to the segment at meeting time `to`, or to the end. A cursor that was put on a line stays there. */
  export function scrollTo(to: number | "end") {
    if (lines.length === 0) return;
    let i = to === "end" ? lines.length - 1 : lines.findIndex((l) => l.end_ms > to);
    if (i < 0) i = lines.length - 1;
    cursor ??= lines[i]?.id ?? null;
    lastUserScroll = performance.now();
    void tick().then(() =>
      requestAnimationFrame(() => {
        vlist?.scrollToIndex(i, { align: to === "end" ? "end" : "start" });
        scheduleWords(30);
      }),
    );
  }

  interface Tool {
    icon: IconName;
    word: string;
    label: string;
    key: string;
    run: (seg: Line) => void;
  }
  /** The buttons at a line, as in its menu. */
  const TOOLS: Tool[] = [
    { icon: "edit", word: "Edit", label: "Edit", key: "E", run: (seg) => actions.edit(seg) },
    { icon: "move", word: "Move", label: "Move to another speaker", key: "0, or at once with 1 to 9", run: (seg) => actions.move(seg) },
    { icon: "split", word: "Split", label: "Split", key: "S", run: (seg) => actions.split(seg, playheadWord(seg)) },
    { icon: "join", word: "Join", label: "Join with the next line", key: "Shift+J", run: (seg) => actions.join(seg) },
  ];
</script>

<!-- What is between two words: a spot to choose, where there is text to put there. -->
{#snippet gap(n: number, sep: string, t: Target | null)}<span
    class:gap={placing?.mode.gaps}
    class:here={t && t.from === n && t.to === n}
    class:picked={t && placing?.mode.what === "words" && t.from < n && n < t.to}
    data-gap={placing?.mode.gaps ? n : undefined}>{n > 0 ? sep : ""}</span
  >{/snippet}

<div class="transcript-wrap">
  {#if lines.length === 0}
    <p class="empty">No transcript yet.</p>
  {:else}
    <VList
      id="transcript"
      class="transcript"
      role="listbox"
      tabindex={0}
      aria-label="Transcript"
      aria-activedescendant={cursorSeg ? `seg-${cursorSeg.id}` : undefined}
      data={lines}
      getKey={(l) => l.id}
      keepMounted={boxIndex < 0 ? undefined : [boxIndex]}
      bind:this={vlist}
      onscroll={() => scheduleWords()}
      onwheel={() => (lastUserScroll = performance.now())}
      onpointermove={() => (lastUserScroll = performance.now())}
      onfocusin={(e: FocusEvent) => {
        const list = e.currentTarget as HTMLElement;
        if ((e.target as HTMLElement).closest(".line-edit")) return;
        // Rows and timestamps are not tab stops; keep focus on the listbox.
        if (e.target !== list) list.focus({ preventScroll: true });
        // Bring the cursor into view only when focus arrives from outside by
        // keyboard. A click on a row focuses the row and then the list: scrolling
        // to the old cursor between mousedown and mouseup would lose that click.
        else if (!list.contains(e.relatedTarget as Node | null) && list.matches(":focus-visible")) {
          vlist?.scrollToIndex(cursorIndex, { align: "nearest" });
        }
      }}
      {onkeydown}
    >
      {#snippet children(seg: Line, i: number)}
        {@const ws = words.get(seg.id)}
        {@const edited = draft?.line === seg.id ? draft : null}
        {@const mark = review.marks.get(seg.id)}
        <div
          id="seg-{seg.id}"
          class="seg"
          class:cursor={seg.id === cursorSeg?.id}
          class:playing={i === activeIndex}
          class:flash={seg.id === flashId}
          class:edited={edited !== null}
          class:placing={placing !== null}
          class:off={placing !== null && !isPlaceable(seg)}
          class:chosen={placing?.mode.what === "line" && (seg.id === placing.target.line || seg.id === joined)}
          style="--spk: {seg.speaker_color}"
          role="option"
          tabindex="-1"
          aria-selected={seg.id === cursorSeg?.id}
          aria-disabled={placing !== null && !isPlaceable(seg)}
          onpointerdown={(e) => onPlacePointer(e, seg, true)}
          onpointermove={(e) => onPlacePointer(e, seg, false)}
          onclick={(e) => onRowClick(e, seg)}
          oncontextmenu={(e) => onRowContext(e, seg)}
          onpointerenter={() => (hovered = seg.id)}
          onpointerleave={() => (hovered = null)}
          onkeydown={() => {}}
        >
          <button
            type="button"
            class="ts mono"
            tabindex="-1"
            title="Move the playhead to {formatClock(seg.start_ms, true)}"
            onclick={(e) => {
              e.stopPropagation();
              if (!placing) cursor = seg.id;
              seekTo(seg.start_ms);
            }}>{formatClock(seg.start_ms, long)}</button
          >
          <div class="body">
            <span class="chip spk" class:review={seg.needs_review} title={seg.needs_review ? "Check who this is" : undefined}>{seg.speaker_name}{#if seg.needs_review}<span class="sr-only">, check who this is</span>{/if}</span>
            {#if edited}
              <!-- Clicks in the box do not go to the line. -->
              <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
              <div class="box" onclick={(e) => e.stopPropagation()} oncontextmenu={(e) => e.stopPropagation()}>
                <LineEditor draft={edited} {note} {player} {actions} />
              </div>
            {:else}<span class="text"
                >{#if ws?.length && placing && placing.mode.what !== "line" && isPlaceable(seg)}{@const t =
                    placing.target.line === seg.id ? placing.target : null}{#each ws as w, n (w.id)}{@render gap(n, w.sep ?? " ", t)}<span
                      class="w"
                      class:picked={t && n >= t.from && n < t.to}
                      class:cut={t && n === t.from && placing.mode.what === "cut"}
                      data-n={n}>{w.text}</span
                    >{/each}{@render gap(ws.length, "", t)}{:else if ws?.length}{#each ws as w, n (w.id)}{n > 0 ? (w.sep ?? " ") : ""}<span
                      class="w"
                      class:now={w.id === activeWordId}
                      data-w={w.id}>{w.text}</span
                    >{/each}{:else}{seg.text}{/if}</span
              >{#if mark && !placing}<button
                  type="button"
                  class="mark"
                  tabindex="-1"
                  title="Your correction here should be looked at (opens Review)"
                  onclick={(e) => {
                    e.stopPropagation();
                    review.open(mark);
                  }}>to review</button
                >{/if}{/if}
          </div>
          {#if !edited && !placing && (seg.id === cursorSeg?.id || seg.id === hovered)}
            <!-- Beside the text, in a column that is always free: nothing moves when they show. -->
            <div class="tools">
              {#each TOOLS as t (t.icon)}
                <button
                  type="button"
                  tabindex="-1"
                  aria-label={t.label}
                  title="{t.label} ({t.key})"
                  onclick={(e) => {
                    e.stopPropagation();
                    cursor = seg.id;
                    t.run(seg);
                  }}><span class="word">{t.word}</span><span class="icon"><Icon name={t.icon} /></span></button
                >
              {/each}
              <button
                type="button"
                tabindex="-1"
                aria-label="More"
                title="More (Shift+F10)"
                onclick={(e) => {
                  e.stopPropagation();
                  cursor = seg.id;
                  const r = e.currentTarget.getBoundingClientRect();
                  openMenu(seg, playheadWord(seg), r.left, r.bottom + 2);
                }}><Icon name="more" /></button
              >
            </div>
          {/if}
        </div>
      {/snippet}
    </VList>
  {/if}
</div>

{#if menu}
  <Menu items={menu.items} x={menu.x} y={menu.y} label={menu.label} onclose={() => (menu = null)} />
{/if}

<style>
  .transcript-wrap {
    --tools-width: 180px;
    position: relative;
    flex: 1;
    /* Some lines stay in view beside Review, also in the smallest window. */
    min-height: 84px;
  }
  .transcript-wrap :global(.transcript) {
    padding: 6px 0 24px;
    outline: none;
  }
  .transcript-wrap :global(.transcript:focus-visible) {
    outline: none;
  }
  .empty {
    margin: 24px;
    color: var(--fg-muted);
  }
  .seg {
    display: grid;
    grid-template-columns: auto 1fr var(--tools-width);
    gap: 10px;
    margin: 0 10px 0 8px;
    padding: 4px 8px 4px 6px;
    border-left: 3px solid var(--spk);
    border-radius: 0 4px 4px 0;
    line-height: 1.5;
  }
  .seg:hover {
    background: var(--bg-hover-soft);
  }
  .seg.edited {
    background: var(--bg-hover-soft);
  }
  .seg.playing {
    background: var(--bg-playing);
  }
  .seg.cursor {
    box-shadow: inset 0 0 0 1px var(--border-strong);
  }
  :global(.transcript:focus-visible) .seg.cursor {
    box-shadow: inset 0 0 0 2px var(--focus);
  }
  .seg.flash {
    animation: flash 1.6s ease-out;
  }
  @keyframes flash {
    0%,
    30% {
      background: var(--mark-bg);
    }
  }
  .ts {
    align-self: start;
    padding: 1px 2px;
    border: 0;
    background: none;
    color: var(--fg-muted);
    font-size: 12px;
    line-height: 21px;
    cursor: pointer;
  }
  .ts:hover {
    color: var(--accent);
    text-decoration: underline;
  }
  .body {
    min-width: 0;
  }
  .spk {
    margin-right: 6px;
    border-color: color-mix(in srgb, var(--spk) 55%, transparent);
    background: color-mix(in srgb, var(--spk) 16%, transparent);
    font-weight: 600;
    vertical-align: 1px;
  }
  .spk.review::after {
    content: "";
    display: inline-block;
    width: 6px;
    height: 6px;
    margin-left: 5px;
    border-radius: 50%;
    background: var(--warning-fg);
    vertical-align: 1px;
  }
  .text {
    overflow-wrap: anywhere;
  }
  .mark {
    margin-left: 8px;
    padding: 0 5px;
    border: 0;
    background: none;
    color: var(--warning-fg);
    font-size: 12px;
    text-decoration: underline dotted;
    text-underline-offset: 3px;
    cursor: pointer;
  }
  .mark:hover {
    text-decoration-style: solid;
  }
  /* Choosing a place: the mouse selects words here, not text. */
  .seg.placing {
    cursor: pointer;
    user-select: none;
  }
  .seg.off {
    cursor: default;
    opacity: 0.4;
  }
  .seg.off:hover {
    background: none;
  }
  .seg.chosen {
    background: var(--bg-selected);
  }
  .picked:not(.cut) {
    border-radius: 0;
    background: var(--word-now-bg);
    color: var(--word-now-fg);
    box-shadow: none;
  }
  .w.cut {
    margin-left: -3px;
    border-left: 3px solid var(--accent);
    border-radius: 0;
  }
  /* Wider to hit than it looks. */
  .gap {
    position: relative;
    margin: 0 -3px;
    padding: 0 3px;
    white-space: pre-wrap;
  }
  .gap:hover {
    box-shadow: inset 0 -2px var(--accent-border);
  }
  /* Not over the letters beside it. */
  .gap.picked {
    background-clip: content-box;
    box-shadow: none;
  }
  .gap.here {
    box-shadow: none;
  }
  .gap.here::after {
    content: "";
    position: absolute;
    inset: 0 calc(50% - 1.5px);
    border-radius: 2px;
    background: var(--accent);
  }
  .tools {
    display: flex;
    gap: 1px;
    align-self: start;
    justify-content: flex-end;
    /* No higher than one line of text. */
    height: 21px;
  }
  .tools button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 24px;
    height: 24px;
    margin-top: -1px;
    padding: 0 5px;
    border: 0;
    border-radius: 4px;
    background: none;
    color: var(--fg-muted);
    font-size: 13px;
  }
  .tools .icon {
    display: none;
  }
  .tools button:hover {
    background: var(--bg-hover);
    color: var(--accent);
  }
  /* A small window: icons, and the text keeps most of the width. */
  @container meeting (max-width: 620px) {
    .transcript-wrap {
      --tools-width: 108px;
    }
    .tools button {
      min-width: 0;
      padding: 0 2px;
    }
    .tools .word {
      display: none;
    }
    .tools .icon {
      display: inline-flex;
    }
  }
  .w {
    border-radius: 3px;
    cursor: pointer;
  }
  .w:hover {
    text-decoration: underline;
    text-decoration-color: var(--fg-faint);
  }
  .w.now {
    background: var(--word-now-bg);
    color: var(--word-now-fg);
    box-shadow: 0 0 0 1px var(--word-now-bg);
  }
</style>
