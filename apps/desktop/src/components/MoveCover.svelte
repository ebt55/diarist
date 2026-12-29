<script lang="ts">
  // Over the whole app while the data folder is moved (Settings), until the
  // restart: the database is copied first, so what is changed after that
  // would stay behind in the old folder and be deleted with it. The tray and
  // Ctrl+Alt+R open the window meanwhile, nothing else (commands.rs).
  import { onMount, tick } from "svelte";
  import { api, errorText } from "../lib/api";
  import { formatBytes } from "../lib/format";
  import { app } from "../lib/state.svelte";

  /** A moment to read that everything is copied. */
  const RESTART_AFTER = 900;

  let dialog: HTMLDialogElement | undefined = $state();
  const copied = $derived(app.moving === "done" ? null : app.moving);
  const percent = $derived(copied?.total_bytes ? Math.floor((copied.done_bytes / copied.total_bytes) * 100) : 0);

  onMount(() => {
    const from = document.activeElement as HTMLElement | null;
    dialog?.showModal();
    // The move failed: the button it was started with is there again.
    return () => void tick().then(() => from?.focus());
  });
  $effect(() => {
    if (copied) return;
    dialog?.querySelector("button")?.focus();
    const timer = setTimeout(restart, RESTART_AFTER);
    return () => clearTimeout(timer);
  });

  /** Why it did not restart. Said here: a message would be behind this, out of reach. */
  let failed = $state<string | null>(null);
  async function restart() {
    failed = null;
    await api.restartApp().catch((e: unknown) => (failed = errorText(e)));
  }

  function onkeydowncapture(e: KeyboardEvent) {
    // The question about a text that is not saved is on top of this.
    if (app.confirmRequest) return;
    e.stopPropagation();
    // Alt with F4 is the system's.
    if (!["Tab", "Enter", " "].includes(e.key) && !e.altKey) e.preventDefault();
  }
</script>

<svelte:window {onkeydowncapture} />

<dialog
  bind:this={dialog}
  class="modal"
  aria-labelledby="move-title"
  aria-describedby="move-text"
  oncancel={(e) => e.preventDefault()}
>
  {#if copied}
    <h2 id="move-title">Moving the data folder</h2>
    <p id="move-text">
      Diarist copies everything, waits until it is on the disk, checks the copy and then restarts by itself. During a
      large file the bar can stand still for a while. Until then nothing can be recorded or changed, because it would be
      missing in the new folder. Keep Diarist open.
    </p>
    <div class="bar" role="progressbar" aria-label="Copying" aria-valuenow={percent} aria-valuemin={0} aria-valuemax={100}>
      <div class="fill" style="width: {percent}%"></div>
    </div>
    <p class="count">{formatBytes(copied.done_bytes)} of {formatBytes(copied.total_bytes)}</p>
  {:else}
    <h2 id="move-title">Everything is in the new folder</h2>
    <p id="move-text" class:error={failed !== null} aria-live="assertive">
      {#if failed === null}
        Diarist restarts now and goes on from there.
      {:else}
        Could not restart ({failed}). Choose Quit on Diarist's icon in the notification area, then start it again.
      {/if}
    </p>
    <div class="buttons">
      <button type="button" class="btn btn-primary" onclick={restart}>Restart now</button>
    </div>
  {/if}
</dialog>

<style>
  .modal {
    width: min(460px, calc(100vw - 48px));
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
  h2 {
    margin: 0 0 8px;
    font-size: 16px;
  }
  p {
    margin: 0 0 14px;
    color: var(--fg-muted);
  }
  p.error {
    color: var(--danger);
  }
  .bar {
    height: 6px;
    overflow: hidden;
    border-radius: 3px;
    background: var(--bg-hover);
  }
  .fill {
    height: 100%;
    background: var(--accent);
  }
  .count {
    margin: 6px 0 0;
    font-variant-numeric: tabular-nums;
  }
  .buttons {
    display: flex;
    justify-content: flex-end;
  }
</style>
