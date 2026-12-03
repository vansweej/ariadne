/**
 * Indexer configuration from `ARIADNE_*` environment variables.
 *
 * The environment is injected (`GetEnv`); only the CLI entry point reads the
 * environment. Path rules mirror `crates/ariadne-store/src/config.rs`, the
 * source of truth; `crates/ariadne-store/fixtures/default-paths.json` pins
 * both sides.
 */
import { basename, dirname, join, resolve } from "node:path";

/** Reads one environment variable; `undefined` when unset. */
export type GetEnv = (key: string) => string | undefined;

/** Resolves an existing path to its canonical form; throws when it cannot. */
export type Realpath = (path: string) => string;

/** Default table name (Rust `DEFAULT_TABLE`). */
export const DEFAULT_TABLE = "codebase";
/** Default embedding model (Rust `DEFAULT_EMBED_MODEL`). */
export const DEFAULT_EMBED_MODEL = "nomic-embed-text";
/** Default Ollama base URL (Rust `DEFAULT_OLLAMA_URL`). */
export const DEFAULT_OLLAMA_URL = "http://127.0.0.1:11434";
/** Directory name of the store inside the data directory (Rust `DB_DIR_NAME`). */
export const DB_DIR_NAME = "codebase.lance";
/** CLI exit code when the resolved store is the pre-M4 shared store. */
export const LEGACY_STORE_EXIT_CODE = 3;

/** Resolved indexer configuration. */
export interface IndexerConfig {
  readonly dbPath: string;
  readonly table: string;
  readonly embedModel: string;
  readonly ollamaUrl: string;
  readonly grammarsDir: string;
}

function nonEmpty(getEnv: GetEnv, key: string): string | undefined {
  const value = getEnv(key);
  return value === undefined || value === "" ? undefined : value;
}

/**
 * Shared data directory for `app`: `XDG_DATA_HOME/<app>/data/<app>`, then
 * `HOME/.local/share/<app>/data/<app>`, then `./data/<app>`. Mirrors Rust
 * `resolve_data_dir`; its Windows `LOCALAPPDATA` branch is not mirrored.
 */
export function resolveDataDir(app: string, getEnv: GetEnv): string {
  const xdg = nonEmpty(getEnv, "XDG_DATA_HOME");
  if (xdg !== undefined) {
    return join(xdg, app, "data", app);
  }
  const home = nonEmpty(getEnv, "HOME");
  if (home !== undefined) {
    return join(home, ".local", "share", app, "data", app);
  }
  return `./data/${app}`;
}

/** Default store path `<resolveDataDir("ariadne")>/codebase.lance` (Rust `default_db_path`). */
export function defaultDbPath(getEnv: GetEnv): string {
  return `${resolveDataDir("ariadne", getEnv)}/${DB_DIR_NAME}`;
}

/**
 * Default grammars directory `HOME/.local/share/ai-coding/grammars`, where
 * home-manager deploys grammars for the legacy ai-coding indexer (until
 * M6/M7). Fallback only: the Nix package's launcher sets
 * `ARIADNE_GRAMMARS_DIR` to its `packages.grammars` store path.
 */
export function defaultGrammarsDir(getEnv: GetEnv): string {
  return join(nonEmpty(getEnv, "HOME") ?? ".", ".local", "share", "ai-coding", "grammars");
}

/**
 * Pre-M4 shared store `HOME/.local/share/ai-coding/codebase.lance` (Rust
 * `legacy_db_path`), still written by the ai-coding indexer.
 */
export function legacyDbPath(getEnv: GetEnv): string {
  return join(nonEmpty(getEnv, "HOME") ?? ".", ".local", "share", "ai-coding", DB_DIR_NAME);
}

/**
 * Absolute form of `path` for comparisons: `resolve` it, then realpath its
 * parent directory (the store itself may not exist yet). Falls back to the
 * resolved path when the parent cannot be resolved.
 */
export function normaliseStorePath(path: string, realpath: Realpath): string {
  const absolute = resolve(path);
  try {
    return join(realpath(dirname(absolute)), basename(absolute));
  } catch {
    return absolute;
  }
}

/**
 * True when `dbPath` is the pre-M4 shared store ({@link legacyDbPath}),
 * compared after {@link normaliseStorePath}. The CLI refuses to write it
 * unless `--allow-legacy-store` is passed.
 */
export function isLegacyStore(dbPath: string, getEnv: GetEnv, realpath: Realpath): boolean {
  const legacy = normaliseStorePath(legacyDbPath(getEnv), realpath);
  return normaliseStorePath(dbPath, realpath) === legacy;
}

/**
 * Resolve `ARIADNE_DB_PATH`, `ARIADNE_TABLE`, `ARIADNE_EMBED_MODEL`,
 * `ARIADNE_OLLAMA_URL` and `ARIADNE_GRAMMARS_DIR`. Empty values count as
 * unset. Legacy `AI_CODING_*` variables are deliberately ignored.
 */
export function resolveIndexerConfig(getEnv: GetEnv): IndexerConfig {
  return {
    dbPath: nonEmpty(getEnv, "ARIADNE_DB_PATH") ?? defaultDbPath(getEnv),
    table: nonEmpty(getEnv, "ARIADNE_TABLE") ?? DEFAULT_TABLE,
    embedModel: nonEmpty(getEnv, "ARIADNE_EMBED_MODEL") ?? DEFAULT_EMBED_MODEL,
    ollamaUrl: nonEmpty(getEnv, "ARIADNE_OLLAMA_URL") ?? DEFAULT_OLLAMA_URL,
    grammarsDir: nonEmpty(getEnv, "ARIADNE_GRAMMARS_DIR") ?? defaultGrammarsDir(getEnv),
  };
}
