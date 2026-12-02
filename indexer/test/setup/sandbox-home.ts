/**
 * `bun test` preload: point HOME and XDG_DATA_HOME at a throwaway directory
 * and drop every ARIADNE_* and AI_CODING_* variable before any test file
 * loads, so no test can read or write a real store, meta, manifest or lock.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const sandboxHome = mkdtempSync(join(tmpdir(), "ariadne-indexer-test-home-"));
process.env.HOME = sandboxHome;
process.env.XDG_DATA_HOME = join(sandboxHome, ".local", "share");
for (const key of Object.keys(process.env)) {
  if (key.startsWith("ARIADNE_") || key.startsWith("AI_CODING_")) {
    Reflect.deleteProperty(process.env, key);
  }
}

process.on("exit", () => {
  try {
    rmSync(sandboxHome, { recursive: true, force: true });
  } catch {
    // Best-effort cleanup; never throw during process exit.
  }
});
