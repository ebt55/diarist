// Drives the built page (vite.config.ts) in the Edge or Chrome of this PC, headless, with a profile of its own that
// is deleted afterwards. The page is served on 127.0.0.1, and the browser cannot reach any other host.
import { deepStrictEqual } from "node:assert";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { isDeepStrictEqual } from "node:util";

export const sleep = (ms: number) => new Promise<void>((done) => setTimeout(done, ms));

/** null: there is none on this PC. DIARIST_BROWSER names another one. */
export function findBrowser(): string | null {
  const folders = [process.env["ProgramFiles(x86)"], process.env.ProgramFiles, process.env.LOCALAPPDATA];
  const files = ["Microsoft/Edge/Application/msedge.exe", "Google/Chrome/Application/chrome.exe"];
  const installed = files.flatMap((file) => folders.map((folder) => join(folder ?? "", file)));
  const named = ["msedge", "google-chrome", "chromium"].map((name) => Bun.which(name) ?? "");
  return [process.env.DIARIST_BROWSER ?? "", ...installed, ...named].find((path) => path && existsSync(path)) ?? null;
}

const FLAGS = [
  "--headless=new", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check", "--disable-extensions",
  "--disable-sync", "--disable-background-networking", "--disable-component-update", "--mute-audio",
  "--autoplay-policy=no-user-gesture-required", "--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1",
];

/** Keys that are not named like the character they type. */
const CODES: Record<string, number> = {
  Enter: 13, Escape: 27, Tab: 9, Delete: 46, Home: 36, End: 35, ArrowUp: 38, ArrowDown: 40, F5: 116, F8: 119, F10: 121,
};

export type Screen = Awaited<ReturnType<typeof openScreen>>;

export async function openScreen(browser: string, dist: string) {
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch: (req) => new Response(Bun.file(join(dist, new URL(req.url).pathname.replace(/\/$/, "/index.html")))),
  });
  const profile = mkdtempSync(join(tmpdir(), "diarist-screen-"));
  const process = Bun.spawn([browser, ...FLAGS, `--user-data-dir=${profile}`, "about:blank"], { stdout: "ignore", stderr: "ignore" });
  const portFile = join(profile, "DevToolsActivePort");
  for (let n = 0; n < 150 && !existsSync(portFile); n++) await sleep(100);
  await sleep(100);
  const port = readFileSync(portFile, "utf8").split("\n")[0];
  const pages = (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()) as { type: string; webSocketDebuggerUrl: string }[];
  const socket = new WebSocket(pages.find((p) => p.type === "page")!.webSocketDebuggerUrl);
  await new Promise((done) => (socket.onopen = done));

  /** Errors and warnings of the page itself. */
  const problems: string[] = [];
  /** The browser's own "Leave site?": how often it came, and what is answered. */
  const leaving = { asked: 0, isAllowed: true };
  const waiting = new Map<number, { resolve: (v: any) => void; reject: (e: Error) => void }>();
  socket.onmessage = ({ data }) => {
    const { id, result, error, method, params } = JSON.parse(String(data));
    const asked = waiting.get(id);
    waiting.delete(id);
    if (error) asked?.reject(new Error(error.message));
    else asked?.resolve(result);
    if (method === "Page.javascriptDialogOpening") {
      leaving.asked++;
      void send("Page.handleJavaScriptDialog", { accept: leaving.isAllowed });
    }
    if (method === "Runtime.exceptionThrown") problems.push(params.exceptionDetails.exception?.description);
    if (method !== "Runtime.consoleAPICalled" || !["error", "warning"].includes(params.type)) return;
    problems.push(params.args.map((a: any) => a.value ?? a.description).join(" "));
  };
  let sent = 0;
  const send = (method: string, params: object = {}) =>
    new Promise<any>((resolve, reject) => {
      waiting.set(++sent, { resolve, reject });
      socket.send(JSON.stringify({ id: sent, method, params }));
    });
  await send("Runtime.enable");
  await send("Page.enable");
  const size = { width: 1120, height: 760, deviceScaleFactor: 0, mobile: false };
  await send("Emulation.setDeviceMetricsOverride", size);

  /** The value of an expression in the page. */
  async function js<T>(expression: string): Promise<T> {
    const how = { awaitPromise: true, returnByValue: true };
    const { result, exceptionDetails: e } = await send("Runtime.evaluate", { expression, ...how });
    if (e) throw new Error(`${e.exception?.description ?? e.text}\nin ${expression}`);
    return result.value;
  }

  /** Waits until `read` gives `wanted`, or something it matches. */
  async function sees<T>(read: () => Promise<T>, wanted: T | RegExp, ms = 6_000): Promise<void> {
    const end = Date.now() + ms;
    for (;;) {
      const now = await read();
      if (wanted instanceof RegExp ? wanted.test(String(now)) : isDeepStrictEqual(now, wanted)) return;
      if (Date.now() > end) return deepStrictEqual(now, wanted);
      await sleep(15);
    }
  }

  /** "Shift+J", "Ctrl+Z", "Enter"; `down`: it is pressed and stays down, `repeat`: it still is. */
  async function key(combo: string, how: { down?: boolean; repeat?: boolean; code?: string } = {}) {
    const parts = combo.split("+");
    const name = parts.pop()!;
    const [ctrl, shift] = [parts.includes("Ctrl"), parts.includes("Shift")];
    const letter = shift ? name.toUpperCase() : name.toLowerCase();
    const isLetter = name.length === 1;
    const vk = CODES[name] ?? name.toUpperCase().charCodeAt(0);
    const text = name === "Enter" ? "\r" : isLetter && !ctrl ? letter : undefined;
    const event = {
      key: isLetter ? letter : name,
      code: how.code ?? (/^[a-z]$/i.test(name) ? `Key${name.toUpperCase()}` : name),
      windowsVirtualKeyCode: vk,
      modifiers: (ctrl ? 2 : 0) + (shift ? 8 : 0),
    };
    await send("Input.dispatchKeyEvent", { type: text ? "keyDown" : "rawKeyDown", ...event, text, autoRepeat: !!how.repeat });
    if (!how.down && !how.repeat) await send("Input.dispatchKeyEvent", { type: "keyUp", ...event });
  }

  /** A click in the middle of the first element that fits. `count` 2: the second one of a double-click. */
  async function click(selector: string, text = "", { button = "left", count = 1 } = {}) {
    const find = `[...document.querySelectorAll(${JSON.stringify(selector)})].find((e) => e.checkVisibility({ visibilityProperty: true })
      && e.textContent.trim().startsWith(${JSON.stringify(text)}))`;
    const isThere = () => js<boolean>(`!!${find}`);
    await sees(isThere, true).catch(() => { throw new Error(`nothing to click: ${selector} "${text}"`); });
    const at = await js<{ x: number; y: number }>(`(() => { const e = ${find}; e.scrollIntoView({ block: "nearest" });
      const r = e.getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; })()`);
    for (const type of ["mouseMoved", "mousePressed", "mouseReleased"]) {
      await send("Input.dispatchMouseEvent", { type, ...at, button: type === "mouseMoved" ? "none" : button, clickCount: count });
    }
  }

  return {
    problems, leaving, js, sees, key, click,
    type: (text: string) => send("Input.insertText", { text }),
    /** Everything as at the start. */
    async load() {
      leaving.isAllowed = true;
      await send("Page.navigate", { url: `http://127.0.0.1:${server.port}/?${sent}` });
      await sees(() => js(`document.querySelectorAll("#meeting-list .row-title").length > 3`), true, 10_000);
      problems.length = 0;
      // The page before may have asked.
      leaving.asked = 0;
    },
    async close() {
      await send("Browser.close").catch(() => {});
      await Promise.race([process.exited, sleep(4_000)]);
      process.kill();
      server.stop(true);
      await sleep(300);
      rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
    },
  };
}
