//! `ariadne` binary: serves the MCP server over stdio. Logs go to stderr only.

use std::sync::Arc;

use ariadne_server::refresh::{CommandRefresher, NoRefresh, RefreshConfig, Refresher};
use ariadne_server::server::AriadneServer;
use ariadne_store::config::StoreConfig;
use ariadne_store::embed::OllamaEmbedder;
use ariadne_store::error::StoreError;
use ariadne_store::reader::CodebaseReader;
use rmcp::ServiceExt;

#[cfg(not(tarpaulin_include))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let get_env = |k: &str| std::env::var(k).ok();
    let cfg = StoreConfig::from_env(&get_env);
    let reader = if cfg.db_path.exists() {
        match CodebaseReader::open(&cfg).await {
            Ok(r) => {
                for w in r.warnings() {
                    eprintln!("ariadne: {w}");
                }
                Some(Arc::new(r))
            }
            Err(StoreError::MissingTable { table }) => {
                eprintln!("ariadne: table `{table}` not found; serving NO_INDEX replies");
                None
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        eprintln!(
            "ariadne: no store at {}; serving NO_INDEX replies",
            cfg.db_path.display()
        );
        None
    };
    let embedder = OllamaEmbedder::new(&cfg)?;
    let refresher: Arc<dyn Refresher> = match RefreshConfig::from_env(&get_env) {
        Ok(Some(c)) => {
            for w in &c.warnings {
                eprintln!("ariadne: {w}");
            }
            Arc::new(CommandRefresher::new(c))
        }
        Ok(None) => Arc::new(NoRefresh),
        Err(e) => {
            eprintln!("ariadne: refresh disabled: {e}");
            Arc::new(NoRefresh)
        }
    };
    let server = AriadneServer::new(
        reader,
        Arc::new(embedder),
        refresher,
        cfg.db_path.to_string_lossy().to_string(),
        cfg.table.clone(),
    );
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
