//! Optional index refresh before searching, with debounce.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;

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
pub fn build_argv(template: &[String], repo: &str) -> Vec<String> {
    let has_token = template.iter().any(|a| a.contains("{repo}"));
    let mut argv: Vec<String> = template.iter().map(|a| a.replace("{repo}", repo)).collect();
    if !has_token {
        argv.push(repo.to_string());
    }
    argv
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

fn secs(get_env: &dyn Fn(&str) -> Option<String>, key: &str, default: u64) -> Duration {
    Duration::from_secs(
        get_env(key)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default),
    )
}

impl CommandRefresher {
    /// Create a refresher for a command template.
    pub fn new(argv: Vec<String>, timeout: Duration, debounce_window: Duration) -> Self {
        Self {
            argv,
            timeout,
            debounce: Debouncer::new(debounce_window),
            lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Build from `ARIADNE_REFRESH_CMD`, `ARIADNE_REFRESH_TIMEOUT_SECS` and
    /// `ARIADNE_REFRESH_DEBOUNCE_SECS`; `None` when the command is empty or unset.
    pub fn from_env(get_env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let cmd = get_env("ARIADNE_REFRESH_CMD")?;
        let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
        if argv.is_empty() {
            return None;
        }
        Some(Self::new(
            argv,
            secs(get_env, "ARIADNE_REFRESH_TIMEOUT_SECS", 30),
            secs(get_env, "ARIADNE_REFRESH_DEBOUNCE_SECS", 30),
        ))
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

    fn secs_env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn from_env_empty_is_none() {
        assert!(CommandRefresher::from_env(&secs_env(&[])).is_none());
        assert!(CommandRefresher::from_env(&secs_env(&[("ARIADNE_REFRESH_CMD", "  ")])).is_none());
    }

    #[test]
    fn from_env_reads_timeouts() {
        let env = secs_env(&[
            ("ARIADNE_REFRESH_CMD", "idx --repo {repo}"),
            ("ARIADNE_REFRESH_TIMEOUT_SECS", "7"),
            ("ARIADNE_REFRESH_DEBOUNCE_SECS", "9"),
        ]);
        let r = CommandRefresher::from_env(&env).expect("some");
        assert_eq!(r.argv, vec!["idx", "--repo", "{repo}"]);
        assert_eq!(r.timeout, Duration::from_secs(7));
        assert_eq!(r.debounce.window, Duration::from_secs(9));
        let d =
            CommandRefresher::from_env(&secs_env(&[("ARIADNE_REFRESH_CMD", "x")])).expect("some");
        assert_eq!(d.timeout, Duration::from_secs(30));
        assert_eq!(d.debounce.window, Duration::from_secs(30));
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

    #[tokio::test]
    async fn refresh_success() {
        let r = CommandRefresher::new(sh("exit 0"), Duration::from_secs(5), Duration::ZERO);
        assert_eq!(r.refresh("/r").await, Ok(()));
        assert_eq!(NoRefresh.refresh("/r").await, Ok(()));
    }

    #[tokio::test]
    async fn refresh_failure_reports_error() {
        let r = CommandRefresher::new(
            sh("echo oops >&2; exit 3"),
            Duration::from_secs(5),
            Duration::ZERO,
        );
        let err = r.refresh("/r").await.expect_err("fails");
        assert!(err.contains("oops"));
    }

    #[tokio::test]
    async fn refresh_spawn_failure_is_error() {
        let r = CommandRefresher::new(
            vec!["/nonexistent/ariadne-cmd".to_string()],
            Duration::from_secs(5),
            Duration::ZERO,
        );
        assert!(r.refresh("/r").await.is_err());
        let empty = CommandRefresher::new(Vec::new(), Duration::from_secs(5), Duration::ZERO);
        // an empty template still gets the repo appended, so it spawns `/r`
        assert!(empty.refresh("/r").await.is_err());
    }

    #[tokio::test]
    async fn refresh_timeout() {
        let r = CommandRefresher::new(sh("sleep 5"), Duration::from_millis(100), Duration::ZERO);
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
        let r = CommandRefresher::new(
            sh("exit 3"),
            Duration::from_secs(5),
            Duration::from_secs(60),
        );
        assert!(r.refresh("/r").await.is_err());
        assert_eq!(r.refresh("/r").await, Ok(()));
    }
}
