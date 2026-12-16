use super::*;

pub(super) fn create_catalog_views(conn: &Connection) -> Result<(), SqlError> {
    conn.execute_batch(include_str!("views.sql"))
        .map_err(|e| SqlError::internal(format!("Failed to initialize catalog: {e}")))
}
