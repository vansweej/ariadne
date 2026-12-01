//! Optional index refresh before searching, with debounce.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ariadne_store::config::StoreConfig;
use async_trait::async_trait;

/// Default refresh timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Largest accepted refresh timeout in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 300;
/// Default debounce window in seconds.
pub const DEFAULT_DEBOUNCE_SECS: u64 = 30;
/// Default backoff window after a failed refresh, in seconds.
pub const DEFAULT_BACKOFF_SECS: u64 = 600;
/// Largest accepted backoff window in seconds.
pub const MAX_BACKOFF_SECS: u64 = 86_400;

/// Stand-in for the repo path while validating a command template.
const SENTINEL: &str = "<ariadne-repo>";

/// Refreshes the index of one repository.
#[async_trait]
pub trait Refresher: Send + Sync {
    /// Refresh `repo`; the error text is for logging only.
    async fn refresh(&self, repo: &str) -> Result<(), String>;
}

/// Refresher that does nothing.
pub struct NoRefresh;

#[async_trait]
impl Refresher for NoRefresh {
    async fn refresh(&self, _repo: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Replace every `{repo}` token in `template`; append `repo` when there is none.
///
/// The repo is appended when no token has `{repo}`; for `index-codebase` use
/// `index-codebase {repo} --ttl 3650` (validated in [`RefreshConfig::from_env`]).
pub fn build_argv(template: &[String], repo: &str) -> Vec<String> {
    let has_token = template.iter().any(|a| a.contains("{repo}"));
    let mut argv: Vec<String> = template.iter().map(|a| a.replace("{repo}", repo)).collect();
    if !has_token {
        argv.push(repo.to_string());
    }
    argv
}

/// First argument after the program that does not start with `--`.
///
/// Mirrors how the TS indexer picks its repo (`cli.ts:57`): option values are
/// not skipped, so `--ttl 3650 /repo` takes `3650` as the repo.
pub fn first_positional(argv: &[String]) -> Option<&str> {
    argv.iter()
        .skip(1)
        .map(String::as_str)
        .find(|a| !a.starts_with("--"))
}

/// Path of the indexer's staleness metadata for `db_path`.
///
/// Mirrors `index-codebase.ts:180`: the db path with `.meta.json` appended.
pub fn meta_path_for(db_path: &Path) -> PathBuf {
    let mut s: OsString = db_path.as_os_str().to_os_string();
    s.push(".meta.json");
    PathBuf::from(s)
}

/// Why a refresh command template was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RefreshConfigError {
    /// The template contains a `--force` token.
    #[error(
        "--force is not allowed in ARIADNE_REFRESH_CMD (refresh runs are timed and may be killed; forced runs are manual-only)"
    )]
    ForceNotAllowed,
    /// `index-codebase` would not receive the repo as its first positional.
    #[error(
        "index-codebase would take {first:?} as the repo; use `index-codebase {{repo}} --ttl 3650`"
    )]
    MisorderedRepo {
        /// The token `index-codebase` would take as the repo.
        first: String,
    },
}

/// Validated refresh configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshConfig {
    /// Whitespace-split command template.
    pub argv: Vec<String>,
    /// Time allowed for one refresh run.
    pub timeout: Duration,
    /// Minimum time between two runs for the same repo.
    pub debounce: Duration,
    /// Pause after a failed (non-timeout) refresh.
    pub backoff: Duration,
    /// Staleness metadata file written by the indexer.
    pub meta_path: PathBuf,
    /// Non-fatal problems found while reading the configuration.
    pub warnings: Vec<String>,
}

fn parse_secs(
    get_env: &dyn Fn(&str) -> Option<String>,
    key: &str,
    default: u64,
    lo: u64,
    hi: u64,
    warnings: &mut Vec<String>,
) -> Duration {
    let Some(raw) = get_env(key).filter(|v| !v.trim().is_empty()) else {
        return Duration::from_secs(default);
    };
    match raw.trim().parse::<u64>() {
        Ok(v) if (lo..=hi).contains(&v) => Duration::from_secs(v),
        _ => {
            warnings.push(format!(
                "{key}={raw:?} is invalid (allowed {lo}..={hi}); using {default}"
            ));
            Duration::from_secs(default)
        }
    }
}

fn check_order(argv: &[String], warnings: &mut Vec<String>) -> Result<(), RefreshConfigError> {
    let built = build_argv(argv, SENTINEL);
    let first = first_positional(&built);
    let is_index_codebase = argv
        .first()
        .and_then(|p| Path::new(p).file_name())
        .is_some_and(|n| n == "index-codebase");
    if first != Some(SENTINEL) {
        let found = first.unwrap_or("<none>");
        if is_index_codebase {
            return Err(RefreshConfigError::MisorderedRepo {
                first: found.to_string(),
            });
        }
        warnings.push(format!(
            "refresh command would receive {found:?} before the repo; put {{repo}} directly after the program if it expects the repo first"
        ));
    }
    if is_index_codebase && !argv.iter().any(|a| a == "--ttl") {
        warnings.push(
            "index-codebase refresh has no --ttl; the TTL sweep would drop this repo's rows for files unchanged for more than 30 days (use --ttl 3650)"
                .to_string(),
        );
    }
    Ok(())
}

impl RefreshConfig {
    /// Build from `ARIADNE_REFRESH_CMD`, `ARIADNE_REFRESH_TIMEOUT_SECS`,
    /// `ARIADNE_REFRESH_DEBOUNCE_SECS` and `ARIADNE_REFRESH_BACKOFF_SECS`.
    ///
    /// `Ok(None)` when the command is empty or unset. Invalid numbers fall back
    /// to their defaults with a warning.
    pub fn from_env(
        get_env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, RefreshConfigError> {
        let Some(cmd) = get_env("ARIADNE_REFRESH_CMD") else {
            return Ok(None);
        };
        let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
        if argv.is_empty() {
            return Ok(None);
        }
        if argv.iter().any(|a| a == "--force") {
            return Err(RefreshConfigError::ForceNotAllowed);
        }
        let mut warnings = Vec::new();
        check_order(&argv, &mut warnings)?;
        let db_path = StoreConfig::from_env(get_env).db_path;
        let meta_path = meta_path_for(&db_path);
        if let Some(v) = argv
            .iter()
            .position(|a| a == "--db-path")
            .and_then(|i| argv.get(i + 1))
        {
            if Path::new(v) != db_path {
                warnings.push(format!(
                    "ARIADNE_REFRESH_CMD passes --db-path {v:?} but ariadne reads {db_path:?}; a manual index run cannot clear a timeout pause before restart"
                ));
            }
        }
        let timeout = parse_secs(
            get_env,
            "ARIADNE_REFRESH_TIMEOUT_SECS",
            DEFAULT_TIMEOUT_SECS,
            1,
            MAX_TIMEOUT_SECS,
            &mut warnings,
        );
        let debounce = parse_secs(
            get_env,
            "ARIADNE_REFRESH_DEBOUNCE_SECS",
            DEFAULT_DEBOUNCE_SECS,
            0,
            u64::MAX,
            &mut warnings,
        );
        let backoff = parse_secs(
            get_env,
            "ARIADNE_REFRESH_BACKOFF_SECS",
            DEFAULT_BACKOFF_SECS,
            1,
            MAX_BACKOFF_SECS,
            &mut warnings,
        );
        Ok(Some(Self {
            argv,
            timeout,
            debounce,
            backoff,
            meta_path,
            warnings,
        }))
    }
}

/// Per-repo rate limiter.
pub struct Debouncer {
    window: Duration,
    last: Mutex<HashMap<String, Instant>>,
}

impl Debouncer {
    /// Create a debouncer with the given window.
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            last: Mutex::new(HashMap::new()),
        }
    }

    /// True (and recorded) when `repo` has not run within the window.
    pub fn should_run(&self, repo: &str, now: Instant) -> bool {
        let Ok(mut last) = self.last.lock() else {
            return true;
        };
        match last.get(repo) {
            Some(prev) if now.saturating_duration_since(*prev) < self.window => false,
            _ => {
                last.insert(repo.to_string(), now);
                true
            }
        }
    }
}

/// Refresher that runs an external command.
pub struct CommandRefresher {
    argv: Vec<String>,
    timeout: Duration,
    debounce: Debouncer,
    lock: tokio::sync::Mutex<()>,
}

impl CommandRefresher {
    /// Create a refresher from a validated configuration.
    pub fn new(config: RefreshConfig) -> Self {
        Self {
            argv: config.argv,
            timeout: config.timeout,
            debounce: Debouncer::new(config.debounce),
            lock: tokio::sync::Mutex::new(()),
        }
    }
}

#[async_trait]
impl Refresher for CommandRefresher {
    async fn refresh(&self, repo: &str) -> Result<(), String> {
        if !self.debounce.should_run(repo, Instant::now()) {
            return Ok(());
        }
        let _guard = self.lock.lock().await;
        let argv = build_argv(&self.argv, repo);
        let Some((program, args)) = argv.split_first() else {
            return Err("empty refresh command".to_string());
        };
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = match tokio::time::timeout(self.timeout, cmd.output()).await {
            Err(_) => return Err("timeout".to_string()),
            Ok(Err(e)) => return Err(e.to_string()),
            Ok(Ok(output)) => output,
        };
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let chars: Vec<char> = stderr.chars().collect();
        let start = chars.len().saturating_sub(500);
        Err(chars[start..].iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".to_string(), "-c".to_string(), script.to_string()]
    }

    fn config(argv: Vec<String>, timeout: Duration, debounce: Duration) -> RefreshConfig {
        RefreshConfig {
            argv,
            timeout,
            debounce,
            backoff: Duration::from_secs(600),
            meta_path: PathBuf::from("/nonexistent/ariadne-test.meta.json"),
            warnings: Vec::new(),
        }
    }

    fn cfg_from(pairs: &[(&str, &str)]) -> Result<Option<RefreshConfig>, RefreshConfigError> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        RefreshConfig::from_env(&|k| m.get(k).cloned())
    }

    fn ok_cfg(pairs: &[(&str, &str)]) -> RefreshConfig {
        cfg_from(pairs).expect("valid").expect("some")
    }

    fn argv_of(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn from_env_empty_is_none() {
        assert_eq!(cfg_from(&[]), Ok(None));
        assert_eq!(cfg_from(&[("ARIADNE_REFRESH_CMD", "  ")]), Ok(None));
    }

    #[test]
    fn from_env_reads_timeouts() {
        let c = ok_cfg(&[
            ("ARIADNE_REFRESH_CMD", "idx --repo {repo}"),
            ("ARIADNE_REFRESH_TIMEOUT_SECS", "7"),
            ("ARIADNE_REFRESH_DEBOUNCE_SECS", "9"),
            ("ARIADNE_REFRESH_BACKOFF_SECS", "11"),
        ]);
        assert_eq!(c.argv, vec!["idx", "--repo", "{repo}"]);
        assert_eq!(c.timeout, Duration::from_secs(7));
        assert_eq!(c.debounce, Duration::from_secs(9));
        assert_eq!(c.backoff, Duration::from_secs(11));
        assert!(c.warnings.is_empty());
        let d = ok_cfg(&[("ARIADNE_REFRESH_CMD", "x")]);
        assert_eq!(d.timeout, Duration::from_secs(30));
        assert_eq!(d.debounce, Duration::from_secs(30));
        assert_eq!(d.backoff, Duration::from_secs(600));
    }

    #[test]
    fn build_argv_substitutes_placeholder() {
        let t = vec!["idx".to_string(), "--repo={repo}".to_string()];
        assert_eq!(build_argv(&t, "/r"), vec!["idx", "--repo=/r"]);
    }

    #[test]
    fn build_argv_appends_when_no_placeholder() {
        let t = vec!["idx".to_string()];
        assert_eq!(build_argv(&t, "/r"), vec!["idx", "/r"]);
    }

    #[test]
    fn build_argv_appends_after_flags() {
        let t = argv_of(&["idx", "--quiet"]);
        assert_eq!(build_argv(&t, "/r"), vec!["idx", "--quiet", "/r"]);
    }

    #[test]
    fn build_argv_repo_with_spaces_stays_one_token() {
        let t = argv_of(&["idx", "{repo}"]);
        assert_eq!(build_argv(&t, "/a b"), vec!["idx", "/a b"]);
    }

    #[test]
    fn first_positional_skips_double_dash_tokens() {
        assert_eq!(first_positional(&argv_of(&["p", "--x", "/r"])), Some("/r"));
        assert_eq!(
            first_positional(&argv_of(&["p", "--ttl", "3650"])),
            Some("3650")
        );
        assert_eq!(first_positional(&argv_of(&["p", "--x=1"])), None);
        assert_eq!(first_positional(&argv_of(&[])), None);
    }

    #[test]
    fn config_index_codebase_flags_only_is_misordered() {
        let r = cfg_from(&[(
            "ARIADNE_REFRESH_CMD",
            "/nix/store/x/bin/index-codebase --ttl 3650",
        )]);
        assert_eq!(
            r,
            Err(RefreshConfigError::MisorderedRepo {
                first: "3650".into()
            })
        );
    }

    #[test]
    fn config_index_codebase_repo_last_is_misordered() {
        let r = cfg_from(&[(
            "ARIADNE_REFRESH_CMD",
            "/nix/store/x/bin/index-codebase --ttl 3650 {repo}",
        )]);
        assert_eq!(
            r,
            Err(RefreshConfigError::MisorderedRepo {
                first: "3650".into()
            })
        );
    }

    #[test]
    fn config_index_codebase_repo_flag_is_misordered() {
        let r = cfg_from(&[(
            "ARIADNE_REFRESH_CMD",
            "/nix/store/x/bin/index-codebase --repo={repo}",
        )]);
        assert_eq!(
            r,
            Err(RefreshConfigError::MisorderedRepo {
                first: "<none>".into()
            })
        );
    }

    #[test]
    fn config_index_codebase_repo_first_is_ok() {
        let c = ok_cfg(&[(
            "ARIADNE_REFRESH_CMD",
            "/nix/store/x/bin/index-codebase {repo} --ttl 3650",
        )]);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn config_renamed_wrapper_only_warns() {
        let c = ok_cfg(&[("ARIADNE_REFRESH_CMD", "/x/my-indexer --ttl 3650")]);
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
    }

    #[test]
    fn config_warns_index_codebase_without_ttl() {
        let c = ok_cfg(&[("ARIADNE_REFRESH_CMD", "/x/index-codebase {repo}")]);
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings[0].contains("--ttl"));
    }

    #[test]
    fn config_rejects_force_token() {
        assert_eq!(
            cfg_from(&[("ARIADNE_REFRESH_CMD", "x {repo} --force")]),
            Err(RefreshConfigError::ForceNotAllowed)
        );
        assert!(cfg_from(&[("ARIADNE_REFRESH_CMD", "x {repo} --forced")]).is_ok());
    }

    #[test]
    fn config_invalid_timeout_falls_back_with_warning() {
        for bad in ["0", "abc", "301"] {
            let c = ok_cfg(&[
                ("ARIADNE_REFRESH_CMD", "x {repo}"),
                ("ARIADNE_REFRESH_TIMEOUT_SECS", bad),
            ]);
            assert_eq!(c.timeout, Duration::from_secs(30), "{bad}");
            assert_eq!(c.warnings.len(), 1, "{bad}");
        }
    }

    #[test]
    fn config_invalid_backoff_falls_back_with_warning() {
        for bad in ["0", "x"] {
            let c = ok_cfg(&[
                ("ARIADNE_REFRESH_CMD", "x {repo}"),
                ("ARIADNE_REFRESH_BACKOFF_SECS", bad),
            ]);
            assert_eq!(c.backoff, Duration::from_secs(600), "{bad}");
            assert_eq!(c.warnings.len(), 1, "{bad}");
        }
    }

    #[test]
    fn config_debounce_zero_is_allowed() {
        let c = ok_cfg(&[
            ("ARIADNE_REFRESH_CMD", "x {repo}"),
            ("ARIADNE_REFRESH_DEBOUNCE_SECS", "0"),
        ]);
        assert_eq!(c.debounce, Duration::ZERO);
        assert!(c.warnings.is_empty());
    }

    #[test]
    fn config_meta_path_follows_ariadne_db_path() {
        let c = ok_cfg(&[
            ("ARIADNE_REFRESH_CMD", "x {repo}"),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert_eq!(c.meta_path, PathBuf::from("/db.meta.json"));
        let h = ok_cfg(&[("ARIADNE_REFRESH_CMD", "x {repo}"), ("HOME", "/h")]);
        assert_eq!(
            h.meta_path,
            PathBuf::from("/h/.local/share/ai-coding/codebase.lance.meta.json")
        );
    }

    #[test]
    fn config_warns_db_path_mismatch() {
        let c = ok_cfg(&[
            (
                "ARIADNE_REFRESH_CMD",
                "/x/index-codebase {repo} --db-path /other --ttl 3650",
            ),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings[0].contains("--db-path"));
    }

    #[test]
    fn config_db_path_match_no_warning() {
        let c = ok_cfg(&[
            (
                "ARIADNE_REFRESH_CMD",
                "/x/index-codebase {repo} --db-path /db --ttl 3650",
            ),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[tokio::test]
    async fn refresh_success() {
        let r = CommandRefresher::new(config(sh("exit 0"), Duration::from_secs(5), Duration::ZERO));
        assert_eq!(r.refresh("/r").await, Ok(()));
        assert_eq!(NoRefresh.refresh("/r").await, Ok(()));
    }

    #[tokio::test]
    async fn refresh_failure_reports_error() {
        let r = CommandRefresher::new(config(
            sh("echo oops >&2; exit 3"),
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        let err = r.refresh("/r").await.expect_err("fails");
        assert!(err.contains("oops"));
    }

    #[tokio::test]
    async fn refresh_spawn_failure_is_error() {
        let r = CommandRefresher::new(config(
            vec!["/nonexistent/ariadne-cmd".to_string()],
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        assert!(r.refresh("/r").await.is_err());
        let empty =
            CommandRefresher::new(config(Vec::new(), Duration::from_secs(5), Duration::ZERO));
        // an empty template still gets the repo appended, so it spawns `/r`
        assert!(empty.refresh("/r").await.is_err());
    }

    #[tokio::test]
    async fn refresh_timeout() {
        let r = CommandRefresher::new(config(
            sh("sleep 5"),
            Duration::from_millis(100),
            Duration::ZERO,
        ));
        assert_eq!(r.refresh("/r").await, Err("timeout".to_string()));
    }

    #[test]
    fn debounce_skips_within_window() {
        let d = Debouncer::new(Duration::from_secs(30));
        let now = Instant::now();
        assert!(d.should_run("/r", now));
        assert!(!d.should_run("/r", now + Duration::from_secs(1)));
        assert!(d.should_run("/other", now));
    }

    #[test]
    fn debounce_runs_after_window() {
        let d = Debouncer::new(Duration::from_secs(30));
        let now = Instant::now();
        assert!(d.should_run("/r", now));
        assert!(d.should_run("/r", now + Duration::from_secs(31)));
    }

    #[tokio::test]
    async fn debounced_second_call_does_not_spawn() {
        let r = CommandRefresher::new(config(
            sh("exit 3"),
            Duration::from_secs(5),
            Duration::from_secs(60),
        ));
        assert!(r.refresh("/r").await.is_err());
        assert_eq!(r.refresh("/r").await, Ok(()));
    }
}
