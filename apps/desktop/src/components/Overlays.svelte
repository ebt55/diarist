<script lang="ts">
  // Toasts (with the crash notice and the recommended-downloads notice at
  // the bottom of their stack, clear of the page header), the confirm dialog,
  // the shortcut sheet and the drop overlay.
  import { tick } from "svelte";
  import { isUnfocused } from "../lib/focus";
  import { app, type Toast } from "../lib/state.svelte";
  import CrashNotice from "./CrashNotice.svelte";
  import DownloadsNotice from "./DownloadsNotice.svelte";
  import Icon from "./Icon.svelte";

  let dialog: HTMLDialogElement | undefined = $state();
  let help: HTMLDialogElement | undefined = $state();

  $effect(() => {
    if (!dialog) return;
    const req = app.confirmRequest;
    // Answered elsewhere (a second Ctrl+Alt+R confirms "Stop recording?").
    if (!req) return dialog.close();
    if (!dialog.open) dialog.showModal();
    // Also when it takes the place of another question.
    dialog.querySelector<HTMLElement>(req.cancelFirst ? ".cancel" : ".confirm")?.focus();
  });
  $effect(() => {
    if (!help) return;
    if (app.helpOpen && !help.open) help.showModal();
    if (!app.helpOpen && help.open) help.close();
  });

  /** The message goes once its button has done what it says. */
  function press(t: Toast) {
    if (t.action?.run() !== false) dismiss(t);
  }

  /** The button that had the focus goes with it: then the list has it. */
  function dismiss(t: Toast) {
    app.dismiss(t.id);
    void tick().then(() => {
      for (const id of ["transcript", "meeting-list"]) if (isUnfocused()) document.getElementById(id)?.focus();
    });
  }

  /** With the mouse, the focus stays where the user works. */
  const keepFocus = (e: MouseEvent) => e.preventDefault();

  const SHORTCUTS: [string, [string, string][]][] = [
    [
      "Anywhere",
      [
        ["Ctrl K", "Search transcripts"],
        ["Ctrl O", "Import audio or video"],
        ["R", "Start a recording"],
        ["Ctrl Alt R", "Record from any app; again: asks to stop"],
        ["Ctrl 1 / Ctrl 2", "Focus meeting list / transcript"],
        ["Ctrl ,", "Settings"],
        ["Ctrl Shift D", "Diagnostics"],
        ["Ctrl R", "Refresh the current view"],
        ["? or F1", "This sheet"],
        ["Esc", "Close menu, dialog or page"],
      ],
    ],
    [
      "Library",
      [
        ["↑ ↓  Home End", "Move in the list"],
        ["Enter", "Open meeting or search hit"],
        ["Delete", "Delete meeting"],
        ["Shift F10", "Meeting menu (open, pin, delete)"],
        ["/", "Back to search"],
      ],
    ],
    [
      "Playback",
      [
        ["Space", "Play or pause"],
        ["F8", "Play or pause, also while typing in a line"],
        ["← →", "Skip 5 s (Shift: 15 s)"],
        ["[ ]", "Slower / faster"],
        ["M", "Channels: mix, mic, system"],
        [".", "Jump to the playhead"],
      ],
    ],
    [
      "Meeting",
      [
        ["↑ ↓", "Move between lines"],
        ["Enter", "Play from the line"],
        ["R", "Rename the line's speaker"],
        ["L / H", "Next / previous line by the same speaker"],
        ["Shift F10", "Line menu"],
        ["G", "Go to the speaker legend (L / H there jump to that speaker)"],
        ["F2", "Edit the title"],
        ["P", "Pin or unpin the audio"],
        ["F", "Follow playback on or off"],
        ["Ctrl E", "Export"],
        ["Ctrl Delete", "Delete meeting"],
      ],
    ],
    [
      "Corrections",
      [
        ["E", "Edit the text of the line (Enter saves, Esc leaves)"],
        ["1 – 9", "Move the line to speaker N"],
        ["0", "Move the line to another speaker, also a new one"],
        ["S", "Split the line, from the playhead on if it is there"],
        ["Shift J", "Join the line with the next one"],
        ["Ctrl Z", "Undo the last correction"],
        ["V", "Review: what a new transcript left open"],
      ],
    ],
    [
      "Recording",
      [
        ["Ctrl .", "Stop recording (asks first; Enter confirms)"],
        ["↑ ↓", "Move between live lines"],
        ["R", "Rename the line's speaker"],
        ["End", "Follow the live text again"],
        ["N", "Echo banner: turn echo handling off for this recording"],
        ["Ctrl 2", "Focus the live transcript"],
      ],
    ],
  ];
</script>

<div class="toasts" aria-live="polite">
  {#each app.toasts as t (t.id)}
    <div class="toast {t.kind}" role={t.kind === "error" ? "alert" : "status"}>
      <span class="msg">{t.message}</span>
      {#if t.action}
        <button type="button" class="link" onmousedown={keepFocus} onclick={() => press(t)}>{t.action.label}</button>
      {/if}
      <button type="button" class="x" aria-label="Dismiss" onmousedown={keepFocus} onclick={() => dismiss(t)}>
        <Icon name="close" size={14} />
      </button>
    </div>
  {/each}
  <CrashNotice />
  <DownloadsNotice />
</div>

<dialog
  bind:this={dialog}
  class="modal"
  aria-labelledby="confirm-title"
  aria-describedby="confirm-text"
  oncancel={(e) => {
    e.preventDefault();
    dialog?.close();
    app.confirmRequest?.resolve(false);
  }}
  onkeydown={(e) => {
    // Enter confirms, unless a button other than the confirm one has the focus.
    if (e.key !== "Enter" || e.defaultPrevented || !app.confirmRequest) return;
    if (e.target instanceof HTMLButtonElement && !e.target.classList.contains("confirm")) return;
    e.preventDefault();
    const req = app.confirmRequest;
    dialog?.close();
    req.resolve(true);
  }}
>
  {#if app.confirmRequest}
    {@const req = app.confirmRequest}
    <h2 id="confirm-title">{req.title}</h2>
    <p id="confirm-text">{req.message}</p>
    <div class="buttons">
      <button
        type="button"
        class="btn cancel"
        onclick={() => {
          dialog?.close();
          req.resolve(false);
        }}>{req.cancelLabel ?? "Cancel"}</button
      >
      <button
        type="button"
        class="btn confirm {req.danger ? 'btn-danger' : 'btn-primary'}"
        onclick={() => {
          dialog?.close();
          req.resolve(true);
        }}>{req.confirmLabel}</button
      >
    </div>
  {/if}
</dialog>

<dialog
  bind:this={help}
  class="modal help"
  aria-label="Keyboard shortcuts"
  oncancel={(e) => {
    e.preventDefault();
    app.helpOpen = false;
  }}
  onclose={() => (app.helpOpen = false)}
>
  <div class="help-head">
    <h2>Keyboard shortcuts</h2>
    <button type="button" class="btn btn-icon" aria-label="Close" onclick={() => (app.helpOpen = false)}>
      <Icon name="close" />
    </button>
  </div>
  <div class="help-grid">
    {#each SHORTCUTS as [group, rows] (group)}
      <section>
        <h3>{group}</h3>
        <dl>
          {#each rows as [keys, what] (keys)}
            <dt><kbd>{keys}</kbd></dt>
            <dd>{what}</dd>
          {/each}
        </dl>
      </section>
    {/each}
  </div>
</dialog>

{#if app.dragging}
  <div class="drop" aria-hidden="true">
    <div class="drop-box">
      <Icon name="import" size={28} />
      <strong>Drop to import</strong>
      <span>Audio or video files become new meetings</span>
    </div>
  </div>
{/if}

<style>
  .toasts {
    position: fixed;
    right: 16px;
    bottom: 72px;
    z-index: 60;
    display: flex;
    flex-direction: column;
    gap: 8px;
    align-items: flex-end;
    pointer-events: none;
  }
  .toast {
    display: flex;
    gap: 10px;
    align-items: center;
    max-width: 460px;
    padding: 8px 8px 8px 12px;
    border: 1px solid var(--border-strong);
    border-left: 4px solid var(--accent);
    border-radius: var(--radius);
    background: var(--bg-raised);
    box-shadow: var(--shadow);
    pointer-events: auto;
  }
  .toast.success {
    border-left-color: var(--ok-fg);
  }
  .toast.error {
    border-left-color: var(--danger);
  }
  .msg {
    flex: 1;
    overflow-wrap: anywhere;
  }
  .x {
    display: inline-flex;
    padding: 4px;
    border: 0;
    border-radius: 4px;
    background: none;
    color: var(--fg-muted);
  }
  .x:hover {
    background: var(--bg-hover);
  }
  .modal {
    max-width: 440px;
    padding: 18px 20px 16px;
    border: 1px solid var(--border-strong);
    border-radius: 10px;
    background: var(--bg-raised);
    color: var(--fg);
    box-shadow: var(--shadow);
  }
  .modal::backdrop {
    background: rgb(0 0 0 / 0.35);
  }
  .modal h2 {
    margin: 0 0 8px;
    font-size: 16px;
  }
  .modal p {
    max-height: 50vh;
    margin: 0 0 16px;
    overflow-y: auto;
    color: var(--fg-muted);
    white-space: pre-line;
  }
  .buttons {
    display: flex;
    gap: 8px;
    justify-content: flex-end;
  }
  .help {
    max-width: 860px;
    width: calc(100vw - 80px);
  }
  .help-head {
    display: flex;
    justify-content: space-between;
    align-items: center;
  }
  .help-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
    gap: 4px 24px;
  }
  h3 {
    margin: 10px 0 4px;
    color: var(--fg-muted);
    font-size: 12px;
    letter-spacing: 0.03em;
    text-transform: uppercase;
  }
  dl {
    display: grid;
    grid-template-columns: auto 1fr;
    gap: 4px 12px;
    margin: 0;
  }
  dt {
    white-space: nowrap;
  }
  dd {
    margin: 0;
  }
  .drop {
    position: fixed;
    inset: 0;
    z-index: 70;
    display: flex;
    align-items: center;
    justify-content: center;
    background: color-mix(in srgb, var(--bg) 70%, transparent);
  }
  .drop-box {
    display: flex;
    flex-direction: column;
    gap: 6px;
    align-items: center;
    padding: 32px 48px;
    border: 2px dashed var(--accent);
    border-radius: 14px;
    background: var(--bg-raised);
    color: var(--accent);
  }
  .drop-box span {
    color: var(--fg-muted);
  }
</style>
