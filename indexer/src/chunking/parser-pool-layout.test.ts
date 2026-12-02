import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { existsSync, realpathSync } from "node:fs";
import { copyFile, mkdir, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

/**
 * Probe run in a child `bun` process inside the simulated workspace. It only
 * uses `ParserPool` and `getParser`, which exist both before and after the
 * fix, so this test is a genuine red/green check against the old hardcoded
 * runtime path.
 */
const PROBE_SOURCE = [
  'import { ParserPool } from "./packages/codebase/src/chunking/parser-pool.ts";',
  "try {",
  '  await new ParserPool("/nonexistent-grammars").getParser("typescript");',
  '  console.log("unexpected-success");',
  "} catch (err) {",
  '  console.log(String(err instanceof Error ? err.message : err).split("\\n")[0]);',
  "}",
].join("\n");

/**
 * Regression guard for the Nix (hoisted-linker) layout: `web-tree-sitter` lives
 * ONLY in `<root>/node_modules` and `packages/codebase/node_modules` does not
 * exist. A runtime-wasm path computed relative to `packages/codebase` fails here.
 */
describe("ParserPool under a hoisted node_modules layout", () => {
  let root: string;

  beforeEach(async () => {
    root = await mkdtemp(join(tmpdir(), "parser-pool-hoisted-"));
  });

  afterEach(async () => {
    await rm(root, { recursive: true, force: true });
  });

  it("initialises the runtime when web-tree-sitter is hoisted to the workspace root", async () => {
    const installedWasm = Bun.resolveSync("web-tree-sitter/tree-sitter.wasm", import.meta.dir);
    const packageDir = dirname(realpathSync(installedWasm));
    const chunkingDir = join(root, "packages", "codebase", "src", "chunking");
    const backendsDir = join(root, "packages", "codebase", "src", "backends");
    await mkdir(chunkingDir, { recursive: true });
    await mkdir(backendsDir, { recursive: true });
    await mkdir(join(root, "node_modules"), { recursive: true });
    await copyFile(join(import.meta.dir, "parser-pool.ts"), join(chunkingDir, "parser-pool.ts"));
    await copyFile(
      join(import.meta.dir, "..", "backends", "retrieval-result.ts"),
      join(backendsDir, "retrieval-result.ts"),
    );
    await symlink(packageDir, join(root, "node_modules", "web-tree-sitter"), "dir");
    await writeFile(join(root, "probe.ts"), PROBE_SOURCE);

    expect(existsSync(join(root, "packages", "codebase", "node_modules"))).toBe(false);

    const proc = Bun.spawn([process.execPath, "probe.ts"], {
      cwd: root,
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, exitCode] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ]);
    if (exitCode !== 0) {
      console.error(stderr);
    }

    expect(exitCode).toBe(0);
    expect(stdout.trim()).toStartWith('Grammar not found for language "typescript"');
  }, 30_000);
});
