# Ariadne

Ariadne is an MCP server for semantic code lookup. Milestones M1 to M3 (this state) are
a read-only Rust reader of the codebase store written by the TypeScript indexer in
ai-coding, plus an optional, bounded external refresh: it embeds the query through
Ollama and runs an L2 nearest-neighbour search over the LanceDB table. It never creates,
writes or deletes the data table itself; the optional refresh command is the indexer.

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

Returns pretty JSON `{db_path, table, dim, repos}` with chunk and file counts and the
latest index time per repo. It is a full scan (O(rows)). Without a store `dim` is `null`
and `repos` is empty.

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
| `ARIADNE_REFRESH_CMD` | empty (no refresh); whitespace-split, no shell (`sh -c '...'` is not supported); `{repo}` placeholder, repo appended if absent; for `index-codebase` the repo must be the first positional (`index-codebase {repo} --ttl 3650`), otherwise refresh is disabled; renamed wrappers only get a warning; `--force` disables refresh (forced runs are manual-only); a `--db-path` different from `ARIADNE_DB_PATH` triggers a warning; `--db-path=VALUE` (ignored by the indexer), or no `--db-path` while `ARIADNE_DB_PATH` is non-default, also triggers a warning |
| `ARIADNE_REFRESH_TIMEOUT_SECS` | `30` (1..=300); on expiry the whole process group is SIGKILLed and reaped; refresh for that repo is then paused until that repo's `lastIndexedAt` in `<db>.meta.json` changes (a completed index run of that repo) or ariadne restarts |
| `ARIADNE_REFRESH_DEBOUNCE_SECS` | `30`; `0` disables |
| `ARIADNE_REFRESH_BACKOFF_SECS` | `600` (1..=86400); per-repo pause after a failed (non-timeout) refresh; in memory |

Empty values count as unset. Invalid refresh values fall back to the default with a
warning on stderr.

Refresh lock: `<ARIADNE_DB_PATH or default>.refresh.lock`, created on the first refresh
and never deleted (safe to leave in place).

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
  run rewrites the global meta file and runs the global dead-repo purge. If either lock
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
- **Not covered yet.** Manual `index-codebase` runs, scheduled index runs, and the legacy
  `codebase-retrieval` tool (which refreshes by default) do not take this lock until the
  ai-coding side does. Do not run them while ariadne refresh is enabled. `flock` is not
  reliable on NFS; keep the db on a local disk.
- **Stderr tail.** If a background descendant keeps the stderr pipe open, the logged
  stderr tail is empty after a 1 s grace.
- **Pauses.** A failed (non-timeout) refresh pauses that repo for
  `ARIADNE_REFRESH_BACKOFF_SECS`. A timeout pauses it until that repo's own
  `lastIndexedAt` in `<db>.meta.json` changes, or ariadne restarts; index runs of other
  repos rewrite the same file but do not clear the pause. A killed run saves nothing,
  so retrying would only repeat the stall.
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
- **Dead-repo sweep.** Every completed refresh also runs the indexer's global dead-repo
  purge. Any `repo_id` whose root path is missing (unmounted volume, removed worktree)
  is wiped from the shared index on the next refreshing search of any repo.
- **Refresh writes.** Even a refresh of an unchanged tree rewrites `indexed_at` on all
  of that repo's rows and rewrites `meta.json`.
- **`--force`.** A `--force` token in the template disables refresh entirely: a timed
  forced run can lose rows and an untimed one would hold the refresh lock for minutes.
  Forced runs are manual-only.

## Single-writer rule

The indexer is the only writer of the store; Ariadne's own code only reads it. With
`ARIADNE_REFRESH_CMD` set, Ariadne starts the indexer under the cross-process refresh
lock. Manual, scheduled and legacy (`codebase-retrieval`) index runs are other writers,
and that lock does not cover them yet.

## Development

    nix develop --command cargo test --workspace
    nix build
    nix develop --command bash -c 'cd indexer && bun install --frozen-lockfile && bunx tsc --noEmit && bunx biome check . && bun test'

Registration is managed by home-manager; set the MCP timeout above refresh plus embed
time.

## Roadmap

- M1: read-only MCP server (`search`, `status`). Done.
- M2: home-manager wiring. Done.
- M3: safe index refresh (kill-on-timeout, backoff, hint). Done.
- M3.1: cross-process refresh lock. Done.
- M4: move the Bun indexer into this repo with its own XDG store and manifest.
- M5: Nix packaging of the indexer.
- M6: retire the agora `codebase-retrieval` tool and home-manager wrappers.
- M7: remove `packages/codebase` from ai-coding.

(M4 to M7 were M3 to M6 before the safe-refresh milestone.)

Note: `CodeRecord` is shaped so a future, separate shared-LanceDB-crate project could
adopt it. That is not an Ariadne milestone.
