# Ariadne indexer

The Bun/TypeScript indexer that writes the codebase store read by the ariadne server
(`crates/`). Moved from ai-coding `packages/codebase` (plus `packages/embeddings`,
copied) in M4. The ai-coding copy remains in place until M7.

## Run

Packaged (Nix; aarch64-darwin, x86_64-linux, aarch64-linux):

    nix build .#indexer --out-link result-indexer
    ./result-indexer/bin/index-codebase <repo> --ttl 3650

`result-*` links are git-ignored; `--no-link --print-out-paths` avoids the link
entirely. `packages.indexer` holds the sources (without any `*.test.ts`) and a hoisted
`node_modules` under `lib/ariadne-indexer`, installed by bun2nix from `indexer/bun.lock`
via the committed `indexer/bun.nix.generated`, and the launcher `bin/index-codebase`
(generated from `nix/index-codebase.in`). The launcher puts git on `PATH`, defaults
`ARIADNE_GRAMMARS_DIR` to the `packages.grammars` store path (all six grammars), sets
`BUN_RUNTIME_TRANSPILER_CACHE_PATH=0` unless it is set, and execs
`bun run --no-env-file --config=<package>/bunfig.toml` (a comment-only runtime config):
no `.env` or `bunfig.toml` from the caller's working directory is read, while relative
repository paths still resolve against it. Use the store path (basename
`index-codebase`) in `ARIADNE_REFRESH_CMD`. On Linux the prebuilt LanceDB addon is
patched with autoPatchelf; on darwin the package is not fixed up.

From a checkout (development):

    nix develop . --command bash -c 'cd indexer && bun install --frozen-lockfile'
    indexer/bin/index-codebase <repo> --ttl 3650

The `indexer/bin/index-codebase` dev shim runs `bun run --no-env-file src/indexer/cli.ts`,
so no `.env` from the caller's working directory is loaded. `ARIADNE_INDEXER_DIR`
overrides the indexer checkout directory and `ARIADNE_BUN` the bun binary used to run
it. The shim does not set `ARIADNE_GRAMMARS_DIR`.

After any change to `indexer/bun.lock`, regenerate `indexer/bun.nix.generated` (the
`bun-nix-fresh` check in `nix flake check` fails while it is stale). The file is
generated output: never edit or format it.

    nix develop . --command bash -c 'cd indexer && bun2nix -o bun.nix.generated'

## Options

    Usage: index-codebase <repo-path> [options]
           index-codebase --purge-only [--db-path <path>]
           index-codebase --purge-repo <path> [--db-path <path>]
    Options: --force --purge-dead --ttl <days> --db-path <path> --model <name>
             --grammars <dir> --max-file-bytes <n> --checkpoint-every <n> --exclude <glob>...
             --allow-legacy-store (write the pre-M4 ai-coding store; refused by default)
    Value options also accept --name=value.

- `--force` re-indexes all files, ignoring staleness hashes.
- `--purge-only` runs only the global dead-repo purge.
- `--purge-dead` also runs the global dead-repo purge after indexing.
- `--purge-repo <path>` removes all indexed chunks for a specific repo.
- `--ttl <days>` default 30.
- `--checkpoint-every <n>` default 200 (files per checkpoint; also every 60 s).
- `--max-file-bytes <n>` default 100000; larger files are skipped.
- `--exclude <glob>` is repeatable and uses gitignore syntax, on top of the repo's
  `.ai-coding-ignore`.

Unknown options and missing values are a usage error (exit 2), as are more than one
positional repository path, and a missing repository path when neither `--purge-only`
nor `--purge-repo` is given. `--ttl`, `--max-file-bytes` and `--checkpoint-every` must
be integers of at least 1; anything else (including non-numeric values) is exit 2.

## Configuration

| Variable | Default |
| --- | --- |
| `ARIADNE_DB_PATH` | `<XDG data>/ariadne/data/ariadne/codebase.lance` (same rule as `crates/ariadne-store/src/config.rs`, pinned by `crates/ariadne-store/fixtures/default-paths.json`) |
| `ARIADNE_TABLE` | `codebase` |
| `ARIADNE_EMBED_MODEL` | `nomic-embed-text` |
| `ARIADNE_OLLAMA_URL` | `http://127.0.0.1:11434` |
| `ARIADNE_GRAMMARS_DIR` | the `packages.grammars` store path under the Nix launcher; otherwise `~/.local/share/ai-coding/grammars` |

Command-line flags override these variables; empty values count as unset. Legacy
`AI_CODING_*` variables are never read. When ariadne runs this indexer as its refresh
command, the indexer inherits ariadne's own environment.

## Legacy-store guard

Before anything is written, the resolved db path (after `resolve` and a realpath of its
parent directory) is compared with the pre-M4 shared store
`~/.local/share/ai-coding/codebase.lance`. A match exits 3 and writes nothing, unless
`--allow-legacy-store` is passed. Do not pass that flag for normal work; it exists only
for a deliberate one-off write to the old store.

## Files next to the store

- `<db>.meta.json`: per-repo `lastIndexedAt` and `fileHashes`, written atomically.
  Checkpoints keep `lastIndexedAt` current; a first-seen repo gets the run's start time,
  never an empty value. An empty hash for a file means "no complete rows exist for it";
  it is re-indexed.
- `<db>.<table>.manifest.json`: `{model, dim, schema_version}` (schema_version 1 today).
  Stamped on the first run against a store that has none. A model incompatible with the
  stored one (compatible when the part before `:` matches and the tags match or one side
  has none; `latest` counts as untagged — pinned by
  `crates/ariadne-store/fixtures/model-compat.json`), or a mismatched `schema_version`,
  refuses to write.
- `<db>.refresh.lock`: an flock, re-locked on fd 0 when ariadne started the run,
  otherwise opened and locked directly.

## Safety

- Checkpoints every 200 files or 60 seconds, writing hashes in a blank-hash-first order
  so a crash mid-run leaves conservative state; files meta has never seen skip the
  per-file delete-then-insert, and a repo meta has never seen is cleared once up front.
- SIGINT/SIGTERM stops between files, flushes the last checkpoint, and exits 130.
- The dead-repo purge only runs with `--purge-dead` or `--purge-only` (opt-in).
- Exit codes: `0` ok, `1` failure (including a lock that cannot be opened and FFI being
  unavailable), `2` usage, `3` legacy store refused, `75` refresh lock busy,
  `130` interrupted.

## Troubleshooting

- `TreeSitterRuntimeError`: the `web-tree-sitter` install is broken; indexing aborts,
  but rows and meta from earlier checkpoints stay consistent.
- `WARN: grammars dir ... is missing`: tree-sitter grammars are unavailable, so every
  file uses fallback (paragraph) chunking.
- A manifest mismatch error: use a fresh `--db-path`, or re-index that model's content
  into a new store.
- `refresh lock ... is held by another index run`: another run is active; if not,
  check `lsof <db>.refresh.lock` for a leftover holder.
- Exit code 3: the resolved db path is the pre-M4 shared store; pass the `--db-path`
  you actually intend to write.

## Development

    nix develop . --command cargo fmt --all -- --check
    nix develop . --command cargo clippy --workspace --all-targets -- -D warnings
    nix develop . --command cargo test --workspace
    nix develop . --command cargo tarpaulin --workspace --fail-under 90
    nix build
    nix build .#indexer .#grammars --no-link --print-out-paths
    nix flake check
    nix develop . --command bash -c 'cd indexer && bun install --frozen-lockfile && bunx tsc --noEmit && bunx biome check . && bun test'

Tests are hermetic: a sandboxed `HOME` is preloaded, embedders are mocked, stores live
in tempdirs, and git is required on PATH.
