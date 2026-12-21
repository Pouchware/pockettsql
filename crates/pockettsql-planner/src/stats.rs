use pockettsql_types::Collation;
use std::collections::{HashMap, HashSet};

use chrono::Utc;
use pockettsql_binder::{SessionVarsView, sqlite_ident, sqlite_value_to_sql_value};
use pockettsql_catalog::{ColumnCatalogMeta, TableMeta, load_table_indexes};
use pockettsql_parser::{BinaryOp, Expr, UnaryOp};
use pockettsql_types::{SqlError, SqlValue};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::key::SqlKey;

pub const RESERVOIR_SAMPLE_SIZE: usize = 30_000;
pub const HISTOGRAM_BUCKETS: usize = 16;
pub const MCV_MAX_LEN: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McvEntry {
    pub key: SqlKey,
    pub freq: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistogramBound {
    pub bound: SqlKey,
}

#[derive(Debug, Clone)]
pub struct ColumnStats {
    pub column_name: String,
    pub null_frac: f64,
    pub ndv: i64,
    pub correlation: f64,
    pub min_val: Option<SqlKey>,
    pub max_val: Option<SqlKey>,
    pub mcv: Vec<McvEntry>,
    pub histogram: Vec<SqlKey>,
    pub collation: Collation,
}

#[derive(Debug, Clone)]
pub struct TableStats {
    pub object_id: i64,
    pub row_count: i64,
    pub page_count: i64,
    pub updated_at: String,
    pub columns: HashMap<String, ColumnStats>,
    pub from_catalog: bool,
}

impl TableStats {
    pub fn column(&self, name: &str) -> Option<&ColumnStats> {
        self.columns.get(&name.to_ascii_lowercase())
    }
}

pub fn column_collation(col: &ColumnCatalogMeta) -> Collation {
    col.collation_name.as_deref().and_then(Collation::from_name).unwrap_or_default()
}

fn next_xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn ensure_stats_tables(conn: &Connection) -> Result<(), SqlError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS __sys_table_stats (
            object_id INTEGER PRIMARY KEY,
            row_count INTEGER NOT NULL,
            page_count INTEGER NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS __sys_column_stats (
            object_id INTEGER NOT NULL,
            column_name TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            null_frac REAL NOT NULL,
            ndv INTEGER NOT NULL,
            correlation REAL NOT NULL DEFAULT 0.0,
            min_val TEXT,
            max_val TEXT,
            mcv_json TEXT,
            histogram_json TEXT,
            PRIMARY KEY (object_id, column_name)
        );",
    )
    .map_err(|e| SqlError::internal(format!("stats schema init failed: {e}")))?;
    let _ = conn.execute(
        "ALTER TABLE __sys_column_stats ADD COLUMN correlation REAL NOT NULL DEFAULT 0.0",
        [],
    );
    Ok(())
}

fn physical_column_names(conn: &Connection, phys: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let sql = format!("PRAGMA table_info({})", sqlite_ident(phys));
    if let Ok(mut stmt) = conn.prepare(&sql)
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1))
    {
        for name in rows.flatten() {
            out.insert(name.to_ascii_lowercase());
        }
    }
    out
}

/// Executes PostgreSQL `analyze.c`-style reservoir sampling, MCV extraction,
/// Chao/singleton-adjusted NDV estimation, and MCV-excluded equi-depth histograms,
/// storing results in `__sys_table_stats` and `__sys_column_stats` plus `ANALYZE`.
pub fn update_table_statistics(conn: &Connection, meta: &TableMeta) -> Result<TableStats, SqlError> {
    ensure_stats_tables(conn)?;

    let phys_q = sqlite_ident(&meta.physical_name);
    let count_sql = format!("SELECT COUNT(*) FROM {phys_q}");
    let row_count: i64 = conn
        .query_row(&count_sql, [], |r| r.get(0))
        .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS count failed: {e}")))?;

    let avg_row_bytes = (meta.columns.len().max(1) as i64) * 16 + 24;
    let page_count = ((row_count.max(1) * avg_row_bytes) / 4096).max(1);

    // Refresh SQLite's internal sqlite_stat1 statistics too.
    let _ = conn.execute_batch(&format!("ANALYZE {phys_q}"));

    let phys_cols = physical_column_names(conn, &meta.physical_name);
    let sample_cols: Vec<&ColumnCatalogMeta> = meta
        .columns
        .iter()
        .filter(|c| !c.is_computed && (phys_cols.is_empty() || phys_cols.contains(&c.name.to_ascii_lowercase())))
        .collect();

    let mut reservoir: Vec<(usize, Vec<SqlKey>)> =
        Vec::with_capacity(RESERVOIR_SAMPLE_SIZE.min(row_count.max(0) as usize));
    if !sample_cols.is_empty() && row_count > 0 {
        let select_cols: Vec<String> = sample_cols.iter().map(|c| sqlite_ident(&c.name)).collect();
        let scan_sql = format!("SELECT {} FROM {phys_q}", select_cols.join(", "));
        let mut stmt = conn
            .prepare(&scan_sql)
            .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS scan failed: {e}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS query failed: {e}")))?;

        let collations: Vec<Collation> = sample_cols.iter().map(|c| column_collation(c)).collect();
        let mut rng_state = (meta.object_id as u64) ^ 0x9e37_79b9_7f4a_7c15;
        if rng_state == 0 {
            rng_state = 0xdead_beef_cafe_babe;
        }
        let mut seen: usize = 0;

        while let Some(row) = rows
            .next()
            .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS row failed: {e}")))?
        {
            let target_slot = if seen < RESERVOIR_SAMPLE_SIZE {
                Some(seen)
            } else {
                let j = (next_xorshift64(&mut rng_state) as usize) % (seen + 1);
                if j < RESERVOIR_SAMPLE_SIZE { Some(j) } else { None }
            };
            let seq_num = seen;
            seen += 1;

            if let Some(slot) = target_slot {
                let mut keys = Vec::with_capacity(sample_cols.len());
                for (idx, col) in sample_cols.iter().enumerate() {
                    let val_ref = row.get_ref(idx).map_err(|e| {
                        SqlError::internal(format!("UPDATE STATISTICS cell read failed: {e}"))
                    })?;
                    let sql_val = sqlite_value_to_sql_value(val_ref, &col.sql_type)?;
                    keys.push(SqlKey::from_sql_value(&sql_val, collations[idx]));
                }
                if slot < reservoir.len() {
                    reservoir[slot] = (seq_num, keys);
                } else {
                    reservoir.push((seq_num, keys));
                }
            }
        }
    }
    // Restore physical arrival order across reservoir slots (PG analyze.c qsort_row order)
    reservoir.sort_by_key(|(seq, _)| *seq);

    let sample_n = reservoir.len();
    let mut col_stats_map = HashMap::new();
    let mut computed_cols = Vec::with_capacity(sample_cols.len());

    for (idx, col) in sample_cols.iter().enumerate() {
        let collation = column_collation(col);
        if sample_n == 0 {
            let cs = ColumnStats {
                column_name: col.name.clone(),
                null_frac: 0.0,
                ndv: 0,
                correlation: 1.0,
                min_val: None,
                max_val: None,
                mcv: Vec::new(),
                histogram: Vec::new(),
                collation,
            };
            col_stats_map.insert(col.name.to_ascii_lowercase(), cs.clone());
            computed_cols.push(cs);
            continue;
        }

        let mut null_count: usize = 0;
        let mut freq_map: HashMap<SqlKey, usize> = HashMap::new();
        let mut min_val: Option<SqlKey> = None;
        let mut max_val: Option<SqlKey> = None;
        let mut ordered_items: Vec<(&SqlKey, usize)> = Vec::new();

        for (_, row) in &reservoir {
            let k = &row[idx];
            if k.is_null() {
                null_count += 1;
            } else {
                if min_val.as_ref().is_none_or(|m| k < m) {
                    min_val = Some(k.clone());
                }
                if max_val.as_ref().is_none_or(|m| k > m) {
                    max_val = Some(k.clone());
                }
                ordered_items.push((k, ordered_items.len()));
                *freq_map.entry(k.clone()).or_insert(0) += 1;
            }
        }

        let null_frac = null_count as f64 / sample_n as f64;
        let non_null_n = sample_n - null_count;
        let d_sample = freq_map.len();

        // Compute PostgreSQL 19 physical ordering correlation (corr_xysum)
        let correlation = if non_null_n <= 1 || d_sample <= 1 {
            1.0
        } else {
            ordered_items.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
            let n_f = non_null_n as f64;
            let mut corr_xysum = 0.0f64;
            for (rank, (_, tupno)) in ordered_items.iter().enumerate() {
                corr_xysum += (rank as f64) * (*tupno as f64);
            }
            let mean = (n_f - 1.0) * 0.5;
            let denom = n_f * (n_f * n_f - 1.0) / 12.0;
            if denom > 0.0 {
                ((corr_xysum - n_f * mean * mean) / denom).clamp(-1.0, 1.0)
            } else {
                1.0
            }
        };

        let singletons = freq_map.values().filter(|&&c| c == 1).count();
        let ndv = if non_null_n == 0 {
            0
        } else if row_count <= sample_n as i64 {
            d_sample as i64
        } else if singletons == d_sample {
            ((row_count as f64) * (1.0 - null_frac)).round().max(1.0) as i64
        } else {
            let n_f = non_null_n as f64;
            let d_f = d_sample as f64;
            let f1_f = singletons as f64;
            let total_non_null = ((row_count as f64) * (1.0 - null_frac)).max(n_f);
            let numer = n_f * d_f;
            let denom = (n_f - f1_f + (f1_f * n_f / total_non_null)).max(1.0);
            (numer / denom)
                .round()
                .clamp(d_f, total_non_null) as i64
        };

        // MCV extraction using PG 19 analyze.c backward Wald CI pruning (analyze_mcv_list)
        let mut counts: Vec<(SqlKey, usize)> = freq_map.into_iter().collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut cand: Vec<(SqlKey, usize)> = counts
            .into_iter()
            .filter(|(_, c)| *c >= 2)
            .take(MCV_MAX_LEN)
            .collect();

        let keep_n = if (sample_n as i64) >= row_count || row_count <= 1 {
            cand.len()
        } else {
            let mut num_mcv = cand.len();
            let mut sumcount: f64 = if num_mcv > 0 {
                cand[..num_mcv - 1].iter().map(|(_, c)| *c as f64).sum()
            } else {
                0.0
            };
            let n_samp = sample_n as f64;
            let n_pop = row_count as f64;
            while num_mcv > 0 {
                let selec = (1.0 - sumcount / n_samp - null_frac).clamp(0.0, 1.0);
                let other_distinct = (ndv as f64) - ((num_mcv - 1) as f64);
                let non_mcv_selec = if other_distinct > 1.0 {
                    selec / other_distinct
                } else {
                    selec
                };
                let last_cnt = cand[num_mcv - 1].1 as f64;
                let k_pop = n_pop * last_cnt / n_samp;
                let variance =
                    (n_samp * k_pop * (n_pop - k_pop) * (n_pop - n_samp) / (n_pop * n_pop * (n_pop - 1.0)))
                        .max(0.0);
                let stddev = variance.sqrt();
                if last_cnt > non_mcv_selec * n_samp + 2.0 * stddev + 0.5 {
                    break;
                }
                num_mcv -= 1;
                if num_mcv == 0 {
                    break;
                }
                sumcount -= cand[num_mcv - 1].1 as f64;
            }
            num_mcv
        };
        cand.truncate(keep_n);

        let mut mcv = Vec::with_capacity(cand.len());
        let mut mcv_keys = HashSet::with_capacity(cand.len());
        for (key, cnt) in cand {
            mcv.push(McvEntry {
                key: key.clone(),
                freq: cnt as f64 / sample_n as f64,
            });
            mcv_keys.insert(key);
        }

        // MCV-excluded equi-depth histogram
        let mut non_mcv: Vec<SqlKey> = reservoir
            .iter()
            .filter_map(|(_, r)| {
                let k = &r[idx];
                if k.is_null() || mcv_keys.contains(k) {
                    None
                } else {
                    Some(k.clone())
                }
            })
            .collect();
        non_mcv.sort();

        let mut histogram = Vec::new();
        if non_mcv.len() >= 2 {
            let num_bounds = (HISTOGRAM_BUCKETS + 1).min(non_mcv.len());
            for b in 0..num_bounds {
                let pos = b * (non_mcv.len() - 1) / (num_bounds - 1);
                histogram.push(non_mcv[pos].clone());
            }
        } else if non_mcv.len() == 1 {
            histogram.push(non_mcv[0].clone());
        }

        let cs = ColumnStats {
            column_name: col.name.clone(),
            null_frac,
            ndv,
            correlation,
            min_val,
            max_val,
            mcv,
            histogram,
            collation,
        };
        col_stats_map.insert(col.name.to_ascii_lowercase(), cs.clone());
        computed_cols.push(cs);
    }

    let updated_at = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

    conn.execute(
        "INSERT OR REPLACE INTO __sys_table_stats (object_id, row_count, page_count, updated_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![meta.object_id, row_count, page_count, updated_at],
    )
    .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS table write failed: {e}")))?;

    conn.execute(
        "DELETE FROM __sys_column_stats WHERE object_id = ?1",
        params![meta.object_id],
    )
    .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS column clear failed: {e}")))?;

    let mut ins = conn
        .prepare_cached(
            "INSERT INTO __sys_column_stats
             (object_id, column_name, null_frac, ndv, correlation, min_val, max_val, mcv_json, histogram_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS prepare failed: {e}")))?;

    for cs in &computed_cols {
        let min_json = cs
            .min_val
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok());
        let max_json = cs
            .max_val
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok());
        let mcv_json = serde_json::to_string(&cs.mcv).unwrap_or_else(|_| "[]".to_string());
        let hist_bounds: Vec<HistogramBound> = cs
            .histogram
            .iter()
            .map(|b| HistogramBound { bound: b.clone() })
            .collect();
        let hist_json = serde_json::to_string(&hist_bounds).unwrap_or_else(|_| "[]".to_string());

        ins.execute(params![
            meta.object_id,
            cs.column_name,
            cs.null_frac,
            cs.ndv,
            cs.correlation,
            min_json,
            max_json,
            mcv_json,
            hist_json,
        ])
        .map_err(|e| SqlError::internal(format!("UPDATE STATISTICS column insert failed: {e}")))?;
    }

    Ok(TableStats {
        object_id: meta.object_id,
        row_count,
        page_count,
        updated_at,
        columns: col_stats_map,
        from_catalog: true,
    })
}

/// Loads catalog statistics for `meta`, or estimates row/page/ndv counts via an O(log N)
/// SQLite `MAX(_rowid_)` / `sqlite_stat1` probe if `UPDATE STATISTICS` has not been run yet.
pub fn load_or_estimate_table_stats(
    conn: &Connection,
    meta: &TableMeta,
) -> Result<TableStats, SqlError> {
    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT row_count, page_count, updated_at FROM __sys_table_stats WHERE object_id = ?1",
    ) && let Ok(Some((row_count, page_count, updated_at))) = stmt
        .query_row(params![meta.object_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
        })
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })
    {
        let mut columns = HashMap::new();
        if let Ok(mut cstmt) = conn.prepare_cached(
            "SELECT column_name, null_frac, ndv, correlation, min_val, max_val, mcv_json, histogram_json
             FROM __sys_column_stats WHERE object_id = ?1",
        ) && let Ok(rows) = cstmt.query_map(params![meta.object_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        }) {
            let meta_cols: HashMap<String, Collation> = meta
                .columns
                .iter()
                .map(|c| (c.name.to_ascii_lowercase(), column_collation(c)))
                .collect();

            for item in rows.flatten() {
                let (col_name, null_frac, ndv, correlation, min_s, max_s, mcv_s, hist_s) = item;
                let key_name = col_name.to_ascii_lowercase();
                let collation = meta_cols.get(&key_name).copied().unwrap_or_default();
                let min_val = min_s.and_then(|s| serde_json::from_str::<SqlKey>(&s).ok());
                let max_val = max_s.and_then(|s| serde_json::from_str::<SqlKey>(&s).ok());
                let mcv = mcv_s
                    .and_then(|s| serde_json::from_str::<Vec<McvEntry>>(&s).ok())
                    .unwrap_or_default();
                let histogram = hist_s
                    .and_then(|s| serde_json::from_str::<Vec<HistogramBound>>(&s).ok())
                    .map(|v| v.into_iter().map(|b| b.bound).collect())
                    .unwrap_or_default();
                columns.insert(
                    key_name,
                    ColumnStats {
                        column_name: col_name,
                        null_frac,
                        ndv,
                        correlation,
                        min_val,
                        max_val,
                        mcv,
                        histogram,
                        collation,
                    },
                );
            }
        }

        return Ok(TableStats {
            object_id: meta.object_id,
            row_count,
            page_count,
            updated_at,
            columns,
            from_catalog: true,
        });
    }

    // Fallback: fast O(log N) estimate using sqlite_stat1 or MAX(_rowid_).
    let mut est_rows: Option<i64> = None;
    if let Ok(mut s1) = conn.prepare_cached("SELECT stat FROM sqlite_stat1 WHERE tbl = ?1 LIMIT 1")
        && let Ok(stat_str) = s1.query_row(params![meta.physical_name], |r| r.get::<_, String>(0))
        && let Some(first_num) = stat_str.split_whitespace().next()
        && let Ok(n) = first_num.parse::<i64>()
    {
        est_rows = Some(n);
    }

    if est_rows.is_none() {
        let phys_q = sqlite_ident(&meta.physical_name);
        let probe_sql = format!("SELECT MAX(_rowid_) FROM {phys_q}");
        if let Ok(Some(max_rowid)) = conn.query_row(&probe_sql, [], |r| r.get::<_, Option<i64>>(0)) {
            est_rows = Some(max_rowid.max(1));
        } else if let Ok(None) = conn.query_row(&probe_sql, [], |r| r.get::<_, Option<i64>>(0)) {
            est_rows = Some(0);
        }
    }

    let row_count = est_rows.unwrap_or(1000);
    let avg_row_bytes = (meta.columns.len().max(1) as i64) * 16 + 24;
    let page_count = ((row_count.max(1) * avg_row_bytes) / 4096).max(1);

    // Collect unique leading columns from PK/unique indexes for sharper default NDV.
    let mut unique_leading = HashSet::new();
    if let Ok(indexes) = load_table_indexes(conn, meta.object_id) {
        for idx in indexes {
            if (idx.is_unique || idx.is_primary_key) && idx.columns.len() == 1 {
                unique_leading.insert(idx.columns[0].to_ascii_lowercase());
            }
        }
    }

    let mut columns = HashMap::new();
    for c in &meta.columns {
        let lower = c.name.to_ascii_lowercase();
        let is_unique = c.is_primary_key || unique_leading.contains(&lower);
        let ndv = if row_count == 0 {
            0
        } else if is_unique {
            row_count
        } else {
            ((row_count as f64) * 0.1).round().clamp(1.0, row_count as f64) as i64
        };
        columns.insert(
            lower,
            ColumnStats {
                column_name: c.name.clone(),
                null_frac: if c.nullable { 0.01 } else { 0.0 },
                ndv,
                correlation: if c.is_primary_key { 1.0 } else { 0.0 },
                min_val: None,
                max_val: None,
                mcv: Vec::new(),
                histogram: Vec::new(),
                collation: column_collation(c),
            },
        );
    }

    Ok(TableStats {
        object_id: meta.object_id,
        row_count,
        page_count,
        updated_at: String::new(),
        columns,
        from_catalog: false,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IneqOp {
    Lt,
    LtEq,
    Gt,
    GtEq,
}

/// Evaluates a simple constant expression (`Int`, `Float`, `String`, `Bool`, `Null`, unary `-`,
/// `@var`, `CAST(lit AS ...)`) into a `SqlKey` for selectivity estimation.
pub fn eval_const_to_key(expr: &Expr, vars: &dyn SessionVarsView, collation: Collation) -> Option<SqlKey> {
    match expr {
        Expr::Null => Some(SqlKey::Null),
        Expr::Bool(b) => Some(SqlKey::from_sql_value(&SqlValue::Bit(*b), collation)),
        Expr::Int(s) => {
            if let Ok(i) = s.parse::<i64>() {
                Some(SqlKey::Int(i as i128))
            } else if let Ok(f) = s.parse::<f64>() {
                Some(SqlKey::from_sql_value(&SqlValue::Float(f), collation))
            } else {
                None
            }
        }
        Expr::Float(s) => {
            if let Ok(f) = s.parse::<f64>() {
                Some(SqlKey::from_sql_value(&SqlValue::Float(f), collation))
            } else {
                None
            }
        }
        Expr::String { value, .. } => {
            Some(SqlKey::from_sql_value(&SqlValue::String(value.clone()), collation))
        }
        Expr::Unary {
            op: UnaryOp::Minus,
            expr,
        } => match eval_const_to_key(expr, vars, collation)? {
            SqlKey::Int(i) => Some(SqlKey::Int(-i)),
            SqlKey::Float(b) => Some(SqlKey::from_sql_value(
                &SqlValue::Float(-f64::from_bits(b)),
                collation,
            )),
            SqlKey::Decimal { unscaled, scale } => Some(SqlKey::Decimal {
                unscaled: -unscaled,
                scale,
            }),
            _ => None,
        },
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => eval_const_to_key(expr, vars, collation),
        Expr::Var(name) => vars
            .get_var(name)
            .map(|(_, v)| SqlKey::from_sql_value(&v, collation)),
        Expr::Cast { expr, .. } => eval_const_to_key(expr, vars, collation),
        Expr::Convert { expr, .. } => eval_const_to_key(expr, vars, collation),
        _ => None,
    }
}

/// Extracts `(table_qualifier_opt, column_name)` if `expr` is a plain column reference.
pub fn extract_col_ref(expr: &Expr) -> Option<(Option<String>, String)> {
    match expr {
        Expr::Ident(col) | Expr::QuotedIdent(col) => Some((None, col.clone())),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            Some((Some(parts[0].clone()), parts[1].clone()))
        }
        Expr::CompoundIdent(parts) if parts.len() == 3 => {
            Some((Some(parts[1].clone()), parts[2].clone()))
        }
        _ => None,
    }
}

fn col_matches_table(
    qual: Option<&str>,
    col_name: &str,
    table_aliases: &HashSet<String>,
    stats: &TableStats,
) -> bool {
    if let Some(q) = qual
        && !table_aliases.contains(&q.to_ascii_lowercase())
    {
        return false;
    }
    stats.column(col_name).is_some()
}

/// PostgreSQL `selfuncs.c` `eqsel`: exact MCV frequency if found, otherwise
/// `(1 - null_frac - sum(mcv)) / max(1, ndv - mcv_len)`.
pub fn eqsel(col: &ColumnStats, key: &SqlKey) -> f64 {
    if key.is_null() {
        return 0.0;
    }
    for m in &col.mcv {
        if &m.key == key {
            return m.freq.clamp(1e-6, 1.0);
        }
    }
    let mcv_sum: f64 = col.mcv.iter().map(|m| m.freq).sum();
    let non_mcv_ndv = (col.ndv as f64 - col.mcv.len() as f64).max(1.0);
    let rem = (1.0 - col.null_frac - mcv_sum).max(0.0);
    (rem / non_mcv_ndv).clamp(1e-6, 1.0)
}

fn interpolate_fraction(key: &SqlKey, lo: &SqlKey, hi: &SqlKey) -> f64 {
    if key <= lo {
        return 0.0;
    }
    if key >= hi {
        return 1.0;
    }
    if let (Some(k), Some(l), Some(h)) = (key.as_f64(), lo.as_f64(), hi.as_f64())
        && (h - l).abs() > f64::EPSILON
    {
        return ((k - l) / (h - l)).clamp(0.0, 1.0);
    }
    0.5
}

/// PostgreSQL `selfuncs.c` `scalarineqsel` using MCVs + equi-depth histogram interpolation.
pub fn scalarineqsel(col: &ColumnStats, key: &SqlKey, op: IneqOp) -> f64 {
    if key.is_null() {
        return 0.0;
    }
    let want_gt = matches!(op, IneqOp::Gt | IneqOp::GtEq);
    let inclusive = matches!(op, IneqOp::LtEq | IneqOp::GtEq);

    // 1. MCV contribution for <= or <
    let mut mcv_lt_prob = 0.0;
    let mut mcv_sum = 0.0;
    for m in &col.mcv {
        mcv_sum += m.freq;
        match m.key.cmp(key) {
            std::cmp::Ordering::Less => mcv_lt_prob += m.freq,
            std::cmp::Ordering::Equal if !want_gt && inclusive => mcv_lt_prob += m.freq,
            std::cmp::Ordering::Equal if want_gt && !inclusive => mcv_lt_prob += m.freq,
            _ => {}
        }
    }

    let non_mcv_mass = (1.0 - col.null_frac - mcv_sum).max(0.0);

    // 2. Histogram contribution for non-MCV values
    let hist_frac = if col.histogram.len() >= 2 {
        let n_buckets = (col.histogram.len() - 1) as f64;
        if key <= &col.histogram[0] {
            0.0
        } else if key >= col.histogram.last().unwrap() {
            1.0
        } else {
            let mut acc = 0.0;
            for i in 0..(col.histogram.len() - 1) {
                let lo = &col.histogram[i];
                let hi = &col.histogram[i + 1];
                if key >= hi {
                    acc += 1.0 / n_buckets;
                } else if key > lo {
                    acc += interpolate_fraction(key, lo, hi) / n_buckets;
                    break;
                } else {
                    break;
                }
            }
            acc.clamp(0.0, 1.0)
        }
    } else if let (Some(mn), Some(mx)) = (&col.min_val, &col.max_val) {
        interpolate_fraction(key, mn, mx)
    } else {
        0.3333
    };

    let lt_prob = (mcv_lt_prob + non_mcv_mass * hist_frac).clamp(0.0, 1.0 - col.null_frac);
    if want_gt {
        (1.0 - col.null_frac - lt_prob).clamp(1e-6, 1.0)
    } else {
        lt_prob.clamp(1e-6, 1.0)
    }
}

/// Estimates predicate selectivity against `stats` for a single table relation.
pub fn estimate_predicate_selectivity(
    expr: &Expr,
    table_aliases: &HashSet<String>,
    stats: &TableStats,
    vars: &dyn SessionVarsView,
) -> f64 {
    match expr {
        Expr::BinaryOp {
            op: BinaryOp::And,
            left,
            right,
        } => {
            let p1 = estimate_predicate_selectivity(left, table_aliases, stats, vars);
            let p2 = estimate_predicate_selectivity(right, table_aliases, stats, vars);
            (p1 * p2).clamp(1e-6, 1.0)
        }
        Expr::BinaryOp {
            op: BinaryOp::Or,
            left,
            right,
        } => {
            let p1 = estimate_predicate_selectivity(left, table_aliases, stats, vars);
            let p2 = estimate_predicate_selectivity(right, table_aliases, stats, vars);
            (p1 + p2 - p1 * p2).clamp(1e-6, 1.0)
        }
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => (1.0 - estimate_predicate_selectivity(expr, table_aliases, stats, vars)).clamp(1e-6, 1.0),
        Expr::IsNull { expr, negated } => {
            if let Some((q, col_name)) = extract_col_ref(expr)
                && col_matches_table(q.as_deref(), &col_name, table_aliases, stats)
                && let Some(col) = stats.column(&col_name)
            {
                return if *negated {
                    (1.0 - col.null_frac).clamp(1e-6, 1.0)
                } else {
                    col.null_frac.clamp(1e-6, 1.0)
                };
            }
            if *negated { 0.99 } else { 0.01 }
        }
        Expr::BinaryOp { op, left, right } => {
            let pair = if let Some((q, c)) = extract_col_ref(left)
                && col_matches_table(q.as_deref(), &c, table_aliases, stats)
                && let Some(cs) = stats.column(&c)
                && let Some(k) = eval_const_to_key(right, vars, cs.collation)
            {
                Some((cs, k, *op))
            } else if let Some((q, c)) = extract_col_ref(right)
                && col_matches_table(q.as_deref(), &c, table_aliases, stats)
                && let Some(cs) = stats.column(&c)
                && let Some(k) = eval_const_to_key(left, vars, cs.collation)
            {
                let flipped = match op {
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::Le => BinaryOp::Ge,
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::Ge => BinaryOp::Le,
                    other => *other,
                };
                Some((cs, k, flipped))
            } else {
                None
            };

            if let Some((cs, k, op)) = pair {
                return match op {
                    BinaryOp::Eq => eqsel(cs, &k),
                    BinaryOp::Neq => (1.0 - cs.null_frac - eqsel(cs, &k)).clamp(1e-6, 1.0),
                    BinaryOp::Lt => scalarineqsel(cs, &k, IneqOp::Lt),
                    BinaryOp::Le => scalarineqsel(cs, &k, IneqOp::LtEq),
                    BinaryOp::Gt => scalarineqsel(cs, &k, IneqOp::Gt),
                    BinaryOp::Ge => scalarineqsel(cs, &k, IneqOp::GtEq),
                    _ => 0.1,
                };
            }
            0.1
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            if let Some((q, c)) = extract_col_ref(expr)
                && col_matches_table(q.as_deref(), &c, table_aliases, stats)
                && let Some(cs) = stats.column(&c)
                && let (Some(k_lo), Some(k_hi)) = (
                    eval_const_to_key(low, vars, cs.collation),
                    eval_const_to_key(high, vars, cs.collation),
                )
            {
                let le_hi = scalarineqsel(cs, &k_hi, IneqOp::LtEq);
                let lt_lo = scalarineqsel(cs, &k_lo, IneqOp::Lt);
                let p = (le_hi - lt_lo).clamp(1e-6, 1.0);
                return if *negated {
                    (1.0 - cs.null_frac - p).clamp(1e-6, 1.0)
                } else {
                    p
                };
            }
            if *negated { 0.9 } else { 0.1 }
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            if list.is_empty() {
                return if *negated { 1.0 } else { 0.0 };
            }
            if let Some((q, c)) = extract_col_ref(expr)
                && col_matches_table(q.as_deref(), &c, table_aliases, stats)
                && let Some(cs) = stats.column(&c)
            {
                let mut miss_prob = 1.0;
                for item in list {
                    let sel = if let Some(k) = eval_const_to_key(item, vars, cs.collation) {
                        eqsel(cs, &k)
                    } else {
                        (1.0 / (cs.ndv.max(1) as f64)).min(0.1)
                    };
                    miss_prob *= 1.0 - sel;
                }
                let hit_prob = (1.0 - miss_prob).clamp(1e-6, 1.0);
                return if *negated {
                    (1.0 - cs.null_frac - hit_prob).clamp(1e-6, 1.0)
                } else {
                    hit_prob
                };
            }
            if *negated { 0.85 } else { 0.15 }
        }
        Expr::Like {
            pattern, negated, ..
        } => {
            let p = if let Expr::String { value, .. } = pattern.as_ref()
                && !value.starts_with('%')
                && !value.starts_with('_')
            {
                0.05
            } else {
                0.20
            };
            if *negated { 1.0 - p } else { p }
        }
        _ => 0.3333,
    }
}

/// PostgreSQL `selfuncs.c` `eqjoinsel`: combines MCV cross-product matching with uniform
/// remainder estimation over `max(ndv1_rem, ndv2_rem)`.
pub fn estimate_join_selectivity(
    left_rows: f64,
    left_col: Option<&ColumnStats>,
    right_rows: f64,
    right_col: Option<&ColumnStats>,
) -> f64 {
    let (Some(c1), Some(c2)) = (left_col, right_col) else {
        return (1.0 / left_rows.max(right_rows).max(10.0)).clamp(1e-8, 1.0);
    };

    let ndv1 = (c1.ndv as f64).max(1.0);
    let ndv2 = (c2.ndv as f64).max(1.0);
    let mcv_len1 = c1.mcv.len() as f64;
    let mcv_len2 = c2.mcv.len() as f64;

    let mut mcv_match_prob = 0.0;
    let mut matched1 = 0.0;
    let mut matched2 = 0.0;
    let total1: f64 = c1.mcv.iter().map(|m| m.freq).sum();
    let total2: f64 = c2.mcv.iter().map(|m| m.freq).sum();

    if c1.mcv.len() * c2.mcv.len() >= 64 {
        let (small, large, small_is_1) = if c1.mcv.len() <= c2.mcv.len() {
            (&c1.mcv, &c2.mcv, true)
        } else {
            (&c2.mcv, &c1.mcv, false)
        };
        let lookup: HashMap<&SqlKey, f64> = small.iter().map(|m| (&m.key, m.freq)).collect();
        for ml in large {
            if let Some(&fs) = lookup.get(&ml.key) {
                mcv_match_prob += fs * ml.freq;
                if small_is_1 {
                    matched1 += fs;
                    matched2 += ml.freq;
                } else {
                    matched1 += ml.freq;
                    matched2 += fs;
                }
            }
        }
    } else {
        for m1 in &c1.mcv {
            if let Some(m2) = c2.mcv.iter().find(|m| m.key == m1.key) {
                mcv_match_prob += m1.freq * m2.freq;
                matched1 += m1.freq;
                matched2 += m2.freq;
            }
        }
    }

    // MCVs on one side that did not match an MCV on the other side match against
    // the non-MCV portion on the opposite side.
    let unm_mcv1 = (total1 - matched1).max(0.0);
    let unm_mcv2 = (total2 - matched2).max(0.0);
    let other_mcv_match =
        unm_mcv1 * ((1.0 - c2.null_frac - total2).max(0.0) / (ndv2 - mcv_len2).max(1.0))
            + unm_mcv2 * ((1.0 - c1.null_frac - total1).max(0.0) / (ndv1 - mcv_len1).max(1.0));

    let rem1 = (1.0 - c1.null_frac - total1).max(0.0);
    let rem2 = (1.0 - c2.null_frac - total2).max(0.0);
    let rem_ndv = (ndv1 - mcv_len1).max(ndv2 - mcv_len2).max(1.0);
    let non_mcv_match = (rem1 * rem2) / rem_ndv;

    let sel = mcv_match_prob + other_mcv_match + non_mcv_match;
    if sel <= 0.0 {
        (1.0 / ndv1.max(ndv2)).clamp(1e-8, 1.0)
    } else {
        sel.clamp(1e-8, 1.0)
    }
}
