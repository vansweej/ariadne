//! Read-only access to the codebase table.
//!
//! This module never creates, writes or deletes the data table.

use std::collections::{BTreeMap, BTreeSet};

use arrow_array::{Array, Float32Array};
use futures::TryStreamExt;
use lancedb::query::{ExecutableQuery, QueryBase, Select};
use lancedb::{Connection, DistanceType, Table};
use serde::Serialize;

use crate::config::StoreConfig;
use crate::error::{StoreError, StoreResult};
use crate::record::CodeRecord;
use crate::schema::{read_embedding_width, VECTOR_COLUMN};
use crate::sql::sql_quote;

/// A search hit with its similarity score.
#[derive(Debug, Clone, PartialEq)]
pub struct CodeHit {
    /// The matched record.
    pub record: CodeRecord,
    /// `1.0 - L2 distance`.
    pub score: f32,
}

/// Per-repository index statistics.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepoStatus {
    /// Repository identifier.
    pub repo_id: String,
    /// Number of chunks.
    pub chunks: usize,
    /// Number of distinct files.
    pub files: usize,
    /// Latest `indexed_at` (lexical max of ISO timestamps).
    pub last_indexed_at: String,
}

/// Read-only handle on the codebase table.
pub struct CodebaseReader {
    conn: Connection,
    table_name: String,
    dim: usize,
}

impl CodebaseReader {
    /// Open the store; fails with `MissingTable` if the table is absent.
    pub async fn open(cfg: &StoreConfig) -> StoreResult<Self> {
        let uri = cfg.db_path.to_string_lossy().to_string();
        let conn = lancedb::connect(&uri).execute().await?;
        let names = conn.table_names().execute().await?;
        if !names.iter().any(|n| n == &cfg.table) {
            return Err(StoreError::MissingTable {
                table: cfg.table.clone(),
            });
        }
        let table = conn.open_table(&cfg.table).execute().await?;
        let dim = read_embedding_width(&table).await?;
        Ok(Self {
            conn,
            table_name: cfg.table.clone(),
            dim,
        })
    }

    /// Width of the stored embeddings.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Name of the table being read.
    pub fn table_name(&self) -> &str {
        &self.table_name
    }

    async fn table(&self) -> StoreResult<Table> {
        Ok(self.conn.open_table(&self.table_name).execute().await?)
    }

    /// Whether any chunk belongs to `repo_id`.
    pub async fn has_repo(&self, repo_id: &str) -> StoreResult<bool> {
        let table = self.table().await?;
        let batches: Vec<_> = table
            .query()
            .only_if(format!("repo_id = {}", sql_quote(repo_id)))
            .select(Select::columns(&["repo_id"]))
            .limit(1)
            .execute()
            .await?
            .try_collect()
            .await?;
        Ok(batches.iter().any(|b| b.num_rows() > 0))
    }

    /// Nearest-neighbour search by L2 distance, optionally within one repo.
    pub async fn search(
        &self,
        vector: &[f32],
        repo_id: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<CodeHit>> {
        if vector.len() != self.dim {
            return Err(StoreError::DimMismatch {
                store: self.dim,
                query: vector.len(),
            });
        }
        let table = self.table().await?;
        let mut query = table
            .query()
            .nearest_to(vector)?
            .distance_type(DistanceType::L2);
        if let Some(repo) = repo_id {
            query = query.only_if(format!("repo_id = {}", sql_quote(repo)));
        }
        let batches: Vec<_> = query.limit(limit).execute().await?.try_collect().await?;
        let mut hits = Vec::new();
        for batch in &batches {
            let distances = batch
                .column_by_name("_distance")
                .and_then(|c| c.as_any().downcast_ref::<Float32Array>())
                .ok_or_else(|| StoreError::BadSchema {
                    reason: format!("missing `_distance` next to `{VECTOR_COLUMN}`"),
                })?;
            for (row, record) in CodeRecord::from_arrow_batch(batch)?.into_iter().enumerate() {
                hits.push(CodeHit {
                    record,
                    score: 1.0 - distances.value(row),
                });
            }
        }
        Ok(hits)
    }

    /// Per-repository statistics; a full scan, O(rows) in v1.
    pub async fn status(&self) -> StoreResult<Vec<RepoStatus>> {
        let table = self.table().await?;
        let batches: Vec<_> = table
            .query()
            .select(Select::columns(&["repo_id", "file_path", "indexed_at"]))
            .execute()
            .await?
            .try_collect()
            .await?;
        let mut acc: BTreeMap<String, (usize, BTreeSet<String>, String)> = BTreeMap::new();
        for batch in &batches {
            let col = |name: &str| {
                batch
                    .column_by_name(name)
                    .and_then(|c| c.as_any().downcast_ref::<arrow_array::StringArray>())
                    .ok_or_else(|| StoreError::BadSchema {
                        reason: format!("missing Utf8 column `{name}`"),
                    })
            };
            let (repos, files, stamps) = (col("repo_id")?, col("file_path")?, col("indexed_at")?);
            for row in 0..batch.num_rows() {
                let entry = acc
                    .entry(repos.value(row).to_string())
                    .or_insert_with(|| (0, BTreeSet::new(), String::new()));
                entry.0 += 1;
                entry.1.insert(files.value(row).to_string());
                if stamps.value(row) > entry.2.as_str() {
                    entry.2 = stamps.value(row).to_string();
                }
            }
        }
        Ok(acc
            .into_iter()
            .map(|(repo_id, (chunks, files, last))| RepoStatus {
                repo_id,
                chunks,
                files: files.len(),
                last_indexed_at: last,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::tests::{batch, sample};
    use arrow_array::RecordBatchIterator;
    use std::path::Path;

    fn cfg(dir: &Path) -> StoreConfig {
        StoreConfig::from_env(&|k| {
            (k == "ARIADNE_DB_PATH").then(|| dir.to_string_lossy().to_string())
        })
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

    fn rows() -> Vec<CodeRecord> {
        let mut b = sample("/r/a", "b.rs", "bar", [0.0, 1.0, 0.0, 0.0]);
        b.indexed_at = "2026-02-01T00:00:00Z".to_string();
        let mut c = sample("/r/b", "c.rs", "", [0.0, 0.0, 1.0, 0.0]);
        c.chunk_index = 1;
        vec![sample("/r/a", "a.rs", "foo", [1.0, 0.0, 0.0, 0.0]), b, c]
    }

    #[tokio::test]
    async fn open_missing_table_errors() {
        let dir = tempfile::tempdir().expect("dir");
        let err = CodebaseReader::open(&cfg(dir.path())).await.err();
        assert!(matches!(err, Some(StoreError::MissingTable { .. })));
    }

    #[tokio::test]
    async fn open_probes_dim() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        assert_eq!(r.dim(), 4);
        assert_eq!(r.table_name(), "codebase");
    }

    #[tokio::test]
    async fn has_repo_true_and_false() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        assert!(r.has_repo("/r/a").await.expect("q"));
        assert!(!r.has_repo("/r/zzz").await.expect("q"));
    }

    #[tokio::test]
    async fn search_filters_by_repo() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        let hits = r
            .search(&[0.0, 0.0, 1.0, 0.0], Some("/r/a"), 10)
            .await
            .expect("search");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.record.repo_id == "/r/a"));
    }

    #[tokio::test]
    async fn search_whole_store_without_repo() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        let hits = r
            .search(&[1.0, 0.0, 0.0, 0.0], None, 10)
            .await
            .expect("search");
        assert_eq!(hits.len(), 3);
    }

    #[tokio::test]
    async fn search_orders_by_l2_and_scores_one_minus_distance() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        let hits = r
            .search(&[1.0, 0.0, 0.0, 0.0], None, 10)
            .await
            .expect("search");
        assert_eq!(hits[0].record.file_path, "a.rs");
        assert!((hits[0].score - 1.0).abs() < 1e-6);
        // squared L2 to an orthogonal unit vector is 2.0
        assert!((hits[1].score - (1.0 - 2.0)).abs() < 1e-6);
        assert!(hits[0].score >= hits[1].score);
    }

    #[tokio::test]
    async fn search_rejects_dim_mismatch() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        let err = r.search(&[1.0, 0.0], None, 3).await.err();
        assert!(matches!(
            err,
            Some(StoreError::DimMismatch { store: 4, query: 2 })
        ));
    }

    #[tokio::test]
    async fn status_aggregates_counts_and_latest() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        let st = r.status().await.expect("status");
        assert_eq!(st.len(), 2);
        assert_eq!(st[0].repo_id, "/r/a");
        assert_eq!(st[0].chunks, 2);
        assert_eq!(st[0].files, 2);
        assert_eq!(st[0].last_indexed_at, "2026-02-01T00:00:00Z");
        assert_eq!(st[1].repo_id, "/r/b");
        assert_eq!(st[1].chunks, 1);
    }

    #[tokio::test]
    async fn sql_quote_prevents_filter_injection() {
        let dir = tempfile::tempdir().expect("dir");
        seed(dir.path(), &rows()).await;
        let r = CodebaseReader::open(&cfg(dir.path())).await.expect("open");
        assert!(!r.has_repo("x' OR '1'='1").await.expect("q"));
    }
}
