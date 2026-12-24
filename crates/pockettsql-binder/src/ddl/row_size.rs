//! The smallest row of a table has to fit in a page.
use pockettsql_types::{SqlError, SqlType};

const LARGEST_ROW: usize = 8060;

/// Check the stored columns of a table. Only columns of a fixed length need
/// their space in every row, and eight bits share a byte.
pub fn check_row_size<'a>(table: &str, stored: impl Iterator<Item = &'a SqlType>) -> Result<(), SqlError> {
    let (mut count, mut bits, mut fixed) = (0usize, 0usize, 0usize);
    for ty in stored {
        count += 1;
        match ty {
            SqlType::Bit => bits += 1,
            SqlType::VarChar(_) | SqlType::NVarChar(_) | SqlType::VarBinary(_) | SqlType::SqlVariant
                | SqlType::Text | SqlType::NText | SqlType::Image | SqlType::Vector(_) | SqlType::HierarchyId => {}
            _ => fixed += usize::try_from(ty.max_length_bytes()).unwrap_or_default(),
        }
    }
    let overhead = 6 + count.div_ceil(8);
    let size = fixed + bits.div_ceil(8) + overhead;
    if size <= LARGEST_ROW {
        return Ok(());
    }
    Err(SqlError::new(1701, 16, 1, format!(
        "Creating or altering table '{table}' failed because the minimum row size would be {size}, including {overhead} bytes of internal overhead. This exceeds the maximum allowable table row size of {LARGEST_ROW} bytes.")))
}
