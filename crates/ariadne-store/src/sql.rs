//! SQL literal quoting for `LanceDB` filter expressions.

/// Quote `value` as a SQL string literal, doubling every single quote.
///
/// ```
/// assert_eq!(ariadne_store::sql::sql_quote("a'b"), "'a''b'");
/// ```
pub fn sql_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_plain() {
        assert_eq!(sql_quote("repo"), "'repo'");
    }

    #[test]
    fn escapes_single_quote() {
        assert_eq!(sql_quote("x' OR '1'='1"), "'x'' OR ''1''=''1'");
    }
}
