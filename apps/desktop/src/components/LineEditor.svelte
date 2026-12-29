<script lang="ts" module>
  import type { KeyFocus } from "../lib/editKeys";
  import type { SpeakerId } from "../lib/generated/SpeakerId";
  import type { Word } from "../lib/generated/Word";
  import type { Line } from "../lib/transcript";

  /** What the user can do with a line; the meeting view does it. */
  export interface LineActions {
    /** Whether the key was one for corrections (editKeys.ts). It is dealt with then. */
    key: (e: KeyboardEvent, focus: KeyFocus) => boolean;
    edit: (line: Line) => void;
    /** Opens the dialog. */
    move: (line: Line) => void;
    moveTo: (line: Line, speaker: SpeakerId) => void;
    /** Opens the dialog, with the cut before `word` if there is one. */
    split: (line: Line, word: Word | null) => void;
    join: (line: Line) => void;
    restore: (line: Line) => void;
    // In the edit box:
    type: (text: string) => void;
    save: (over?: boolean) => void;
    leave: () => void;
    startOver: () => void;
    play: () => void;
  }
</script>

<script lang="ts">
  // The edit box of a line (docs/plans/22, section 8), in the place of its
  // words. What it holds is kept outside the list (drafts.svelte.ts). Its keys
  // are handled where they pass, at the list (Transcript.svelte).
  import { SAVE_OVER, START_OVER, draftNote } from "../lib/correctionText";
  import { readDraft, type Draft } from "../lib/lineDraft";
  import type { Player } from "../lib/player.svelte";
  import Icon from "./Icon.svelte";

  interface Props {
    draft: Draft;
    /** What came of the last save. */
    note: string | null;
    player: Player;
    actions: LineActions;
  }
  let { draft, note, player, actions }: Props = $props();

  const differs = $derived(draft.now !== null && readDraft(draft).changed);
  const isSaving = $derived(draft.save !== null);
  let box: HTMLTextAreaElement | undefined = $state();
  /** Most saves are done before there is anything to read. */
  let isSlow = $state(false);
  $effect(() => {
    if (!isSaving) return;
    const t = setTimeout(() => (isSlow = true), 400);
    return () => {
      clearTimeout(t);
      isSlow = false;
    };
  });
</script>

<div class="line-edit" role="group" aria-label="Edit this line">
  {#if differs}
    <p class="now"><span class="label">The line now reads:</span> <span class="text">{draft.now}</span></p>
  {/if}
  <textarea
    bind:this={box}
    rows="1"
    spellcheck="false"
    aria-label="Text of the line"
    aria-describedby="line-edit-note"
    readonly={isSaving}
    value={draft.text}
    oninput={(e) => actions.type(e.currentTarget.value)}
  ></textarea>
  <!-- A click on a button leaves the focus, and the place in the text, where they are. -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="foot" onmousedown={(e) => e.preventDefault()}>
    <button
      type="button"
      class="btn btn-icon"
      disabled={!player.ready}
      title={player.playing ? "Pause (F8)" : "Play from this line (F8)"}
      aria-label={player.playing ? "Pause" : "Play from this line"}
      onclick={actions.play}><Icon name={player.playing ? "pause" : "play"} size={14} /></button
    >
    <span id="line-edit-note" class="note" class:strong={note !== null || differs} role="status"
      >{isSlow ? "Saving…" : (note ?? draftNote(draft) ?? "Enter saves, Esc leaves.")}</span
    >
    {#if draft.back && !differs}
      <button
        type="button"
        class="btn"
        disabled={isSaving}
        onclick={() => {
          actions.startOver();
          // The button goes, and the text is what is worked on.
          box?.focus();
        }}>{START_OVER}</button
      >
    {/if}
    <button type="button" class="btn" onclick={actions.leave} title="Leave the line as it is (Esc)">Cancel</button>
    <!-- One button for both, and not `disabled` while saving: the focus would be gone. So the second click of a
      double-click on Save could be one on the other: it does nothing. -->
    <button
      type="button"
      class="btn btn-primary"
      aria-disabled={isSaving}
      title={differs ? undefined : "Save (Enter)"}
      onclick={(e) => e.detail <= 1 && actions.save(differs)}>{differs ? SAVE_OVER : "Save"}</button
    >
  </div>
</div>

<style>
  .line-edit {
    display: grid;
    gap: 6px;
    padding: 1px 0 4px;
  }
  textarea {
    width: 100%;
    min-height: 31px;
    max-height: 40vh;
    padding: 4px 7px;
    /* As long as its text, like the line itself. */
    field-sizing: content;
    border: 1px solid var(--focus);
    border-radius: var(--radius);
    outline: 1px solid transparent;
    background: var(--bg);
    line-height: 1.5;
    resize: none;
    overflow-wrap: anywhere;
  }
  textarea:focus {
    outline-color: var(--focus);
  }
  textarea:read-only {
    color: var(--fg-muted);
  }
  .now {
    margin: 0;
    padding: 4px 8px;
    border-left: 3px solid var(--warning-border);
    background: var(--warning-bg);
  }
  .label {
    color: var(--warning-fg);
    font-weight: 600;
  }
  .foot {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
    justify-content: flex-end;
  }
  .foot .btn {
    padding: 3px 10px;
    font-size: 13px;
  }
  .foot .btn-icon {
    padding: 4px 6px;
  }
  .note {
    flex: 1 1 200px;
    color: var(--fg-muted);
    font-size: 12px;
  }
  .note.strong {
    color: var(--fg);
  }
</style>
