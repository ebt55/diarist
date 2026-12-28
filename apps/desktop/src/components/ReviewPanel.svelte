<script lang="ts">
  // Review (docs/plans/22, section 7), above the transcript: one thing at a
  // time, with the transcript at its place below. What waits and which one is
  // shown is in review.svelte.ts, what is said about it in reviewText.ts.
  import { tick } from "svelte";
  import { formatClock } from "../lib/format";
  import type { SpeakerView } from "../lib/generated/SpeakerView";
  import { lineNear } from "../lib/lineCursor";
  import { readsThen, spotOf } from "../lib/placing";
  import type { Player } from "../lib/player.svelte";
  import { decisionsFor, heardAt, type Decision } from "../lib/review";
  import type { ReviewState } from "../lib/review.svelte";
  import { isPlainLetter } from "../lib/editKeys";
  import {
    PLACE_KEYS,
    chosenText,
    decisionText,
    didText,
    dismissText,
    nameText,
    placeText,
    readingsOf,
    waitingText,
    whyText,
    type Reading,
  } from "../lib/reviewText";
  import type { Shown } from "../lib/transcript";
  import Icon from "./Icon.svelte";

  interface Props {
    review: ReviewState;
    shown: Shown;
    roots: SpeakerView[];
    player: Player;
    ondecide: (decision: Decision) => void;
    /** The person of the current name is this speaker; null: nobody here. */
    ongive: (to: SpeakerView | null) => void;
  }
  let { review, shown, roots, player, ondecide, ongive }: Props = $props();

  let card: HTMLElement | undefined = $state();

  const current = $derived(review.current);
  const number = $derived(current ? review.waiting.indexOf(current) : -1);
  const heard = $derived(current && heardAt(current));
  const placing = $derived(review.placing);
  const placeWords = $derived(placing ? shown.words.get(placing.target.line) : undefined);
  const canPut = $derived(placing !== null && spotOf(placing.target, placeWords, placing.mode) !== null);

  /** Whoever speaks at that time now comes first, then those without a name. */
  const speakers = $derived.by(() => {
    if (!current?.name) return [];
    const now = heard && lineNear(shown.lines, heard)?.speaker_id;
    const rank = (s: SpeakerView) => (s.id === now ? 0 : s.display_name === null ? 1 : 2);
    const all = roots.map((s) => ({ speaker: s, isNow: s.id === now }));
    return all.sort((a, b) => rank(a.speaker) - rank(b.speaker));
  });

  /** The focus goes to what is shown now, so it is read out and Tab goes on from it. */
  export function focus() {
    void tick().then(() => card?.focus());
  }

  // Another one is shown, also when a job or an undo did it: the focus in the card stays in it.
  $effect.pre(() => {
    void current?.key;
    if (card?.contains(document.activeElement)) focus();
  });

  function step(dir: 1 | -1) {
    review.step(dir);
    // At either end its button is off, and cannot keep the focus.
    if (number === 0 || number === review.waiting.length - 1) focus();
  }

  /** The second click of a double-click would decide the next one, whose buttons are in the same place. */
  function once(decide: () => void) {
    return (e: MouseEvent) => {
      if (e.detail <= 1) decide();
    };
  }

  function play() {
    if (!heard) return;
    player.seek(heard.start_ms);
    player.play();
  }

  function onkeydown(e: KeyboardEvent) {
    if (e.ctrlKey || e.altKey || e.metaKey) return;
    if (e.key === "Escape") {
      if (placing) review.stopPlacing();
      else review.close();
    } else if (e.target instanceof HTMLSelectElement) {
      // Its own: letters and arrows choose in it.
      e.stopPropagation();
      return;
    } else if (["ArrowDown", "j", "ArrowUp", "k"].includes(e.key) && !placing) {
      review.step(e.key === "ArrowDown" || e.key === "j" ? 1 : -1);
    } else if (e.key === "Enter" && e.target === card) {
      if (!e.repeat) play();
    } else if (!placing || !isPlainLetter(e)) return;
    e.preventDefault();
    e.stopPropagation();
  }
</script>

{#snippet reading(r: Reading)}
  <dt>{r.label}</dt>
  <dd>
    <span class="around">{r.before}</span>
    {#if r.text === null}<span class="cut" aria-label="here"></span>{:else}<span class="said">{r.text || "(deleted)"}</span>{/if}
    <span class="around">{r.after}</span>
  </dd>
{/snippet}

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<section id="review" class="review" aria-label="Review" {onkeydown}>
  <header>
    <h2>Review</h2>
    {#if current}
      <select
        aria-label="Go to"
        value={current.key}
        onchange={(e) => review.goTo(e.currentTarget.value)}
      >
        {#each review.waiting as w, n (w.key)}
          <option value={w.key}>{n + 1} of {review.waiting.length} · {waitingText(w)}</option>
        {/each}
      </select>
      <button type="button" class="btn" disabled={number <= 0} onclick={() => step(-1)} title="Previous (↑)">Previous</button>
      <button
        type="button"
        class="btn"
        disabled={number >= review.waiting.length - 1}
        onclick={() => step(1)}
        title="Next (↓)">Next</button
      >
    {/if}
    <button type="button" class="btn btn-icon close" onclick={() => review.close()} title="Close (Esc)" aria-label="Close Review">
      <Icon name="close" />
    </button>
  </header>

  {#key current?.key}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="card" bind:this={card} tabindex="-1" role="group" aria-labelledby="review-what" aria-describedby="review-why">
      <div class="says">
        {#if !current}
          <p id="review-what" class="what">Nothing is left to review.</p>
        {:else if placing}
          <p id="review-what" class="what">Choose where it belongs</p>
          <p id="review-why">{placeText(placing.item, placing.mode)}</p>
          <p class="keys">{PLACE_KEYS[placing.mode.what]}</p>
          <dl>
            {#if placing.mode.what === "words" && placeWords}
              {@const mine = placing.item.mine ?? ""}
              {@const then = readsThen(placing.target, placeWords, mine)}
              {@render reading({ label: "Then it reads", before: then.before, text: mine, after: then.after })}
            {:else}
              {#each readingsOf(placing.item).slice(0, 1) as r (r.label)}{@render reading(r)}{/each}
            {/if}
          </dl>
        {:else}
          {@const { did, why } = current.name
            ? nameText(current.name)
            : { did: didText(current.item), why: whyText(current.item) }}
          <p id="review-what" class="what">
            {#if heard}<span class="mono at">{formatClock(heard.start_ms)}</span>{/if}
            {#if current.item?.speakers.length}<span class="who">{current.item.speakers.join(", ")}</span>{/if}
            {did}
          </p>
          <p id="review-why">{why}</p>
          {#if current.item}
            <dl>
              {#each readingsOf(current.item) as r (r.label)}{@render reading(r)}{/each}
            </dl>
          {/if}
        {/if}
      </div>

      {#if current}
        <div class="buttons">
          {#if placing}
            <button type="button" class="btn btn-primary" disabled={!canPut || review.isBusy} onclick={() => review.put()}>Put it here</button>
            <button type="button" class="btn" onclick={() => review.stopPlacing()}>Cancel</button>
          {:else if current.name}
            <span class="give">{current.name.name} is</span>
            {#each speakers as { speaker, isNow } (speaker.id)}
              <button type="button" class="btn" disabled={review.isBusy} onclick={once(() => ongive(speaker))}>
                <span class="dot" style="background: {speaker.color}"></span>{speaker.name}{isNow ? " (speaks here)" : ""}
              </button>
            {/each}
            <button type="button" class="btn" disabled={review.isBusy} onclick={once(() => ongive(null))}>{dismissText(current.name.name)}</button>
          {:else}
            {#each decisionsFor(current.item) as d (d)}
              <button type="button" class="btn" disabled={review.isBusy} onclick={once(() => ondecide(d))}>{decisionText(d, current.item)}</button>
            {/each}
          {/if}
          {#if heard}
            <button
              type="button"
              class="btn play"
              disabled={!player.ready}
              onclick={play}
              title="Play from {formatClock(heard.start_ms)} (Enter)"
            >
              <Icon name="play" size={13} />Play
            </button>
          {/if}
        </div>
      {/if}
    </div>
  {/key}
  <p class="sr-only" role="status">
    {#if placing}{chosenText(placing.target, placeWords ?? [])}{:else if current}{number + 1} of {review.waiting.length}{/if}
  </p>
</section>

<style>
  .review {
    display: flex;
    flex: 0 1 auto;
    flex-direction: column;
    min-height: 0;
    max-height: 50%;
    margin: 0 14px 8px;
    border: 1px solid var(--accent-border);
    border-radius: var(--radius);
    background: var(--bg-raised);
  }
  header {
    display: flex;
    flex: none;
    gap: 6px;
    align-items: center;
    padding: 6px 6px 6px 12px;
    border-bottom: 1px solid var(--border);
  }
  h2 {
    margin: 0 4px 0 0;
    font-size: 14px;
  }
  select {
    flex: 1 1 0;
    min-width: 0;
    padding: 3px 6px;
    font-size: 13px;
    text-overflow: ellipsis;
  }
  header .btn {
    padding: 3px 9px;
    font-size: 13px;
  }
  header .close {
    margin-left: auto;
    padding: 5px;
  }
  .card {
    display: flex;
    flex-direction: column;
    min-height: 0;
    padding: 8px 12px 10px;
    outline: none;
  }
  /* In a small window the text scrolls; the buttons stay. */
  .says {
    min-height: 0;
    overflow-y: auto;
  }
  .card:focus-visible {
    box-shadow: inset 0 0 0 2px var(--focus);
  }
  p {
    margin: 0;
    color: var(--fg-muted);
  }
  .what {
    color: var(--fg);
    font-weight: 600;
  }
  .at {
    margin-right: 2px;
    color: var(--fg-muted);
    font-size: 12px;
    font-weight: 400;
  }
  .who::after {
    content: " ·";
    color: var(--fg-muted);
  }
  .keys {
    font-size: 12px;
  }
  dl {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 2px 12px;
    margin: 6px 0 0;
  }
  dt {
    color: var(--fg-muted);
    font-size: 12px;
    line-height: 21px;
  }
  dd {
    margin: 0;
    overflow-wrap: anywhere;
  }
  .around {
    color: var(--fg-muted);
  }
  .said {
    font-weight: 600;
  }
  .cut {
    display: inline-block;
    width: 3px;
    height: 1.2em;
    border-radius: 2px;
    background: var(--accent);
    vertical-align: text-bottom;
  }
  .buttons {
    display: flex;
    flex: none;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
    margin-top: 10px;
  }
  .buttons .btn {
    padding: 3px 10px;
    font-size: 13px;
  }
  .play {
    margin-left: auto;
  }
  .give {
    font-weight: 600;
  }
  .dot {
    width: 9px;
    height: 9px;
    border-radius: 50%;
  }
</style>
