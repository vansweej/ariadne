/**
 * CLI entry point for the ariadne indexer (`indexer/bin/index-codebase`).
 *
 * Usage:
 *   index-codebase <repo-path> [options]
 *
 * Arguments:
 *   <repo-path>     Required (unless --purge-only / --purge-repo). The single
 *                   positional; option values are never taken as the repo.
 *
 * Options (value options also accept --name=value):
 *   --force                  Re-index all files, ignoring staleness hashes.
 *   --purge-only             Run only the global dead-repo purge.
 *   --purge-dead             Also run the global dead-repo purge after indexing.
 *   --purge-repo <path>      Remove all indexed chunks for a specific repo.
 *   --ttl <days>             TTL in days for stale-row purging (default: 30).
 *   --db-path <p>            Override the LanceDB path (default: ARIADNE_DB_PATH or XDG).
 *   --model <name>           Embedding model (default: ARIADNE_EMBED_MODEL or nomic-embed-text).
 *   --grammars <p>           Grammars directory (default: ARIADNE_GRAMMARS_DIR).
 *   --max-file-bytes <n>     Skip files exceeding this byte size (default: 100000).
 *   --checkpoint-every <n>   Files per checkpoint (default: 200; also every 60 s).
 *   --exclude <glob>         Gitignore-syntax pattern to exclude from vectorization,
 *                            on top of the repo's .ai-coding-ignore. Repeatable.
 *   --allow-legacy-store     Allow writing the pre-M4 ai-coding store (refused by default).
 *
 * Exit codes: 0 ok, 1 failure, 2 usage, 3 legacy store refused, 75 refresh lock
 * busy, 130 interrupted.
 */

/* v8 ignore start */
import { existsSync, realpathSync } from "node:fs";

import { OllamaEmbedder, isOllamaReachable } from "../embeddings";

import { ParserPool, TreeSitterRuntimeError } from "../chunking/parser-pool";
import { LEGACY_STORE_EXIT_CODE, isLegacyStore, resolveIndexerConfig } from "../config";
import { CodebaseStore, DEFAULT_TTL_DAYS } from "../store/codebase-store";
import { INDEXER_USAGE, parseIndexerArgs, resolveRepoPath } from "./args";
import { IndexInterruptedError, TotalExclusionError, indexCodebase } from "./index-codebase";
import { LOCK_BUSY_EXIT_CODE, acquireRefreshLock, lockPathFor } from "./lock";
import { purgeDeadRepos, purgeRepo } from "./purge";

const parsed = parseIndexerArgs(process.argv.slice(2));
if (!parsed.ok) {
  console.error(`ERROR: ${parsed.error}`);
  console.error(INDEXER_USAGE);
  process.exit(2);
}

const config = resolveIndexerConfig((key) => process.env[key]);
const force = parsed.value.force;
const purgeOnly = parsed.value.purgeOnly;
const purgeDead = parsed.value.purgeDead;
const purgeRepoArg = parsed.value.purgeRepo;
const ttlDays = parsed.value.ttlDays;
const dbPath = parsed.value.dbPath ?? config.dbPath;
const model = parsed.value.model ?? config.embedModel;
const grammarsDir = parsed.value.grammarsDir ?? config.grammarsDir;
const maxFileSizeBytes = parsed.value.maxFileSizeBytes;
const checkpointEvery = parsed.value.checkpointEvery;
const excludeGlobs = parsed.value.excludeGlobs;

/** Print `message` and exit non-zero; used for every fatal setup error. */
function fail(message: string, code = 1): never {
  console.error(`ERROR: ${message}`);
  process.exit(code);
}

// Refuse the pre-M4 shared store before anything (even the lock file) is
// created next to it; every writer mode passes through here.
const realpath = (path: string): string => realpathSync.native(path);
const legacyStore = isLegacyStore(dbPath, (key) => process.env[key], realpath);
if (legacyStore && !parsed.value.allowLegacyStore) {
  fail(
    `${dbPath} is the pre-M4 shared store; pass --allow-legacy-store to write it`,
    LEGACY_STORE_EXIT_CODE,
  );
}

// Every writer mode takes the refresh lock first. Under ariadne's refresh the
// locked description arrives on fd 0 and is re-locked there (see ./lock).
const lock = acquireRefreshLock(lockPathFor(dbPath));
if (!lock.ok) {
  fail(lock.error.message, lock.error.busy ? LOCK_BUSY_EXIT_CODE : 1);
}

const store = new CodebaseStore(dbPath, config.table);

// ── offline-safe handlers (no Ollama needed) ─────────────────────────────────

if (purgeOnly) {
  console.log(`💾  LanceDB path: ${dbPath}`);
  console.log("🧹  Running purge only (dead repos)…");

  await store.open();
  const deadRepos = await purgeDeadRepos(store);

  if (deadRepos.length > 0) {
    console.log(`🗑️   Removed dead repos (${deadRepos.length}):`);
    for (const repo of deadRepos) {
      console.log(`    • ${repo}`);
    }
  } else {
    console.log("✅  No dead repos found.");
  }
  console.log("\n✨  Done.");
  process.exit(0);
}

if (purgeRepoArg) {
  const resolvedPurgeRepo = resolveRepoPath(purgeRepoArg);
  if (!resolvedPurgeRepo.ok) {
    fail(resolvedPurgeRepo.error);
  }
  const repoPath = resolvedPurgeRepo.value;
  console.log(`💾  LanceDB path: ${dbPath}`);
  console.log(`🗑️   Purging repo: ${repoPath}…`);

  await store.open();
  await purgeRepo(store, repoPath);

  console.log(`✅  Purged all chunks for: ${repoPath}`);
  console.log("\n✨  Done.");
  process.exit(0);
}

// ── indexing (requires Ollama) ────────────────────────────────────────────────

console.log("🔍  Checking Ollama availability…");
const reachable = await isOllamaReachable(config.ollamaUrl);
if (!reachable) {
  console.error(`ERROR: Ollama is not reachable at ${config.ollamaUrl}`);
  console.error("    Start Ollama with: ollama serve");
  process.exit(1);
}

const repoArg = parsed.value.repo;
if (repoArg === undefined) {
  fail("missing <repo-path>");
}
const resolvedRepo = resolveRepoPath(repoArg);
if (!resolvedRepo.ok) {
  fail(resolvedRepo.error);
}
const repoPath = resolvedRepo.value;

console.log(`📂  Repository: ${repoPath}`);
console.log(`💾  LanceDB path: ${dbPath}`);
console.log(`🤖  Embedding model: ${model}`);
console.log(`📁  Grammars dir: ${grammarsDir}`);
if (force) console.log("⚡  Force mode: re-indexing all files");
if (ttlDays !== DEFAULT_TTL_DAYS) console.log(`⏱️   TTL: ${ttlDays} days`);
if (maxFileSizeBytes !== undefined) console.log(`📏  Max file size: ${maxFileSizeBytes} bytes`);
if (excludeGlobs.length > 0) console.log(`🚫  --exclude patterns: ${excludeGlobs.join(", ")}`);

const embedder = new OllamaEmbedder(model, config.ollamaUrl);
const pool = new ParserPool(grammarsDir);
if (!existsSync(grammarsDir)) {
  console.error(`WARN: grammars dir ${grammarsDir} is missing; all files use fallback chunks`);
}

// First SIGINT/SIGTERM: stop between files and flush the last checkpoint.
// A second signal exits at once. (ariadne's timeout uses SIGKILL instead.)
const controller = new AbortController();
const onSignal = (): void => {
  if (controller.signal.aborted) {
    process.exit(130);
  }
  controller.abort();
};
process.on("SIGINT", onSignal);
process.on("SIGTERM", onSignal);

try {
  const result = await indexCodebase(embedder, store, pool, repoPath, {
    force,
    ttlDays,
    maxFileSizeBytes,
    excludeGlobs,
    model,
    purgeDead,
    checkpointEvery,
    signal: controller.signal,
  });

  if (result.indexed.length > 0) {
    console.log(`\n✅  Indexed (${result.indexed.length}):`);
    for (const f of result.indexed) {
      console.log(`    • ${f}`);
    }
  }

  if (result.skipped.length > 0) {
    console.log(`\n⏭️   Skipped unchanged (${result.skipped.length})`);
  }

  if (result.oversized.length > 0) {
    console.log(`\n⚠️   Skipped oversized files (${result.oversized.length}):`);
    for (const f of result.oversized) {
      console.log(`    • ${f}`);
    }
  }

  if (result.ignoredCount > 0) {
    console.log(
      `\n🙈  Excluded from vectorization (${result.ignoredCount}) — ` +
        `patterns: [${result.ignorePatterns.join(", ")}]`,
    );
  }

  if (result.keepPatterns.length > 0) {
    console.log(`\n🔒  TTL-exempt patterns: [${result.keepPatterns.join(", ")}]`);
  }

  if (result.deleted.length > 0) {
    console.log(`\n🗑️   Removed deleted files (${result.deleted.length}):`);
    for (const f of result.deleted) {
      console.log(`    • ${f}`);
    }
  }

  if (result.deadRepos.length > 0) {
    console.log(`\n🧹  Purged dead repos (${result.deadRepos.length}):`);
    for (const repo of result.deadRepos) {
      console.log(`    • ${repo}`);
    }
  }

  if (result.indexed.length > 0) {
    const mix = `${result.treeSitterCount} tree-sitter, ${result.fallbackCount} fallback, ${result.degraded.length} degraded`;
    console.log(
      `\nChunking (${result.indexed.length} file(s)): ${mix}; ${result.embeddedChunkCount} chunk(s) embedded`,
    );
  }

  if (result.degraded.length > 0) {
    console.log(
      `\nWARN: ${result.degraded.length} file(s) have an installed grammar but fell back to paragraph chunks:`,
    );
    for (const f of result.degraded) {
      console.log(`    - ${f}`);
    }
  }

  if (
    result.indexed.length === 0 &&
    result.skipped.length === 0 &&
    result.deleted.length === 0 &&
    result.oversized.length === 0
  ) {
    console.log("\n⚠️   No files found. Is the repo empty or is git ls-files returning nothing?");
  }

  console.log(`\n✨  Done. Rows older than ${result.staleBefore} were purged.`);
} catch (err) {
  if (err instanceof TotalExclusionError) {
    console.error(`❌  ${err.message}`);
    console.error("    Nothing was indexed. The database was not touched.");
  } else if (err instanceof IndexInterruptedError) {
    console.error(`ERROR: ${err.message}`);
    process.exit(130);
  } else if (err instanceof TreeSitterRuntimeError) {
    console.error(`ERROR: ${err.message}`);
    console.error("    Indexing aborted; rows and meta from earlier checkpoints are consistent.");
    console.error("    See indexer/README.md Troubleshooting (TreeSitterRuntimeError).");
  } else {
    console.error("❌  Indexing failed:", err instanceof Error ? err.message : String(err));
  }
  process.exit(1);
}
/* v8 ignore stop */
