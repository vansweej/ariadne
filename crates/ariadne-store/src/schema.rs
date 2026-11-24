//! Arrow schema of the codebase table, mirroring the TS store.

use std::sync::Arc;

use arrow_schema::{DataType, Field, Schema};

use crate::error::{StoreError, StoreResult};

/// Name of the embedding column.
pub const VECTOR_COLUMN: &str = "vector";

/// Build the 11-column codebase schema for vectors of width `dim`.
pub fn schema(dim: usize) -> StoreResult<Arc<Schema>> {
    let width = i32::try_from(dim).map_err(|_| StoreError::BadSchema {
        reason: format!("vector width {dim} overflows i32"),
    })?;
    let item = Arc::new(Field::new("item", DataType::Float32, true));
    Ok(Arc::new(Schema::new(vec![
        Field::new(VECTOR_COLUMN, DataType::FixedSizeList(item, width), false),
        Field::new("text", DataType::Utf8, false),
        Field::new("repo_id", DataType::Utf8, false),
        Field::new("file_path", DataType::Utf8, false),
        Field::new("symbol_name", DataType::Utf8, false),
        Field::new("symbol_kind", DataType::Utf8, false),
        Field::new("chunk_index", DataType::Int32, false),
        Field::new("start_line", DataType::Int32, false),
        Field::new("end_line", DataType::Int32, false),
        Field::new("content_hash", DataType::Utf8, false),
        Field::new("indexed_at", DataType::Utf8, false),
    ])))
}

/// Read the width of the `vector` column from an open table.
pub async fn read_embedding_width(table: &lancedb::Table) -> StoreResult<usize> {
    let schema = table.schema().await?;
    let field = schema
        .field_with_name(VECTOR_COLUMN)
        .map_err(|e| StoreError::BadSchema {
            reason: e.to_string(),
        })?;
    match field.data_type() {
        DataType::FixedSizeList(_, size) => {
            usize::try_from(*size).map_err(|_| StoreError::BadSchema {
                reason: format!("negative vector width {size}"),
            })
        }
        other => Err(StoreError::BadSchema {
            reason: format!("`{VECTOR_COLUMN}` is {other}, expected FixedSizeList"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_has_eleven_fields() {
        let s = schema(4).expect("schema");
        assert_eq!(s.fields().len(), 11);
        assert_eq!(s.field(0).name(), VECTOR_COLUMN);
    }

    #[test]
    fn schema_vector_dim_matches() {
        let s = schema(768).expect("schema");
        match s.field(0).data_type() {
            DataType::FixedSizeList(_, n) => assert_eq!(*n, 768),
            other => panic!("unexpected {other}"),
        }
    }
}
