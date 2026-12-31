use chrono::Datelike;
use pockettsql_types::{SqlError, SqlValue};

use crate::model::{
    ColumnDef, ForeignKeyDef, IndexColumnDef, IndexDef, SequenceDef, SynonymDef, TableDef,
    TableTypeDef,
};

pub fn bracket_ident(name: &str) -> String {
    let inner = name.trim_matches(['[', ']']).replace(']', "]]");
    format!("[{inner}]")
}

pub fn qualified_name(schema: &str, name: &str) -> String {
    format!("{}.{}", bracket_ident(schema), bracket_ident(name))
}

pub fn strip_outer_parens_for_default(expr: &str) -> String {
    let mut s = expr.trim();
    if let Some(raw_sql) = s.strip_prefix("__SQL__:") {
        s = raw_sql.trim();
    }
    // Convert pockettsql catalog Debug representations (e.g. `Int("1")`, `String { value: "x", is_unicode: true }`)
    if let Some(inner) = s.strip_prefix("Int(\"").and_then(|x| x.strip_suffix("\")")) {
        return inner.to_string();
    }
    if let Some(inner) = s.strip_prefix("Float(\"").and_then(|x| x.strip_suffix("\")")) {
        return inner.to_string();
    }
    if s == "Bool(true)" {
        return "1".to_string();
    }
    if s == "Bool(false)" {
        return "0".to_string();
    }
    if s == "Null" {
        return "NULL".to_string();
    }
    if let Some(rest) = s.strip_prefix("String { value: \"")
        && let Some((val_part, tail)) = rest.rsplit_once("\", is_unicode: ")
    {
        let unescaped = val_part.replace("\\\"", "\"").replace("\\\\", "\\");
        let is_uni = tail.trim_end_matches('}').trim() == "true";
        return if is_uni {
            format!("N'{}'", escape_sql_str(&unescaped))
        } else {
            format!("'{}'", escape_sql_str(&unescaped))
        };
    }
    if s.starts_with('(') && s.ends_with(')') {
        let mut depth = 0i32;
        let mut wraps_all = true;
        for (i, ch) in s.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 && i + ch.len_utf8() < s.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_all {
            return strip_outer_parens_for_default(&s[1..s.len() - 1]);
        }
    }
    s.to_string()
}

pub fn sql_type_ddl(c: &ColumnDef) -> String {
    let ty = c.type_name.to_ascii_lowercase();
    match ty.as_str() {
        "int" | "bigint" | "smallint" | "tinyint" | "bit" | "float" | "real" | "money"
        | "smallmoney" | "uniqueidentifier" | "date" | "datetime" | "smalldatetime" | "xml"
        | "text" | "ntext" | "image" | "sql_variant" | "hierarchyid" | "geometry"
        | "geography" | "json" => ty.to_ascii_uppercase(),
        "timestamp" | "rowversion" => "ROWVERSION".to_string(),
        "decimal" | "numeric" => {
            let p = c.precision.clamp(1, 38);
            let s = c.scale.min(p);
            format!("{}({p}, {s})", ty.to_ascii_uppercase())
        }
        "time" | "datetime2" | "datetimeoffset" => {
            let s = c.scale.min(7);
            format!("{}({s})", ty.to_ascii_uppercase())
        }
        "char" | "varchar" | "binary" | "varbinary" => {
            if c.is_max || c.max_length < 0 {
                format!("{}(MAX)", ty.to_ascii_uppercase())
            } else {
                let len = c.max_length.max(1);
                format!("{}({len})", ty.to_ascii_uppercase())
            }
        }
        "nchar" | "nvarchar" => {
            if c.is_max || c.max_length < 0 {
                format!("{}(MAX)", ty.to_ascii_uppercase())
            } else {
                let len = c.max_length.max(1);
                format!("{}({len})", ty.to_ascii_uppercase())
            }
        }
        "vector" => {
            let dims = (c.max_length / 4).max(1);
            format!("VECTOR({dims})")
        }
        other => other.to_ascii_uppercase(),
    }
}

pub fn emit_create_table_type(tt: &TableTypeDef) -> Result<String, SqlError> {
    let cols: Vec<String> = tt.columns.iter().map(format_column_def).collect::<Result<_, _>>()?;
    Ok(format!(
        "CREATE TYPE {} AS TABLE (\n  {}\n);",
        qualified_name(&tt.schema, &tt.name),
        cols.join(",\n  ")
    ))
}

pub fn emit_create_sequence(seq: &SequenceDef) -> String {
    let start = seq.current_value.unwrap_or(seq.start_value);
    format!(
        "CREATE SEQUENCE {} AS {} START WITH {start} INCREMENT BY {};",
        qualified_name(&seq.schema, &seq.name),
        seq.type_name.to_ascii_uppercase(),
        seq.increment
    )
}

pub fn emit_create_synonym(syn: &SynonymDef) -> String {
    format!(
        "CREATE SYNONYM {} FOR {};",
        qualified_name(&syn.schema, &syn.name),
        syn.base_object_name
    )
}

fn format_column_def(c: &ColumnDef) -> Result<String, SqlError> {
    if c.is_computed {
        let expr = c
            .computed_definition
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| SqlError::internal(format!(
                "Missing computed expression for column '{}'.", c.name
            )))?;
        let persisted = if c.is_persisted { " PERSISTED" } else { "" };
        return Ok(format!("{} AS ({expr}){persisted}", bracket_ident(&c.name)));
    }
    let mut parts = vec![bracket_ident(&c.name), sql_type_ddl(c)];
    if let Some(col) = &c.collation_name
        && !col.is_empty()
        && matches!(
            c.type_name.to_ascii_lowercase().as_str(),
            "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext"
        )
    {
        parts.push(format!("COLLATE {col}"));
    }
    if c.is_identity {
        parts.push(format!(
            "IDENTITY({}, {})",
            c.identity_seed, c.identity_increment
        ));
    }
    if let Some(mask) = &c.masking_function
        && !mask.is_empty()
    {
        parts.push(format!("MASKED WITH (FUNCTION = '{}')", mask.replace('\'', "''")));
    }
    if c.nullable {
        parts.push("NULL".to_string());
    } else {
        parts.push("NOT NULL".to_string());
    }
    if let Some(def) = &c.default_definition {
        let cleaned = strip_outer_parens_for_default(def);
        if let Some(df_name) = &c.default_name {
            parts.push(format!(
                "CONSTRAINT {} DEFAULT ({cleaned})",
                bracket_ident(df_name)
            ));
        } else {
            parts.push(format!("DEFAULT ({cleaned})"));
        }
    }
    Ok(parts.join(" "))
}

fn format_idx_cols(cols: &[IndexColumnDef]) -> String {
    cols.iter()
        .map(|ic| {
            let dir = if ic.descending { " DESC" } else { " ASC" };
            format!("{}{dir}", bracket_ident(&ic.name))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn emit_create_table(t: &TableDef) -> Result<String, SqlError> {
    let mut lines: Vec<String> = t.columns.iter().map(format_column_def).collect::<Result<_, _>>()?;
    if let Some(pk) = &t.primary_key
        && !pk.columns.is_empty()
    {
        lines.push(format!(
            "CONSTRAINT {} PRIMARY KEY ({})",
            bracket_ident(&pk.name),
            format_idx_cols(&pk.columns)
        ));
    }
    for uq in &t.unique_constraints {
        if !uq.columns.is_empty() {
            lines.push(format!(
                "CONSTRAINT {} UNIQUE ({})",
                bracket_ident(&uq.name),
                format_idx_cols(&uq.columns)
            ));
        }
    }
    for chk in &t.check_constraints {
        let clause = strip_outer_parens_for_default(&chk.definition);
        lines.push(format!(
            "CONSTRAINT {} CHECK ({clause})",
            bracket_ident(&chk.name)
        ));
    }
    Ok(format!(
        "CREATE TABLE {} (\n  {}\n);",
        qualified_name(&t.schema, &t.name),
        lines.join(",\n  ")
    ))
}

pub fn emit_create_index(schema: &str, table: &str, idx: &IndexDef) -> String {
    let uniq = if idx.is_unique { "UNIQUE " } else { "" };
    let mut sql = format!(
        "CREATE {uniq}INDEX {} ON {} ({})",
        bracket_ident(&idx.name),
        qualified_name(schema, table),
        format_idx_cols(&idx.columns)
    );
    if !idx.included_columns.is_empty() {
        let inc: Vec<String> = idx
            .included_columns
            .iter()
            .map(|c| bracket_ident(c))
            .collect();
        sql.push_str(&format!(" INCLUDE ({})", inc.join(", ")));
    }
    if let Some(pred) = &idx.filter_definition
        && !pred.trim().is_empty()
    {
        sql.push_str(&format!(" WHERE {}", pred.trim()));
    }
    sql.push(';');
    sql
}

pub fn emit_add_fk(schema: &str, table: &str, fk: &ForeignKeyDef) -> String {
    let cols: Vec<String> = fk.columns.iter().map(|c| bracket_ident(c)).collect();
    let rcols: Vec<String> = fk.ref_columns.iter().map(|c| bracket_ident(c)).collect();
    let mut sql = format!(
        "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
        qualified_name(schema, table),
        bracket_ident(&fk.name),
        cols.join(", "),
        qualified_name(&fk.ref_schema, &fk.ref_table),
        rcols.join(", ")
    );
    if !fk.delete_action.eq_ignore_ascii_case("NO_ACTION")
        && !fk.delete_action.eq_ignore_ascii_case("NO ACTION")
    {
        sql.push_str(&format!(
            " ON DELETE {}",
            fk.delete_action.replace('_', " ")
        ));
    }
    if !fk.update_action.eq_ignore_ascii_case("NO_ACTION")
        && !fk.update_action.eq_ignore_ascii_case("NO ACTION")
    {
        sql.push_str(&format!(
            " ON UPDATE {}",
            fk.update_action.replace('_', " ")
        ));
    }
    sql.push(';');
    sql
}

pub fn escape_sql_str(s: &str) -> String {
    s.replace('\'', "''")
}

pub fn format_sql_literal(v: &SqlValue, col: &ColumnDef) -> Result<String, SqlError> {
    if v.is_null() {
        return Ok("NULL".to_string());
    }
    if col.type_name.eq_ignore_ascii_case("sql_variant") {
        return Err(SqlError::internal("Migration cannot preserve SQL_VARIANT base metadata."));
    }
    if let Some(udt) = col.is_clr_spatial_or_hierarchy() {
        if let ("hierarchyid", SqlValue::String(text)) = (udt, v) {
            return Ok(format!("hierarchyid::Parse(N'{}')", escape_sql_str(text)));
        }
        return Err(SqlError::internal(format!("Lossless migration of {udt} is unsupported.")));
    }

    Ok(match v {
        SqlValue::Null => "NULL".to_string(),
        SqlValue::Bit(b) => {
            if *b {
                "1".to_string()
            } else {
                "0".to_string()
            }
        }
        SqlValue::TinyInt(x) => x.to_string(),
        SqlValue::SmallInt(x) => x.to_string(),
        SqlValue::Int(x) => x.to_string(),
        SqlValue::BigInt(x) => x.to_string(),
        SqlValue::Real(x) if x.is_finite() => format!("{x:e}"),
        SqlValue::Float(x) if x.is_finite() => format!("{x:e}"),
        SqlValue::Real(_) | SqlValue::Float(_) => {
            return Err(SqlError::internal("Non-finite migration value."));
        }
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::String(s) => format!("N'{}'", escape_sql_str(s)),
        SqlValue::Binary(b) => {
            let mut out = String::with_capacity(2 + b.len() * 2);
            out.push_str("0x");
            for byte in b {
                use std::fmt::Write;
                let _ = write!(&mut out, "{byte:02x}");
            }
            out
        }
        SqlValue::Guid(g) => {
            let u = uuid::Uuid::from_bytes(*g);
            format!("CAST('{}' AS UNIQUEIDENTIFIER)", u.to_string().to_uppercase())
        }
        SqlValue::Date(d) => {
            format!(
                "CAST('{:04}-{:02}-{:02}' AS DATE)",
                d.year(),
                d.month(),
                d.day()
            )
        }
        SqlValue::DateTime2(dt) => {
            let frac7 = dt.and_utc().timestamp_subsec_nanos() / 100;
            if col.type_name.eq_ignore_ascii_case("time") {
                format!("'{}.{:07}'", dt.format("%H:%M:%S"), frac7)
            } else if col.type_name.eq_ignore_ascii_case("datetime")
                || col.type_name.eq_ignore_ascii_case("smalldatetime")
            {
                // DATETIME text takes at most three fractional digits. Its 1/300 second
                // ticks stay distinct at that width, and never round up to a full second.
                format!("'{}.{:03}'", dt.format("%Y-%m-%d %H:%M:%S"), (frac7 + 5_000) / 10_000)
            } else {
                format!("'{}.{:07}'", dt.format("%Y-%m-%d %H:%M:%S"), frac7)
            }
        }
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            let sign = if *offset_minutes < 0 { '-' } else { '+' };
            if !(-840..=840).contains(offset_minutes) {
                return Err(SqlError::internal("Invalid migration time zone offset."));
            }
            let abs_m = offset_minutes.unsigned_abs();
            let frac7 = dt.and_utc().timestamp_subsec_nanos() / 100;
            format!(
                "'{}.{:07} {}{:02}:{:02}'",
                dt.format("%Y-%m-%d %H:%M:%S"),
                frac7,
                sign,
                abs_m / 60,
                abs_m % 60
            )
        }
        SqlValue::Variant { .. } => return Err(SqlError::internal("Unsupported variant value.")),
    })
}
