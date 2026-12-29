// The real screen on an invented backend (backend.ts): no Tauri, no database, nothing of the user's.
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { answer, mock } from "./backend";

mockWindows("main");
mockIPC((cmd, args) => answer(cmd, (args ?? {}) as Record<string, unknown>), { shouldMockEvents: true });
Object.assign(window, { mock });
void import("../../../src/main");
