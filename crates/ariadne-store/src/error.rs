//! Error type for the Ariadne store.

/// Errors produced by the `ariadne-store` crate.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A `LanceDB` operation failed.
    #[error("lancedb error: {0}")]
    Lance(#[from] lancedb::Error),
    /// An Arrow operation failed.
    #[error("arrow error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    /// An I/O operation failed.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// The configured table does not exist in the store.
    #[error("table `{table}` not found")]
    MissingTable {
        /// Name of the missing table.
        table: String,
    },
    /// The table schema is not the expected codebase schema.
    #[error("bad schema: {reason}")]
    BadSchema {
        /// Why the schema was rejected.
        reason: String,
    },
    /// The query vector width differs from the stored vector width.
    #[error("dimension mismatch: store has {store}, query has {query}")]
    DimMismatch {
        /// Width of vectors in the store.
        store: usize,
        /// Width of the query vector.
        query: usize,
    },
    /// The store manifest exists but cannot be parsed.
    #[error("bad manifest {path}: {reason}")]
    BadManifest {
        /// Manifest file path.
        path: String,
        /// Why parsing failed.
        reason: String,
    },
    /// The store manifest rejects this reader's configuration.
    #[error("manifest mismatch: {reason}")]
    ManifestMismatch {
        /// What does not match.
        reason: String,
    },
    /// Embedding the query failed.
    #[error("embed error: {reason}")]
    Embed {
        /// Why embedding failed.
        reason: String,
    },
}

/// Result alias for store operations.
pub type StoreResult<T> = Result<T, StoreError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dim_mismatch_message_names_both_widths() {
        let msg = StoreError::DimMismatch {
            store: 768,
            query: 4,
        }
        .to_string();
        assert!(msg.contains("768"));
        assert!(msg.contains('4'));
    }
}
