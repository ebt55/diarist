<script lang="ts" module>
  import type { SpeakerView } from "../lib/generated/SpeakerView";
  import type { Word } from "../lib/generated/Word";
  import type { Line } from "../lib/transcript";

  export type LineRequest =
    | { kind: "move"; line: Line; speakers: SpeakerView[] }
    /** `cut`: the word the second part begins with, never the first. */
    | { kind: "split"; line: Line; speakers: SpeakerView[]; words: readonly Word[]; cut: number };
</script>

<script lang="ts">
  // Who said a line, or its second part (docs/plans/22, section 8): one
  // dialog for a speaker who is there and for a new one, because a split and
  // its move are one correction. Enter does it, Esc closes.
  import { onMount } from "svelte";
  import { formatClock } from "../lib/format";
  import type { Correction } from "../lib/generated/Correction";
  import type { SpeakerId } from "../lib/generated/SpeakerId";
  import { lineChange, speakerOfKey } from "../lib/lineDialog";

  interface Props {
    request: LineRequest;
    /** How many of the speakers have a number key, as on the list. */
    numbered: number;
    ondo: (change: Correction) => void;
    onclose: () => void;
  }
  let { request, numbered, ondo, onclose }: Props = $props();

  // The dialog is made anew for every request.
  // svelte-ignore state_referenced_locally
  const { kind, line, speakers } = request;
  // svelte-ignore state_referenced_locally
  const words = request.kind === "split" ? request.words : [];
  // svelte-ignore state_referenced_locally
  let cut = $state(request.kind === "split" ? request.cut : 0);
  const isNow = (s: SpeakerView) => s.id === line.speaker_id;
  let who = $state<SpeakerId | "new">(
    kind === "split" ? line.speaker_id : (speakers.find((s) => !isNow(s))?.id ?? "new"),
  );
  let name = $state("");
  const namesake = $derived(
    who === "new" ? speakers.find((s) => s.name.toLowerCase() === name.trim().toLowerCase()) : undefined,
  );

  let dialog: HTMLDialogElement | undefined = $state();
  let wordsEl: HTMLElement | undefined = $state();

  onMount(() => {
    dialog?.showModal();
    dialog?.querySelector<HTMLInputElement>("input[type=radio]:checked")?.focus();
  });
  $effect(() => {
    void cut;
    wordsEl?.querySelector(".cut")?.scrollIntoView({ block: "nearest" });
  });

  function onkeydown(e: KeyboardEvent) {
    // None of them is for the page behind.
    e.stopPropagation();
    if (e.ctrlKey || e.altKey || e.metaKey) return;
    if (e.target instanceof HTMLInputElement && e.target.type === "text") return;
    const s = speakerOfKey(speakers, numbered, e.key);
    if (s && !(kind === "move" && isNow(s))) {
      who = s.id;
      dialog?.querySelector<HTMLInputElement>(`#who-${s.id}`)?.focus();
    } else if (kind === "split" && ["ArrowLeft", "ArrowRight", "Home", "End"].includes(e.key)) {
      const to = { ArrowLeft: cut - 1, ArrowRight: cut + 1, Home: 1, End: words.length - 1 }[e.key]!;
      cut = Math.max(1, Math.min(words.length - 1, to));
    } else return;
    e.preventDefault();
  }

  function onsubmit(e: SubmitEvent) {
    e.preventDefault();
    ondo(lineChange(line, who, name, words[cut]));
    onclose();
  }
</script>

<dialog
  bind:this={dialog}
  class="modal line-dialog"
  aria-labelledby="line-dialog-title"
  {onkeydown}
  oncancel={(e) => {
    e.preventDefault();
    onclose();
  }}
>
  <form {onsubmit}>
    <h2 id="line-dialog-title">{kind === "move" ? "Move to another speaker" : "Split this line"}</h2>
    {#if kind === "move"}
      <p class="quote"><span class="mono at">{formatClock(line.start_ms)}</span> {line.text}</p>
    {:else}
      <p class="hint"><kbd>←</kbd> <kbd>→</kbd> or a click choose where the second part begins.</p>
      <p class="quote words" bind:this={wordsEl}>
        {#each words as w, n (w.id)}{n > 0 ? (w.sep ?? " ") : ""}{#if n === cut}<span class="cut" aria-hidden="true"></span>{/if}<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions --><span
            class="word"
            class:second={n >= cut}
            class:first={n === 0}
            onclick={() => (cut = Math.max(1, n))}>{w.text}</span
          >{/each}
      </p>
      <p class="sr-only" role="status">The second part begins with “{words[cut]?.text}”.</p>
    {/if}

    <fieldset>
      <legend>{kind === "move" ? "This line is by" : "The second part is by"}</legend>
      <div class="people">
        {#each speakers as s, n (s.id)}
          <label class:off={kind === "move" && isNow(s)}>
            <input id="who-{s.id}" type="radio" name="who" value={s.id} bind:group={who} disabled={kind === "move" && isNow(s)} />
            <span class="dot" style="background: {s.color}"></span>
            <span class="name">{s.name}{isNow(s) ? (kind === "move" ? " (now)" : " (same speaker)") : ""}</span>
            {#if n < numbered && n < 9}<kbd>{n + 1}</kbd>{/if}
          </label>
        {/each}
        <label>
          <input type="radio" name="who" value="new" bind:group={who} />
          <span class="dot new"></span>
          <span class="name">New speaker</span>
        </label>
        <input
          type="text"
          class="new-name"
          aria-label="Name of the new speaker"
          placeholder="Name (may be left empty)"
          maxlength="80"
          spellcheck="false"
          bind:value={name}
          onfocus={() => (who = "new")}
        />
        {#if namesake}
          <p class="namesake">There is already somebody called {namesake.name}. Choose that name above, or go on to add another one.</p>
        {/if}
      </div>
    </fieldset>

    <div class="buttons">
      <button type="button" class="btn" onclick={onclose}>Cancel</button>
      <button type="submit" class="btn btn-primary">{kind === "move" ? "Move" : "Split"}</button>
    </div>
  </form>
</dialog>

<style>
  .line-dialog {
    width: min(520px, calc(100vw - 48px));
    max-width: none;
    padding: 18px 20px 16px;
    border: 1px solid var(--border-strong);
    border-radius: 10px;
    background: var(--bg-raised);
    color: var(--fg);
    box-shadow: var(--shadow);
  }
  .line-dialog::backdrop {
    background: rgb(0 0 0 / 0.35);
  }
  h2 {
    margin: 0 0 8px;
    font-size: 16px;
  }
  .hint {
    margin: 0 0 6px;
    color: var(--fg-muted);
    font-size: 12px;
  }
  .quote {
    max-height: 132px;
    margin: 0 0 14px;
    padding: 8px 10px;
    overflow-y: auto;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg);
    line-height: 1.6;
    overflow-wrap: anywhere;
  }
  .at {
    margin-right: 4px;
    color: var(--fg-muted);
    font-size: 12px;
  }
  .word {
    border-radius: 3px;
    cursor: pointer;
  }
  .word:hover:not(.first) {
    text-decoration: underline;
  }
  .word.second {
    color: var(--accent);
  }
  .word.first {
    cursor: default;
  }
  .cut {
    display: inline-block;
    width: 3px;
    height: 1.25em;
    margin: 0 4px 0 1px;
    border-radius: 2px;
    background: var(--accent);
    vertical-align: text-bottom;
  }
  fieldset {
    margin: 0 0 16px;
    padding: 0;
    border: 0;
  }
  legend {
    margin-bottom: 4px;
    padding: 0;
    color: var(--fg-muted);
    font-size: 12px;
    font-weight: 600;
  }
  .people {
    display: grid;
    gap: 1px;
    max-height: 260px;
    overflow-y: auto;
  }
  label {
    display: flex;
    gap: 8px;
    align-items: center;
    padding: 4px 6px;
    border-radius: 4px;
  }
  label:hover:not(.off) {
    background: var(--bg-hover-soft);
  }
  label:has(input:checked) {
    background: var(--bg-selected);
  }
  label.off {
    color: var(--fg-faint);
  }
  label input {
    margin: 0;
  }
  .dot {
    flex: none;
    width: 10px;
    height: 10px;
    border-radius: 50%;
  }
  .dot.new {
    border: 1px dashed var(--border-strong);
  }
  .name {
    flex: 1;
    overflow-wrap: anywhere;
  }
  .new-name {
    margin: 2px 6px 4px 45px;
  }
  .namesake {
    margin: 0 6px 4px 45px;
    color: var(--fg-muted);
    font-size: 12px;
  }
  .buttons {
    display: flex;
    gap: 8px;
    justify-content: flex-end;
  }
</style>
