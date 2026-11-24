//! Configuration for the Ariadne store.
//!
//! Environment access is injected through a closure so this module never
//! reads the process environment directly; only the binary entry point does.

use std::path::PathBuf;
use std::time::Duration;

/// Default table name.
pub const DEFAULT_TABLE: &str = "codebase";
/// Default embedding model.
pub const DEFAULT_EMBED_MODEL: &str = "nomic-embed-text";
/// Default Ollama base URL.
pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
/// Default request timeout for embedding calls.
pub const DEFAULT_EMBED_TIMEOUT: Duration = Duration::from_secs(60);
/// Default connect timeout for embedding calls.
pub const DEFAULT_EMBED_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum number of characters sent to the embedder per input.
pub const MAX_INPUT_CHARS: usize = 96_000;

fn non_empty(get_env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get_env(key).filter(|v| !v.is_empty())
}

/// Resolve the shared harmonized data directory for `app`.
///
/// Order: `XDG_DATA_HOME/<app>/data/<app>`, then (Windows only)
/// `LOCALAPPDATA/<app>/data/<app>`, then `HOME/.local/share/<app>/data/<app>`,
/// then `./data/<app>`. This is the shared shape; it is not used as the M1
/// default (see [`legacy_db_path`]).
pub fn resolve_data_dir(app: &str, get_env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(xdg) = non_empty(get_env, "XDG_DATA_HOME") {
        return PathBuf::from(xdg).join(app).join("data").join(app);
    }
    #[cfg(windows)]
    if let Some(local) = non_empty(get_env, "LOCALAPPDATA") {
        return PathBuf::from(local).join(app).join("data").join(app);
    }
    if let Some(home) = non_empty(get_env, "HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join(app)
            .join("data")
            .join(app);
    }
    PathBuf::from(".").join("data").join(app)
}

/// Default location of the TS-written codebase store.
///
/// Mirrors TS `codebase-store.ts`, which uses `homedir()` only, so only `HOME`
/// is read. It deliberately does NOT honour `AI_CODING_CODEBASE_DB` (the TS CLI
/// ignores it too, passing `--db-path` defaulting to `DEFAULT_CODEBASE_DB_PATH`);
/// `ARIADNE_DB_PATH` is the only override.
pub fn legacy_db_path(get_env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let base = non_empty(get_env, "HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    base.join(".local")
        .join("share")
        .join("ai-coding")
        .join("codebase.lance")
}

/// Resolved store configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreConfig {
    /// Path of the `LanceDB` database directory.
    pub db_path: PathBuf,
    /// Table name inside the database.
    pub table: String,
    /// Embedding model name.
    pub embed_model: String,
    /// Ollama base URL.
    pub ollama_url: String,
    /// Request timeout for embedding calls.
    pub embed_timeout: Duration,
}

impl StoreConfig {
    /// Build a config from `ARIADNE_*` variables; empty values count as unset.
    pub fn from_env(get_env: &dyn Fn(&str) -> Option<String>) -> Self {
        let db_path = non_empty(get_env, "ARIADNE_DB_PATH")
            .map_or_else(|| legacy_db_path(get_env), PathBuf::from);
        let table =
            non_empty(get_env, "ARIADNE_TABLE").unwrap_or_else(|| DEFAULT_TABLE.to_string());
        let embed_model = non_empty(get_env, "ARIADNE_EMBED_MODEL")
            .unwrap_or_else(|| DEFAULT_EMBED_MODEL.to_string());
        let ollama_url = non_empty(get_env, "ARIADNE_OLLAMA_URL")
            .unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string());
        let embed_timeout = non_empty(get_env, "ARIADNE_EMBED_TIMEOUT_SECS")
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(DEFAULT_EMBED_TIMEOUT, Duration::from_secs);
        Self {
            db_path,
            table,
            embed_model,
            ollama_url,
            embed_timeout,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn resolve_prefers_xdg_data_app() {
        let m = env(&[("XDG_DATA_HOME", "/xdg"), ("HOME", "/home/u")]);
        let p = resolve_data_dir("ai-coding", &|k| m.get(k).cloned());
        assert_eq!(
            p,
            PathBuf::from("/xdg")
                .join("ai-coding")
                .join("data")
                .join("ai-coding")
        );
    }

    #[test]
    fn resolve_ignores_empty_xdg() {
        let m = env(&[("XDG_DATA_HOME", ""), ("HOME", "/home/u")]);
        let p = resolve_data_dir("app", &|k| m.get(k).cloned());
        assert!(p.starts_with("/home/u"));
    }

    #[test]
    fn resolve_falls_back_to_home_data_app() {
        let m = env(&[("HOME", "/home/u")]);
        let p = resolve_data_dir("app", &|k| m.get(k).cloned());
        assert_eq!(
            p,
            PathBuf::from("/home/u")
                .join(".local")
                .join("share")
                .join("app")
                .join("data")
                .join("app")
        );
    }

    #[test]
    fn resolve_falls_back_to_relative_data_app() {
        let m = env(&[]);
        let p = resolve_data_dir("app", &|k| m.get(k).cloned());
        assert_eq!(p, PathBuf::from(".").join("data").join("app"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_uses_localappdata_on_windows() {
        let m = env(&[("LOCALAPPDATA", "C:\\L"), ("HOME", "C:\\H")]);
        let p = resolve_data_dir("app", &|k| m.get(k).cloned());
        assert!(p.starts_with("C:\\L"));
    }

    #[test]
    fn legacy_uses_home() {
        let m = env(&[("HOME", "/home/u")]);
        let p = legacy_db_path(&|k| m.get(k).cloned());
        assert_eq!(
            p,
            PathBuf::from("/home/u/.local/share/ai-coding/codebase.lance")
        );
    }

    #[test]
    fn legacy_ignores_xdg() {
        let m = env(&[("XDG_DATA_HOME", "/xdg"), ("HOME", "/home/u")]);
        let p = legacy_db_path(&|k| m.get(k).cloned());
        assert_eq!(
            p,
            PathBuf::from("/home/u/.local/share/ai-coding/codebase.lance")
        );
    }

    #[test]
    fn legacy_falls_back_without_home() {
        let m = env(&[]);
        let p = legacy_db_path(&|k| m.get(k).cloned());
        assert_eq!(p, PathBuf::from("./.local/share/ai-coding/codebase.lance"));
    }

    #[test]
    fn from_env_defaults() {
        let m = env(&[("HOME", "/h")]);
        let c = StoreConfig::from_env(&|k| m.get(k).cloned());
        assert_eq!(c.table, DEFAULT_TABLE);
        assert_eq!(c.embed_model, DEFAULT_EMBED_MODEL);
        assert_eq!(c.ollama_url, DEFAULT_OLLAMA_URL);
        assert_eq!(c.embed_timeout, DEFAULT_EMBED_TIMEOUT);
        assert_eq!(
            c.db_path,
            PathBuf::from("/h/.local/share/ai-coding/codebase.lance")
        );
    }

    #[test]
    fn from_env_overrides_all() {
        let m = env(&[
            ("ARIADNE_DB_PATH", "/db"),
            ("ARIADNE_TABLE", "t"),
            ("ARIADNE_EMBED_MODEL", "m"),
            ("ARIADNE_OLLAMA_URL", "http://x:1"),
            ("ARIADNE_EMBED_TIMEOUT_SECS", "7"),
        ]);
        let c = StoreConfig::from_env(&|k| m.get(k).cloned());
        assert_eq!(c.db_path, PathBuf::from("/db"));
        assert_eq!(c.table, "t");
        assert_eq!(c.embed_model, "m");
        assert_eq!(c.ollama_url, "http://x:1");
        assert_eq!(c.embed_timeout, Duration::from_secs(7));
    }

    #[test]
    fn from_env_ignores_bad_timeout() {
        let m = env(&[("ARIADNE_EMBED_TIMEOUT_SECS", "abc")]);
        let c = StoreConfig::from_env(&|k| m.get(k).cloned());
        assert_eq!(c.embed_timeout, DEFAULT_EMBED_TIMEOUT);
        let m = env(&[("ARIADNE_EMBED_TIMEOUT_SECS", "")]);
        let c = StoreConfig::from_env(&|k| m.get(k).cloned());
        assert_eq!(c.embed_timeout, DEFAULT_EMBED_TIMEOUT);
    }
}
