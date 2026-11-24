//! Row type of the codebase table.
//!
//! Shaped so it can later implement the `Record` trait of a possible shared
//! `LanceDB` crate (cerebrum `shared-lancedb-crate.md`; a separate future project).

use std::sync::Arc;

use arrow_array::{Array, FixedSizeListArray, Float32Array, Int32Array, RecordBatch, StringArray};
use arrow_schema::Schema;

use crate::error::{StoreError, StoreResult};
use crate::schema::VECTOR_COLUMN;

/// One indexed chunk of source code.
#[derive(Debug, Clone, PartialEq)]
pub struct CodeRecord {
    /// Repository identifier (canonical path).
    pub repo_id: String,
    /// File path of the chunk.
    pub file_path: String,
    /// Symbol name, `None` when empty.
    pub symbol_name: Option<String>,
    /// Symbol kind, `None` when empty.
    pub symbol_kind: Option<String>,
    /// Chunk index within the file.
    pub chunk_index: i32,
    /// First line of the chunk.
    pub start_line: i32,
    /// Last line of the chunk.
    pub end_line: i32,
    /// Chunk text.
    pub text: String,
    /// Content hash of the file.
    pub content_hash: String,
    /// ISO timestamp of indexing.
    pub indexed_at: String,
    /// Embedding vector (empty when the column was not read).
    pub vector: Vec<f32>,
}

fn bad(reason: String) -> StoreError {
    StoreError::BadSchema { reason }
}

fn strings<'a>(batch: &'a RecordBatch, name: &str) -> StoreResult<&'a StringArray> {
    batch
        .column_by_name(name)
        .ok_or_else(|| bad(format!("missing column `{name}`")))?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| bad(format!("column `{name}` is not Utf8")))
}

fn ints<'a>(batch: &'a RecordBatch, name: &str) -> StoreResult<&'a Int32Array> {
    batch
        .column_by_name(name)
        .ok_or_else(|| bad(format!("missing column `{name}`")))?
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| bad(format!("column `{name}` is not Int32")))
}

fn opt(array: &StringArray, row: usize) -> Option<String> {
    if array.is_null(row) || array.value(row).is_empty() {
        None
    } else {
        Some(array.value(row).to_string())
    }
}

fn vector_at(batch: &RecordBatch, row: usize) -> StoreResult<Vec<f32>> {
    let Some(col) = batch.column_by_name(VECTOR_COLUMN) else {
        return Ok(Vec::new());
    };
    let list = col
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .ok_or_else(|| bad(format!("column `{VECTOR_COLUMN}` is not FixedSizeList")))?;
    let row_values = list.value(row);
    let floats = row_values
        .as_any()
        .downcast_ref::<Float32Array>()
        .ok_or_else(|| bad("vector items are not Float32".to_string()))?;
    Ok(floats.values().to_vec())
}

impl CodeRecord {
    /// Arrow schema for vectors of width `dim`.
    pub fn schema(dim: usize) -> StoreResult<Arc<Schema>> {
        crate::schema::schema(dim)
    }

    /// Stable identifier `repo:path:chunk`.
    pub fn id(&self) -> String {
        format!("{}:{}:{}", self.repo_id, self.file_path, self.chunk_index)
    }

    /// The embedding vector.
    pub fn embedding(&self) -> &[f32] {
        &self.vector
    }

    /// Decode every row of `batch`.
    pub fn from_arrow_batch(batch: &RecordBatch) -> StoreResult<Vec<Self>> {
        let repo_id = strings(batch, "repo_id")?;
        let file_path = strings(batch, "file_path")?;
        let symbol_name = strings(batch, "symbol_name")?;
        let symbol_kind = strings(batch, "symbol_kind")?;
        let chunk_index = ints(batch, "chunk_index")?;
        let start_line = ints(batch, "start_line")?;
        let end_line = ints(batch, "end_line")?;
        let text = strings(batch, "text")?;
        let content_hash = strings(batch, "content_hash")?;
        let indexed_at = strings(batch, "indexed_at")?;
        let mut out = Vec::with_capacity(batch.num_rows());
        for row in 0..batch.num_rows() {
            out.push(Self {
                repo_id: repo_id.value(row).to_string(),
                file_path: file_path.value(row).to_string(),
                symbol_name: opt(symbol_name, row),
                symbol_kind: opt(symbol_kind, row),
                chunk_index: chunk_index.value(row),
                start_line: start_line.value(row),
                end_line: end_line.value(row),
                text: text.value(row).to_string(),
                content_hash: content_hash.value(row).to_string(),
                indexed_at: indexed_at.value(row).to_string(),
                vector: vector_at(batch, row)?,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use arrow_array::types::Float32Type;

    pub(crate) fn sample(repo: &str, path: &str, name: &str, vector: [f32; 4]) -> CodeRecord {
        CodeRecord {
            repo_id: repo.to_string(),
            file_path: path.to_string(),
            symbol_name: if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            },
            symbol_kind: if name.is_empty() {
                None
            } else {
                Some("function".to_string())
            },
            chunk_index: 0,
            start_line: 1,
            end_line: 9,
            text: format!("text of {path}"),
            content_hash: "h".to_string(),
            indexed_at: "2026-01-01T00:00:00Z".to_string(),
            vector: vector.to_vec(),
        }
    }

    pub(crate) fn batch(rows: &[CodeRecord]) -> RecordBatch {
        let schema = CodeRecord::schema(4).expect("schema");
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
            schema,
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

    #[test]
    fn from_batch_roundtrips_fields() {
        let rows = vec![sample("r", "a.rs", "foo", [1.0, 2.0, 3.0, 4.0])];
        let back = CodeRecord::from_arrow_batch(&batch(&rows)).expect("decode");
        assert_eq!(back, rows);
    }

    #[test]
    fn empty_symbol_maps_to_none() {
        let rows = vec![sample("r", "a.rs", "", [0.0; 4])];
        let back = CodeRecord::from_arrow_batch(&batch(&rows)).expect("decode");
        assert_eq!(back[0].symbol_name, None);
        assert_eq!(back[0].symbol_kind, None);
    }

    #[test]
    fn id_is_repo_path_chunk() {
        let r = sample("repo", "p.rs", "", [0.0; 4]);
        assert_eq!(r.id(), "repo:p.rs:0");
        assert_eq!(r.embedding().len(), 4);
    }

    #[test]
    fn missing_column_is_bad_schema() {
        let b = batch(&[sample("r", "a.rs", "", [0.0; 4])]);
        let projected = b.project(&[0, 1]).expect("project");
        assert!(matches!(
            CodeRecord::from_arrow_batch(&projected),
            Err(StoreError::BadSchema { .. })
        ));
    }

    #[test]
    fn missing_vector_column_gives_empty_vector() {
        let b = batch(&[sample("r", "a.rs", "", [0.0; 4])]);
        let idx: Vec<usize> = (1..11).collect();
        let projected = b.project(&idx).expect("project");
        let back = CodeRecord::from_arrow_batch(&projected).expect("decode");
        assert!(back[0].vector.is_empty());
    }
}
