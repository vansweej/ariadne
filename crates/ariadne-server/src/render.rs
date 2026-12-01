//! Markdown rendering of search hits, matching the TS `codebase-retrieval` CLI.

use ariadne_store::reader::CodeHit;

use crate::refresh::{ceil_secs, BackoffUntil, RefreshError, RefreshStatus};

/// Render hits as `### [i] path:start-end (kind: name)` blocks joined by `---` rules.
///
/// A symbol without a kind renders as ` (name)`; the TS CLI printed
/// `(undefined: name)` there, which is a deliberate deviation.
pub fn render_hits(hits: &[CodeHit]) -> String {
    if hits.is_empty() {
        return "No results found.".to_string();
    }
    hits.iter()
        .enumerate()
        .map(|(i, hit)| {
            let r = &hit.record;
            let suffix = match (&r.symbol_name, &r.symbol_kind) {
                (Some(name), Some(kind)) => format!(" ({}: {name})", kind.replace('_', " ")),
                (Some(name), None) => format!(" ({name})"),
                (None, _) => String::new(),
            };
            format!(
                "### [{}] {}:{}-{}{}\n\n{}",
                i + 1,
                r.file_path,
                r.start_line,
                r.end_line,
                suffix,
                r.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

/// Message telling the consumer `repo` is not indexed; consumers match on the `NO_INDEX:` prefix.
pub fn no_index_message(repo: &str) -> String {
    format!("NO_INDEX: {repo} not vectorized - use grep or run index-codebase")
}

/// Quote one shell token: bare when it only has safe characters, else `'...'`.
///
/// A leading `=` is quoted because zsh expands `=word` to a command path.
pub fn shell_quote(token: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._+:,@%=-".contains(c);
    if !token.is_empty() && !token.starts_with('=') && token.chars().all(safe) {
        token.to_string()
    } else {
        format!("'{}'", token.replace('\'', "'\\''"))
    }
}

/// The documented manual refresh command for `repo`.
pub fn default_hint_command(repo: &str) -> String {
    format!("index-codebase {} --ttl 3650", shell_quote(repo))
}

/// One-line notice for a refresh that failed or is paused; `None` when the
/// refresh needs no notice.
///
/// `cmd` is the command the operator should run to update the index. A note is
/// only shown for a warm repo, never in front of a `NO_INDEX:` reply, and the
/// hit format that follows it is unchanged.
pub fn refresh_note(
    repo: &str,
    result: &Result<RefreshStatus, RefreshError>,
    cmd: &str,
) -> Option<String> {
    let tail = format!(
        "results below come from the existing index and may be stale. To update it, run: {cmd}"
    );
    match result {
        Err(RefreshError::Timeout { after }) => Some(format!(
            "NOTE: index refresh for {repo} timed out after {}s and was stopped; automatic refresh for this repo is paused until the index has been rebuilt manually or ariadne restarts; {tail}",
            after.as_secs().max(1)
        )),
        Err(e) => Some(format!(
            "NOTE: index refresh for {repo} failed ({}); {tail}",
            e.reason()
        )),
        Ok(RefreshStatus::BackedOff {
            until: BackoffUntil::Window { remaining },
        }) => Some(format!(
            "NOTE: index refresh for {repo} is paused for {}s after a failed refresh; {tail}",
            ceil_secs(*remaining)
        )),
        Ok(RefreshStatus::BackedOff {
            until: BackoffUntil::ManualIndex,
        }) => Some(format!(
            "NOTE: index refresh for {repo} is paused until the index has been rebuilt manually or ariadne restarts (the last refresh timed out); {tail}"
        )),
        Ok(RefreshStatus::Refreshed | RefreshStatus::Debounced | RefreshStatus::Busy) => None,
    }
}

/// Put `note` and a blank line in front of `body`.
pub fn with_note(note: Option<&str>, body: String) -> String {
    match note {
        Some(n) => format!("{n}\n\n{body}"),
        None => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ariadne_store::record::CodeRecord;
    use std::time::Duration;

    fn hit(name: Option<&str>, kind: Option<&str>, text: &str) -> CodeHit {
        CodeHit {
            record: CodeRecord {
                repo_id: "/r".to_string(),
                file_path: "src/a.rs".to_string(),
                symbol_name: name.map(str::to_string),
                symbol_kind: kind.map(str::to_string),
                chunk_index: 0,
                start_line: 3,
                end_line: 9,
                text: text.to_string(),
                content_hash: "h".to_string(),
                indexed_at: "t".to_string(),
                vector: Vec::new(),
            },
            score: 0.5,
        }
    }

    #[test]
    fn render_with_symbol() {
        let out = render_hits(&[hit(Some("foo"), Some("function"), "body")]);
        assert_eq!(out, "### [1] src/a.rs:3-9 (function: foo)\n\nbody");
    }

    #[test]
    fn render_without_symbol() {
        let out = render_hits(&[hit(None, None, "body")]);
        assert_eq!(out, "### [1] src/a.rs:3-9\n\nbody");
    }

    #[test]
    fn render_name_without_kind() {
        let out = render_hits(&[hit(Some("foo"), None, "body")]);
        assert_eq!(out, "### [1] src/a.rs:3-9 (foo)\n\nbody");
    }

    #[test]
    fn render_kind_underscores_become_spaces() {
        let out = render_hits(&[hit(Some("Foo"), Some("type_alias"), "b")]);
        assert!(out.contains("(type alias: Foo)"));
    }

    #[test]
    fn render_joins_blocks_with_rule() {
        let out = render_hits(&[hit(None, None, "one"), hit(None, None, "two")]);
        assert_eq!(
            out,
            "### [1] src/a.rs:3-9\n\none\n\n---\n\n### [2] src/a.rs:3-9\n\ntwo"
        );
    }

    #[test]
    fn render_empty_says_no_results() {
        assert_eq!(render_hits(&[]), "No results found.");
    }

    #[test]
    fn no_index_prefix() {
        assert_eq!(
            no_index_message("/r"),
            "NO_INDEX: /r not vectorized - use grep or run index-codebase"
        );
    }

    #[test]
    fn shell_quote_plain_token_unchanged() {
        assert_eq!(shell_quote("--ttl=3650"), "--ttl=3650");
        assert_eq!(shell_quote("/nix/store/a-b/bin/x"), "/nix/store/a-b/bin/x");
    }

    #[test]
    fn shell_quote_token_with_space() {
        assert_eq!(shell_quote("/a b"), "'/a b'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn shell_quote_single_quote() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn shell_quote_leading_equals_is_quoted() {
        assert_eq!(shell_quote("=foo"), "'=foo'");
    }

    #[test]
    fn default_hint_quotes_repo() {
        assert_eq!(
            default_hint_command("/a b"),
            "index-codebase '/a b' --ttl 3650"
        );
    }

    const CMD: &str = "index-codebase /r --ttl 3650";
    const TAIL: &str = "results below come from the existing index and may be stale. To update it, run: index-codebase /r --ttl 3650";

    fn note(result: &Result<RefreshStatus, RefreshError>) -> Option<String> {
        refresh_note("/r", result, CMD)
    }

    #[test]
    fn refresh_note_timeout_text() {
        let r = Err(RefreshError::Timeout {
            after: Duration::from_secs(30),
        });
        assert_eq!(
            note(&r),
            Some(format!(
                "NOTE: index refresh for /r timed out after 30s and was stopped; automatic refresh for this repo is paused until the index has been rebuilt manually or ariadne restarts; {TAIL}"
            ))
        );
    }

    #[test]
    fn refresh_note_failed_exit_text() {
        let r = Err(RefreshError::Exit {
            code: Some(3),
            stderr_tail: "secret".into(),
        });
        assert_eq!(
            note(&r),
            Some(format!(
                "NOTE: index refresh for /r failed (exit status 3); {TAIL}"
            ))
        );
        let signal = Err(RefreshError::Exit {
            code: None,
            stderr_tail: String::new(),
        });
        assert_eq!(
            note(&signal),
            Some(format!(
                "NOTE: index refresh for /r failed (terminated by signal); {TAIL}"
            ))
        );
    }

    #[test]
    fn refresh_note_spawn_text() {
        let r = Err(RefreshError::Spawn {
            message: "no such file".into(),
        });
        assert_eq!(
            note(&r),
            Some(format!(
                "NOTE: index refresh for /r failed (command could not be started); {TAIL}"
            ))
        );
        let w = Err(RefreshError::Wait {
            message: "x".into(),
        });
        assert_eq!(
            note(&w),
            Some(format!(
                "NOTE: index refresh for /r failed (command could not be awaited); {TAIL}"
            ))
        );
    }

    #[test]
    fn refresh_note_lock_text() {
        let r = Err(RefreshError::Lock {
            path: "/l".into(),
            message: "m".into(),
        });
        assert_eq!(
            note(&r),
            Some(
                "NOTE: index refresh for /r failed (refresh lock could not be taken); results below come from the existing index and may be stale. To update it, run: index-codebase /r --ttl 3650"
                    .to_string()
            )
        );
    }

    #[test]
    fn refresh_note_window_text() {
        let r = Ok(RefreshStatus::BackedOff {
            until: BackoffUntil::Window {
                remaining: Duration::from_millis(1500),
            },
        });
        assert_eq!(
            note(&r),
            Some(format!(
                "NOTE: index refresh for /r is paused for 2s after a failed refresh; {TAIL}"
            ))
        );
    }

    #[test]
    fn refresh_note_sticky_text() {
        let r = Ok(RefreshStatus::BackedOff {
            until: BackoffUntil::ManualIndex,
        });
        assert_eq!(
            note(&r),
            Some(format!(
                "NOTE: index refresh for /r is paused until the index has been rebuilt manually or ariadne restarts (the last refresh timed out); {TAIL}"
            ))
        );
    }

    #[test]
    fn refresh_note_none_for_ok_statuses() {
        for status in [
            RefreshStatus::Refreshed,
            RefreshStatus::Debounced,
            RefreshStatus::Busy,
        ] {
            assert_eq!(note(&Ok(status)), None);
        }
    }

    #[test]
    fn with_note_prepends_with_blank_line() {
        assert_eq!(with_note(Some("NOTE: x"), "body".into()), "NOTE: x\n\nbody");
        assert_eq!(with_note(None, "body".into()), "body");
        assert_eq!(
            with_note(Some("NOTE: x"), render_hits(&[])),
            "NOTE: x\n\nNo results found."
        );
    }
}
