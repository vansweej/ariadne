import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { mkdirSync, readdirSync, writeFileSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { writeFileAtomic } from "./atomic-write";

describe("writeFileAtomic", () => {
  let dir: string;

  beforeEach(async () => {
    dir = await mkdtemp(join(tmpdir(), "atomic-write-test-"));
  });

  afterEach(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  it("writes content with no leftovers", async () => {
    const path = join(dir, "m.json");
    await writeFileAtomic(path, "a");
    expect(await readFile(path, "utf8")).toBe("a");
    expect(readdirSync(dir).filter((n) => n.includes(".tmp-"))).toEqual([]);
  });

  it("overwrites", async () => {
    const path = join(dir, "m.json");
    await writeFileAtomic(path, "a");
    await writeFileAtomic(path, "b");
    expect(await readFile(path, "utf8")).toBe("b");
  });

  it("creates the parent", async () => {
    const path = join(dir, "x", "y", "m.json");
    await writeFileAtomic(path, "a");
    expect(await readFile(path, "utf8")).toBe("a");
  });

  it("failure cleans up", async () => {
    const target = join(dir, "target");
    mkdirSync(target);
    writeFileSync(join(target, "inner.txt"), "x");

    await expect(writeFileAtomic(target, "z")).rejects.toThrow();

    expect(readdirSync(dir).filter((n) => n.includes(".tmp-"))).toEqual([]);
  });
});
