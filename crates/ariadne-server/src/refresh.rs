//! Optional index refresh before searching, with debounce, backoff and a hard timeout.
//!
//! Unix-only: refresh commands run in their own process group; on timeout the
//! group is SIGKILLed and the leader reaped before the next refresh can start.
//!
//! Refreshes are serialised across processes by an exclusive `flock` on
//! `<db>.refresh.lock` (see [`lock_path_for`]). The lock is handed to the
//! refresh child as its stdin, so an orphaned indexer still holds it. A busy
//! lock skips the refresh; any other lock error fails closed.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ariadne_store::config::StoreConfig;
use async_trait::async_trait;
use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;
use rustix::process::{kill_process_group, Pid, Signal};
use tokio::io::AsyncReadExt;

use crate::render::shell_quote;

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

/// Why a refresh did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackoffUntil {
    /// Paused for a fixed window after a failed refresh.
    Window {
        /// Time left in the window.
        remaining: Duration,
    },
    /// Paused after a timeout until that repo is indexed again or ariadne restarts.
    ManualIndex,
}

/// Outcome of a refresh call that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshStatus {
    /// The refresh command ran and succeeded.
    Refreshed,
    /// Skipped: the repo was refreshed within the debounce window.
    Debounced,
    /// Skipped: another refresh is running.
    Busy,
    /// Skipped: refresh for this repo is paused.
    BackedOff {
        /// How long the pause lasts.
        until: BackoffUntil,
    },
}

fn exit_label(code: &Option<i32>) -> String {
    code.map_or_else(|| "signal".to_string(), |c| format!("status {c}"))
}

/// Why a refresh failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RefreshError {
    /// The command did not finish in time and was stopped.
    #[error("timed out after {}s and was stopped", .after.as_secs())]
    Timeout {
        /// The timeout that expired.
        after: Duration,
    },
    /// The command exited unsuccessfully.
    #[error("exited with {}: {stderr_tail}", exit_label(.code))]
    Exit {
        /// Exit code, `None` when killed by a signal.
        code: Option<i32>,
        /// Last part of the command's stderr.
        stderr_tail: String,
    },
    /// The command could not be started.
    #[error("could not start refresh command: {message}")]
    Spawn {
        /// Operating-system error text.
        message: String,
    },
    /// Waiting for the command failed.
    #[error("could not wait for refresh command: {message}")]
    Wait {
        /// Operating-system error text.
        message: String,
    },
    /// The cross-process refresh lock could not be opened or locked.
    #[error("could not take refresh lock {}: {message}", .path.display())]
    Lock {
        /// The lock file.
        path: PathBuf,
        /// Operating-system error text.
        message: String,
    },
}

impl RefreshError {
    /// Short phrase for a user-facing notice; the stderr tail is not included.
    pub fn reason(&self) -> String {
        match self {
            Self::Timeout { .. } => "timed out".to_string(),
            Self::Exit {
                code: Some(code), ..
            } => format!("exit status {code}"),
            Self::Exit { code: None, .. } => "terminated by signal".to_string(),
            Self::Spawn { .. } => "command could not be started".to_string(),
            Self::Wait { .. } => "command could not be awaited".to_string(),
            Self::Lock { .. } => "refresh lock could not be taken".to_string(),
        }
    }
}

/// Whole seconds in `d`, rounded up, at least 1.
pub fn ceil_secs(d: Duration) -> u64 {
    (d.as_secs() + u64::from(d.subsec_nanos() > 0)).max(1)
}

/// Refreshes the index of one repository.
#[async_trait]
pub trait Refresher: Send + Sync {
    /// Refresh `repo`, or report why it was skipped or failed.
    async fn refresh(&self, repo: &str) -> Result<RefreshStatus, RefreshError>;

    /// The command that rebuilds the index of `repo` by hand, when known.
    fn hint_command(&self, _repo: &str) -> Option<String> {
        None
    }
}

/// Refresher that does nothing.
pub struct NoRefresh;

#[async_trait]
impl Refresher for NoRefresh {
    async fn refresh(&self, _repo: &str) -> Result<RefreshStatus, RefreshError> {
        Ok(RefreshStatus::Refreshed)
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
/// Deliberately stricter than the indexer (`indexer/src/indexer/args.ts`, which
/// skips option values): the legacy ai-coding CLI took this token as the repo,
/// so requiring the repo first is correct for both.
pub fn first_positional(argv: &[String]) -> Option<&str> {
    argv.iter()
        .skip(1)
        .map(String::as_str)
        .find(|a| !a.starts_with("--"))
}

/// Path of the indexer's staleness metadata for `db_path`.
///
/// Mirrors `metaPath` in `indexer/src/indexer/index-codebase.ts`: the db path
/// with `.meta.json` appended.
pub fn meta_path_for(db_path: &Path) -> PathBuf {
    let mut s: OsString = db_path.as_os_str().to_os_string();
    s.push(".meta.json");
    PathBuf::from(s)
}

/// Cross-process refresh lock for `db_path`: the db path with `.refresh.lock`
/// appended. One lock per db, because every index run rewrites the global meta
/// file.
pub fn lock_path_for(db_path: &Path) -> PathBuf {
    let mut s: OsString = db_path.as_os_str().to_os_string();
    s.push(".refresh.lock");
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
    /// The template contains a purge token (`--purge-dead`, `--purge-only`,
    /// `--purge-repo`, also as `--name=value`).
    #[error(
        "{flag} is not allowed in ARIADNE_REFRESH_CMD (a refresh must only touch the refreshed repo; purges are manual-only)"
    )]
    PurgeNotAllowed {
        /// The rejected token.
        flag: String,
    },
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
    /// Cross-process lock taken around every refresh run.
    pub lock_path: PathBuf,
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

/// Indexer purge modes, which a refresh must never run.
const PURGE_FLAGS: [&str; 3] = ["--purge-dead", "--purge-only", "--purge-repo"];

/// True for an indexer purge token, alone or as `--name=value`.
fn is_purge_token(token: &str) -> bool {
    let name = token.split_once('=').map_or(token, |(flag, _)| flag);
    PURGE_FLAGS.contains(&name)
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
    /// to their defaults with a warning. The lock path is derived from the db
    /// path with [`lock_path_for`].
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
        if let Some(token) = argv.iter().find(|a| is_purge_token(a)) {
            return Err(RefreshConfigError::PurgeNotAllowed {
                flag: token.to_string(),
            });
        }
        let mut warnings = Vec::new();
        check_order(&argv, &mut warnings)?;
        let db_path = StoreConfig::from_env(get_env).db_path;
        let meta_path = meta_path_for(&db_path);
        let lock_path = lock_path_for(&db_path);
        // the in-repo indexer accepts `--db-path VALUE` and `--db-path=VALUE`;
        // a bare trailing `--db-path` counts as an empty value (the indexer rejects it)
        let flag_value = argv.iter().enumerate().find_map(|(i, a)| {
            if a == "--db-path" {
                Some(argv.get(i + 1).cloned().unwrap_or_default())
            } else {
                a.strip_prefix("--db-path=").map(str::to_string)
            }
        });
        if let Some(v) = &flag_value {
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
            lock_path,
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

/// Parse `repos[repo].lastIndexedAt` out of the indexer's `meta.json`.
///
/// Mirrors `GlobalMeta` / `RepoMeta` in `indexer/src/indexer/index-codebase.ts`. Any
/// problem (bad JSON, missing repo, wrong type) gives `None`.
pub fn last_indexed_at(meta_json: &[u8], repo: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(meta_json).ok()?;
    v.get("repos")?
        .get(repo)?
        .get("lastIndexedAt")?
        .as_str()
        .map(str::to_string)
}

enum Entry {
    Until(Instant),
    Sticky(Option<String>),
}

/// Per-repo pause after a failed refresh.
///
/// A window entry expires on its own; a sticky entry (after a timeout) clears
/// only when the repo's `lastIndexedAt` changes. State is in memory only.
pub struct Backoff {
    window: Duration,
    entries: Mutex<HashMap<String, Entry>>,
}

impl Backoff {
    /// Create a backoff with the given window length.
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// True when `repo` has a sticky (timeout) pause.
    pub fn is_sticky(&self, repo: &str) -> bool {
        self.entries
            .lock()
            .is_ok_and(|m| matches!(m.get(repo), Some(Entry::Sticky(_))))
    }

    /// The active pause for `repo`, if any.
    ///
    /// `last_indexed` is the repo's current `lastIndexedAt`; it is only
    /// consulted for sticky entries. Expired or cleared entries are removed.
    pub fn check(
        &self,
        repo: &str,
        now: Instant,
        last_indexed: Option<&str>,
    ) -> Option<BackoffUntil> {
        let Ok(mut m) = self.entries.lock() else {
            return None;
        };
        let (active, drop_entry) = match m.get(repo) {
            None => return None,
            Some(Entry::Until(until)) if now < *until => (
                Some(BackoffUntil::Window {
                    remaining: *until - now,
                }),
                false,
            ),
            Some(Entry::Until(_)) => (None, true),
            Some(Entry::Sticky(recorded)) => match last_indexed {
                Some(current) if recorded.as_deref() != Some(current) => (None, true),
                _ => (Some(BackoffUntil::ManualIndex), false),
            },
        };
        if drop_entry {
            m.remove(repo);
        }
        active
    }

    /// Pause `repo` for the configured window starting at `now`.
    pub fn trip_window(&self, repo: &str, now: Instant) {
        if let Ok(mut m) = self.entries.lock() {
            m.insert(repo.to_string(), Entry::Until(now + self.window));
        }
    }

    /// Pause `repo` until its `lastIndexedAt` differs from `last_indexed`.
    pub fn trip_sticky(&self, repo: &str, last_indexed: Option<String>) {
        if let Ok(mut m) = self.entries.lock() {
            m.insert(repo.to_string(), Entry::Sticky(last_indexed));
        }
    }

    /// Remove any pause for `repo`.
    pub fn clear(&self, repo: &str) {
        if let Ok(mut m) = self.entries.lock() {
            m.remove(repo);
        }
    }
}

/// Longer than any refresh run can hold the lock (max timeout plus reap bound).
const BUSY_ESCALATE_AFTER: Duration = Duration::from_secs(MAX_TIMEOUT_SECS + REAP_BOUND.as_secs());

/// Tracks how long the cross-process refresh lock has been busy without
/// interruption; in memory, per process; a poisoned mutex fails open.
pub struct BusyWatch {
    after: Duration,
    since: Mutex<Option<Instant>>,
}

impl BusyWatch {
    /// Create a watch that escalates once the lock has been busy for `after`.
    pub fn new(after: Duration) -> Self {
        Self {
            after,
            since: Mutex::new(None),
        }
    }

    /// Record a busy lock at `now`. Returns how long the streak has lasted once
    /// it reaches the bound, otherwise `None`.
    pub fn note_busy(&self, now: Instant) -> Option<Duration> {
        let Ok(mut since) = self.since.lock() else {
            return None;
        };
        let start = *since.get_or_insert(now);
        let held = now.saturating_duration_since(start);
        (held >= self.after).then_some(held)
    }

    /// End the current busy streak.
    pub fn clear(&self) {
        if let Ok(mut since) = self.since.lock() {
            *since = None;
        }
    }
}

/// Stderr line for a refresh lock that has stayed busy past the bound.
pub fn busy_lock_message(lock: &Path, held_for: Duration) -> String {
    format!(
        "every refresh attempt for {}s found refresh lock {} busy; if no index run is active, a leftover process holds it (check: lsof {})",
        held_for.as_secs(),
        lock.display(),
        lock.display()
    )
}

/// Refresher that runs an external command.
pub struct CommandRefresher {
    argv: Vec<String>,
    timeout: Duration,
    debounce: Debouncer,
    backoff: Backoff,
    meta_path: PathBuf,
    lock_path: PathBuf,
    // in-process fast path; the flock on `lock_path` excludes other processes
    lock: tokio::sync::Mutex<()>,
    busy: BusyWatch,
}

/// Exclusive, non-blocking `flock` on the refresh lock file; released when
/// every fd sharing its open file description is closed. Never unlocked
/// explicitly.
struct RefreshLock {
    path: PathBuf,
    file: File,
}

impl RefreshLock {
    /// `Ok(None)` when another holder has the lock; `Err` on any other I/O error.
    fn try_acquire(path: &Path) -> Result<Option<Self>, RefreshError> {
        let lock_err = |message: String| RefreshError::Lock {
            path: path.to_path_buf(),
            message,
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| lock_err(e.to_string()))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(Self {
                path: path.to_path_buf(),
                file,
            })),
            Err(e) if e == Errno::WOULDBLOCK => Ok(None),
            Err(e) => Err(lock_err(e.to_string())),
        }
    }

    /// A duplicate of the lock fd for the child's stdin, so the child and its
    /// descendants keep the lock held after ariadne's own handle is gone.
    fn child_stdin(&self) -> Result<Stdio, RefreshError> {
        self.file
            .try_clone()
            .map(Stdio::from)
            .map_err(|e| RefreshError::Lock {
                path: self.path.clone(),
                message: e.to_string(),
            })
    }
}

impl CommandRefresher {
    /// Create a refresher from a validated configuration.
    pub fn new(config: RefreshConfig) -> Self {
        Self {
            argv: config.argv,
            timeout: config.timeout,
            debounce: Debouncer::new(config.debounce),
            backoff: Backoff::new(config.backoff),
            meta_path: config.meta_path,
            lock_path: config.lock_path,
            lock: tokio::sync::Mutex::new(()),
            busy: BusyWatch::new(BUSY_ESCALATE_AFTER),
        }
    }

    async fn repo_last_indexed(&self, repo: &str) -> Option<String> {
        let bytes = tokio::fs::read(&self.meta_path).await.ok()?;
        last_indexed_at(&bytes, repo)
    }
}

/// How long to wait for the leader to be reaped after the group was killed.
const REAP_BOUND: Duration = Duration::from_secs(5);
/// How long to keep reading stderr after the leader exited.
const STDERR_GRACE: Duration = Duration::from_secs(1);

/// Kills the refresh process group when a run is abandoned (timeout or dropped
/// request future); disarmed once the leader has been reaped.
struct GroupKill {
    pgid: Option<Pid>,
    armed: bool,
}

impl GroupKill {
    fn fire(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let Some(pgid) = self.pgid else {
            return;
        };
        if let Err(e) = kill_process_group(pgid, Signal::KILL) {
            if e != Errno::SRCH {
                eprintln!("ariadne: could not kill refresh process group: {e}");
            }
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.fire();
    }
}

fn last_chars(bytes: &[u8], n: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(n)..].iter().collect()
}

async fn read_tail(reader: tokio::task::JoinHandle<Vec<u8>>) -> String {
    let abort = reader.abort_handle();
    match tokio::time::timeout(STDERR_GRACE, reader).await {
        Ok(Ok(buf)) => last_chars(&buf, 500),
        _ => {
            abort.abort();
            String::new()
        }
    }
}

/// The error for a failed `wait` on the refresh child.
fn wait_failed(e: &std::io::Error) -> RefreshError {
    RefreshError::Wait {
        message: e.to_string(),
    }
}

/// Map the child's exit status to a result; a failure carries the stderr tail.
fn exit_result(status: std::process::ExitStatus, stderr_tail: String) -> Result<(), RefreshError> {
    if status.success() {
        Ok(())
    } else {
        Err(RefreshError::Exit {
            code: status.code(),
            stderr_tail,
        })
    }
}

/// Run `argv` with the lock as its stdin.
///
/// The child's fd 0 shares the lock's open file description: the lock stays
/// held while any descendant keeps it, also if ariadne dies. Never unlock
/// explicitly.
async fn run_command(
    argv: &[String],
    timeout: Duration,
    lock: &RefreshLock,
) -> Result<(), RefreshError> {
    let Some((program, args)) = argv.split_first() else {
        return Err(RefreshError::Spawn {
            message: "empty refresh command".to_string(),
        });
    };
    let stdin = lock.child_stdin()?;
    let mut cmd = tokio::process::Command::new(program);
    // the child's fd 0 shares the lock's open file description: the lock stays
    // held while any descendant keeps it, also if ariadne dies; never unlock
    // explicitly
    cmd.args(args)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| RefreshError::Spawn {
        message: e.to_string(),
    })?;
    // `id()` is `None` once the child is reaped, so capture the group id now.
    let pgid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw);
    // Declared after `child`, so it drops first: the whole group is killed
    // before `child`'s own `kill_on_drop` runs.
    let mut guard = GroupKill { pgid, armed: true };
    let stderr = child.stderr.take();
    let reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            // a read error just ends the capture; the tail is for logging only
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            guard.disarm();
            exit_result(status, read_tail(reader).await)
        }
        Ok(Err(e)) => {
            guard.fire();
            reader.abort();
            Err(wait_failed(&e))
        }
        Err(_) => {
            // the leader is still unreaped, so its pid cannot have been reused
            guard.fire();
            if tokio::time::timeout(REAP_BOUND, child.wait())
                .await
                .is_err()
            {
                eprintln!("ariadne: refresh leader not reaped within 5s");
            }
            reader.abort();
            Err(RefreshError::Timeout { after: timeout })
        }
    }
}

#[async_trait]
impl Refresher for CommandRefresher {
    fn hint_command(&self, repo: &str) -> Option<String> {
        let argv = build_argv(&self.argv, repo);
        Some(
            argv.iter()
                .map(|t| shell_quote(t))
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

    async fn refresh(&self, repo: &str) -> Result<RefreshStatus, RefreshError> {
        let current = if self.backoff.is_sticky(repo) {
            self.repo_last_indexed(repo).await
        } else {
            None
        };
        if let Some(until) = self.backoff.check(repo, Instant::now(), current.as_deref()) {
            return Ok(RefreshStatus::BackedOff { until });
        }
        let Ok(_lock) = self.lock.try_lock() else {
            return Ok(RefreshStatus::Busy);
        };
        let file_lock = match RefreshLock::try_acquire(&self.lock_path) {
            Ok(Some(lock)) => {
                self.busy.clear();
                lock
            }
            Ok(None) => {
                if let Some(held) = self.busy.note_busy(Instant::now()) {
                    eprintln!("ariadne: {}", busy_lock_message(&self.lock_path, held));
                }
                return Ok(RefreshStatus::Busy);
            }
            Err(e) => {
                self.backoff.trip_window(repo, Instant::now());
                return Err(e);
            }
        };
        if !self.debounce.should_run(repo, Instant::now()) {
            return Ok(RefreshStatus::Debounced);
        }
        let argv = build_argv(&self.argv, repo);
        match run_command(&argv, self.timeout, &file_lock).await {
            Ok(()) => {
                self.backoff.clear(repo);
                Ok(RefreshStatus::Refreshed)
            }
            Err(e @ RefreshError::Timeout { .. }) => {
                self.backoff
                    .trip_sticky(repo, self.repo_last_indexed(repo).await);
                Err(e)
            }
            Err(e) => {
                self.backoff.trip_window(repo, Instant::now());
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_LOCK: AtomicUsize = AtomicUsize::new(0);

    fn unique_lock_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "ariadne-test-{}-{}.refresh.lock",
            std::process::id(),
            NEXT_LOCK.fetch_add(1, Ordering::Relaxed)
        ))
    }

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
            lock_path: unique_lock_path(),
            warnings: Vec::new(),
        }
    }

    /// Poll until the lock at `path` can be taken, or panic after `bound`.
    async fn wait_for_lock(path: &Path, bound: Duration) -> RefreshLock {
        let start = Instant::now();
        loop {
            if let Some(lock) = RefreshLock::try_acquire(path).expect("lock io") {
                return lock;
            }
            assert!(
                start.elapsed() < bound,
                "lock {} was not released within {bound:?}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Retry while the refresh is `Busy` (a just-released lock can look held
    /// for a few milliseconds); `Busy` records nothing, so this is safe.
    async fn refresh_when_not_busy(
        r: &CommandRefresher,
        repo: &str,
    ) -> Result<RefreshStatus, RefreshError> {
        let start = Instant::now();
        loop {
            let result = r.refresh(repo).await;
            if result != Ok(RefreshStatus::Busy) || start.elapsed() >= Duration::from_secs(3) {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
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
    fn config_rejects_purge_tokens() {
        for token in ["--purge-dead", "--purge-only", "--purge-repo"] {
            let cmd = format!("x {{repo}} {token}");
            assert_eq!(
                cfg_from(&[("ARIADNE_REFRESH_CMD", cmd.as_str())]),
                Err(RefreshConfigError::PurgeNotAllowed {
                    flag: token.to_string()
                }),
                "{token}"
            );
        }
        let eq = cfg_from(&[("ARIADNE_REFRESH_CMD", "x {repo} --purge-repo=/r")]);
        assert!(matches!(
            eq,
            Err(RefreshConfigError::PurgeNotAllowed { .. })
        ));
        assert!(cfg_from(&[("ARIADNE_REFRESH_CMD", "x {repo} --purged")]).is_ok());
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
            PathBuf::from("/h/.local/share/ariadne/data/ariadne/codebase.lance.meta.json")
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

    #[test]
    fn config_db_path_equals_form_match_no_warning() {
        let c = ok_cfg(&[
            (
                "ARIADNE_REFRESH_CMD",
                "/x/index-codebase {repo} --db-path=/db --ttl 3650",
            ),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn config_warns_db_path_equals_form_mismatch() {
        let c = ok_cfg(&[
            (
                "ARIADNE_REFRESH_CMD",
                "/x/index-codebase {repo} --db-path=/other --ttl 3650",
            ),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings[0].contains("--db-path"));
    }

    #[test]
    fn config_warns_bare_trailing_db_path() {
        let c = ok_cfg(&[
            (
                "ARIADNE_REFRESH_CMD",
                "/x/index-codebase {repo} --ttl 3650 --db-path",
            ),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings[0].contains("--db-path \"\""));
    }

    #[test]
    fn config_custom_db_path_without_flag_no_warning() {
        // the indexer inherits ARIADNE_DB_PATH from ariadne's environment
        let c = ok_cfg(&[
            ("ARIADNE_REFRESH_CMD", "/x/index-codebase {repo} --ttl 3650"),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn config_default_db_path_without_flag_no_warning() {
        let c = ok_cfg(&[
            ("ARIADNE_REFRESH_CMD", "/x/index-codebase {repo} --ttl 3650"),
            ("HOME", "/h"),
        ]);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn config_explicit_default_db_path_without_flag_no_warning() {
        let c = ok_cfg(&[
            ("ARIADNE_REFRESH_CMD", "/x/index-codebase {repo} --ttl 3650"),
            ("HOME", "/h"),
            (
                "ARIADNE_DB_PATH",
                "/h/.local/share/ariadne/data/ariadne/codebase.lance",
            ),
        ]);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn wait_failed_maps_to_wait_error() {
        assert_eq!(
            wait_failed(&std::io::Error::other("boom")),
            RefreshError::Wait {
                message: "boom".into()
            }
        );
    }

    #[test]
    fn exit_result_maps_status() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;
        assert_eq!(exit_result(ExitStatus::from_raw(0), "t".into()), Ok(()));
        assert_eq!(
            exit_result(ExitStatus::from_raw(3 << 8), "t".into()),
            Err(RefreshError::Exit {
                code: Some(3),
                stderr_tail: "t".into()
            })
        );
        assert!(matches!(
            exit_result(ExitStatus::from_raw(9), String::new()),
            Err(RefreshError::Exit { code: None, .. })
        ));
    }

    fn matches_window(r: &Result<RefreshStatus, RefreshError>) -> bool {
        matches!(
            r,
            Ok(RefreshStatus::BackedOff {
                until: BackoffUntil::Window { .. }
            })
        )
    }

    const MANUAL: Result<RefreshStatus, RefreshError> = Ok(RefreshStatus::BackedOff {
        until: BackoffUntil::ManualIndex,
    });

    #[tokio::test]
    async fn refresh_success_returns_refreshed() {
        let r = CommandRefresher::new(config(sh("exit 0"), Duration::from_secs(5), Duration::ZERO));
        assert_eq!(r.refresh("/r").await, Ok(RefreshStatus::Refreshed));
        assert_eq!(NoRefresh.refresh("/r").await, Ok(RefreshStatus::Refreshed));
    }

    #[tokio::test]
    async fn refresh_failure_reports_exit() {
        let r = CommandRefresher::new(config(
            sh("echo oops >&2; exit 3"),
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        match r.refresh("/r").await {
            Err(RefreshError::Exit { code, stderr_tail }) => {
                assert_eq!(code, Some(3));
                assert!(stderr_tail.contains("oops"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn refresh_spawn_failure_is_spawn_error() {
        let r = CommandRefresher::new(config(
            vec!["/nonexistent/ariadne-cmd".to_string()],
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        assert!(matches!(
            r.refresh("/r").await,
            Err(RefreshError::Spawn { .. })
        ));
        let empty =
            CommandRefresher::new(config(Vec::new(), Duration::from_secs(5), Duration::ZERO));
        // an empty template still gets the repo appended, so it spawns `/r`
        assert!(matches!(
            empty.refresh("/r").await,
            Err(RefreshError::Spawn { .. })
        ));
        let lock = RefreshLock::try_acquire(&unique_lock_path())
            .expect("io")
            .expect("free");
        assert!(matches!(
            run_command(&[], Duration::from_secs(1), &lock).await,
            Err(RefreshError::Spawn { .. })
        ));
    }

    #[tokio::test]
    async fn refresh_timeout_is_typed() {
        let r = CommandRefresher::new(config(
            sh("sleep 5"),
            Duration::from_millis(100),
            Duration::ZERO,
        ));
        assert_eq!(
            r.refresh("/r").await,
            Err(RefreshError::Timeout {
                after: Duration::from_millis(100)
            })
        );
    }

    #[test]
    fn error_display_texts() {
        assert_eq!(
            RefreshError::Timeout {
                after: Duration::from_secs(2)
            }
            .to_string(),
            "timed out after 2s and was stopped"
        );
        assert_eq!(
            RefreshError::Exit {
                code: Some(3),
                stderr_tail: "x".into()
            }
            .to_string(),
            "exited with status 3: x"
        );
        assert_eq!(
            RefreshError::Exit {
                code: None,
                stderr_tail: "x".into()
            }
            .to_string(),
            "exited with signal: x"
        );
        assert_eq!(
            RefreshError::Wait {
                message: "m".into()
            }
            .to_string(),
            "could not wait for refresh command: m"
        );
        assert_eq!(
            RefreshError::Lock {
                path: "/x.lock".into(),
                message: "m".into()
            }
            .to_string(),
            "could not take refresh lock /x.lock: m"
        );
        assert_eq!(ceil_secs(Duration::from_millis(1)), 1);
        assert_eq!(ceil_secs(Duration::ZERO), 1);
        assert_eq!(ceil_secs(Duration::from_millis(2001)), 3);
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
    async fn debounced_second_success_reports_debounced() {
        let r = CommandRefresher::new(config(
            sh("exit 0"),
            Duration::from_secs(5),
            Duration::from_secs(60),
        ));
        assert_eq!(r.refresh("/r").await, Ok(RefreshStatus::Refreshed));
        assert_eq!(
            refresh_when_not_busy(&r, "/r").await,
            Ok(RefreshStatus::Debounced)
        );
    }

    #[tokio::test]
    async fn failure_trips_window_and_does_not_respawn() {
        let dir = tempfile::tempdir().expect("dir");
        let marker = dir.path().join("marker");
        let r = CommandRefresher::new(config(
            sh(&format!("echo x >> '{}'; exit 3", marker.display())),
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        assert!(matches!(
            r.refresh("/r").await,
            Err(RefreshError::Exit { code: Some(3), .. })
        ));
        assert!(matches_window(&r.refresh("/r").await));
        let lines = std::fs::read_to_string(&marker).expect("marker");
        assert_eq!(lines.lines().count(), 1);
    }

    #[test]
    fn backoff_window_blocks_then_expires() {
        let b = Backoff::new(Duration::from_secs(600));
        let now = Instant::now();
        b.trip_window("/r", now);
        assert_eq!(
            b.check("/r", now + Duration::from_secs(59), None),
            Some(BackoffUntil::Window {
                remaining: Duration::from_secs(541)
            })
        );
        assert_eq!(b.check("/r", now + Duration::from_secs(601), None), None);
        assert_eq!(b.check("/r", now, None), None);
    }

    #[test]
    fn backoff_sticky_stays_past_window() {
        let b = Backoff::new(Duration::from_secs(600));
        let now = Instant::now();
        b.trip_sticky("/a", Some("t0".into()));
        assert!(b.is_sticky("/a"));
        assert_eq!(
            b.check("/a", now + Duration::from_secs(3600), Some("t0")),
            Some(BackoffUntil::ManualIndex)
        );
    }

    #[test]
    fn backoff_sticky_clears_when_last_indexed_changes() {
        let b = Backoff::new(Duration::from_secs(600));
        b.trip_sticky("/a", Some("t0".into()));
        assert_eq!(b.check("/a", Instant::now(), Some("t1")), None);
        assert!(!b.is_sticky("/a"));
    }

    #[test]
    fn backoff_sticky_clears_when_last_indexed_appears() {
        let b = Backoff::new(Duration::from_secs(600));
        b.trip_sticky("/a", None);
        assert_eq!(b.check("/a", Instant::now(), Some("t1")), None);
    }

    #[test]
    fn backoff_sticky_stays_when_last_indexed_missing() {
        let b = Backoff::new(Duration::from_secs(600));
        b.trip_sticky("/a", None);
        assert_eq!(
            b.check("/a", Instant::now(), None),
            Some(BackoffUntil::ManualIndex)
        );
    }

    #[test]
    fn backoff_sticky_stays_on_read_failure() {
        let b = Backoff::new(Duration::from_secs(600));
        b.trip_sticky("/a", Some("t0".into()));
        assert_eq!(
            b.check("/a", Instant::now(), None),
            Some(BackoffUntil::ManualIndex)
        );
    }

    #[test]
    fn backoff_clear_unblocks() {
        let b = Backoff::new(Duration::from_secs(600));
        b.trip_window("/r", Instant::now());
        b.clear("/r");
        assert_eq!(b.check("/r", Instant::now(), None), None);
    }

    #[test]
    fn backoff_is_per_repo() {
        let b = Backoff::new(Duration::from_secs(600));
        let now = Instant::now();
        b.trip_window("/a", now);
        assert!(b.check("/a", now, None).is_some());
        assert_eq!(b.check("/b", now, None), None);
    }

    #[test]
    fn last_indexed_at_reads_repo_entry() {
        let meta = br#"{"repos":{"/a":{"lastIndexedAt":"t0","fileHashes":{}}}}"#;
        assert_eq!(last_indexed_at(meta, "/a"), Some("t0".to_string()));
    }

    #[test]
    fn last_indexed_at_missing_repo_is_none() {
        let meta = br#"{"repos":{"/a":{"lastIndexedAt":"t0","fileHashes":{}}}}"#;
        assert_eq!(last_indexed_at(meta, "/b"), None);
    }

    #[test]
    fn last_indexed_at_garbled_is_none() {
        assert_eq!(last_indexed_at(b"{ not json", "/a"), None);
        assert_eq!(
            last_indexed_at(br#"{"repos":{"/a":{"lastIndexedAt":5}}}"#, "/a"),
            None
        );
    }

    fn write_meta(path: &Path, entries: &[(&str, &str)]) {
        let repos: serde_json::Map<String, serde_json::Value> = entries
            .iter()
            .map(|(repo, at)| {
                (
                    (*repo).to_string(),
                    serde_json::json!({"lastIndexedAt": at, "fileHashes": {}}),
                )
            })
            .collect();
        let doc = serde_json::json!({ "repos": repos });
        std::fs::write(path, doc.to_string()).expect("write meta");
    }

    /// A refresher whose first call for `/a` has timed out and tripped a sticky pause.
    async fn timed_out_refresher(dir: &Path) -> (CommandRefresher, PathBuf, PathBuf) {
        let meta = dir.join("meta.json");
        let flag = dir.join("flag");
        write_meta(&meta, &[("/a", "t0")]);
        std::fs::write(&flag, "").expect("flag");
        let mut c = config(
            sh(&format!(
                "if [ -e '{}' ]; then sleep 5; fi; exit 0",
                flag.display()
            )),
            Duration::from_millis(300),
            Duration::ZERO,
        );
        c.meta_path = meta.clone();
        let r = CommandRefresher::new(c);
        assert!(matches!(
            r.refresh("/a").await,
            Err(RefreshError::Timeout { .. })
        ));
        (r, meta, flag)
    }

    #[tokio::test]
    async fn timeout_then_manual_index_reenables_refresh() {
        let dir = tempfile::tempdir().expect("dir");
        let (r, meta, flag) = timed_out_refresher(dir.path()).await;
        assert_eq!(r.refresh("/a").await, MANUAL);
        std::fs::remove_file(&flag).expect("rm flag");
        write_meta(&meta, &[("/a", "t1")]);
        assert_eq!(
            refresh_when_not_busy(&r, "/a").await,
            Ok(RefreshStatus::Refreshed)
        );
    }

    #[tokio::test]
    async fn sticky_survives_meta_write_for_other_repo() {
        let dir = tempfile::tempdir().expect("dir");
        let (r, meta, flag) = timed_out_refresher(dir.path()).await;
        std::fs::remove_file(&flag).expect("rm flag");
        write_meta(&meta, &[("/a", "t0"), ("/b", "t9")]);
        assert_eq!(r.refresh("/a").await, MANUAL);
    }

    #[tokio::test]
    async fn sticky_stays_paused_on_garbled_meta() {
        let dir = tempfile::tempdir().expect("dir");
        let (r, meta, _flag) = timed_out_refresher(dir.path()).await;
        std::fs::write(&meta, "{ not json").expect("garble");
        assert_eq!(r.refresh("/a").await, MANUAL);
    }

    #[tokio::test]
    async fn concurrent_refresh_other_repo_is_busy() {
        let r = CommandRefresher::new(config(
            sh("sleep 1"),
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        let (a, b) = tokio::join!(r.refresh("/a"), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            r.refresh("/b").await
        });
        assert_eq!(a, Ok(RefreshStatus::Refreshed));
        assert_eq!(b, Ok(RefreshStatus::Busy));
        assert_eq!(
            refresh_when_not_busy(&r, "/b").await,
            Ok(RefreshStatus::Refreshed)
        );
    }

    fn heartbeat_script(hb: &Path) -> String {
        format!(
            "(i=0; while :; do i=$((i+1)); echo $i > '{}'; sleep 0.2; done) & sleep 30",
            hb.display()
        )
    }

    fn read_hb(hb: &Path) -> Option<u64> {
        std::fs::read_to_string(hb).ok()?.trim().parse().ok()
    }

    async fn wait_for_heartbeat(hb: &Path) {
        for _ in 0..50 {
            if read_hb(hb).is_some_and(|v| v >= 2) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("heartbeat never advanced");
    }

    /// The heartbeat advanced before the kill, and no longer changes after it.
    async fn assert_heartbeat_ran_then_stopped(hb: &Path) {
        let v1 = read_hb(hb).expect("heartbeat file exists");
        assert!(v1 >= 2, "heartbeat only reached {v1}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(read_hb(hb), Some(v1), "process group is still running");
    }

    #[tokio::test]
    async fn timeout_kills_whole_process_group() {
        let dir = tempfile::tempdir().expect("dir");
        let hb = dir.path().join("hb");
        let r = CommandRefresher::new(config(
            sh(&heartbeat_script(&hb)),
            Duration::from_secs(2),
            Duration::ZERO,
        ));
        assert!(matches!(
            r.refresh("/r").await,
            Err(RefreshError::Timeout { .. })
        ));
        assert_heartbeat_ran_then_stopped(&hb).await;
    }

    #[tokio::test]
    async fn timeout_returns_promptly() {
        let r = CommandRefresher::new(config(
            sh("sleep 30"),
            Duration::from_secs(1),
            Duration::ZERO,
        ));
        let start = Instant::now();
        assert!(r.refresh("/r").await.is_err());
        assert!(start.elapsed() < Duration::from_secs(7));
    }

    #[tokio::test]
    async fn timeout_releases_lock_after_kill() {
        let dir = tempfile::tempdir().expect("dir");
        let flag = dir.path().join("flag");
        std::fs::write(&flag, "").expect("flag");
        let r = CommandRefresher::new(config(
            sh(&format!(
                "if [ -e '{}' ]; then sleep 30; fi; exit 0",
                flag.display()
            )),
            Duration::from_secs(1),
            Duration::ZERO,
        ));
        assert!(matches!(
            r.refresh("/a").await,
            Err(RefreshError::Timeout { .. })
        ));
        std::fs::remove_file(&flag).expect("rm flag");
        assert_eq!(
            refresh_when_not_busy(&r, "/b").await,
            Ok(RefreshStatus::Refreshed)
        );
    }

    #[tokio::test]
    async fn dropped_refresh_kills_process_group() {
        let dir = tempfile::tempdir().expect("dir");
        let hb = dir.path().join("hb");
        let r = std::sync::Arc::new(CommandRefresher::new(config(
            sh(&heartbeat_script(&hb)),
            Duration::from_secs(30),
            Duration::ZERO,
        )));
        let task = {
            let r = r.clone();
            tokio::spawn(async move { r.refresh("/r").await })
        };
        wait_for_heartbeat(&hb).await;
        task.abort();
        assert!(task.await.is_err());
        assert_heartbeat_ran_then_stopped(&hb).await;
    }

    #[tokio::test]
    async fn background_child_does_not_block_success() {
        let r = CommandRefresher::new(config(
            sh("sleep 5 & exit 0"),
            Duration::from_secs(10),
            Duration::ZERO,
        ));
        let start = Instant::now();
        assert_eq!(r.refresh("/r").await, Ok(RefreshStatus::Refreshed));
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn hint_command_renders_configured_argv() {
        let r = CommandRefresher::new(config(
            argv_of(&[
                "index-codebase",
                "{repo}",
                "--db-path",
                "/tmp/x y",
                "--ttl",
                "3650",
            ]),
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        assert_eq!(
            r.hint_command("/r"),
            Some("index-codebase /r --db-path '/tmp/x y' --ttl 3650".to_string())
        );
    }

    #[test]
    fn hint_command_appends_repo_like_build_argv() {
        let r = CommandRefresher::new(config(
            argv_of(&["idx", "--quiet"]),
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        assert_eq!(r.hint_command("/r"), Some("idx --quiet /r".to_string()));
        assert_eq!(NoRefresh.hint_command("/r"), None);
    }

    #[test]
    fn reason_names_each_failure() {
        let t = RefreshError::Timeout {
            after: Duration::from_secs(1),
        };
        assert_eq!(t.reason(), "timed out");
        let exit = |code| RefreshError::Exit {
            code,
            stderr_tail: String::new(),
        };
        assert_eq!(exit(Some(3)).reason(), "exit status 3");
        assert_eq!(exit(None).reason(), "terminated by signal");
        let spawn = RefreshError::Spawn {
            message: "m".into(),
        };
        assert_eq!(spawn.reason(), "command could not be started");
        let wait = RefreshError::Wait {
            message: "m".into(),
        };
        assert_eq!(wait.reason(), "command could not be awaited");
        let lock = RefreshError::Lock {
            path: "/l".into(),
            message: "m".into(),
        };
        assert_eq!(lock.reason(), "refresh lock could not be taken");
    }

    #[test]
    fn busy_watch_escalates_after_bound() {
        let w = BusyWatch::new(Duration::from_secs(305));
        let t0 = Instant::now();
        assert_eq!(w.note_busy(t0), None);
        assert_eq!(w.note_busy(t0 + Duration::from_secs(304)), None);
        assert_eq!(
            w.note_busy(t0 + Duration::from_secs(306)),
            Some(Duration::from_secs(306))
        );
        assert_eq!(
            w.note_busy(t0 + Duration::from_secs(400)),
            Some(Duration::from_secs(400))
        );
    }

    #[test]
    fn busy_watch_clear_resets_streak() {
        let w = BusyWatch::new(Duration::from_secs(305));
        let t0 = Instant::now();
        assert_eq!(w.note_busy(t0), None);
        w.clear();
        assert_eq!(w.note_busy(t0 + Duration::from_secs(400)), None);
        assert_eq!(
            w.note_busy(t0 + Duration::from_secs(706)),
            Some(Duration::from_secs(306))
        );
    }

    #[test]
    fn busy_lock_message_text() {
        assert_eq!(
            busy_lock_message(Path::new("/d.refresh.lock"), Duration::from_secs(306)),
            "every refresh attempt for 306s found refresh lock /d.refresh.lock busy; if no index run is active, a leftover process holds it (check: lsof /d.refresh.lock)"
        );
    }

    #[test]
    fn busy_escalate_after_exceeds_max_run() {
        assert_eq!(
            BUSY_ESCALATE_AFTER,
            Duration::from_secs(MAX_TIMEOUT_SECS) + REAP_BOUND
        );
    }

    #[test]
    fn lock_path_for_appends_suffix() {
        assert_eq!(
            lock_path_for(Path::new("/db")),
            PathBuf::from("/db.refresh.lock")
        );
        assert_eq!(
            lock_path_for(Path::new("/a b/c.lance")),
            PathBuf::from("/a b/c.lance.refresh.lock")
        );
    }

    #[test]
    fn config_lock_path_follows_ariadne_db_path() {
        let c = ok_cfg(&[
            ("ARIADNE_REFRESH_CMD", "x {repo}"),
            ("ARIADNE_DB_PATH", "/db"),
        ]);
        assert_eq!(c.lock_path, PathBuf::from("/db.refresh.lock"));
        let h = ok_cfg(&[("ARIADNE_REFRESH_CMD", "x {repo}"), ("HOME", "/h")]);
        assert_eq!(
            h.lock_path,
            PathBuf::from("/h/.local/share/ariadne/data/ariadne/codebase.lance.refresh.lock")
        );
    }

    #[tokio::test]
    async fn refresh_lock_excludes_second_description() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("lock");
        let first = RefreshLock::try_acquire(&path).expect("io");
        assert!(first.is_some());
        assert!(RefreshLock::try_acquire(&path).expect("io").is_none());
        drop(first);
        drop(wait_for_lock(&path, Duration::from_secs(3)).await);
    }

    /// A refresher config with an explicit lock path and a marker-writing script.
    fn locked_config(
        script: &str,
        timeout: Duration,
        debounce: Duration,
        lock_path: &Path,
    ) -> RefreshConfig {
        let mut c = config(sh(script), timeout, debounce);
        c.lock_path = lock_path.to_path_buf();
        c
    }

    #[tokio::test]
    async fn second_refresher_same_lock_is_busy_without_debounce() {
        let dir = tempfile::tempdir().expect("dir");
        let lock = dir.path().join("lock");
        let marker = dir.path().join("marker");
        let script = format!("echo x >> '{}'; sleep 1", marker.display());
        let timeout = Duration::from_secs(5);
        let r1 = CommandRefresher::new(locked_config(&script, timeout, Duration::ZERO, &lock));
        let r2 = CommandRefresher::new(locked_config(
            &script,
            timeout,
            Duration::from_secs(60),
            &lock,
        ));
        let (a, b) = tokio::join!(r1.refresh("/a"), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            r2.refresh("/a").await
        });
        assert_eq!(a, Ok(RefreshStatus::Refreshed));
        assert_eq!(b, Ok(RefreshStatus::Busy));
        let lines = std::fs::read_to_string(&marker).expect("marker");
        assert_eq!(lines.lines().count(), 1);
        // a recorded debounce would give Debounced, a recorded backoff BackedOff
        assert_eq!(
            refresh_when_not_busy(&r2, "/a").await,
            Ok(RefreshStatus::Refreshed)
        );
        let lines = std::fs::read_to_string(&marker).expect("marker");
        assert_eq!(lines.lines().count(), 2);
    }

    #[tokio::test]
    async fn external_flock_holder_makes_refresh_busy() {
        let dir = tempfile::tempdir().expect("dir");
        let lock = dir.path().join("lock");
        let marker = dir.path().join("marker");
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
            .expect("open");
        flock(&holder, FlockOperation::NonBlockingLockExclusive).expect("flock");
        let script = format!("echo x >> '{}'", marker.display());
        let r = CommandRefresher::new(locked_config(
            &script,
            Duration::from_secs(5),
            Duration::ZERO,
            &lock,
        ));
        assert_eq!(r.refresh("/a").await, Ok(RefreshStatus::Busy));
        assert!(!marker.exists());
        drop(holder);
        assert_eq!(
            refresh_when_not_busy(&r, "/a").await,
            Ok(RefreshStatus::Refreshed)
        );
        let lines = std::fs::read_to_string(&marker).expect("marker");
        assert_eq!(lines.lines().count(), 1);
    }

    #[tokio::test]
    async fn lock_open_failure_fails_closed() {
        let dir = tempfile::tempdir().expect("dir");
        let lock = dir.path().join("missing").join("x.refresh.lock");
        let marker = dir.path().join("marker");
        let script = format!("echo x >> '{}'", marker.display());
        let r = CommandRefresher::new(locked_config(
            &script,
            Duration::from_secs(5),
            Duration::ZERO,
            &lock,
        ));
        match r.refresh("/a").await {
            Err(RefreshError::Lock { path, .. }) => assert_eq!(path, lock),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!marker.exists());
        assert!(matches_window(&r.refresh("/a").await));
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn timeout_releases_cross_process_lock() {
        let dir = tempfile::tempdir().expect("dir");
        let lock = dir.path().join("lock");
        let r = CommandRefresher::new(locked_config(
            "sleep 30",
            Duration::from_secs(1),
            Duration::ZERO,
            &lock,
        ));
        assert!(matches!(
            r.refresh("/a").await,
            Err(RefreshError::Timeout { .. })
        ));
        drop(wait_for_lock(&lock, Duration::from_secs(3)).await);
    }

    /// Hermetic stand-in for "ariadne was SIGKILLed mid-refresh": the child
    /// outlives every ariadne-side handle and must still hold the lock. The
    /// real case is live check L2.
    #[tokio::test]
    async fn orphaned_child_keeps_lock_after_parent_handles_close() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("lock");
        let lock = RefreshLock::try_acquire(&path).expect("io").expect("free");
        let mut child = {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c")
                .arg("sleep 2")
                .stdin(lock.child_stdin().expect("dup"));
            cmd.spawn().expect("spawn")
        };
        drop(lock);
        let r = CommandRefresher::new(locked_config(
            "exit 0",
            Duration::from_secs(5),
            Duration::ZERO,
            &path,
        ));
        assert_eq!(r.refresh("/a").await, Ok(RefreshStatus::Busy));
        tokio::task::spawn_blocking(move || child.wait())
            .await
            .expect("join")
            .expect("wait");
        assert_eq!(
            refresh_when_not_busy(&r, "/a").await,
            Ok(RefreshStatus::Refreshed)
        );
    }

    #[tokio::test]
    async fn refresh_child_holds_lock_via_stdin() {
        let dir = tempfile::tempdir().expect("dir");
        let lock = dir.path().join("lock");
        let flag = dir.path().join("flag");
        std::fs::write(&flag, "").expect("flag");
        // sh gives `&` jobs /dev/null as stdin, so the holder keeps the lock
        // through fd 3, a dup of fd 0
        let script = format!(
            "if [ -e '{}' ]; then exec 3<&0; sleep 3 >/dev/null 2>&1 & fi; exit 0",
            flag.display()
        );
        let r = CommandRefresher::new(locked_config(
            &script,
            Duration::from_secs(10),
            Duration::ZERO,
            &lock,
        ));
        let start = Instant::now();
        assert_eq!(r.refresh("/a").await, Ok(RefreshStatus::Refreshed));
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(r.refresh("/b").await, Ok(RefreshStatus::Busy));
        // removing the flag only stops later runs from starting a new holder;
        // it does not affect the running sleeper, which ends by itself
        std::fs::remove_file(&flag).expect("rm flag");
        drop(wait_for_lock(&lock, Duration::from_secs(10)).await);
        assert_eq!(
            refresh_when_not_busy(&r, "/b").await,
            Ok(RefreshStatus::Refreshed)
        );
    }

    #[tokio::test]
    async fn timeout_kills_lock_holding_grandchild() {
        let dir = tempfile::tempdir().expect("dir");
        let lock = dir.path().join("lock");
        let script = "exec 3<&0; (while :; do sleep 0.2; done) >/dev/null 2>&1 & sleep 30";
        let r = CommandRefresher::new(locked_config(
            script,
            Duration::from_secs(2),
            Duration::ZERO,
            &lock,
        ));
        assert!(matches!(
            r.refresh("/a").await,
            Err(RefreshError::Timeout { .. })
        ));
        drop(wait_for_lock(&lock, Duration::from_secs(3)).await);
    }

    #[tokio::test]
    async fn dropped_refresh_releases_lock() {
        let dir = tempfile::tempdir().expect("dir");
        let hb = dir.path().join("hb");
        let lock = dir.path().join("lock");
        let r = std::sync::Arc::new(CommandRefresher::new(locked_config(
            &heartbeat_script(&hb),
            Duration::from_secs(30),
            Duration::ZERO,
            &lock,
        )));
        let task = {
            let r = r.clone();
            tokio::spawn(async move { r.refresh("/r").await })
        };
        wait_for_heartbeat(&hb).await;
        task.abort();
        assert!(task.await.is_err());
        drop(wait_for_lock(&lock, Duration::from_secs(3)).await);
    }

    #[tokio::test]
    async fn refresh_child_stdin_is_readable() {
        // only proves stdin is open and readable, not closed or write-only;
        // /dev/null would pass too. Lock inheritance itself is proven by
        // `refresh_child_holds_lock_via_stdin`.
        let r = CommandRefresher::new(config(
            sh("cat >/dev/null || exit 4; exit 0"),
            Duration::from_secs(5),
            Duration::ZERO,
        ));
        assert_eq!(r.refresh("/a").await, Ok(RefreshStatus::Refreshed));
    }
}
