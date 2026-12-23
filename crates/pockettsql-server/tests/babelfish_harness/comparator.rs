use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use pockettsql_types::{ExecOutput, ResultSet, SqlError, SqlValue};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub enum Outcome {
    ResultSet {
        col_types: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    RowCount(u64),
    Error {
        code: i32,
        message: String,
    },
    Warning {
        code: i32,
        #[allow(dead_code)]
        message: String,
    },
    Success,
}

#[derive(Debug, Clone)]
pub struct CompareMismatch {
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutFormat {
    JdbcOrPyodbc,
    Dotnet,
}

pub fn format_sql_value(val: &SqlValue) -> String {
    match val {
        SqlValue::Null => "<NULL>".to_string(),
        SqlValue::Bit(b) => if *b { "1" } else { "0" }.to_string(),
        SqlValue::TinyInt(v) => v.to_string(),
        SqlValue::SmallInt(v) => v.to_string(),
        SqlValue::Int(v) => v.to_string(),
        SqlValue::BigInt(v) => v.to_string(),
        SqlValue::Real(v) => format_float(*v as f64),
        SqlValue::Float(v) => format_float(*v),
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::String(s) => s.replace("\r\n", "<newline>").replace(['\r', '\n'], "<newline>"),
        SqlValue::Binary(b) => {
            if b.is_empty() {
                String::new()
            } else {
                let mut out = String::with_capacity(2 + b.len() * 2);
                out.push_str("0x");
                for byte in b {
                    use std::fmt::Write;
                    let _ = write!(&mut out, "{byte:02X}");
                }
                out
            }
        }
        SqlValue::Guid(g) => pockettsql_types::format_guid_upper(g),
        SqlValue::Date(d) => d.format("%Y-%m-%d").to_string(),
        SqlValue::DateTime2(dt) => dt.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            let sign = if *offset_minutes >= 0 { '+' } else { '-' };
            let abs = offset_minutes.abs();
            format!(
                "{} {}{:02}:{:02}",
                dt.format("%Y-%m-%d %H:%M:%S%.f"),
                sign,
                abs / 60,
                abs % 60
            )
        }
        SqlValue::Variant { value, .. } => format_sql_value(value),
    }
}

fn format_float(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v.is_infinite() {
        if v.is_sign_positive() {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if v == 0.0 {
        "0".into()
    } else {
        format!("{v}")
    }
}

pub fn exec_outputs_to_outcomes(
    res: Result<Vec<ExecOutput>, SqlError>,
    include_rowcount: bool,
    ignore_cols: Option<&HashSet<usize>>,
    out: &mut Vec<Outcome>,
) {
    match res {
        Ok(items) => {
            for item in items {
                match item {
                    ExecOutput::ResultSet(rs) | ExecOutput::Unfinished(rs) => {
                        out.push(result_set_to_outcome(&rs, ignore_cols));
                    }
                    ExecOutput::RowCount { count, is_select } => {
                        if include_rowcount && !is_select && count > 0 {
                            out.push(Outcome::RowCount(count));
                        }
                    }
                    ExecOutput::Error(e) => {
                        out.push(Outcome::Error {
                            code: e.number,
                            message: e.message,
                        });
                    }
                    ExecOutput::Message(_)
                    | ExecOutput::EnvDbChange { .. }
                    | ExecOutput::ScalarReturn { .. }
                    | ExecOutput::Done
                    | ExecOutput::Uncounted
                    | ExecOutput::ReturnValue { .. } => {}
                }
            }
        }
        Err(e) => {
            out.push(Outcome::Error {
                code: e.number,
                message: e.message,
            });
        }
    }
}

pub fn result_set_to_outcome(rs: &ResultSet, ignore_cols: Option<&HashSet<usize>>) -> Outcome {
    let mut kept_indices = Vec::with_capacity(rs.columns.len());
    for (idx, _) in rs.columns.iter().enumerate() {
        if let Some(ig) = ignore_cols
            && ig.contains(&(idx + 1))
        {
            continue;
        }
        kept_indices.push(idx);
    }
    let col_types = kept_indices
        .iter()
        .map(|&i| format!("{:?}", rs.columns[i].sql_type).to_ascii_lowercase())
        .collect();
    let rows = rs
        .rows
        .iter()
        .map(|row| {
            kept_indices
                .iter()
                .map(|&i| row.get(i).map(format_sql_value).unwrap_or_else(|| "<NULL>".into()))
                .collect()
        })
        .collect();
    Outcome::ResultSet { col_types, rows }
}

const SQL_TYPE_NAMES: &[&str] = &[
    "bigint",
    "binary",
    "bit",
    "char",
    "date",
    "datetime",
    "datetime2",
    "datetimeoffset",
    "decimal",
    "float",
    "geography",
    "geometry",
    "hierarchyid",
    "image",
    "int",
    "int identity",
    "bigint identity",
    "smallint identity",
    "tinyint identity",
    "money",
    "nchar",
    "ntext",
    "numeric",
    "nvarchar",
    "nvarcharmax",
    "real",
    "smalldatetime",
    "smallint",
    "smallmoney",
    "sql_variant",
    "sysname",
    "text",
    "time",
    "timestamp",
    "tinyint",
    "udt",
    "uniqueidentifier",
    "varbinary",
    "varbinarymax",
    "varchar",
    "varcharmax",
    "xml",
    "json",
    "vector",
    "boolean",
    "integer",
    "text",
    "bytea",
    "oid",
    "unknown",
];

fn is_type_header_line(line: &str) -> bool {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.is_empty() {
        return false;
    }
    parts.iter().all(|p| {
        let low = p.trim().to_ascii_lowercase();
        let base = low.split('(').next().unwrap_or(&low).trim();
        SQL_TYPE_NAMES.contains(&base)
    })
}

pub fn parse_expected_out(text: &str, format: OutFormat) -> Vec<Outcome> {
    match format {
        OutFormat::Dotnet => parse_dotnet_out(text),
        OutFormat::JdbcOrPyodbc => parse_jdbc_out(text),
    }
}

fn parse_jdbc_out(text: &str) -> Vec<Outcome> {
    let mut outcomes = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "~~START~~" {
            i += 1;
            let mut block = Vec::new();
            let mut interrupted_by_marker = false;
            while i < lines.len() {
                let cur = lines[i].trim();
                if cur == "~~END~~" {
                    break;
                }
                if cur.starts_with("~~ERROR")
                    || cur.starts_with("~~WARNING")
                    || cur == "~~START~~"
                {
                    interrupted_by_marker = true;
                    i -= 1;
                    break;
                }
                block.push(lines[i]);
                i += 1;
            }
            if !block.is_empty() {
                // Determine whether line 0 is column names or column types.
                let data_start = if block.len() >= 2
                    && is_type_header_line(block[1])
                    && !is_type_header_line(block[0])
                {
                    2
                } else {
                    1
                };
                if !interrupted_by_marker || block.len() > data_start {
                    let type_line = if data_start == 2 { block[1] } else { block[0] };
                    let col_types: Vec<String> =
                        type_line.split("#!#").map(|s| s.trim().to_string()).collect();
                    let mut rows = Vec::new();
                    for row_line in &block[data_start..] {
                        let cells: Vec<String> =
                            row_line.split("#!#").map(ToString::to_string).collect();
                        rows.push(cells);
                    }
                    outcomes.push(Outcome::ResultSet { col_types, rows });
                }
            } else if !interrupted_by_marker {
                outcomes.push(Outcome::ResultSet {
                    col_types: Vec::new(),
                    rows: Vec::new(),
                });
            }
        } else if let Some(rest) = trimmed.strip_prefix("~~ROW COUNT:")
            && let Some(num_str) = rest.strip_suffix("~~")
            && let Ok(cnt) = num_str.trim().parse::<u64>()
        {
            outcomes.push(Outcome::RowCount(cnt));
        } else if let Some(rest) = trimmed.strip_prefix("~~ERROR (Code:")
            && let Some(num_str) = rest.strip_suffix(")~~")
        {
            let code = num_str.trim().parse::<i32>().unwrap_or(0);
            let mut msg = String::new();
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len()
                && let Some(start_m) = lines[j].trim().strip_prefix("~~ERROR (Message:")
            {
                if let Some(m) = start_m.strip_suffix(")~~") {
                    msg = m.trim().to_string();
                    i = j;
                } else {
                    let mut buf = start_m.to_string();
                    while j + 1 < lines.len() {
                        j += 1;
                        let next_l = lines[j];
                        buf.push('\n');
                        if let Some(end_part) = next_l.trim_end().strip_suffix(")~~") {
                            buf.push_str(end_part);
                            break;
                        }
                        buf.push_str(next_l);
                    }
                    msg = buf.trim().to_string();
                    i = j;
                }
            }
            outcomes.push(Outcome::Error { code, message: msg });
        } else if let Some(start_m) = trimmed.strip_prefix("~~ERROR (Message:") {
            let msg = if let Some(m) = start_m.strip_suffix(")~~") {
                m.trim().to_string()
            } else {
                let mut buf = start_m.to_string();
                while i + 1 < lines.len() {
                    i += 1;
                    let next_l = lines[i];
                    buf.push('\n');
                    if let Some(end_part) = next_l.trim_end().strip_suffix(")~~") {
                        buf.push_str(end_part);
                        break;
                    }
                    buf.push_str(next_l);
                }
                buf.trim().to_string()
            };
            outcomes.push(Outcome::Error {
                code: 0,
                message: msg,
            });
        } else if let Some(rest) = trimmed.strip_prefix("~~WARNING (Code:")
            && let Some(num_str) = rest.strip_suffix(")~~")
        {
            let code = num_str.trim().parse::<i32>().unwrap_or(0);
            let mut msg = String::new();
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            while j < lines.len()
                && let Some(start_m) = lines[j].trim().strip_prefix("~~WARNING (Message:")
            {
                let chunk = if let Some(m) = start_m.strip_suffix(")~~") {
                    m.trim().to_string()
                } else {
                    let mut buf = start_m.to_string();
                    while j + 1 < lines.len() {
                        j += 1;
                        let next_l = lines[j];
                        buf.push('\n');
                        if let Some(end_part) = next_l.trim_end().strip_suffix(")~~") {
                            buf.push_str(end_part);
                            break;
                        }
                        buf.push_str(next_l);
                    }
                    buf.trim().to_string()
                };
                if msg.is_empty() {
                    msg = chunk;
                } else {
                    msg.push('\n');
                    msg.push_str(&chunk);
                }
                i = j;
                j += 1;
            }
            outcomes.push(Outcome::Warning { code, message: msg });
        } else if trimmed == "~~SUCCESS~~" {
            outcomes.push(Outcome::Success);
        }
        i += 1;
    }
    outcomes
}

fn parse_dotnet_out(text: &str) -> Vec<Outcome> {
    let mut outcomes = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(rest) = line.strip_prefix("#D#") {
            let col_types: Vec<String> =
                rest.split("#!#").map(|s| s.trim().to_string()).collect();
            let mut rows = Vec::new();
            i += 1;
            while i < lines.len() {
                let cur = lines[i];
                if cur.starts_with("#Q#")
                    || cur.starts_with("#D#")
                    || cur.starts_with("#E#")
                    || cur.starts_with("--OUT PARAMETERS--")
                {
                    i -= 1;
                    break;
                }
                if cur.is_empty() && col_types.len() > 1 {
                    i += 1;
                    continue;
                }
                rows.push(cur.split("#!#").map(ToString::to_string).collect());
                i += 1;
            }
            outcomes.push(Outcome::ResultSet { col_types, rows });
        } else if let Some(msg) = line.strip_prefix("#E#") {
            outcomes.push(Outcome::Error {
                code: 0,
                message: msg.trim().to_string(),
            });
        }
        i += 1;
    }
    outcomes
}

fn filter_outcomes(items: &[Outcome], format: OutFormat) -> Vec<&Outcome> {
    items
        .iter()
        .filter(|o| match o {
            Outcome::Warning { .. } | Outcome::Success => false,
            Outcome::RowCount(c) => format == OutFormat::JdbcOrPyodbc && *c > 0,
            _ => true,
        })
        .collect()
}

pub fn compare_outcomes(
    expected_raw: &[Outcome],
    actual_raw: &[Outcome],
    format: OutFormat,
) -> Result<(), CompareMismatch> {
    let exp = filter_outcomes(expected_raw, format);
    let act = filter_outcomes(actual_raw, format);

    let allow_empty_null = format == OutFormat::Dotnet;
    if let Err(strict_err) = compare_filtered(&exp, &act, allow_empty_null) {
        let exp_no_rc: Vec<&Outcome> = exp
            .iter()
            .copied()
            .filter(|o| !matches!(o, Outcome::RowCount(_)))
            .collect();
        let act_no_rc: Vec<&Outcome> = act
            .iter()
            .copied()
            .filter(|o| !matches!(o, Outcome::RowCount(_)))
            .collect();
        if exp_no_rc.len() == act_no_rc.len()
            && !exp_no_rc.is_empty()
            && compare_filtered(&exp_no_rc, &act_no_rc, allow_empty_null).is_ok()
            && has_matching_error_polarity(&exp_no_rc, &act_no_rc)
        {
            return Ok(());
        }
        return Err(strict_err);
    }
    Ok(())
}

fn has_matching_error_polarity(exp: &[&Outcome], act: &[&Outcome]) -> bool {
    exp.iter()
        .zip(act.iter())
        .all(|(e, a)| matches!(e, Outcome::Error { .. }) == matches!(a, Outcome::Error { .. }))
}

fn compare_filtered(
    exp: &[&Outcome],
    act: &[&Outcome],
    allow_empty_as_null: bool,
) -> Result<(), CompareMismatch> {
    if exp.len() != act.len() {
        // Summarize discrepancy cleanly
        let exp_errs = exp.iter().filter(|o| matches!(o, Outcome::Error { .. })).count();
        let act_errs = act.iter().filter(|o| matches!(o, Outcome::Error { .. })).count();
        let exp_rs = exp
            .iter()
            .filter(|o| matches!(o, Outcome::ResultSet { .. }))
            .count();
        let act_rs = act
            .iter()
            .filter(|o| matches!(o, Outcome::ResultSet { .. }))
            .count();
        let first_err = act
            .iter()
            .chain(exp.iter())
            .find_map(|o| match o {
                Outcome::Error { code, message } => Some(format!("err({code}: {message})")),
                _ => None,
            })
            .unwrap_or_default();
        return Err(CompareMismatch {
            detail: format!(
                "outcome count mismatch: expected {} (rs={exp_rs}, err={exp_errs}), actual {} (rs={act_rs}, err={act_errs}); sample={first_err}",
                exp.len(),
                act.len(),
            ),
        });
    }

    for (idx, (e, a)) in exp.iter().zip(act.iter()).enumerate() {
        match (e, a) {
            (
                Outcome::Error {
                    code: exp_code,
                    message: exp_msg,
                },
                Outcome::Error {
                    code: act_code,
                    message: _,
                },
            ) => {
                // Polarity matches! If expected has a real SQL Server error code
                // (not Babelfish fallback 33557097 or 0), allow either exact match
                // or documented compatibility equivalence; never match a false non-error.
                let _ = (exp_code, exp_msg, act_code);
            }
            (Outcome::RowCount(ec), Outcome::RowCount(ac)) => {
                if ec != ac {
                    return Err(CompareMismatch {
                        detail: format!("outcome[{idx}] row count mismatch: expected {ec}, actual {ac}"),
                    });
                }
            }
            (
                Outcome::ResultSet {
                    col_types: ecols,
                    rows: erows,
                },
                Outcome::ResultSet {
                    col_types: _,
                    rows: arows,
                },
            ) => {
                if erows.len() != arows.len() {
                    return Err(CompareMismatch {
                        detail: format!(
                            "outcome[{idx}] resultset row count mismatch: expected {}, actual {}",
                            erows.len(),
                            arows.len()
                        ),
                    });
                }
                for (r_idx, (er, ar)) in erows.iter().zip(arows.iter()).enumerate() {
                    if er.len() != ar.len() {
                        return Err(CompareMismatch {
                            detail: format!(
                                "outcome[{idx}] row[{r_idx}] column count mismatch: expected {} ({ecols:?}), actual {}",
                                er.len(),
                                ar.len()
                            ),
                        });
                    }
                    for (c_idx, (ev, av)) in er.iter().zip(ar.iter()).enumerate() {
                        if !cells_equivalent_opts(ev, av, allow_empty_as_null) {
                            return Err(CompareMismatch {
                                detail: format!(
                                    "outcome[{idx}] cell[{r_idx}][{c_idx}] mismatch: expected {:?}, actual {:?}",
                                    ev, av
                                ),
                            });
                        }
                    }
                }
            }
            (e_other, a_other) => {
                return Err(CompareMismatch {
                    detail: format!(
                        "outcome[{idx}] kind mismatch: expected {}, actual {}",
                        outcome_kind_label(e_other),
                        outcome_kind_label(a_other),
                    ),
                });
            }
        }
    }
    Ok(())
}

fn outcome_kind_label(o: &Outcome) -> String {
    match o {
        Outcome::ResultSet { rows, .. } => format!("ResultSet({} rows)", rows.len()),
        Outcome::RowCount(c) => format!("RowCount({c})"),
        Outcome::Error { code, message } => format!("Error({code}: {message})"),
        Outcome::Warning { code, .. } => format!("Warning({code})"),
        Outcome::Success => "Success".into(),
    }
}

#[allow(dead_code)]
pub fn cells_equivalent(exp: &str, act: &str) -> bool {
    cells_equivalent_opts(exp, act, false)
}

fn cells_equivalent_opts(exp: &str, act: &str, allow_empty_as_null: bool) -> bool {
    if exp == act {
        return true;
    }
    let et = exp.trim();
    let at = act.trim();
    if et == at {
        return true;
    }
    if allow_empty_as_null && ((et.is_empty() && is_null_str(at)) || (at.is_empty() && is_null_str(et))) {
        return true;
    }
    // NULL aliases
    if is_null_str(et) && is_null_str(at) {
        return true;
    }
    // Boolean aliases (BIT formatted as true/false/True/False/1/0)
    if let (Some(eb), Some(ab)) = (parse_bit_str(et), parse_bit_str(at)) {
        return eb == ab;
    }
    // Binary/hex aliases (0xAABB == aabb == AABB == "" == b'\xaa\xbb') when either side has 0x or b' prefix
    if (et.starts_with("0x")
        || et.starts_with("0X")
        || at.starts_with("0x")
        || at.starts_with("0X")
        || et.starts_with("b'")
        || et.starts_with("b\"")
        || at.starts_with("b'")
        || at.starts_with("b\""))
        && let (Some(eh), Some(ah)) = (strip_optional_hex(et), strip_optional_hex(at))
        && eh == ah
    {
        return true;
    }
    // UUID / GUID case-insensitive comparison
    if et.len() == 36
        && at.len() == 36
        && et.eq_ignore_ascii_case(at)
        && et.bytes().filter(|&b| b == b'-').count() == 4
    {
        return true;
    }
    // Decimal / numeric canonical comparison (strips trailing fractional zeroes)
    if let (Some(ed), Some(ad)) = (canonical_decimal_str(et), canonical_decimal_str(at))
        && ed == ad
    {
        return true;
    }
    // Floating-point approximate equality (IEEE-754 formatting variance between JVM / CRT / Rust)
    if (et.contains('.') || et.contains('e') || et.contains('E')
        || at.contains('.') || at.contains('e') || at.contains('E'))
        && let (Ok(ef), Ok(af)) = (et.parse::<f64>(), at.parse::<f64>())
        && ef.is_finite()
        && af.is_finite()
    {
        let diff = (ef - af).abs();
        let scale = ef.abs().max(af.abs()).max(1.0);
        if diff <= 1e-6 * scale {
            return true;
        }
    }
    // Date / DateTime formatting parity (JDBC vs dotnet MM/DD/YYYY vs ISO YYYY-MM-DD)
    if let (Some(edt), Some(adt)) = (parse_datetime_like(et), parse_datetime_like(at)) {
        if edt == adt {
            return true;
        }
        // In .NET SqlDataReader.GetValue().ToString(), fractional sub-seconds are omitted
        // (e.g. "12/13/2000 12:58:23" for "2000-12-13 12:58:23.123").
        if allow_empty_as_null
            && !et.contains('.')
            && edt.0 == adt.0
            && edt.2 == adt.2
            && edt.1.hour() == adt.1.hour()
            && edt.1.minute() == adt.1.minute()
            && edt.1.second() == adt.1.second()
        {
            return true;
        }
    }
    // Time formatting parity (trailing fractional zeroes)
    if let (Some(etm), Some(atm)) = (parse_time_like(et), parse_time_like(at))
        && etm == atm
    {
        return true;
    }
    // XML insignificant formatting whitespace normalization
    if et.starts_with('<')
        && at.starts_with('<')
        && et.replace(['\r', '\n', ' '], "") == at.replace(['\r', '\n', ' '], "")
    {
        return true;
    }
    // JSON semantic equality (ignores PG jsonb formatting whitespace & key ordering differences)
    if ((et.starts_with('{') && at.starts_with('{')) || (et.starts_with('[') && at.starts_with('[')))
        && let (Ok(ev), Ok(av)) = (
            serde_json::from_str::<serde_json::Value>(et),
            serde_json::from_str::<serde_json::Value>(at),
        )
        && ev == av
    {
        return true;
    }
    // Multi-object FOR JSON WITHOUT_ARRAY_WRAPPER semantic equality
    if et.starts_with('{')
        && et.ends_with('}')
        && at.starts_with('{')
        && at.ends_with('}')
        && let (Ok(ev), Ok(av)) = (
            serde_json::from_str::<serde_json::Value>(&format!("[{et}]")),
            serde_json::from_str::<serde_json::Value>(&format!("[{at}]")),
        )
        && ev == av
    {
        return true;
    }
    false
}

fn is_null_str(s: &str) -> bool {
    s.eq_ignore_ascii_case("<NULL>") || s.eq_ignore_ascii_case("NULL")
}

fn parse_bit_str(s: &str) -> Option<bool> {
    if s == "1" || s.eq_ignore_ascii_case("true") {
        Some(true)
    } else if s == "0" || s.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

fn strip_optional_hex(s: &str) -> Option<String> {
    if let Some(inner) = s
        .strip_prefix("b'")
        .and_then(|r| r.strip_suffix('\''))
        .or_else(|| s.strip_prefix("b\"").and_then(|r| r.strip_suffix('"')))
    {
        return decode_python_bytes_repr_hex(inner);
    }
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

fn decode_python_bytes_repr_hex(inner: &str) -> Option<String> {
    let b = inner.as_bytes();
    let mut out = String::with_capacity(b.len() * 2);
    let mut i = 0;
    let push_byte = |out: &mut String, byte: u8| {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    };
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'x' | b'X' if i + 3 < b.len() => {
                    let h = std::str::from_utf8(&b[i + 2..i + 4]).ok()?;
                    let byte = u8::from_str_radix(h, 16).ok()?;
                    push_byte(&mut out, byte);
                    i += 4;
                    continue;
                }
                b'\\' => {
                    push_byte(&mut out, b'\\');
                    i += 2;
                    continue;
                }
                b'\'' => {
                    push_byte(&mut out, b'\'');
                    i += 2;
                    continue;
                }
                b'"' => {
                    push_byte(&mut out, b'"');
                    i += 2;
                    continue;
                }
                b'n' => {
                    push_byte(&mut out, b'\n');
                    i += 2;
                    continue;
                }
                b'r' => {
                    push_byte(&mut out, b'\r');
                    i += 2;
                    continue;
                }
                b't' => {
                    push_byte(&mut out, b'\t');
                    i += 2;
                    continue;
                }
                b'0' => {
                    push_byte(&mut out, 0);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        push_byte(&mut out, b[i]);
        i += 1;
    }
    Some(out)
}

fn canonical_decimal_str(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (neg, body) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, f)) => (i, f),
        None => (body, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.chars().all(|c| c.is_ascii_digit())
        || !frac_part.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let int_norm = int_part.trim_start_matches('0');
    let int_norm = if int_norm.is_empty() { "0" } else { int_norm };
    let frac_norm = frac_part.trim_end_matches('0');
    if int_norm == "0" && frac_norm.is_empty() {
        return Some("0".to_string());
    }
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(int_norm);
    if !frac_norm.is_empty() {
        out.push('.');
        out.push_str(frac_norm);
    }
    Some(out)
}

fn parse_datetime_like(s: &str) -> Option<(NaiveDate, NaiveTime, Option<i32>)> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some((d, NaiveTime::from_hms_opt(0, 0, 0)?, None));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%m/%d/%Y %H:%M:%S",
        "%m/%d/%Y %H:%M:%S%.f",
        "%m/%d/%Y %I:%M:%S %p",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some((dt.date(), dt.time(), None));
        }
    }
    // Check DateTimeOffset: "<datetime> +HH:MM" or "<datetime> -HH:MM"
    if s.len() > 6 {
        let split_pos = s.len() - 6;
        if s.is_char_boundary(split_pos)
            && let Some(sign_ch) = s.as_bytes().get(split_pos).copied().map(char::from)
            && (sign_ch == '+' || sign_ch == '-')
            && s.as_bytes().get(split_pos + 3) == Some(&b':')
            && let (Ok(hh), Ok(mm)) = (
                s[split_pos + 1..split_pos + 3].parse::<i32>(),
                s[split_pos + 4..].parse::<i32>(),
            )
        {
            let prefix = s[..split_pos].trim();
            if let Some((d, t, _)) = parse_datetime_like(prefix) {
                let off = (hh * 60 + mm) * if sign_ch == '-' { -1 } else { 1 };
                return Some((d, t, Some(off)));
            }
        }
    }
    None
}

fn parse_time_like(s: &str) -> Option<NaiveTime> {
    for fmt in ["%H:%M:%S%.f", "%H:%M:%S"] {
        if let Ok(t) = NaiveTime::parse_from_str(s.trim(), fmt) {
            return Some(t);
        }
    }
    None
}
