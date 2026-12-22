//! Select the input order before generating bulk identity values.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_planner::{SqlKey, stats::column_collation};

impl Session {
    /// Return whether a separate unique key can reject allocated values.
    /// A heap and an index on the generated identity itself preserve wire order.
    pub(super) fn order_bulk_identity(
        &self,
        table: &TableMeta,
        names: &[String],
        rows: &mut [Vec<SqlValue>],
    ) -> Result<bool, SqlError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT i.index_id, c.name, ic.is_descending_key, i.has_filter, COALESCE(i.is_clustered,i.is_primary_key), i.is_unique
             FROM main.__sys_indexes i
             JOIN main.__sys_index_columns ic USING(object_id,index_id)
             JOIN main.__sys_columns c USING(object_id,column_id)
             WHERE i.object_id=?1 AND (i.is_unique=1 OR COALESCE(i.is_clustered,i.is_primary_key)=1) AND i.is_disabled=0 AND ic.key_ordinal>0
             ORDER BY i.index_id, ic.key_ordinal",
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        let keys = stmt
            .query_map([table.object_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, bool>(3)?,
                    r.get::<_, bool>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            })
            .and_then(|it| it.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|e| self.map_sqlite_err(e))?;
        // A clustered index drives the load. On heaps only a lone
        // unique index supplies the input order. Other unique indexes
        // can still reject the row after an identity was generated.
        let indexes: Vec<_> = keys.chunk_by(|a, b| a.0 == b.0).collect();
        let generated_key = |name: &str| {
            table
                .columns
                .iter()
                .any(|c| c.is_identity && c.name.same_name(name))
        };
        let retain = indexes
            .iter()
            .any(|index| index[0].5 && !index.iter().any(|k| generated_key(&k.1)));
        let selected = indexes.iter().find(|index| index[0].4).or_else(|| {
            if indexes.len() == 1 {
                indexes.first()
            } else {
                None
            }
        });
        let Some(index) = selected else {
            return Ok(retain);
        };
        if rows.len() < 2 || generated_key(&index[0].1) {
            return Ok(retain);
        }
        if index[0].3 {
            return Err(SqlError::internal(
                "Bulk identity ordering on a filtered index is not supported.",
            ));
        }
        let mut order = Vec::new();
        for (_, name, desc, ..) in *index {
            if generated_key(name) {
                break;
            }
            let column = table
                .columns
                .iter()
                .find(|c| c.name.same_name(name))
                .ok_or_else(|| SqlError::invalid_column(name))?;
            let pos = names
                .iter()
                .position(|n| n.same_name(name))
                .ok_or_else(|| {
                    SqlError::internal(
                        "Bulk identity ordering by an omitted unique key is not supported.",
                    )
                })?;
            let ty = &column.sql_type;
            let compatible = |value: &SqlValue| match value {
                SqlValue::Null => true,
                SqlValue::String(_) => ty.is_string(),
                SqlValue::Binary(_) => ty.is_binary(),
                SqlValue::Decimal(d) => {
                    matches!(ty, SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } if *scale == d.scale)
                }
                SqlValue::Variant { .. } => false,
                _ => value.default_type() == *ty,
            };
            if rows.iter().any(|row| !compatible(&row[pos])) {
                return Err(SqlError::internal(
                    "Bulk identity ordering requires assignment-compatible key values.",
                ));
            }
            order.push((
                pos,
                *desc,
                column_collation(column),
                ty.is_string() || ty.is_binary(),
            ));
        }
        // Stable least-significant-first passes preserve composite index
        // precedence. Cache allocating keys once per row, one column at a time.
        for (pos, desc, collation, cache) in order.into_iter().rev() {
            self.check_attention()?;
            let key = |row: &Vec<SqlValue>| SqlKey::from_sql_value(&row[pos], collation);
            if cache {
                if desc {
                    rows.sort_by_cached_key(|row| std::cmp::Reverse(key(row)));
                } else {
                    rows.sort_by_cached_key(key);
                }
            } else {
                rows.sort_by(|a, b| {
                    let cmp = key(a).cmp(&key(b));
                    if desc { cmp.reverse() } else { cmp }
                });
            }
        }
        Ok(retain)
    }
}
