# Ariadne

Ariadne is an MCP server for semantic code lookup. Milestone M1 (this state) is a
read-only Rust reader of the codebase store written by the TypeScript indexer in
ai-coding: it embeds the query through Ollama and runs an L2 nearest-neighbour search
over the LanceDB table. It never creates, writes or deletes the data table.

Default database: `$HOME/.local/share/ai-coding/codebase.lance` (HOME only, like the TS
store). `AI_CODING_CODEBASE_DB` is deliberately not honoured (the TS CLI ignores it too);
`ARIADNE_DB_PATH` is the only override.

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
| `ARIADNE_DB_PATH` | `$HOME/.local/share/ai-coding/codebase.lance` |
| `ARIADNE_TABLE` | `codebase` |
| `ARIADNE_EMBED_MODEL` | `nomic-embed-text` |
| `ARIADNE_OLLAMA_URL` | `http://127.0.0.1:11434` |
| `ARIADNE_EMBED_TIMEOUT_SECS` | `60` |
| `ARIADNE_REFRESH_CMD` | empty (no refresh); whitespace-split, `{repo}` placeholder, repo appended if absent |
| `ARIADNE_REFRESH_TIMEOUT_SECS` | `30` |
| `ARIADNE_REFRESH_DEBOUNCE_SECS` | `30` |

Empty values count as unset.

## Single-writer rule

Exactly one process (the indexer) writes the store; Ariadne only reads it.

## Development

    nix develop --command cargo test --workspace
    nix build

Registration is managed by home-manager; set the MCP timeout above refresh plus embed
time.

## Roadmap

- M2: home-manager wiring.
- M3: move the Bun indexer into this repo with its own XDG store and manifest.
- M4: Nix packaging of the indexer.
- M5: retire the agora `codebase-retrieval` tool and home-manager wrappers.
- M6: remove `packages/codebase` from ai-coding.

Note: `CodeRecord` is shaped so a future, separate shared-LanceDB-crate project could
adopt it. That is not an Ariadne milestone.
