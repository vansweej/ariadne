# Ariadne

Ariadne is an MCP server for semantic code lookup. The Rust server (`crates/`) is a
read-only reader of the codebase store: it embeds the query through Ollama and runs an
L2 nearest-neighbour search over the LanceDB table. The store is written only by the Bun
indexer in `indexer/` (moved here from ai-coding in M4; see `indexer/README.md`), run by
hand or as the optional, bounded refresh command. The server never creates, writes or
deletes the data table itself.

Default database: `<data dir>/codebase.lance`, where the data dir is
`$XDG_DATA_HOME/ariadne/data/ariadne`, else `$HOME/.local/share/ariadne/data/ariadne`
(normally `~/.local/share/ariadne/data/ariadne/codebase.lance`). `ARIADNE_DB_PATH`
overrides it. The pre-M4 store `$HOME/.local/share/ai-coding/codebase.lance` is no longer
a default, and `AI_CODING_*` variables are not honoured.

## Tools

### `search`

Arguments: `query` (required), `workspace` (absolute repo path; omit to search every
indexed repo), `limit` (default 10, clamped to 1..=50), `refresh` (default true,
debounced).

Output is markdown. Each hit is a block:

    ### [i] path:start-end (kind: name)

    <chunk text>

Underscores in `kind` are rendered as spaces. When a symbol has a name but no kind the
suffix is ` (name)`; with no symbol there is no suffix. Blocks are joined with `---`
rules. Zero hits yield `No results found.`.

A reply may begin with a `NOTE:` line and a blank line when the index refresh failed or
is paused; the blocks after it are unchanged and come from the existing index.
`NO_INDEX:` replies never carry one. See [Refresh safety](#refresh-safety).

### `status`

Returns pretty JSON `{db_path, table, dim, embed_model, manifest, search_error, repos}`
with chunk and file counts and the latest index time per repo. It is a full scan
(O(rows)). `manifest` is the store manifest (`null` when absent), `embed_model` the
configured `ARIADNE_EMBED_MODEL`, and `search_error` says why `search` is refused, if it
is. Without a store `dim`, `embed_model`, `manifest` and `search_error` are `null` and
`repos` is empty.

## The `NO_INDEX:` contract

When a repository is not indexed (or the path does not exist, or there is no store at
all) `search` replies with text starting with `NO_INDEX:`, for example
`NO_INDEX: /path not vectorized - use grep or run index-codebase`. Consumers match on the
prefix only and should fall back to grep. The repo label is `(global)` when no
`workspace` is given. A missing store yields `NO_INDEX:` rather than a crash.

## Configuration

| Variable | Default |
| --- | --- |
| `ARIADNE_DB_PATH` | `~/.local/share/ariadne/data/ariadne/codebase.lance` (XDG rule above) |
| `ARIADNE_TABLE` | `codebase` |
| `ARIADNE_EMBED_MODEL` | `nomic-embed-text` |
| `ARIADNE_OLLAMA_URL` | `http://127.0.0.1:11434` |
| `ARIADNE_EMBED_TIMEOUT_SECS` | `60` |
| `ARIADNE_REFRESH_CMD` | empty (no refresh); whitespace-split, no shell (`sh -c '...'` is not supported); `{repo}` placeholder, repo appended if absent; for `index-codebase` the repo must be the first positional (`index-codebase {repo} --ttl 3650`), otherwise refresh is disabled; renamed wrappers only get a warning; `--force`, `--purge-dead`, `--purge-only` and `--purge-repo` (also as `--name=value`) disable refresh (forced runs and purges are manual-only); a `--db-path VALUE` or `--db-path=VALUE` different from `ARIADNE_DB_PATH`, or a `--db-path` without a value, triggers a warning; without `--db-path` the indexer inherits `ARIADNE_DB_PATH` from ariadne's environment; the indexer refuses to write the pre-M4 store `~/.local/share/ai-coding/codebase.lance` (exit 3) |
| `ARIADNE_REFRESH_TIMEOUT_SECS` | `30` (1..=300); on expiry the whole process group is SIGKILLed and reaped; refresh for that repo is then paused until that repo's `lastIndexedAt` in `<db>.meta.json` changes (a completed index run of that repo) or ariadne restarts |
| `ARIADNE_REFRESH_DEBOUNCE_SECS` | `30`; `0` disables |
| `ARIADNE_REFRESH_BACKOFF_SECS` | `600` (1..=86400); per-repo pause after a failed (non-timeout) refresh; in memory |

Empty values count as unset. Invalid refresh values fall back to the default with a
warning on stderr.

Refresh lock: `<ARIADNE_DB_PATH or default>.refresh.lock`, created on the first refresh
and never deleted (safe to leave in place).

Manifest: `<db>.<table>.manifest.json` (`{model, dim, schema_version}`), written
atomically by the indexer. At startup the reader warns when it is absent (pre-M4
stores) and warns and uses the stored width when `dim` differs. When the manifest names
a model incompatible with `ARIADNE_EMBED_MODEL`, or has an older `schema_version`, the
server still starts: `search` returns an error reply naming both models (or the
version), and `status` keeps working. Model names are compatible when the part before
`:` is equal and the tags are equal or one side has none (`latest` counts as none), so
`nomic-embed-text:v1.5` matches `nomic-embed-text`. A newer `schema_version` or an
unparsable manifest stops the server at startup.

## Refresh safety

With `ARIADNE_REFRESH_CMD` set, `search` with a `workspace` of a warm repo refreshes
that repo's index first (unless `refresh` is `false`). The search always runs, on the
existing index if the refresh did not succeed.

- **Timeout.** The command runs in its own process group (Unix only). On timeout the
  whole group is SIGKILLed and the leader is reaped before the next refresh can start,
  so a timed-out or cancelled run leaves no indexer behind. If ariadne itself is killed
  (SIGKILL), the indexer keeps running, but it keeps holding the refresh lock, so no
  second refresh starts until it exits.
- **Single runner, across processes.** Every MCP client starts its own ariadne process.
  A refresh first takes an in-process lock, then an exclusive non-blocking `flock` on
  `<db>.refresh.lock`. There is one lock per db, covering all repos, because every index
  run rewrites the global meta file. If either lock
  is held, the search skips its refresh and never waits. This is logged on stderr as
  `busy`; there is no note, and no debounce or pause is recorded. If the lock stays busy
  for longer than any run may take (timeout maximum plus reap bound, 305 s), stderr also
  logs `every refresh attempt for <n>s found refresh lock <path> busy; if no index run is
  active, a leftover process holds it (check: lsof <path>)`.
- **The lock goes with the indexer.** The refresh command gets the lock file as its
  stdin; it never reads it. So the lock stays held while the indexer runs, or while any
  descendant that kept that fd runs. A timeout kill of the process group releases it.
  Kill a leftover holder to unblock refreshes.
- **Fail closed.** If the lock file cannot be opened or locked for any reason other than
  "busy", the command is not started. The reply carries
  `failed (refresh lock could not be taken)`, and the repo is paused for
  `ARIADNE_REFRESH_BACKOFF_SECS`.
- **Who takes the lock.** Every run of the in-repo indexer (`indexer/`), manual or
  scheduled, takes the same lock: on fd 0 when ariadne started it, otherwise on its own
  open of the lock file. It exits with code 75 when the lock is busy and with code 1
  when the lock cannot be taken for another reason. The legacy ai-coding indexer and
  the agora `codebase-retrieval` tool do not, but after the M4 cutover they write the
  old store under `~/.local/share/ai-coding/`, not this one. `flock` is not reliable on
  NFS; keep the db on a local disk.
- **Stderr tail.** If a background descendant keeps the stderr pipe open, the logged
  stderr tail is empty after a 1 s grace.
- **Pauses.** A failed (non-timeout) refresh pauses that repo for
  `ARIADNE_REFRESH_BACKOFF_SECS`. A timeout pauses it until that repo's own
  `lastIndexedAt` in `<db>.meta.json` changes, or ariadne restarts; index runs of other
  repos rewrite the same file but do not clear the pause. A killed run keeps the rows
  and meta of its last checkpoint (every 200 files or 60 s), but `lastIndexedAt` only
  changes when a run completes, so the pause lasts until a manual run finishes; that
  run only redoes the remaining files.
- **Meta path.** The meta file is `<ARIADNE_DB_PATH or default>.meta.json`. If the
  refresh template passes a different `--db-path`, a manual run cannot clear a timeout
  pause before restart; ariadne warns about this at startup. The refresh lock is derived
  from the same db path, so a template `--db-path` that differs is not protected by it.
- **Notes.** The reply starts with one of these lines (`{cmd}` is the configured
  refresh command rendered for the repo; with the recommended configuration it reads
  `index-codebase <repo> --ttl 3650`):

        NOTE: index refresh for {repo} timed out after {n}s and was stopped; automatic refresh for this repo is paused until the index has been rebuilt manually or ariadne restarts; results below come from the existing index and may be stale. To update it, run: {cmd}
        NOTE: index refresh for {repo} failed ({reason}); results below come from the existing index and may be stale. To update it, run: {cmd}
        NOTE: index refresh for {repo} is paused for {n}s after a failed refresh; results below come from the existing index and may be stale. To update it, run: {cmd}
        NOTE: index refresh for {repo} is paused until the index has been rebuilt manually or ariadne restarts (the last refresh timed out); results below come from the existing index and may be stale. To update it, run: {cmd}

  A debounced or busy refresh produces no note.
- **MCP timeout budget.** Refresh timeout + 5 s (reaping) + `ARIADNE_EMBED_TIMEOUT_SECS`
  must stay below the MCP tool timeout. With the defaults that is 95 s, below 120000 ms.
- **Why `--ttl 3650`.** After indexing, the TTL sweep deletes the refreshed repo's rows
  whose `indexed_at` is older than the TTL (default 30 days), which hits unchanged files
  unless `.ai-coding-keep` matches them. `--ttl 3650` keeps those rows. It does not
  protect other repos.
- **Dead-repo sweep.** Opt-in since M4: the indexer's global dead-repo purge (delete
  every `repo_id` whose root path is missing) only runs with `--purge-dead` or
  `--purge-only`. A refresh only sweeps the refreshed repo's stale rows.
- **Refresh writes.** Even a refresh of an unchanged tree rewrites `indexed_at` on all
  of that repo's rows and rewrites `meta.json`.
- **`--force`.** A `--force` token in the template disables refresh entirely: a forced
  run re-embeds every file and would hold the refresh lock for minutes, and a timed one
  would be killed and pause the repo. Forced runs are manual-only.
- **Purges.** `--purge-dead`, `--purge-only` and `--purge-repo` tokens (also in the
  `--name=value` form) disable refresh too: a refresh must only touch the refreshed
  repo, and purges are manual-only.

## Single-writer rule

The indexer in `indexer/` is the only writer of the store; Ariadne's own code only reads
it. Every indexer run takes the cross-process refresh lock, whether ariadne started it
or not, so refreshes, manual and scheduled runs never overlap. Legacy ai-coding writers
do not take the lock; after the M4 cutover they write a different (old) store, which the
in-repo indexer refuses to write unless `--allow-legacy-store` is passed (exit 3).

## Development

    nix develop --command cargo test --workspace
    nix build
    nix build .#indexer .#grammars --no-link --print-out-paths
    nix flake check
    nix develop --command bash -c 'cd indexer && bun install --frozen-lockfile && bunx tsc --noEmit && bunx biome check . && bun test'

Registration is managed by home-manager; set the MCP timeout above refresh plus embed
time.

## Roadmap

- M1: read-only MCP server (`search`, `status`). Done.
- M2: home-manager wiring. Done.
- M3: safe index refresh (kill-on-timeout, backoff, hint). Done.
- M3.1: cross-process refresh lock. Done.
- M4: move the Bun indexer into this repo with its own XDG store and manifest. Done.
- M5: Nix packaging of the indexer (`packages.indexer`, `packages.grammars`). Done.
- M6: retire the agora `codebase-retrieval` tool and home-manager wrappers.
- M7: remove `packages/codebase` from ai-coding.

(M4 to M7 were M3 to M6 before the safe-refresh milestone.)

Note: `CodeRecord` is shaped so a future, separate shared-LanceDB-crate project could
adopt it. That is not an Ariadne milestone.
