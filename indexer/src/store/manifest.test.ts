import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  ManifestError,
  type StoreManifest,
  ensureManifest,
  manifestPathFor,
  modelsCompatible,
  readManifest,
} from "./manifest";

describe("manifestPathFor", () => {
  it("appends .<table>.manifest.json", () => {
    expect(manifestPathFor("/x/db.lance", "codebase")).toBe("/x/db.lance.codebase.manifest.json");
  });
});

describe("modelsCompatible", () => {
  const fixturePath = join(
    import.meta.dir,
    "../../../crates/ariadne-store/fixtures/model-compat.json",
  );

  it("has fixture rows", async () => {
    const rows = JSON.parse(await readFile(fixturePath, "utf8")) as readonly (readonly [
      string,
      string,
      boolean,
    ])[];
    expect(rows.length).toBeGreaterThan(0);
  });

  it("matches every fixture row", async () => {
    const rows = JSON.parse(await readFile(fixturePath, "utf8")) as readonly (readonly [
      string,
      string,
      boolean,
    ])[];
    for (const [stored, configured, expected] of rows) {
      expect(modelsCompatible(stored, configured)).toBe(expected);
    }
  });
});

describe("readManifest", () => {
  let dir: string;

  beforeEach(async () => {
    dir = await mkdtemp(join(tmpdir(), "manifest-test-"));
  });

  afterEach(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  it("returns null for an absent file", async () => {
    const result = await readManifest(join(dir, "missing.json"));
    expect(result).toEqual({ ok: true, value: null });
  });

  it("reads the shared fixture", async () => {
    const fixturePath = join(
      import.meta.dir,
      "../../../crates/ariadne-store/fixtures/manifest-v1.json",
    );
    const result = await readManifest(fixturePath);
    expect(result.ok).toBe(true);
    if (result.ok) {
      expect(result.value).toEqual({
        model: "nomic-embed-text",
        dim: 768,
        schema_version: 1,
      });
    }
  });

  it("fails on invalid JSON", async () => {
    const path = join(dir, "bad.json");
    await writeFile(path, "{");
    const result = await readManifest(path);
    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toBeInstanceOf(ManifestError);
    }
  });

  it("fails on malformed manifest", async () => {
    const path = join(dir, "malformed.json");
    await writeFile(path, JSON.stringify({ model: 1 }));
    const result = await readManifest(path);
    expect(result.ok).toBe(false);
  });
});

describe("ensureManifest", () => {
  let dir: string;
  let path: string;

  beforeEach(async () => {
    dir = await mkdtemp(join(tmpdir(), "manifest-ensure-test-"));
    path = join(dir, "m.json");
  });

  afterEach(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  it("writes on an absent manifest", async () => {
    const result = await ensureManifest(path, "nomic-embed-text", 4, 4);
    expect(result).toEqual({ ok: true, value: "written" });
    const written = JSON.parse(await readFile(path, "utf8")) as StoreManifest;
    expect(written).toEqual({ model: "nomic-embed-text", dim: 4, schema_version: 1 });
  });

  it("is unchanged on a second call", async () => {
    await ensureManifest(path, "nomic-embed-text", 4, 4);
    const result = await ensureManifest(path, "nomic-embed-text", 4, 4);
    expect(result).toEqual({ ok: true, value: "unchanged" });
  });

  it("is unchanged with a :latest tag", async () => {
    await ensureManifest(path, "nomic-embed-text", 4, 4);
    const result = await ensureManifest(path, "nomic-embed-text:latest", 4, 4);
    expect(result).toEqual({ ok: true, value: "unchanged" });
  });

  it("is unchanged with a differing tag only", async () => {
    await ensureManifest(path, "nomic-embed-text", 4, 4);
    const result = await ensureManifest(path, "nomic-embed-text:v1.5", 4, 4);
    expect(result).toEqual({ ok: true, value: "unchanged" });
    const written = JSON.parse(await readFile(path, "utf8")) as StoreManifest;
    expect(written.model).toBe("nomic-embed-text");
  });

  it("refuses an incompatible model", async () => {
    await ensureManifest(path, "nomic-embed-text", 4, 4);
    const result = await ensureManifest(path, "other", 4, 4);
    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error.message).toContain("nomic-embed-text");
    }
  });

  it("refuses a tag clash", async () => {
    await writeFile(path, JSON.stringify({ model: "m:v1", dim: 4, schema_version: 1 }));
    const result = await ensureManifest(path, "m:v2", 4, 4);
    expect(result.ok).toBe(false);
  });

  it("rewrites a stale width", async () => {
    await writeFile(path, JSON.stringify({ model: "m", dim: 768, schema_version: 1 }));
    const result = await ensureManifest(path, "m", 4, 4);
    expect(result).toEqual({ ok: true, value: "written" });
    const written = JSON.parse(await readFile(path, "utf8")) as StoreManifest;
    expect(written.dim).toBe(4);
  });

  it("refuses an unknown schema_version", async () => {
    await writeFile(path, JSON.stringify({ model: "m", dim: 4, schema_version: 2 }));
    const result = await ensureManifest(path, "m", 4, 4);
    expect(result.ok).toBe(false);
  });

  it("refuses a width mismatch and creates no file", async () => {
    const result = await ensureManifest(path, "m", 4, 8);
    expect(result.ok).toBe(false);
    const file = Bun.file(path);
    expect(await file.exists()).toBe(false);
  });
});
