import { describe, expect, it } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  DEFAULT_EMBED_MODEL,
  DEFAULT_OLLAMA_URL,
  DEFAULT_TABLE,
  LEGACY_STORE_EXIT_CODE,
  defaultDbPath,
  defaultGrammarsDir,
  isLegacyStore,
  legacyDbPath,
  normaliseStorePath,
  resolveDataDir,
  resolveIndexerConfig,
} from "./config";

interface PathCase {
  readonly env: Record<string, string>;
  readonly data_dir: string;
  readonly db_path: string;
}

const FIXTURE = join(import.meta.dir, "../../crates/ariadne-store/fixtures/default-paths.json");
const cases = JSON.parse(readFileSync(FIXTURE, "utf8")) as readonly PathCase[];

function envOf(vars: Record<string, string>): (key: string) => string | undefined {
  return (key) => vars[key];
}

describe("default paths shared with ariadne-store", () => {
  it("has fixture cases", () => {
    expect(cases.length).toBeGreaterThan(0);
  });

  for (const c of cases) {
    it(`resolves ${JSON.stringify(c.env)}`, () => {
      expect(resolveDataDir("ariadne", envOf(c.env))).toBe(c.data_dir);
      expect(defaultDbPath(envOf(c.env))).toBe(c.db_path);
    });
  }
});

describe("resolveIndexerConfig", () => {
  it("uses defaults when only HOME is set", () => {
    expect(resolveIndexerConfig(envOf({ HOME: "/home/u" }))).toEqual({
      dbPath: "/home/u/.local/share/ariadne/data/ariadne/codebase.lance",
      table: DEFAULT_TABLE,
      embedModel: DEFAULT_EMBED_MODEL,
      ollamaUrl: DEFAULT_OLLAMA_URL,
      grammarsDir: "/home/u/.local/share/ai-coding/grammars",
    });
  });

  it("honours every ARIADNE_* override", () => {
    const config = resolveIndexerConfig(
      envOf({
        HOME: "/home/u",
        ARIADNE_DB_PATH: "/db",
        ARIADNE_TABLE: "t",
        ARIADNE_EMBED_MODEL: "m",
        ARIADNE_OLLAMA_URL: "http://x:1",
        ARIADNE_GRAMMARS_DIR: "/g",
      }),
    );
    expect(config).toEqual({
      dbPath: "/db",
      table: "t",
      embedModel: "m",
      ollamaUrl: "http://x:1",
      grammarsDir: "/g",
    });
  });

  it("treats empty values as unset", () => {
    const config = resolveIndexerConfig(envOf({ HOME: "/h", ARIADNE_DB_PATH: "" }));
    expect(config.dbPath).toBe(defaultDbPath(envOf({ HOME: "/h" })));
  });

  it("ignores legacy AI_CODING_* variables", () => {
    const config = resolveIndexerConfig(
      envOf({ HOME: "/h", AI_CODING_CODEBASE_DB: "/legacy", AI_CODING_GRAMMARS_DIR: "/lg" }),
    );
    expect(config.dbPath).toBe(defaultDbPath(envOf({ HOME: "/h" })));
    expect(config.grammarsDir).toBe(defaultGrammarsDir(envOf({ HOME: "/h" })));
  });
});

describe("legacy store guard", () => {
  const legacy = "/home/u/.local/share/ai-coding/codebase.lance";
  const identity = (path: string): string => path;
  const nativeRealpath = (path: string): string => realpathSync.native(path);

  it("names the pre-M4 store under HOME", () => {
    expect(legacyDbPath(envOf({ HOME: "/home/u" }))).toBe(legacy);
  });

  it("matches the legacy path after normalisation", () => {
    const env = envOf({ HOME: "/home/u" });
    const dotted = "/home/u/.local/share/x/../ai-coding/codebase.lance";
    expect(isLegacyStore(legacy, env, identity)).toBe(true);
    expect(isLegacyStore(`${legacy}/`, env, identity)).toBe(true);
    expect(isLegacyStore(dotted, env, identity)).toBe(true);
    expect(isLegacyStore(defaultDbPath(env), env, identity)).toBe(false);
  });

  it("resolves a symlinked parent with realpath", () => {
    const root = mkdtempSync(join(tmpdir(), "ariadne-legacy-test-"));
    try {
      const real = join(root, "real");
      mkdirSync(join(real, ".local", "share", "ai-coding"), { recursive: true });
      symlinkSync(real, join(root, "link"));
      const env = envOf({ HOME: real });
      const viaLink = join(root, "link", ".local", "share", "ai-coding", "codebase.lance");
      expect(isLegacyStore(viaLink, env, nativeRealpath)).toBe(true);
      expect(isLegacyStore(viaLink, env, identity)).toBe(false);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

  it("falls back to the resolved path when the parent is missing", () => {
    const missing = (path: string): string => {
      throw new Error(`ENOENT ${path}`);
    };
    const target = "/no/such/dir/codebase.lance";
    expect(normaliseStorePath(target, missing)).toBe(target);
  });

  it("uses a dedicated exit code", () => {
    expect(LEGACY_STORE_EXIT_CODE).toBe(3);
  });
});
