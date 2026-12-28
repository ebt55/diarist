// Builds the page of the screen checks (run.ts) into tests/screen/dist. DIARIST_SCREEN_OUT: into another folder.
import { fileURLToPath } from "node:url";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { defineConfig } from "vite";

const here = (path: string) => fileURLToPath(new URL(path, import.meta.url));

export default defineConfig({
  root: here("./page"),
  publicDir: false,
  plugins: [svelte()],
  logLevel: "warn",
  build: {
    outDir: process.env.DIARIST_SCREEN_OUT ?? here("./dist"),
    emptyOutDir: true,
    minify: false,
    chunkSizeWarningLimit: 5_000,
  },
});
