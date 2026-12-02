//! Store manifest written by the indexer next to the database.
//!
//! The manifest records which embedding model and vector width built the
//! table, so the reader can refuse to search a store the configured model
//! cannot query.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};

/// Manifest layout version understood by this reader.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Contents of `<db>.<table>.manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Embedding model that produced the stored vectors.
    pub model: String,
    /// Width of the stored vectors.
    pub dim: usize,
    /// Manifest layout version.
    pub schema_version: u32,
}

/// Result of [`check_manifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestCheck {
    /// Non-fatal note logged at startup (vector width drift).
    pub warning: Option<String>,
    /// Why `search` must refuse to run; `status` keeps working.
    pub mismatch: Option<String>,
}

/// Path of the manifest for `table`: the db path with `.<table>.manifest.json` appended.
pub fn manifest_path_for(db_path: &Path, table: &str) -> PathBuf {
    let mut s: OsString = db_path.as_os_str().to_os_string();
    s.push(format!(".{table}.manifest.json"));
    PathBuf::from(s)
}

/// Read the manifest; `Ok(None)` when the file does not exist.
pub fn read_manifest(path: &Path) -> StoreResult<Option<Manifest>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StoreError::Io(e)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| StoreError::BadManifest {
            path: path.display().to_string(),
            reason: e.to_string(),
        })
}

/// Split a model name into base and tag; a `latest` tag counts as no tag.
fn split_model(name: &str) -> (&str, Option<&str>) {
    match name.split_once(':') {
        Some((base, "latest")) => (base, None),
        Some((base, tag)) => (base, Some(tag)),
        None => (name, None),
    }
}

/// True when vectors built with `stored` can be queried with `configured`.
///
/// The bases (text before the first `:`) must be equal. The tags must be
/// equal too, unless one side has no tag (`latest` counts as no tag), so
/// `nomic-embed-text:v1.5` matches `nomic-embed-text` but not
/// `nomic-embed-text:v2`. Pinned by `fixtures/model-compat.json`.
pub fn models_compatible(stored: &str, configured: &str) -> bool {
    let (stored_base, stored_tag) = split_model(stored);
    let (wanted_base, wanted_tag) = split_model(configured);
    let tags_ok = stored_tag.is_none() || wanted_tag.is_none() || stored_tag == wanted_tag;
    stored_base == wanted_base && tags_ok
}

/// Check `manifest` against the probed vector width and the configured model.
///
/// A `schema_version` newer than [`MANIFEST_SCHEMA_VERSION`] is an error: a
/// newer indexer wrote the store and this reader cannot interpret it. An
/// older `schema_version` or an incompatible model (see
/// [`models_compatible`]) sets [`ManifestCheck::mismatch`], which disables
/// `search` only. A manifest `dim` that differs from `probed_dim` sets
/// [`ManifestCheck::warning`]; the probed width wins.
pub fn check_manifest(
    manifest: &Manifest,
    probed_dim: usize,
    model: &str,
) -> StoreResult<ManifestCheck> {
    let version = manifest.schema_version;
    if version > MANIFEST_SCHEMA_VERSION {
        return Err(StoreError::ManifestMismatch {
            reason: format!(
                "schema_version {version} is newer than this reader supports ({MANIFEST_SCHEMA_VERSION}); upgrade ariadne"
            ),
        });
    }
    let stored = &manifest.model;
    let mismatch = if version < MANIFEST_SCHEMA_VERSION {
        Some(format!(
            "schema_version {version} is not supported (expected {MANIFEST_SCHEMA_VERSION}); re-index into a fresh ARIADNE_DB_PATH"
        ))
    } else if models_compatible(stored, model) {
        None
    } else {
        Some(format!(
            "store was built with model {stored:?} but ARIADNE_EMBED_MODEL is {model:?}; set ARIADNE_EMBED_MODEL to the store's model or index into a fresh ARIADNE_DB_PATH"
        ))
    };
    let width = manifest.dim;
    let warning = if width == probed_dim {
        None
    } else {
        Some(format!(
            "manifest dim {width} differs from the stored vector width {probed_dim}; using {probed_dim}"
        ))
    };
    Ok(ManifestCheck { warning, mismatch })
}

/// Warning logged when a store has no manifest yet.
pub fn missing_manifest_warning(path: &Path) -> String {
    format!(
        "no manifest at {}; the embedding model is unchecked until the next index run",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = "nomic-embed-text";

    fn manifest(model: &str, dim: usize, schema_version: u32) -> Manifest {
        Manifest {
            model: model.to_string(),
            dim,
            schema_version,
        }
    }

    fn clean() -> ManifestCheck {
        ManifestCheck {
            warning: None,
            mismatch: None,
        }
    }

    #[test]
    fn path_appends_table_and_suffix() {
        assert_eq!(
            manifest_path_for(Path::new("/x/db.lance"), "codebase"),
            PathBuf::from("/x/db.lance.codebase.manifest.json")
        );
    }

    #[test]
    fn read_absent_is_none() {
        let dir = tempfile::tempdir().expect("dir");
        let got = read_manifest(&dir.path().join("m.json")).expect("read");
        assert!(got.is_none());
    }

    #[test]
    fn read_garbled_is_bad_manifest() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("m.json");
        std::fs::write(&path, "not json").expect("write");
        let err = read_manifest(&path).err();
        assert!(matches!(err, Some(StoreError::BadManifest { .. })));
    }

    #[test]
    fn shared_fixture_parses() {
        let raw = include_str!("../fixtures/manifest-v1.json");
        let m: Manifest = serde_json::from_str(raw).expect("fixture");
        assert_eq!(m, manifest(MODEL, 768, 1));
    }

    #[test]
    fn model_compat_matches_shared_fixture() {
        let raw = include_str!("../fixtures/model-compat.json");
        let cases: Vec<(String, String, bool)> = serde_json::from_str(raw).expect("fixture");
        assert!(!cases.is_empty());
        for (stored, configured, expected) in &cases {
            assert_eq!(
                models_compatible(stored, configured),
                *expected,
                "{stored} vs {configured}"
            );
        }
    }

    #[test]
    fn check_accepts_matching_manifest() {
        let got = check_manifest(&manifest(MODEL, 4, 1), 4, MODEL);
        assert_eq!(got.ok(), Some(clean()));
    }

    #[test]
    fn check_accepts_tag_only_difference() {
        let got = check_manifest(&manifest("nomic-embed-text:v1.5", 4, 1), 4, MODEL);
        assert_eq!(got.ok(), Some(clean()));
    }

    #[test]
    fn check_disables_search_for_other_model() {
        let got = check_manifest(&manifest("other", 4, 1), 4, MODEL);
        let mismatch = got.ok().and_then(|c| c.mismatch).unwrap_or_default();
        assert!(mismatch.contains("\"other\""), "{mismatch}");
        assert!(mismatch.contains(MODEL), "{mismatch}");
    }

    #[test]
    fn check_errors_on_newer_schema_version() {
        let got = check_manifest(&manifest(MODEL, 4, 2), 4, MODEL);
        assert!(matches!(got, Err(StoreError::ManifestMismatch { .. })));
    }

    #[test]
    fn check_disables_search_for_older_schema_version() {
        let got = check_manifest(&manifest(MODEL, 4, 0), 4, MODEL);
        let mismatch = got.ok().and_then(|c| c.mismatch).unwrap_or_default();
        assert!(mismatch.contains("schema_version 0"), "{mismatch}");
    }

    #[test]
    fn check_warns_on_dim_drift() {
        let got = check_manifest(&manifest(MODEL, 768, 1), 4, MODEL);
        let check = got.ok().unwrap_or_else(clean);
        assert!(check.warning.is_some_and(|w| w.contains("768")));
        assert!(check.mismatch.is_none());
    }

    #[test]
    fn missing_warning_names_path() {
        let w = missing_manifest_warning(Path::new("/db.codebase.manifest.json"));
        assert!(w.contains("/db.codebase.manifest.json"));
    }
}
