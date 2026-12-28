// `bun run test:screen [part of a name]`: corrections by hand on the real screen, with an invented backend. Not
// part of `bun test`: it needs Edge or Chrome, and about a minute. DIARIST_SCREEN_OUT: a page built elsewhere.
import { fileURLToPath } from "node:url";
import { findBrowser, openScreen } from "./browser";
import { CHECKS } from "./checks";

const browser = findBrowser();
if (!browser) {
  console.error("No Edge or Chrome found on this PC; DIARIST_BROWSER can name one.");
  process.exit(2);
}
const dist = process.env.DIARIST_SCREEN_OUT ?? fileURLToPath(new URL("./dist", import.meta.url));
const screen = await openScreen(browser, dist);
const failed: string[] = [];
try {
  for (const [name, run] of CHECKS.filter(([name]) => name.includes(process.argv[2] ?? ""))) {
    let why: unknown = null;
    try {
      await screen.load();
      await run(screen);
      const missing = await screen.js<string[]>("mock.unknown");
      if (missing.length > 0) why = `asked for commands the invented backend does not have: ${missing}`;
      if (screen.problems.length > 0) why = screen.problems.join("\n");
    } catch (e) {
      why = e;
    }
    console.log(why === null ? `ok      ${name}` : `FAILED  ${name}\n${why}`);
    if (why !== null) failed.push(name);
  }
} finally {
  await screen.close();
}
console.log(failed.length === 0 ? "all fine" : `${failed.length} failed:\n${failed.join("\n")}`);
process.exit(failed.length === 0 ? 0 : 1);
