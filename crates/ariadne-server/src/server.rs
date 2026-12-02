//! MCP server exposing `search` and `status` over the codebase index.

use std::sync::Arc;

use ariadne_store::embed::Embedder;
use ariadne_store::error::StoreError;
use ariadne_store::reader::CodebaseReader;
use rmcp::{
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, Content, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, ServerHandler,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::refresh::{ceil_secs, BackoffUntil, RefreshError, RefreshStatus, Refresher};
use crate::render::{default_hint_command, no_index_message, refresh_note, render_hits, with_note};

/// Arguments of the `search` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Natural-language query.
    pub query: String,
    /// Absolute path of the repository to search; omit to search every indexed repository.
    pub workspace: Option<String>,
    /// Maximum number of results (default 10, clamped to 1..=50).
    pub limit: Option<usize>,
    /// Refresh the index before searching (default true; debounced).
    pub refresh: Option<bool>,
}

/// Arguments of the `status` tool (none).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatusArgs {}

/// The Ariadne MCP server.
#[derive(Clone)]
pub struct AriadneServer {
    reader: Option<Arc<CodebaseReader>>,
    embedder: Arc<dyn Embedder>,
    refresher: Arc<dyn Refresher>,
    db_path: String,
    table: String,
    tool_router: ToolRouter<Self>,
}

fn internal(e: &StoreError) -> rmcp::ErrorData {
    rmcp::ErrorData::internal_error(e.to_string(), None)
}

fn log_refresh(repo: &str, result: &Result<RefreshStatus, RefreshError>) {
    match result {
        Ok(RefreshStatus::Refreshed) => {}
        Ok(RefreshStatus::Debounced) => {
            eprintln!("ariadne: refresh skipped for {repo}: debounced");
        }
        Ok(RefreshStatus::Busy) => eprintln!("ariadne: refresh skipped for {repo}: busy"),
        Ok(RefreshStatus::BackedOff {
            until: BackoffUntil::Window { remaining },
        }) => eprintln!(
            "ariadne: refresh skipped for {repo}: backing off for {}s",
            ceil_secs(*remaining)
        ),
        Ok(RefreshStatus::BackedOff {
            until: BackoffUntil::ManualIndex,
        }) => eprintln!("ariadne: refresh skipped for {repo}: paused until a manual index run"),
        Err(e) => eprintln!("ariadne: refresh failed for {repo}: {e}"),
    }
}

fn text(body: String) -> CallToolResult {
    CallToolResult::success(vec![Content::text(body)])
}

/// A tool-level error reply: shown to the caller, unlike a protocol error.
fn tool_error(body: String) -> CallToolResult {
    CallToolResult::error(vec![Content::text(body)])
}

#[tool_router]
impl AriadneServer {
    /// Create a server; `reader` is `None` when no store exists yet.
    pub fn new(
        reader: Option<Arc<CodebaseReader>>,
        embedder: Arc<dyn Embedder>,
        refresher: Arc<dyn Refresher>,
        db_path: String,
        table: String,
    ) -> Self {
        Self {
            reader,
            embedder,
            refresher,
            db_path,
            table,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Semantic search over an indexed codebase. Returns markdown blocks; a reply starting with NO_INDEX: means the repo is not indexed. A reply may start with a NOTE: line when the index refresh failed or is paused; results then come from the existing index."
    )]
    async fn search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let label = match &args.workspace {
            Some(raw) => match tokio::fs::canonicalize(raw).await {
                Ok(path) => path.to_string_lossy().to_string(),
                Err(_) => return Ok(text(no_index_message(raw))),
            },
            None => "(global)".to_string(),
        };
        let Some(reader) = &self.reader else {
            return Ok(text(no_index_message(&label)));
        };
        if let Err(e) = reader.ensure_searchable() {
            return Ok(tool_error(format!("ERROR: {e}")));
        }
        let repo = args.workspace.as_ref().map(|_| label.as_str());
        let mut note: Option<String> = None;
        if let Some(repo) = repo {
            if !reader.has_repo(repo).await.map_err(|e| internal(&e))? {
                return Ok(text(no_index_message(&label)));
            }
            if args.refresh != Some(false) {
                let result = self.refresher.refresh(repo).await;
                log_refresh(repo, &result);
                let cmd = self
                    .refresher
                    .hint_command(repo)
                    .unwrap_or_else(|| default_hint_command(repo));
                note = refresh_note(repo, &result, &cmd);
                if note.is_some() {
                    eprintln!("ariadne: hint: {cmd}");
                }
            }
        }
        let vectors = self
            .embedder
            .embed(std::slice::from_ref(&args.query))
            .await
            .map_err(|e| internal(&e))?;
        let Some(vector) = vectors.first() else {
            return Err(rmcp::ErrorData::internal_error(
                "embedder returned no vectors".to_string(),
                None,
            ));
        };
        let limit = args.limit.unwrap_or(10).clamp(1, 50);
        let hits = reader
            .search(vector, repo, limit)
            .await
            .map_err(|e| internal(&e))?;
        Ok(text(with_note(note.as_deref(), render_hits(&hits))))
    }

    #[tool(
        description = "Index status: database path, table, embedding width and per-repo counts as JSON."
    )]
    async fn status(
        &self,
        Parameters(StatusArgs {}): Parameters<StatusArgs>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let body = match &self.reader {
            Some(reader) => {
                let repos = reader.status().await.map_err(|e| internal(&e))?;
                serde_json::json!({
                    "db_path": self.db_path,
                    "table": self.table,
                    "dim": reader.dim(),
                    "embed_model": reader.embed_model(),
                    "manifest": reader.manifest(),
                    "search_error": reader.ensure_searchable().err().map(|e| e.to_string()),
                    "repos": repos,
                })
            }
            None => serde_json::json!({
                "db_path": self.db_path,
                "table": self.table,
                "dim": null,
                "embed_model": null,
                "manifest": null,
                "search_error": null,
                "repos": [],
            }),
        };
        let pretty = serde_json::to_string_pretty(&body)
            .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;
        Ok(text(pretty))
    }
}

#[tool_handler]
impl ServerHandler for AriadneServer {
    fn get_info(&self) -> ServerInfo {
        let mut names: Vec<String> = self
            .tool_router
            .list_all()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        let instructions = format!(
            "Codebase semantic search (tools: {}). `search` returns markdown blocks; a reply \
             starting with `NO_INDEX:` means the repository is not indexed, so fall back to \
             grep. A leading `NOTE:` line means the index refresh failed or is paused; the hits \
             come from the existing index. `status` returns JSON.",
            names.join(", ")
        );
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(instructions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::{NoRefresh, RefreshError};
    use ariadne_store::config::StoreConfig;
    use ariadne_store::embed::FakeEmbedder;
    use ariadne_store::manifest::manifest_path_for;
    use ariadne_store::record::CodeRecord;
    use arrow_array::types::Float32Type;
    use arrow_array::{
        Array, FixedSizeListArray, Int32Array, RecordBatch, RecordBatchIterator, StringArray,
    };
    use rmcp::model::RawContent;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type Outcome = Result<RefreshStatus, RefreshError>;

    struct RecordingRefresher {
        calls: AtomicUsize,
        outcome: Outcome,
        hint: Option<String>,
    }

    #[async_trait::async_trait]
    impl Refresher for RecordingRefresher {
        async fn refresh(&self, _repo: &str) -> Outcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.outcome.clone()
        }

        fn hint_command(&self, _repo: &str) -> Option<String> {
            self.hint.clone()
        }
    }

    fn refreshed() -> Outcome {
        Ok(RefreshStatus::Refreshed)
    }

    fn record(repo: &str, i: u8) -> CodeRecord {
        CodeRecord {
            repo_id: repo.to_string(),
            file_path: format!("f{i}.rs"),
            symbol_name: Some(format!("sym{i}")),
            symbol_kind: Some("function".to_string()),
            chunk_index: i32::from(i),
            start_line: 1,
            end_line: 2,
            text: format!("body {i}"),
            content_hash: "h".to_string(),
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            vector: vec![f32::from(i), 1.0, 0.0, 0.0],
        }
    }

    fn batch(rows: &[CodeRecord]) -> RecordBatch {
        let s = |f: fn(&CodeRecord) -> String| {
            Arc::new(StringArray::from_iter_values(rows.iter().map(f))) as Arc<dyn Array>
        };
        let i = |f: fn(&CodeRecord) -> i32| {
            Arc::new(Int32Array::from_iter_values(rows.iter().map(f))) as Arc<dyn Array>
        };
        let vectors = FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
            rows.iter()
                .map(|r| Some(r.vector.iter().copied().map(Some).collect::<Vec<_>>())),
            4,
        );
        RecordBatch::try_new(
            CodeRecord::schema(4).expect("schema"),
            vec![
                Arc::new(vectors),
                s(|r| r.text.clone()),
                s(|r| r.repo_id.clone()),
                s(|r| r.file_path.clone()),
                s(|r| r.symbol_name.clone().unwrap_or_default()),
                s(|r| r.symbol_kind.clone().unwrap_or_default()),
                i(|r| r.chunk_index),
                i(|r| r.start_line),
                i(|r| r.end_line),
                s(|r| r.content_hash.clone()),
                s(|r| r.indexed_at.clone()),
            ],
        )
        .expect("batch")
    }

    async fn seed(dir: &Path, rows: &[CodeRecord]) {
        let conn = lancedb::connect(&dir.to_string_lossy())
            .execute()
            .await
            .expect("connect");
        let schema = CodeRecord::schema(4).expect("schema");
        let table = conn
            .create_empty_table("codebase", schema.clone())
            .execute()
            .await
            .expect("create");
        let reader: Box<dyn arrow_array::RecordBatchReader + Send> =
            Box::new(RecordBatchIterator::new(vec![Ok(batch(rows))], schema));
        table.add(reader).execute().await.expect("add");
    }

    struct Fixture {
        _db: tempfile::TempDir,
        repo_dir: tempfile::TempDir,
        repo: String,
        server: AriadneServer,
        refresher: Arc<RecordingRefresher>,
    }

    async fn fixture(count: u8, outcome: Outcome) -> Fixture {
        fixture_hint(count, outcome, None).await
    }

    async fn fixture_hint(count: u8, outcome: Outcome, hint: Option<&str>) -> Fixture {
        let db = tempfile::tempdir().expect("db");
        let repo_dir = tempfile::tempdir().expect("repo");
        let repo = repo_dir
            .path()
            .canonicalize()
            .expect("canon")
            .to_string_lossy()
            .to_string();
        let rows: Vec<CodeRecord> = (0..count).map(|i| record(&repo, i)).collect();
        seed(db.path(), &rows).await;
        let db_path = db.path().to_string_lossy().to_string();
        let cfg = StoreConfig::from_env(&|k| (k == "ARIADNE_DB_PATH").then(|| db_path.clone()));
        let reader = CodebaseReader::open(&cfg).await.expect("open");
        let refresher = Arc::new(RecordingRefresher {
            calls: AtomicUsize::new(0),
            outcome,
            hint: hint.map(str::to_string),
        });
        let server = AriadneServer::new(
            Some(Arc::new(reader)),
            Arc::new(FakeEmbedder { dim: 4 }),
            refresher.clone(),
            db_path,
            "codebase".to_string(),
        );
        Fixture {
            _db: db,
            repo_dir,
            repo,
            server,
            refresher,
        }
    }

    fn body(result: &CallToolResult) -> String {
        match &result.content[0].raw {
            RawContent::Text(t) => t.text.clone(),
            _ => String::new(),
        }
    }

    fn args(query: &str, workspace: Option<&str>) -> SearchArgs {
        SearchArgs {
            query: query.to_string(),
            workspace: workspace.map(str::to_string),
            limit: None,
            refresh: None,
        }
    }

    async fn run(server: &AriadneServer, a: SearchArgs) -> String {
        body(&server.search(Parameters(a)).await.expect("search"))
    }

    #[tokio::test]
    async fn search_cold_repo_returns_no_index() {
        let f = fixture(2, refreshed()).await;
        let other = tempfile::tempdir().expect("other");
        let raw = other.path().to_string_lossy().to_string();
        let out = run(&f.server, args("q", Some(&raw))).await;
        assert!(out.starts_with("NO_INDEX:"));
        assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn search_unknown_path_returns_no_index() {
        let f = fixture(2, refreshed()).await;
        let out = run(&f.server, args("q", Some("/nonexistent/ariadne/path"))).await;
        assert_eq!(
            out,
            "NO_INDEX: /nonexistent/ariadne/path not vectorized - use grep or run index-codebase"
        );
    }

    #[tokio::test]
    async fn search_warm_repo_returns_blocks() {
        let f = fixture(3, refreshed()).await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out.starts_with("### [1] "));
        assert!(out.contains("(function: sym"));
        assert!(out.contains("\n\n---\n\n"));
        drop(f.repo_dir);
    }

    #[tokio::test]
    async fn search_refresh_true_invokes_refresher() {
        let f = fixture(2, refreshed()).await;
        run(&f.server, args("q", Some(&f.repo))).await;
        assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn search_refresh_false_skips_refresher() {
        let f = fixture(2, refreshed()).await;
        let mut a = args("q", Some(&f.repo));
        a.refresh = Some(false);
        run(&f.server, a).await;
        assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn search_refresh_failure_still_searches() {
        let f = fixture(
            2,
            Err(RefreshError::Exit {
                code: Some(1),
                stderr_tail: "boom".to_string(),
            }),
        )
        .await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out.starts_with("NOTE: "));
        assert!(out.contains("\n\n### [1] "));
        assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 1);
    }

    fn timeout() -> Outcome {
        Err(RefreshError::Timeout {
            after: std::time::Duration::from_secs(30),
        })
    }

    #[tokio::test]
    async fn search_refresh_timeout_prepends_note() {
        let f = fixture(2, timeout()).await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out.starts_with(&format!(
            "NOTE: index refresh for {} timed out after 30s",
            f.repo
        )));
        let first = out.lines().next().expect("first line");
        assert!(first.ends_with(&format!(
            "To update it, run: {}",
            default_hint_command(&f.repo)
        )));
        assert!(out.contains("\n\n### [1] "));
    }

    #[tokio::test]
    async fn search_note_uses_configured_hint() {
        let f = fixture_hint(2, timeout(), Some("idx /r --db-path /d")).await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out
            .lines()
            .next()
            .is_some_and(|l| l.ends_with("To update it, run: idx /r --db-path /d")));
    }

    #[tokio::test]
    async fn search_refresh_window_backoff_prepends_note() {
        let f = fixture(
            2,
            Ok(RefreshStatus::BackedOff {
                until: BackoffUntil::Window {
                    remaining: std::time::Duration::from_secs(5),
                },
            }),
        )
        .await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out.contains("is paused for 5s after a failed refresh"));
        assert!(out.contains("\n\n### [1] "));
    }

    #[tokio::test]
    async fn search_refresh_sticky_backoff_prepends_note() {
        let f = fixture(
            2,
            Ok(RefreshStatus::BackedOff {
                until: BackoffUntil::ManualIndex,
            }),
        )
        .await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out.contains("(the last refresh timed out)"));
        assert!(out.contains("\n\n### [1] "));
    }

    #[tokio::test]
    async fn search_refresh_busy_has_no_note() {
        let f = fixture(2, Ok(RefreshStatus::Busy)).await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out.starts_with("### [1] "));
    }

    #[tokio::test]
    async fn search_refresh_ok_has_no_note() {
        let f = fixture(2, refreshed()).await;
        let out = run(&f.server, args("q", Some(&f.repo))).await;
        assert!(out.starts_with("### [1] "));
    }

    #[tokio::test]
    async fn search_cold_repo_never_has_note() {
        let f = fixture(2, timeout()).await;
        let other = tempfile::tempdir().expect("other");
        let raw = other.path().to_string_lossy().to_string();
        let out = run(&f.server, args("q", Some(&raw))).await;
        assert!(out.starts_with("NO_INDEX:"));
        assert!(!out.contains("NOTE:"));
        assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn search_refresh_false_has_no_note() {
        let f = fixture(2, timeout()).await;
        let mut a = args("q", Some(&f.repo));
        a.refresh = Some(false);
        let out = run(&f.server, a).await;
        assert!(!out.contains("NOTE:"));
        assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn search_skipped_refresh_statuses_still_search() {
        let skips = [
            RefreshStatus::Debounced,
            RefreshStatus::Busy,
            RefreshStatus::BackedOff {
                until: BackoffUntil::Window {
                    remaining: std::time::Duration::from_secs(5),
                },
            },
            RefreshStatus::BackedOff {
                until: BackoffUntil::ManualIndex,
            },
        ];
        for status in skips {
            let f = fixture(2, Ok(status)).await;
            let out = run(&f.server, args("q", Some(&f.repo))).await;
            assert!(out.contains("### [1] "), "{status:?}");
            assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn search_without_workspace_searches_all() {
        let f = fixture(2, refreshed()).await;
        let out = run(&f.server, args("q", None)).await;
        assert!(out.starts_with("### [1] "));
        assert_eq!(f.refresher.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn search_clamps_limit() {
        let f = fixture(60, refreshed()).await;
        let mut a = args("q", None);
        a.limit = Some(1000);
        assert_eq!(run(&f.server, a).await.matches("### [").count(), 50);
        let mut a = args("q", None);
        a.limit = Some(0);
        assert_eq!(run(&f.server, a).await.matches("### [").count(), 1);
        assert_eq!(
            run(&f.server, args("q", None))
                .await
                .matches("### [")
                .count(),
            10
        );
    }

    fn storeless() -> AriadneServer {
        AriadneServer::new(
            None,
            Arc::new(FakeEmbedder { dim: 4 }),
            Arc::new(NoRefresh),
            "/none".to_string(),
            "codebase".to_string(),
        )
    }

    #[tokio::test]
    async fn search_without_store_returns_no_index() {
        let server = storeless();
        let dir = tempfile::tempdir().expect("dir");
        let canon = dir
            .path()
            .canonicalize()
            .expect("canon")
            .to_string_lossy()
            .to_string();
        let out = run(&server, args("q", Some(&canon))).await;
        assert_eq!(out, no_index_message(&canon));
        let out = run(&server, args("q", None)).await;
        assert_eq!(
            out,
            "NO_INDEX: (global) not vectorized - use grep or run index-codebase"
        );
    }

    #[tokio::test]
    async fn status_lists_repos() {
        let f = fixture(3, refreshed()).await;
        let r = f
            .server
            .status(Parameters(StatusArgs {}))
            .await
            .expect("status");
        let v: serde_json::Value = serde_json::from_str(&body(&r)).expect("json");
        assert_eq!(v["dim"], 4);
        assert_eq!(v["table"], "codebase");
        assert_eq!(v["repos"][0]["chunks"], 3);
        assert_eq!(v["repos"][0]["repo_id"], f.repo.as_str());
    }

    #[tokio::test]
    async fn status_without_store_is_empty() {
        let r = storeless()
            .status(Parameters(StatusArgs {}))
            .await
            .expect("status");
        let v: serde_json::Value = serde_json::from_str(&body(&r)).expect("json");
        assert!(v["dim"].is_null());
        assert_eq!(v["repos"], serde_json::json!([]));
        assert_eq!(v["db_path"], "/none");
    }

    #[tokio::test]
    async fn search_refuses_model_mismatch_and_status_reports_it() {
        let dir = tempfile::tempdir().expect("dir");
        let db = dir.path().join("db.lance");
        std::fs::create_dir_all(&db).expect("mkdir");
        seed(&db, &[record("/r", 0)]).await;
        let manifest_json = r#"{"model":"other-model","dim":4,"schema_version":1}"#;
        std::fs::write(manifest_path_for(&db, "codebase"), manifest_json).expect("manifest");
        let db_path = db.to_string_lossy().to_string();
        let cfg = StoreConfig::from_env(&|k| (k == "ARIADNE_DB_PATH").then(|| db_path.clone()));
        let reader = CodebaseReader::open(&cfg).await.expect("open");
        let server = AriadneServer::new(
            Some(Arc::new(reader)),
            Arc::new(FakeEmbedder { dim: 4 }),
            Arc::new(NoRefresh),
            db_path,
            "codebase".to_string(),
        );
        let reply = server
            .search(Parameters(args("q", None)))
            .await
            .expect("search");
        assert_eq!(reply.is_error, Some(true));
        let reply_text = body(&reply);
        assert!(reply_text.contains("other-model"), "{reply_text}");
        assert!(reply_text.contains("nomic-embed-text"), "{reply_text}");
        let r = server
            .status(Parameters(StatusArgs {}))
            .await
            .expect("status");
        let v: serde_json::Value = serde_json::from_str(&body(&r)).expect("json");
        assert_eq!(v["manifest"]["model"], "other-model");
        assert_eq!(v["embed_model"], "nomic-embed-text");
        assert!(v["search_error"].is_string());
    }

    #[test]
    fn get_info_mentions_note() {
        let info = storeless().get_info();
        assert!(info.instructions.is_some_and(|s| s.contains("NOTE:")));
    }

    #[test]
    fn get_info_mentions_no_index() {
        let info = storeless().get_info();
        assert!(info.capabilities.tools.is_some());
        assert!(info.instructions.is_some_and(|s| s.contains("NO_INDEX:")));
    }
}
