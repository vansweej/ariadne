//! Markdown rendering of search hits, matching the TS `codebase-retrieval` CLI.

use ariadne_store::reader::CodeHit;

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

#[cfg(test)]
mod tests {
    use super::*;
    use ariadne_store::record::CodeRecord;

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
}
