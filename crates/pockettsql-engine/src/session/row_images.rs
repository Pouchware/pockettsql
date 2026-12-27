//! The columns in the images of the rows that a statement writes.
use super::*;
use std::fmt::Debug;

/// Whether a text names the column, or lists all columns.
fn reads(text: &str, column: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$');
    let (lower, name) = (text.to_lowercase(), column.to_lowercase());
    lower.match_indices(&name).any(|(at, _)| {
        !lower[..at].ends_with(word) && !lower[at + name.len()..].starts_with(word)
    }) || lower.match_indices('*').any(|(at, _)| {
        // COUNT(*) and a product read no other column.
        let before = lower[..at].trim_end();
        let after = lower[at + 1..].trim_start();
        !before.ends_with('(') && (before.ends_with('.') || after.is_empty()
            || after.starts_with([',', ';', ')']) || after.starts_with("from") || after.starts_with("into"))
    })
}

impl Session {
    /// Whether `meta` has at least one non-persisted computed column.
    pub(crate) fn has_non_persisted_computed(&self, meta: &TableMeta) -> Result<bool, SqlError> {
        for column in meta.columns.iter().filter(|c| c.is_computed) {
            if !pockettsql_binder::ddl::is_persisted(&self.conn, meta, &column.name)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The columns of a table in SQL, with NULL for a computed column that
    /// neither `reads_col` nor a trigger reads.
    pub(crate) fn image_columns_with(
        &self,
        meta: &TableMeta,
        prefix: &str,
        mut reads_col: impl FnMut(&str) -> bool,
    ) -> Result<Vec<String>, SqlError> {
        let mut names: Vec<String> = meta.columns.iter().map(|c| format!("{prefix}{}", sqlite_ident(&c.name))).collect();
        if !meta.columns.iter().any(|c| c.is_computed) || meta.versioning != pockettsql_catalog::schema::Versioning::Off {
            return Ok(names);
        }
        let triggers = self.triggers_for_table_cached(meta.object_id)?;
        for (name, column) in names.iter_mut().zip(&meta.columns).filter(|(_, c)| c.is_computed) {
            let read = reads_col(&column.name) || triggers.iter().any(|t| !t.is_disabled && reads(&t.definition, &column.name));
            if !read && !pockettsql_binder::ddl::is_persisted(&self.conn, meta, &column.name)? {
                "NULL".clone_into(name);
            }
        }
        Ok(names)
    }

    /// The columns of a table in SQL, with NULL for a computed column that
    /// neither the statement nor a trigger reads. Its expression can fail, and
    /// on the server the write does not evaluate it.
    pub(crate) fn image_columns(&self, meta: &TableMeta, statement: &dyn Debug, prefix: &str) -> Result<Vec<String>, SqlError> {
        let statement = format!("{statement:?}");
        let wildcard = statement.contains("Wildcard");
        self.image_columns_with(meta, prefix, |col| wildcard || reads(&statement, col))
    }
}

#[cfg(test)]
mod tests {
    use super::reads;

    #[test]
    fn a_product_or_a_count_is_not_a_list_of_columns() {
        for text in ["select * from inserted", "select i.*, 1 from t", "SELECT D FROM t", "select [d] from t", "select *\ninto #t"] {
            assert!(reads(text, "d"), "{text}");
        }
        for text in ["select count(*) from inserted", "select a * b from t", "select id, dd, @d from t"] {
            assert!(!reads(text, "d"), "{text}");
        }
    }
}
