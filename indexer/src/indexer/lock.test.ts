import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { existsSync } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  LOCK_BUSY_EXIT_CODE,
  acquireRefreshLock,
  loadFlock,
  lockPathFor,
  stdinIsLockFile,
} from "./lock";

function probeSource(lockModule: string): string {
  return [
    `import { acquireRefreshLock } from ${JSON.stringify(lockModule)};`,
    "const result = acquireRefreshLock(process.argv[2] ?? '');",
    "const inherited = result.ok && result.value.inherited;",
    "console.log(JSON.stringify({ ok: result.ok, inherited }));",
  ].join("\n");
}

async function runProbe(dir: string, lockPath: string, stdin: number | "ignore"): Promise<string> {
  const probe = join(dir, "probe.ts");
  await writeFile(probe, probeSource(join(import.meta.dir, "lock.ts")));
  const proc = Bun.spawn([process.execPath, probe, lockPath], {
    stdin,
    stdout: "pipe",
    stderr: "pipe",
  });
  const [out, code] = await Promise.all([new Response(proc.stdout).text(), proc.exited]);
  expect(code).toBe(0);
  return out.trim();
}

describe("lockPathFor", () => {
  it("appends .refresh.lock like ariadne's lock_path_for", () => {
    expect(lockPathFor("/x/db.lance")).toBe("/x/db.lance.refresh.lock");
  });
});

describe("loadFlock", () => {
  it("refuses unsupported platforms as a non-busy error", () => {
    const loaded = loadFlock("win32");
    expect(loaded.ok).toBe(false);
    if (!loaded.ok) expect(loaded.error.busy).toBe(false);
  });

  it("loads flock on this host", () => {
    expect(loadFlock().ok).toBe(true);
  });
});

describe("acquireRefreshLock", () => {
  let dir: string;

  beforeEach(async () => {
    dir = await mkdtemp(join(tmpdir(), "ariadne-lock-test-"));
  });

  afterEach(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  it("creates the lock file and its directory", () => {
    const path = join(dir, "nested", "db.lance.refresh.lock");
    expect(acquireRefreshLock(path).ok).toBe(true);
    expect(existsSync(path)).toBe(true);
  });

  it("is busy for a second open of the same lock", () => {
    const path = lockPathFor(join(dir, "db.lance"));
    expect(acquireRefreshLock(path).ok).toBe(true);
    const second = acquireRefreshLock(path);
    expect(second.ok).toBe(false);
    if (!second.ok) {
      expect(second.error.message).toContain("held by another index run");
      expect(second.error.busy).toBe(true);
    }
  });

  it("reports a failing flock as busy", () => {
    const failed = acquireRefreshLock(join(dir, "x.lock"), () => -1);
    expect(failed.ok).toBe(false);
    if (!failed.ok) expect(failed.error.busy).toBe(true);
  });

  it("reports an unopenable lock path as a non-busy error", async () => {
    await writeFile(join(dir, "file"), "x");
    const failed = acquireRefreshLock(join(dir, "file", "x.lock"), () => 0);
    expect(failed.ok).toBe(false);
    if (!failed.ok) expect(failed.error.busy).toBe(false);
  });

  it("does not treat the test runner's stdin as the lock", () => {
    const path = join(dir, "y.lock");
    expect(stdinIsLockFile(path)).toBe(false);
    expect(acquireRefreshLock(path).ok).toBe(true);
    expect(stdinIsLockFile(path)).toBe(false);
  });

  it("re-locks a description inherited on fd 0 and is busy without it", async () => {
    const path = lockPathFor(join(dir, "db.lance"));
    const held = acquireRefreshLock(path);
    if (!held.ok) throw held.error;
    expect(await runProbe(dir, path, held.value.fd)).toBe('{"ok":true,"inherited":true}');
    expect(await runProbe(dir, path, "ignore")).toBe('{"ok":false,"inherited":false}');
  }, 30_000);

  it("uses EX_TEMPFAIL for a busy lock", () => {
    expect(LOCK_BUSY_EXIT_CODE).toBe(75);
  });
});
