import { describe, expect, it } from "bun:test";
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { DEFAULT_TTL_DAYS } from "../store/codebase-store";
import { parseIndexerArgs, resolveRepoPath } from "./args";

describe("parseIndexerArgs", () => {
  it("parses repo and --ttl", () => {
    const r = parseIndexerArgs(["/r", "--ttl", "3650"]);
    if (!r.ok) throw new Error(r.error);
    expect(r.value.repo).toBe("/r");
    expect(r.value.ttlDays).toBe(3650);
  });

  it("never mistakes an option value for the repo", () => {
    const r = parseIndexerArgs(["--ttl", "3650", "/r"]);
    if (!r.ok) throw new Error(r.error);
    expect(r.value.repo).toBe("/r");
  });

  it("accepts --db-path=value and --db-path value", () => {
    const a = parseIndexerArgs(["/r", "--db-path=/x"]);
    const b = parseIndexerArgs(["/r", "--db-path", "/x"]);
    if (!a.ok) throw new Error(a.error);
    if (!b.ok) throw new Error(b.error);
    expect(a.value.dbPath).toBe("/x");
    expect(b.value.dbPath).toBe("/x");
  });

  it("collects repeated --exclude values", () => {
    const r = parseIndexerArgs(["/r", "--exclude", "a", "--exclude=b"]);
    if (!r.ok) throw new Error(r.error);
    expect(r.value.excludeGlobs).toEqual(["a", "b"]);
  });

  it("defaults ttlDays and booleans", () => {
    const r = parseIndexerArgs(["/r"]);
    if (!r.ok) throw new Error(r.error);
    expect(r.value.ttlDays).toBe(DEFAULT_TTL_DAYS);
    expect(r.value.purgeDead).toBe(false);
    expect(r.value.force).toBe(false);
    expect(r.value.allowLegacyStore).toBe(false);
  });

  it("parses --allow-legacy-store", () => {
    const r = parseIndexerArgs(["/r", "--allow-legacy-store"]);
    if (!r.ok) throw new Error(r.error);
    expect(r.value.allowLegacyStore).toBe(true);
  });

  it("rejects unknown options", () => {
    const r = parseIndexerArgs(["/r", "--nope"]);
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error).toContain("unknown option --nope");
  });

  it("rejects missing values", () => {
    const a = parseIndexerArgs(["/r", "--ttl"]);
    const b = parseIndexerArgs(["/r", "--db-path", "--force"]);
    expect(a.ok).toBe(false);
    expect(b.ok).toBe(false);
    if (!a.ok) expect(a.error).toContain("needs a value");
    if (!b.ok) expect(b.error).toContain("needs a value");
  });

  it("rejects more than one positional", () => {
    const r = parseIndexerArgs(["/a", "/b"]);
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error).toContain("expected one repository path");
  });

  it("rejects no arguments at all", () => {
    const r = parseIndexerArgs([]);
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error).toBe("missing <repo-path>");
  });

  it("allows --purge-only and --purge-repo without a repo", () => {
    expect(parseIndexerArgs(["--purge-only"]).ok).toBe(true);
    expect(parseIndexerArgs(["--purge-repo", "/x"]).ok).toBe(true);
  });

  it("rejects invalid integer options", () => {
    expect(parseIndexerArgs(["/r", "--ttl", "abc"]).ok).toBe(false);
    expect(parseIndexerArgs(["/r", "--ttl", "0"]).ok).toBe(false);
    expect(parseIndexerArgs(["/r", "--ttl", "-5"]).ok).toBe(false);
    expect(parseIndexerArgs(["/r", "--ttl=-5"]).ok).toBe(false);
    expect(parseIndexerArgs(["/r", "--checkpoint-every", "0"]).ok).toBe(false);
  });

  it("rejects values on boolean flags", () => {
    const a = parseIndexerArgs(["/r", "--force=1"]);
    const b = parseIndexerArgs(["/r", "--allow-legacy-store=1"]);
    expect(a.ok).toBe(false);
    expect(b.ok).toBe(false);
    if (!a.ok) expect(a.error).toContain("does not take a value");
    if (!b.ok) expect(b.error).toContain("does not take a value");
  });

  it("treats everything after -- as positional", () => {
    const r = parseIndexerArgs(["--", "--weird"]);
    if (!r.ok) throw new Error(r.error);
    expect(r.value.repo).toBe("--weird");
  });
});

describe("resolveRepoPath", () => {
  it("fails with a message containing the path for a missing repo", () => {
    const r = resolveRepoPath("/definitely/missing/repo");
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error).toContain("/definitely/missing/repo");
  });

  it("uses an injected identity realpath", () => {
    const r = resolveRepoPath("/abs", (p) => p);
    if (!r.ok) throw new Error(r.error);
    expect(r.value).toBe("/abs");
  });

  it("resolves a real tempdir", () => {
    const dir = mkdtempSync(join(tmpdir(), "args-test-"));
    try {
      const r = resolveRepoPath(dir);
      if (!r.ok) throw new Error(r.error);
      expect(r.value).toBe(realpathSync(dir));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
