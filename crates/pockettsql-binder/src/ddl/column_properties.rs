//! The rules of ROWGUIDCOL and SPARSE columns.
use super::*;

pub(super) fn rowguid_type() -> SqlError {
    SqlError::new(2761, 16, 2, "The ROWGUIDCOL property can only be specified on the uniqueidentifier data type.")
}

pub(super) fn repeated_rowguid(state: u8) -> SqlError {
    SqlError::new(8196, 16, state, "Duplicate column specified as ROWGUIDCOL.")
}

pub(super) fn invalid_sparse(column: &str, table: &str) -> SqlError {
    SqlError::new(1731, 16, 1, format!(
        "Cannot create the sparse column '{column}' in the table '{table}' because an option or data type specified is not valid. A sparse column must be nullable and cannot have the ROWGUIDCOL, IDENTITY, or FILESTREAM properties. A sparse column cannot be of the following data types: text, ntext, image, geometry, geography, or user-defined type."))
}

pub(super) fn takes_sparse(ty: &SqlType) -> bool {
    !matches!(ty, SqlType::Text | SqlType::NText | SqlType::Image | SqlType::Geometry | SqlType::Geography
        | SqlType::RowVersion | SqlType::UserDefined(_))
}

/// Check the new columns of a table, a table variable or a table type.
pub fn check_column_properties(table: &str, columns: &[ColumnDef]) -> Result<(), SqlError> {
    let mut rowguids = 0;
    for column in columns {
        if column.is_rowguid {
            if column.sql_type != SqlType::UniqueIdentifier {
                return Err(rowguid_type());
            }
            rowguids += 1;
            if rowguids > 1 {
                return Err(repeated_rowguid(1));
            }
        }
        if !column.is_sparse {
            continue;
        }
        if column.nullable == Some(false) || column.is_rowguid || column.identity.is_some() || !takes_sparse(&column.sql_type) {
            return Err(invalid_sparse(&column.name, table));
        }
        let (error, state) = if column.default.is_some() {
            (SqlError::new(1791, 16, 0, format!(
                "A DEFAULT constraint cannot be created on the column '{}' in the table '{table}' because the column is a sparse column or sparse column set. Sparse columns or sparse column sets cannot have a DEFAULT constraint.", column.name)), 0)
        } else if column.is_primary_key {
            (SqlError::new(1919, 16, 3, format!(
                "Column '{}' in table '{table}' is of a type that is invalid for use as a key column in an index.", column.name)), 1)
        } else {
            continue;
        };
        return Err(error.followed_by(SqlError::new(1750, 16, state, "Could not create constraint or index. See previous errors.")));
    }
    Ok(())
}
