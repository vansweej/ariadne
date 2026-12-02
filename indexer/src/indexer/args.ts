import { realpathSync } from "node:fs";
import { resolve } from "node:path";

import type { Result } from "../backends/retrieval-result";
import { DEFAULT_TTL_DAYS } from "../store/codebase-store";

/** Parsed `index-codebase` command line. */
export interface IndexerArgs {
  /** Repository to index: the single positional argument. */
  readonly repo: string | undefined;
  readonly force: boolean;
  readonly purgeOnly: boolean;
  readonly purgeDead: boolean;
  /** Allow writing the pre-M4 shared store (refused by default; see `../config`). */
  readonly allowLegacyStore: boolean;
  readonly purgeRepo: string | undefined;
  readonly ttlDays: number;
  readonly dbPath: string | undefined;
  readonly model: string | undefined;
  readonly grammarsDir: string | undefined;
  readonly maxFileSizeBytes: number | undefined;
  readonly checkpointEvery: number | undefined;
  readonly excludeGlobs: readonly string[];
}

/** Usage text printed on a parse error. */
export const INDEXER_USAGE = [
  "Usage: index-codebase <repo-path> [options]",
  "       index-codebase --purge-only [--db-path <path>]",
  "       index-codebase --purge-repo <path> [--db-path <path>]",
  "Options: --force --purge-dead --ttl <days> --db-path <path> --model <name>",
  "         --grammars <dir> --max-file-bytes <n> --checkpoint-every <n> --exclude <glob>...",
  "         --allow-legacy-store (write the pre-M4 ai-coding store; refused by default)",
  "Value options also accept --name=value.",
].join("\n");

const BOOLEAN_FLAGS: ReadonlySet<string> = new Set([
  "--force",
  "--purge-only",
  "--purge-dead",
  "--allow-legacy-store",
]);

const VALUE_FLAGS: ReadonlySet<string> = new Set([
  "--purge-repo",
  "--ttl",
  "--db-path",
  "--model",
  "--grammars",
  "--max-file-bytes",
  "--checkpoint-every",
  "--exclude",
]);

function fail(message: string): Result<never, string> {
  return { ok: false, error: message };
}

function parseInteger(
  name: string,
  raw: string | undefined,
  min: number,
): Result<number | undefined, string> {
  if (raw === undefined) return { ok: true, value: undefined };
  if (!/^-?\d+$/.test(raw)) return fail(`${name} must be an integer, got "${raw}"`);
  const value = Number.parseInt(raw, 10);
  return value < min ? fail(`${name} must be at least ${min}, got ${value}`) : { ok: true, value };
}

/**
 * Parse `index-codebase` arguments. The repository is the single positional;
 * values of value-taking options are never mistaken for it. Value options
 * accept `--name value` and `--name=value`; unknown options are errors.
 */
export function parseIndexerArgs(argv: readonly string[]): Result<IndexerArgs, string> {
  const positionals: string[] = [];
  const flags = new Set<string>();
  const values = new Map<string, string[]>();
  for (let i = 0; i < argv.length; i++) {
    const token = argv[i] ?? "";
    if (token === "--") {
      positionals.push(...argv.slice(i + 1));
      break;
    }
    if (!token.startsWith("-") || token === "-") {
      positionals.push(token);
      continue;
    }
    const eq = token.indexOf("=");
    const name = eq === -1 ? token : token.slice(0, eq);
    if (BOOLEAN_FLAGS.has(name)) {
      if (eq !== -1) return fail(`${name} does not take a value`);
      flags.add(name);
      continue;
    }
    if (!VALUE_FLAGS.has(name)) return fail(`unknown option ${name}`);
    const value = eq === -1 ? argv[i + 1] : token.slice(eq + 1);
    if (eq === -1) i += 1;
    if (value === undefined || value === "" || (eq === -1 && value.startsWith("--"))) {
      return fail(`${name} needs a value`);
    }
    values.set(name, [...(values.get(name) ?? []), value]);
  }
  if (positionals.length > 1) {
    return fail(`expected one repository path, got: ${positionals.join(" ")}`);
  }
  const last = (name: string): string | undefined => values.get(name)?.at(-1);
  const ttl = parseInteger("--ttl", last("--ttl"), 1);
  if (!ttl.ok) return ttl;
  const maxBytes = parseInteger("--max-file-bytes", last("--max-file-bytes"), 1);
  if (!maxBytes.ok) return maxBytes;
  const checkpoint = parseInteger("--checkpoint-every", last("--checkpoint-every"), 1);
  if (!checkpoint.ok) return checkpoint;
  const args: IndexerArgs = {
    repo: positionals[0],
    force: flags.has("--force"),
    purgeOnly: flags.has("--purge-only"),
    purgeDead: flags.has("--purge-dead"),
    allowLegacyStore: flags.has("--allow-legacy-store"),
    purgeRepo: last("--purge-repo"),
    ttlDays: ttl.value ?? DEFAULT_TTL_DAYS,
    dbPath: last("--db-path"),
    model: last("--model"),
    grammarsDir: last("--grammars"),
    maxFileSizeBytes: maxBytes.value,
    checkpointEvery: checkpoint.value,
    excludeGlobs: values.get("--exclude") ?? [],
  };
  if (!args.purgeOnly && args.purgeRepo === undefined && args.repo === undefined) {
    return fail("missing <repo-path>");
  }
  return { ok: true, value: args };
}

/** Resolve `raw` to the canonical repo id (realpath); a clean error instead of a throw. */
export function resolveRepoPath(
  raw: string,
  realpath: (path: string) => string = (path) => realpathSync(path),
): Result<string, string> {
  try {
    return { ok: true, value: realpath(resolve(raw)) };
  } catch (err) {
    const reason = err instanceof Error ? err.message : String(err);
    return fail(`cannot resolve repository path "${raw}": ${reason}`);
  }
}
