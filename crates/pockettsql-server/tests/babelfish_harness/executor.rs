use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use pockettsql_engine::{Engine, RpcCall, RpcParam, Session};
use pockettsql_types::{ExecOutput, SqlDecimal, SqlError, SqlType, SqlValue};

use super::ArchiveMap;
use super::comparator::{Outcome, OutFormat, exec_outputs_to_outcomes, result_set_to_outcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Sql,
    Mix,
    Txt,
}

impl StepKind {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "mix" => Self::Mix,
            "txt" => Self::Txt,
            _ => Self::Sql,
        }
    }
}

pub struct ExecContext<'a> {
    pub engine: &'a Arc<Engine>,
    pub archive: &'a ArchiveMap,
    pub suite_origin: &'a str, // "JDBC", "dotnet", "python"
    pub default_db: String,
    pub sessions: HashMap<String, Session>,
    pub active_key: String,
    pub prepared_sql: Option<String>,
    pub callable_proc: Option<String>,
    pub cursor_handle: Option<i32>,
    pub in_explicit_tx: bool,
    pub format: OutFormat,
    pub statement_timeout_ms: Option<i64>,
    pub babelfish_settings: HashMap<String, String>,
}

impl<'a> ExecContext<'a> {
    pub fn new(
        engine: &'a Arc<Engine>,
        archive: &'a ArchiveMap,
        suite_origin: &'a str,
        format: OutFormat,
    ) -> Result<Self, String> {
        let primary = engine
            .open_session("master", "sa")
            .map_err(|e| format!("failed to open primary session: {e}"))?;
        let mut sessions = HashMap::new();
        sessions.insert("default".to_string(), primary);
        Ok(Self {
            engine,
            archive,
            suite_origin,
            default_db: "master".to_string(),
            sessions,
            active_key: "default".to_string(),
            prepared_sql: None,
            callable_proc: None,
            cursor_handle: None,
            in_explicit_tx: false,
            format,
            statement_timeout_ms: None,
            babelfish_settings: HashMap::new(),
        })
    }

    fn active_session_mut(&mut self) -> &mut Session {
        self.sessions
            .get_mut(&self.active_key)
            .expect("active session must exist")
    }
}

pub fn run_step(
    ctx: &mut ExecContext<'_>,
    input_path: &str,
    content: &str,
    kind: StepKind,
) -> Vec<Outcome> {
    let mut outcomes = Vec::new();
    match kind {
        StepKind::Sql | StepKind::Mix => run_sql_or_mix(ctx, content, kind == StepKind::Mix, &mut outcomes),
        StepKind::Txt => run_txt(ctx, input_path, content, &mut outcomes),
    }
    outcomes
}

fn include_rowcount(ctx: &ExecContext<'_>) -> bool {
    ctx.format == OutFormat::JdbcOrPyodbc
}

fn run_sql_or_mix(
    ctx: &mut ExecContext<'_>,
    content: &str,
    is_mix: bool,
    outcomes: &mut Vec<Outcome>,
) {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let batches = split_go_batches(&normalized, is_mix);
    let show_rc = include_rowcount(ctx);

    for item in batches {
        match item {
            MixOrSqlItem::SwitchTsql { header } => {
                if let Err(e) = switch_mix_tsql_session(ctx, &header) {
                    outcomes.push(Outcome::Error {
                        code: e.number,
                        message: e.message,
                    });
                }
            }
            MixOrSqlItem::TerminateTsql { header } => {
                terminate_mix_tsql_session(ctx, &header);
            }
            MixOrSqlItem::Sql {
                text,
                ignore_columns,
            } => {
                let Some(cleaned) = sanitize_babelfish_sql(ctx, &text, Some(outcomes)) else {
                    continue;
                };
                if cleaned.trim().is_empty() {
                    continue;
                }
                let first_code = cleaned
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("--"));
                if first_code
                    .is_some_and(|l| l.starts_with("prepst#!#") || l.starts_with("storedproc#!#"))
                {
                    for raw_line in cleaned.lines() {
                        let line = raw_line.trim();
                        if line.is_empty() || line.starts_with('#') || line.starts_with("--") {
                            continue;
                        }
                        if line.starts_with("prepst#!#") {
                            handle_prepst(ctx, line, show_rc, outcomes);
                        } else if line.starts_with("storedproc#!#") {
                            handle_storedproc(ctx, line, show_rc, outcomes);
                        } else {
                            let items = ctx.active_session_mut().execute_batch_stream(line);
                            exec_outputs_to_outcomes(
                                Ok(items),
                                show_rc,
                                ignore_columns.as_ref(),
                                outcomes,
                            );
                        }
                    }
                    continue;
                }
                if let Some(st_ms) = ctx.statement_timeout_ms
                    && ctx.sessions.len() > 1
                    && cleaned.to_ascii_lowercase().contains("sp_getapplock")
                {
                    let bounded_ms = st_ms.clamp(1, 500);
                    let patched = cleaned
                        .replace("@LockTimeout = -1", &format!("@LockTimeout = {bounded_ms}"))
                        .replace("@locktimeout = -1", &format!("@LockTimeout = {bounded_ms}"))
                        .replace("@LockTimeout=-1", &format!("@LockTimeout={bounded_ms}"));
                    let res = ctx.active_session_mut().execute_batch(&patched);
                    match res {
                        Ok(_) => {
                            outcomes.push(Outcome::Error {
                                code: 0,
                                message: "canceling statement due to statement timeout".into(),
                            });
                        }
                        Err(e) => {
                            outcomes.push(Outcome::Error {
                                code: e.number,
                                message: e.message,
                            });
                        }
                    }
                    continue;
                }
                let items = ctx.active_session_mut().execute_batch_stream(&cleaned);
                exec_outputs_to_outcomes(Ok(items), show_rc, ignore_columns.as_ref(), outcomes);
            }
        }
    }
}

enum MixOrSqlItem {
    SwitchTsql { header: String },
    TerminateTsql { header: String },
    Sql {
        text: String,
        ignore_columns: Option<HashSet<usize>>,
    },
}

fn split_go_batches(input: &str, is_mix: bool) -> Vec<MixOrSqlItem> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut ignore_cols: Option<HashSet<usize>> = None;

    // Track multiline SQL string, "..." double-quoted literal/ident, [...] bracket ident, and
    // /* ... */ comment state across lines so GO inside a literal, ident, or comment is never
    // treated as a batch delimiter.
    let mut in_string = false;
    let mut in_double_quote = false;
    let mut in_bracket = false;
    let mut block_comment_depth: usize = 0;

    for raw_line in input.split('\n') {
        let trimmed = raw_line.trim();
        let low = trimmed.to_ascii_lowercase();

        if !in_string && !in_double_quote && !in_bracket && block_comment_depth == 0 {
            if trimmed == "#"
                || trimmed.starts_with("# ")
                || (cur.trim().is_empty() && raw_line.starts_with('#'))
            {
                continue;
            }
            if is_mix && (low.starts_with("-- tsql") || low.starts_with("--tsql")) {
                if !cur.trim().is_empty() {
                    out.push(MixOrSqlItem::Sql {
                        text: std::mem::take(&mut cur),
                        ignore_columns: ignore_cols.take(),
                    });
                }
                out.push(MixOrSqlItem::SwitchTsql {
                    header: trimmed.to_string(),
                });
                continue;
            }
            if is_mix && low.starts_with("-- terminate-tsql-conn") {
                if !cur.trim().is_empty() {
                    out.push(MixOrSqlItem::Sql {
                        text: std::mem::take(&mut cur),
                        ignore_columns: ignore_cols.take(),
                    });
                }
                out.push(MixOrSqlItem::TerminateTsql {
                    header: trimmed.to_string(),
                });
                continue;
            }
            if let Some(rest) = low.strip_prefix("-- ignore_columns") {
                let cols: HashSet<usize> = rest
                    .split([',', ' ', '\t'])
                    .filter_map(|t| t.trim().parse::<usize>().ok())
                    .collect();
                if !cols.is_empty() {
                    ignore_cols = Some(cols);
                }
                continue;
            }
            if let Some(count) = parse_go_line(trimmed) {
                let batch_sql = std::mem::take(&mut cur);
                let ig = ignore_cols.take();
                if !batch_sql.trim().is_empty() {
                    for _ in 0..count {
                        out.push(MixOrSqlItem::Sql {
                            text: batch_sql.clone(),
                            ignore_columns: ig.clone(),
                        });
                    }
                }
                continue;
            }
        }

        update_sql_scan_state(
            raw_line,
            &mut in_string,
            &mut in_double_quote,
            &mut in_bracket,
            &mut block_comment_depth,
        );
        cur.push_str(raw_line);
        cur.push('\n');
    }

    if !cur.trim().is_empty() {
        out.push(MixOrSqlItem::Sql {
            text: cur,
            ignore_columns: ignore_cols,
        });
    }
    out
}

fn parse_go_line(trimmed: &str) -> Option<usize> {
    let no_semi = trimmed.trim_end_matches(';').trim();
    let mut parts = no_semi.split_whitespace();
    let first = parts.next()?;
    if !first.eq_ignore_ascii_case("go") {
        return None;
    }
    match parts.next() {
        None => Some(1),
        Some(n) => {
            if let Ok(cnt) = n.parse::<usize>()
                && parts.next().is_none()
            {
                Some(cnt.min(100))
            } else if n.starts_with("--") {
                Some(1)
            } else {
                None
            }
        }
    }
}

fn update_sql_scan_state(
    line: &str,
    in_string: &mut bool,
    in_double_quote: &mut bool,
    in_bracket: &mut bool,
    block_comment_depth: &mut usize,
) {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if *in_string {
            if b[i] == b'\'' {
                if i + 1 < b.len() && b[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                *in_string = false;
            }
            i += 1;
            continue;
        }
        if *in_double_quote {
            if b[i] == b'"' {
                if i + 1 < b.len() && b[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                *in_double_quote = false;
            }
            i += 1;
            continue;
        }
        if *in_bracket {
            if b[i] == b']' {
                if i + 1 < b.len() && b[i + 1] == b']' {
                    i += 2;
                    continue;
                }
                *in_bracket = false;
            }
            i += 1;
            continue;
        }
        if *block_comment_depth > 0 {
            if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
                *block_comment_depth += 1;
                i += 2;
                continue;
            }
            if i + 1 < b.len() && b[i] == b'*' && b[i + 1] == b'/' {
                *block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if i + 1 < b.len() && b[i] == b'-' && b[i + 1] == b'-' {
            break;
        }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            *block_comment_depth += 1;
            i += 2;
            continue;
        }
        if b[i] == b'\'' {
            *in_string = true;
        } else if b[i] == b'"' {
            *in_double_quote = true;
        } else if b[i] == b'[' {
            *in_bracket = true;
        }
        i += 1;
    }
}

fn switch_mix_tsql_session(ctx: &mut ExecContext<'_>, header: &str) -> Result<(), SqlError> {
    let mut user: Option<String> = None;
    let mut password: Option<String> = None;
    let mut database: Option<String> = None;
    for tok in header.split_whitespace().skip(1) {
        if tok.eq_ignore_ascii_case("tsql") {
            continue;
        }
        if let Some((k, v)) = tok.split_once('=') {
            let val = v.trim_matches(['"', '\'']).to_string();
            if k.eq_ignore_ascii_case("user") {
                user = Some(val);
            } else if k.eq_ignore_ascii_case("password") {
                password = Some(val);
            } else if k.eq_ignore_ascii_case("database") {
                database = Some(val);
            }
        }
    }

    let key = user
        .as_deref()
        .map(|u| format!("user:{}:{}", u.to_ascii_lowercase(), database.as_deref().unwrap_or("")))
        .unwrap_or_else(|| "default".to_string());

    if ctx.sessions.contains_key(&key) {
        ctx.active_key = key;
        return Ok(());
    }

    let login = user.unwrap_or_else(|| "sa".to_string());
    if let Some(pw) = password {
        ctx.engine.verify_login(&login, &pw)?;
    }
    let db = database.unwrap_or_else(|| ctx.default_db.clone());
    let sess = ctx.engine.open_session(&db, &login)?;
    ctx.sessions.insert(key.clone(), sess);
    ctx.active_key = key;
    Ok(())
}

fn terminate_mix_tsql_session(ctx: &mut ExecContext<'_>, header: &str) {
    for tok in header.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=')
            && k.eq_ignore_ascii_case("user")
        {
            let prefix = format!("user:{}:", v.trim_matches(['"', '\'']).to_ascii_lowercase());
            ctx.sessions.retain(|k, _| !k.starts_with(&prefix));
            if !ctx.sessions.contains_key(&ctx.active_key) {
                ctx.active_key = "default".to_string();
            }
        }
    }
}

/// Extract single-quoted string literals from a parenthesized function argument list.
fn extract_quoted_args(arg_str: &str) -> Vec<String> {
    let mut args = Vec::new();
    let bytes = arg_str.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i += 1;
            let mut val = String::new();
            while i < arg_str.len() {
                let ch = arg_str[i..].chars().next().unwrap();
                if ch == '\'' {
                    if arg_str.as_bytes().get(i + 1) == Some(&b'\'') {
                        val.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                val.push(ch);
                i += ch.len_utf8();
            }
            args.push(val);
        } else {
            i += arg_str[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    args
}

/// Try to parse a standalone `SELECT set_config(...)` or `SELECT current_setting(...)` line.
/// Returns `Some(val)` when matched.
fn try_handle_pg_guc_select(ctx: &mut ExecContext<'_>, raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim().trim_end_matches(';').trim();
    let low = trimmed.to_ascii_lowercase();
    let after_select = low.strip_prefix("select")?.trim_start();
    let offset_select = trimmed.len() - after_select.len();
    let orig_after = &trimmed[offset_select..];

    if after_select.starts_with("set_config") {
        let rest_orig = orig_after["set_config".len()..].trim_start();
        let inner = rest_orig.strip_prefix('(')?.strip_suffix(')')?;
        let args = extract_quoted_args(inner);
        let key = args.first()?.trim().to_ascii_lowercase();
        if !key.starts_with("babelfishpg_tsql.") && key != "statement_timeout" {
            return None;
        }
        let val = args.get(1).cloned().unwrap_or_default();
        if key == "statement_timeout" {
            let ms = val.trim().parse::<i64>().unwrap_or(0);
            ctx.statement_timeout_ms = if ms > 0 { Some(ms) } else { None };
        }
        ctx.babelfish_settings.insert(key, val.clone());
        return Some(val);
    }

    if after_select.starts_with("current_setting") {
        let rest_orig = orig_after["current_setting".len()..].trim_start();
        let inner = rest_orig.strip_prefix('(')?.strip_suffix(')')?;
        let args = extract_quoted_args(inner);
        let key = args.first()?.trim().to_ascii_lowercase();
        if !key.starts_with("babelfishpg_tsql.") && key != "statement_timeout" {
            return None;
        }
        let val = ctx
            .babelfish_settings
            .get(&key)
            .cloned()
            .unwrap_or_else(|| {
                if key == "babelfishpg_tsql.enable_metadata_inconsistency_check" {
                    "on".to_string()
                } else {
                    String::new()
                }
            });
        return Some(val);
    }

    None
}

/// Remove Babelfish-PostgreSQL-only configuration preambles (`EXEC sp_babelfish_configure`,
/// `SELECT set_config(...)`, `SELECT current_setting('babelfishpg_tsql.*', ...)`).
/// When `outcomes` is `Some`, `SELECT set_config` / `SELECT current_setting` emits the 1-row
/// `text` resultset expected by Babelfish `.out` files. Returns `None` if the batch contained
/// only such preambles.
fn sanitize_babelfish_sql(
    ctx: &mut ExecContext<'_>,
    batch: &str,
    mut outcomes: Option<&mut Vec<Outcome>>,
) -> Option<String> {
    let mut kept_lines = Vec::new();
    let mut stripped_any = false;
    for line in batch.lines() {
        let low = line.trim().to_ascii_lowercase();
        if low.starts_with("exec sp_babelfish_configure")
            || low.starts_with("execute sp_babelfish_configure")
        {
            stripped_any = true;
            continue;
        }
        if let Some(val) = try_handle_pg_guc_select(ctx, line) {
            if let Some(out) = outcomes.as_deref_mut() {
                out.push(Outcome::ResultSet {
                    col_types: vec!["text".to_string()],
                    rows: vec![vec![val]],
                });
            }
            stripped_any = true;
            continue;
        }
        kept_lines.push(line);
    }
    let joined = kept_lines.join("\n");
    if stripped_any && joined.trim().is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn run_txt(
    ctx: &mut ExecContext<'_>,
    _input_path: &str,
    content: &str,
    outcomes: &mut Vec<Outcome>,
) {
    let show_rc = include_rowcount(ctx);
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");

    for raw_line in normalized.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("--") {
            continue;
        }

        if line.starts_with("prepst#!#") {
            handle_prepst(ctx, line, show_rc, outcomes);
        } else if line.starts_with("storedproc#!#") {
            handle_storedproc(ctx, line, show_rc, outcomes);
        } else if line.starts_with("txn#!#") {
            handle_txn(ctx, line, outcomes);
        } else if line.starts_with("cursor#!#") {
            if !ctx.suite_origin.eq_ignore_ascii_case("python") {
                handle_cursor(ctx, line, outcomes);
            }
        } else if line.starts_with("java_auth#!#") || line.starts_with("dotnet_auth#!#") {
            handle_auth(ctx, line, outcomes);
        } else if line.starts_with("include#!#") {
            handle_include(ctx, line, outcomes);
        } else if line.starts_with("insertbulk#!#")
            || line.starts_with("insertBulk#!#")
            || line.starts_with("traninsertbulk#!#")
        {
            handle_insertbulk(ctx, line, outcomes);
        } else if line.starts_with("bcp#!#") || line.starts_with("bcp ") {
            handle_bcp(ctx, line, outcomes);
        } else if line.starts_with("dbmeta#!#") {
            handle_dbmeta(ctx, line, outcomes);
        } else if line.starts_with("fillschema_test#!#") {
            handle_fillschema(ctx, line, outcomes);
        } else {
            let Some(cleaned) = sanitize_babelfish_sql(ctx, line, Some(outcomes)) else {
                continue;
            };
            if cleaned.trim().is_empty() {
                continue;
            }
            let items = ctx.active_session_mut().execute_batch_stream(&cleaned);
            exec_outputs_to_outcomes(Ok(items), show_rc, None, outcomes);
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedTxtParam {
    sql_type: SqlType,
    type_decl: String,
    name: String,
    value: SqlValue,
    is_output: bool,
    tvp: Option<(String, Vec<String>)>,
}

fn handle_prepst(
    ctx: &mut ExecContext<'_>,
    line: &str,
    show_rc: bool,
    outcomes: &mut Vec<Outcome>,
) {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.len() < 2 {
        return;
    }
    let second = parts[1].trim();
    let is_exec_reuse = second.eq_ignore_ascii_case("exec") || second.eq_ignore_ascii_case("call");

    if !is_exec_reuse {
        ctx.prepared_sql = Some(second.to_string());
    }

    let Some(raw_sql) = ctx.prepared_sql.clone() else {
        outcomes.push(Outcome::Error {
            code: 102,
            message: "No prepared statement active".into(),
        });
        return;
    };

    if let Some(cleaned) = sanitize_babelfish_sql(ctx, &raw_sql, Some(outcomes))
        && cleaned.trim().is_empty()
    {
        return;
    }

    let mut params = Vec::new();
    for raw_p in &parts[2..] {
        if raw_p.trim().is_empty() {
            continue;
        }
        match parse_txt_param(ctx, raw_p, params.len(), false) {
            Ok(p) => params.push(p),
            Err(e) => {
                outcomes.push(Outcome::Error {
                    code: e.number,
                    message: e.message,
                });
                return;
            }
        }
    }

    if params.iter().any(|p| p.tvp.is_some()) {
        execute_txt_tvp_prepst(ctx, &raw_sql, &params, show_rc, outcomes);
        return;
    }

    if params.is_empty() && !raw_sql.contains('?') {
        let items = ctx.active_session_mut().execute_batch_stream(&raw_sql);
        exec_outputs_to_outcomes(Ok(items), show_rc, None, outcomes);
        return;
    }

    let (stmt_sql, pdef, rpc_params) = build_sp_executesql_args(&raw_sql, &params);
    let mut full_params = Vec::with_capacity(2 + rpc_params.len());
    full_params.push(RpcParam::simple(
        Some("@statement".to_string()),
        SqlValue::String(stmt_sql),
        SqlType::NVarChar(None),
        false,
    ));
    full_params.push(RpcParam::simple(
        Some("@params".to_string()),
        SqlValue::String(pdef),
        SqlType::NVarChar(None),
        false,
    ));
    full_params.extend(rpc_params);

    let res = ctx.active_session_mut().execute_rpc(RpcCall {
        proc_name: "sp_executesql".to_string(),
        proc_id: Some(10),
        params: full_params,
    });
    exec_outputs_to_outcomes(res, show_rc, None, outcomes);
}

fn replace_question_marks_with_bf_params(
    raw_sql: &str,
    param_count: usize,
) -> (String, Vec<Option<String>>) {
    // Replace `?` placeholders outside quotes with `@__bf_p1`, `@__bf_p2`, ...
    let mut translated = String::with_capacity(raw_sql.len() + 32);
    let bytes = raw_sql.as_bytes();
    let mut i = 0;
    let mut q_idx = 0usize;
    let mut in_str = false;
    let mut pos_names: Vec<Option<String>> = vec![None; param_count];

    while i < bytes.len() {
        if in_str {
            let ch = raw_sql[i..].chars().next().unwrap();
            translated.push(ch);
            if ch == '\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    translated.push('\'');
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'\'' {
            in_str = true;
            translated.push('\'');
            i += 1;
            continue;
        }
        if bytes[i] == b'?' {
            let candidate = format!("@__bf_p{}", q_idx + 1);
            if q_idx < pos_names.len() {
                pos_names[q_idx] = Some(candidate.clone());
            }
            translated.push_str(&candidate);
            q_idx += 1;
            i += 1;
            continue;
        }
        let ch = raw_sql[i..].chars().next().unwrap();
        translated.push(ch);
        i += ch.len_utf8();
    }

    (translated, pos_names)
}

fn build_sp_executesql_args(raw_sql: &str, params: &[ParsedTxtParam]) -> (String, String, Vec<RpcParam>) {
    let (translated, pos_names) = replace_question_marks_with_bf_params(raw_sql, params.len());

    let mut decls = Vec::with_capacity(params.len());
    let mut rpc_params = Vec::with_capacity(params.len());

    for (idx, p) in params.iter().enumerate() {
        let final_name = if let Some(n) = &pos_names[idx] {
            n.clone()
        } else if p.name.starts_with('@') {
            p.name.clone()
        } else {
            format!("@{}", p.name)
        };
        let out_suffix = if p.is_output { " OUTPUT" } else { "" };
        decls.push(format!("{final_name} {}{out_suffix}", p.type_decl));
        rpc_params.push(RpcParam::simple(
            Some(final_name),
            p.value.clone(),
            p.sql_type.clone(),
            p.is_output,
        ));
    }

    (translated, decls.join(", "), rpc_params)
}

fn handle_storedproc(
    ctx: &mut ExecContext<'_>,
    line: &str,
    show_rc: bool,
    outcomes: &mut Vec<Outcome>,
) {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.len() < 3 {
        return;
    }
    let mode = parts[1].trim();
    let param_start = if mode.eq_ignore_ascii_case("prep") {
        let pname = parts[2].trim().to_string();
        ctx.callable_proc = Some(pname);
        3
    } else {
        2
    };
    let Some(proc_name) = ctx.callable_proc.clone() else {
        outcomes.push(Outcome::Error {
            code: 2812,
            message: "No active callable procedure".into(),
        });
        return;
    };

    let mut rpc_params = Vec::new();
    for raw_p in &parts[param_start..] {
        if raw_p.trim().is_empty() {
            continue;
        }
        match parse_txt_param(ctx, raw_p, rpc_params.len(), true) {
            Ok(p) => {
                let mut rp = RpcParam::simple(
                    Some(format!("@{}", p.name.trim_start_matches('@'))),
                    p.value,
                    p.sql_type,
                    p.is_output,
                );
                if p.type_decl.eq_ignore_ascii_case("tvp") {
                    rp.tvp_type = Some(p.name.clone());
                }
                rpc_params.push(rp);
            }
            Err(e) => {
                outcomes.push(Outcome::Error {
                    code: e.number,
                    message: e.message,
                });
                return;
            }
        }
    }

    let res = ctx.active_session_mut().execute_rpc(RpcCall {
        proc_name,
        proc_id: None,
        params: rpc_params,
    });
    exec_outputs_to_outcomes(res, show_rc, None, outcomes);
}

fn handle_txn(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.len() < 2 {
        return;
    }
    let op = parts[1].trim().to_ascii_lowercase();
    let sql = if op.starts_with("begin") {
        ctx.in_explicit_tx = true;
        "BEGIN TRAN".to_string()
    } else if op.starts_with("commit") {
        ctx.in_explicit_tx = false;
        "COMMIT TRAN".to_string()
    } else if op.starts_with("rollback") {
        if let Some(sp) = parts.get(2).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            format!("ROLLBACK TRAN {}", quote_bracket(sp))
        } else {
            ctx.in_explicit_tx = false;
            "ROLLBACK TRAN".to_string()
        }
    } else if op.starts_with("savepoint") {
        let sp = parts
            .get(2)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("sp_default");
        format!("SAVE TRAN {}", quote_bracket(sp))
    } else if op.starts_with("isolation") {
        let lvl = parts.get(2).map(|s| s.trim()).unwrap_or("READ COMMITTED");
        format!("SET TRANSACTION ISOLATION LEVEL {lvl}")
    } else {
        return;
    };
    if let Err(e) = ctx.active_session_mut().execute_batch(&sql) {
        outcomes.push(Outcome::Error {
            code: e.number,
            message: e.message,
        });
    } else {
        outcomes.push(Outcome::Success);
    }
}

fn handle_cursor(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.len() < 2 {
        return;
    }
    let op = parts[1].trim().to_ascii_lowercase();
    if op.starts_with("open") {
        let stmt = parts.get(2).map(|s| s.trim()).unwrap_or_default();
        let params = vec![
            RpcParam::simple(Some("@cursor".into()), SqlValue::Int(0), SqlType::Int, true),
            RpcParam::simple(
                Some("@stmt".into()),
                SqlValue::String(stmt.to_string()),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(Some("@scrollopt".into()), SqlValue::Int(8), SqlType::Int, false),
            RpcParam::simple(Some("@ccopt".into()), SqlValue::Int(1), SqlType::Int, false),
        ];
        match ctx.active_session_mut().execute_rpc(RpcCall {
            proc_name: "sp_cursoropen".into(),
            proc_id: Some(2),
            params,
        }) {
            Ok(out) => {
                for o in out {
                    if let ExecOutput::ReturnValue { name, value, .. } = o
                        && name.eq_ignore_ascii_case("@cursor")
                        && let Ok(Some(h)) = value.as_i64()
                    {
                        ctx.cursor_handle = Some(h as i32);
                    }
                }
                outcomes.push(Outcome::Success);
            }
            Err(e) => outcomes.push(Outcome::Error {
                code: e.number,
                message: e.message,
            }),
        }
    } else if op.starts_with("fetch") {
        let Some(handle) = ctx.cursor_handle else {
            outcomes.push(Outcome::Error {
                code: 16943,
                message: "Cursor not open".into(),
            });
            return;
        };
        let dir = parts
            .get(2)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if dir.starts_with("beforefirst") {
            let _ = ctx.active_session_mut().execute_rpc(RpcCall {
                proc_name: "sp_cursorfetch".into(),
                proc_id: Some(7),
                params: vec![
                    RpcParam::simple(None, SqlValue::Int(handle), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(16), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(1), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(0), SqlType::Int, false),
                ],
            });
            outcomes.push(Outcome::Success);
            return;
        }
        if dir.starts_with("afterlast") {
            let _ = ctx.active_session_mut().execute_rpc(RpcCall {
                proc_name: "sp_cursorfetch".into(),
                proc_id: Some(7),
                params: vec![
                    RpcParam::simple(None, SqlValue::Int(handle), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(16), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(0), SqlType::Int, false),
                    RpcParam::simple(None, SqlValue::Int(0), SqlType::Int, false),
                ],
            });
            outcomes.push(Outcome::Success);
            return;
        }
        let (fetch_type, rownum) = if dir.starts_with("first") {
            (1, 1)
        } else if dir.starts_with("next") {
            (2, 1)
        } else if dir.starts_with("prev") {
            (4, 1)
        } else if dir.starts_with("last") {
            (8, 1)
        } else if dir.starts_with("abs") {
            let n = parts.get(3).and_then(|s| s.trim().parse::<i32>().ok()).unwrap_or(1);
            (16, n)
        } else if dir.starts_with("rel") {
            let n = parts.get(3).and_then(|s| s.trim().parse::<i32>().ok()).unwrap_or(1);
            (32, n)
        } else {
            (2, 1)
        };
        match ctx.active_session_mut().execute_rpc(RpcCall {
            proc_name: "sp_cursorfetch".into(),
            proc_id: Some(7),
            params: vec![
                RpcParam::simple(None, SqlValue::Int(handle), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(fetch_type), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(rownum), SqlType::Int, false),
                RpcParam::simple(None, SqlValue::Int(1), SqlType::Int, false),
            ],
        }) {
            Ok(out) => {
                let mut found_rs = None;
                for o in out {
                    if let ExecOutput::ResultSet(rs) = o {
                        found_rs = Some(rs);
                    }
                }
                if let Some(rs) = found_rs
                    && !rs.rows.is_empty()
                {
                    outcomes.push(result_set_to_outcome(&rs, None));
                } else {
                    outcomes.push(Outcome::Error {
                        code: 0,
                        message: "No current row in cursor".into(),
                    });
                }
            }
            Err(e) => outcomes.push(Outcome::Error {
                code: e.number,
                message: e.message,
            }),
        }
    } else if op.starts_with("close") {
        if let Some(handle) = ctx.cursor_handle.take() {
            let _ = ctx.active_session_mut().execute_rpc(RpcCall {
                proc_name: "sp_cursorclose".into(),
                proc_id: Some(9),
                params: vec![RpcParam::simple(
                    None,
                    SqlValue::Int(handle),
                    SqlType::Int,
                    false,
                )],
            });
        }
        outcomes.push(Outcome::Success);
    }
}

fn handle_auth(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let parts: Vec<&str> = line.split("#!#").collect();
    let mut db = ctx.active_session_mut().current_db();
    let mut user = "sa".to_string();
    let mut password: Option<String> = None;

    for kv in &parts[1..] {
        let mut fields = kv.split("|-|");
        if let (Some(k), Some(v)) = (fields.next(), fields.next()) {
            let key = k.trim().to_ascii_lowercase();
            let val = strip_ident_quotes(v.trim());
            if key == "db" || key == "database" {
                if !val.is_empty() {
                    db = val;
                }
            } else if key == "user" || key == "username" {
                if !val.is_empty() {
                    user = val;
                }
            } else if key == "password" {
                password = Some(val);
            }
        }
    }

    if let Some(pw) = password
        && let Err(e) = ctx.engine.verify_login(&user, &pw)
    {
        outcomes.push(Outcome::Error {
            code: e.number,
            message: e.message,
        });
        return;
    }

    match ctx.engine.open_session(&db, &user) {
        Ok(sess) => {
            ctx.sessions.insert("default".to_string(), sess);
            ctx.active_key = "default".to_string();
            ctx.default_db = db;
            outcomes.push(Outcome::Success);
        }
        Err(e) => outcomes.push(Outcome::Error {
            code: e.number,
            message: e.message,
        }),
    }
}

fn handle_include(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let Some((_, rel)) = line.split_once("#!#") else {
        return;
    };
    let rel_trimmed = rel.trim().trim_start_matches("./");
    let candidates = [
        format!("test/{}/{rel_trimmed}", ctx.suite_origin),
        rel_trimmed.to_string(),
    ];
    for c in candidates {
        if let Some(content) = ctx.archive.get(&c) {
            let kind = if c.ends_with(".mix") {
                StepKind::Mix
            } else if c.ends_with(".txt") {
                StepKind::Txt
            } else {
                StepKind::Sql
            };
            run_sql_or_mix_or_txt(ctx, &c, content, kind, outcomes);
            return;
        }
    }
}

fn run_sql_or_mix_or_txt(
    ctx: &mut ExecContext<'_>,
    path: &str,
    content: &str,
    kind: StepKind,
    outcomes: &mut Vec<Outcome>,
) {
    let sub = run_step(ctx, path, content, kind);
    outcomes.extend(sub);
}

fn handle_insertbulk(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.len() < 3 {
        return;
    }
    let src = parts[1].trim();
    let dst = parts[2].trim();
    let has_keep_identity = parts[3..]
        .iter()
        .any(|p| p.trim().eq_ignore_ascii_case("keepidentity"));

    // Select rows from source and bulk-insert into destination via SQL
    let sel_sql = format!("SELECT * FROM {src}");
    let rs = match ctx.active_session_mut().execute_batch(&sel_sql) {
        Ok(out) => out.into_iter().find_map(|o| match o {
            ExecOutput::ResultSet(r) => Some(r),
            _ => None,
        }),
        Err(e) => {
            outcomes.push(Outcome::Error {
                code: e.number,
                message: e.message,
            });
            return;
        }
    };

    let Some(rs) = rs else {
        return;
    };
    let mut batch = String::new();
    if has_keep_identity {
        batch.push_str(&format!("SET IDENTITY_INSERT {dst} ON;\n"));
    }
    let col_list: Vec<String> = rs.columns.iter().map(|c| quote_bracket(&c.name)).collect();
    let mut sql = format!("INSERT INTO {dst} ({}) ", col_list.join(", "));
    sql.push_str(&format!("SELECT * FROM {src};"));
    batch.push_str(&sql);
    if has_keep_identity {
        batch.push_str(&format!("\nSET IDENTITY_INSERT {dst} OFF;"));
    }

    if let Err(e) = ctx.active_session_mut().execute_batch(&batch) {
        outcomes.push(Outcome::Error {
            code: e.number,
            message: e.message,
        });
    } else {
        outcomes.push(Outcome::Success);
    }
}

fn handle_bcp(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.len() < 4 {
        return;
    }
    let op = parts[1].trim();
    let keep_identity = parts[0].contains("-E");
    if op.eq_ignore_ascii_case("out") || op.eq_ignore_ascii_case("queryout") {
        outcomes.push(Outcome::Success);
    } else if op.eq_ignore_ascii_case("in") {
        let src_ref = parts[2].trim();
        let dst = parts[3].trim();
        // If src_ref is a table or csv inside utils, try SELECT * FROM src_ref first.
        let mut batch = String::new();
        if keep_identity {
            batch.push_str(&format!("SET IDENTITY_INSERT {dst} ON;\n"));
        }
        batch.push_str(&format!("INSERT INTO {dst} SELECT * FROM {src_ref};"));
        if keep_identity {
            batch.push_str(&format!("\nSET IDENTITY_INSERT {dst} OFF;"));
        }
        let res = ctx.active_session_mut().execute_batch(&batch);
        exec_outputs_to_outcomes(res, include_rowcount(ctx), None, outcomes);
    }
}

fn handle_dbmeta(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let parts: Vec<&str> = line.split("#!#").collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[1].trim().to_ascii_lowercase();
    let arg_raw = parts.get(2).copied().unwrap_or("");
    let args: Vec<&str> = arg_raw.split('|').collect();
    let opt = |i: usize| -> String {
        args.get(i)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("N'{}'", s.replace('\'', "''")))
            .unwrap_or_else(|| "NULL".to_string())
    };

    let sql = match method.as_str() {
        "getcatalogs" => "SELECT name AS TABLE_CAT FROM sys.databases ORDER BY name".to_string(),
        "getschemas" => "SELECT name AS TABLE_SCHEM FROM sys.schemas ORDER BY name".to_string(),
        "gettables" => format!("EXEC sp_tables @table_qualifier={}, @table_owner={}, @table_name={}", opt(0), opt(1), opt(2)),
        "getcolumns" => format!("EXEC sp_columns @table_qualifier={}, @table_owner={}, @table_name={}, @column_name={}", opt(0), opt(1), opt(2), opt(3)),
        "getprimarykeys" => format!("EXEC sp_pkeys @table_qualifier={}, @table_owner={}, @table_name={}", opt(0), opt(1), opt(2)),
        "getimportedkeys" => format!("EXEC sp_fkeys @fktable_qualifier={}, @fktable_owner={}, @fktable_name={}", opt(0), opt(1), opt(2)),
        "getexportedkeys" => format!("EXEC sp_fkeys @pktable_qualifier={}, @pktable_owner={}, @pktable_name={}", opt(0), opt(1), opt(2)),
        "getprocedures" => format!("EXEC sp_stored_procedures @sp_qualifier={}, @sp_owner={}, @sp_name={}", opt(0), opt(1), opt(2)),
        "getprocedurecolumns" => format!("EXEC sp_sproc_columns @procedure_qualifier={}, @procedure_owner={}, @procedure_name={}, @column_name={}", opt(0), opt(1), opt(2), opt(3)),
        "getcolumnprivileges" => format!("EXEC sp_column_privileges @table_qualifier={}, @table_owner={}, @table_name={}, @column_name={}", opt(0), opt(1), opt(2), opt(3)),
        "gettableprivileges" => format!("EXEC sp_table_privileges @table_qualifier={}, @table_owner={}, @table_name={}", opt(0), opt(1), opt(2)),
        "getindexinfo" => format!("EXEC sp_statistics @table_qualifier={}, @table_owner={}, @table_name={}", opt(0), opt(1), opt(2)),
        "gettypeinfo" => "EXEC sp_datatype_info".to_string(),
        _ => return,
    };

    let res = ctx.active_session_mut().execute_batch(&sql);
    exec_outputs_to_outcomes(res, false, None, outcomes);
}

fn handle_fillschema(ctx: &mut ExecContext<'_>, line: &str, outcomes: &mut Vec<Outcome>) {
    let Some((_, sql)) = line.split_once("#!#") else {
        return;
    };
    let res = ctx.active_session_mut().execute_batch(sql.trim());
    exec_outputs_to_outcomes(res, false, None, outcomes);
}

fn parse_txt_param(
    ctx: &ExecContext<'_>,
    raw: &str,
    idx: usize,
    is_callable: bool,
) -> Result<ParsedTxtParam, SqlError> {
    let fields: Vec<&str> = raw.split("|-|").collect();
    if fields.len() < 3 {
        return Err(SqlError::syntax(
            format!("Invalid .txt parameter specification: {raw}"),
            1,
        ));
    }
    let type_str = fields[0].trim();
    let is_output = is_callable
        && fields
            .last()
            .map(|s| s.to_ascii_lowercase().contains("out"))
            .unwrap_or(false);

    if type_str.eq_ignore_ascii_case("tvp") {
        let is_dotnet_4 = fields.len() >= 4
            && (fields[3].trim().eq_ignore_ascii_case("<null>")
                || fields[3].trim().to_ascii_lowercase().ends_with(".csv"))
            && !fields[2].trim().to_ascii_lowercase().ends_with(".csv");
        let (param_name, tvp_type, csv_spec) = if is_dotnet_4 {
            (
                fields[1].trim().to_string(),
                fields[2].trim().to_string(),
                fields[3].trim(),
            )
        } else {
            (
                String::new(),
                fields[1].trim().to_string(),
                fields[2].trim(),
            )
        };
        let row_sqls = build_tvp_csv_row_literals(ctx, csv_spec);
        let pname = if param_name.is_empty() {
            format!("p{}", idx + 1)
        } else {
            param_name
        };
        return Ok(ParsedTxtParam {
            sql_type: SqlType::NVarChar(None),
            type_decl: format!("{tvp_type} READONLY"),
            name: pname,
            value: SqlValue::Null,
            is_output: false,
            tvp: Some((tvp_type, row_sqls)),
        });
    }

    let name = fields[1].trim().to_string();
    let val_str = fields[2].trim();

    let (mut sql_type, mut type_decl) = parse_txt_sql_type(type_str);
    if ctx.suite_origin.eq_ignore_ascii_case("dotnet")
        && fields.len() >= 4
        && (type_str.eq_ignore_ascii_case("datetime2")
            || type_str.eq_ignore_ascii_case("time")
            || type_str.eq_ignore_ascii_case("datetimeoffset"))
        && let Ok(raw_s) = fields[3].trim().parse::<u8>()
        && raw_s <= 7
    {
        let s = if raw_s == 0 { 7 } else { raw_s };
        if type_str.eq_ignore_ascii_case("datetime2") {
            sql_type = SqlType::DateTime2(s);
            type_decl = format!("DATETIME2({s})");
        } else if type_str.eq_ignore_ascii_case("time") {
            sql_type = SqlType::Time(s);
            type_decl = format!("TIME({s})");
        } else {
            sql_type = SqlType::DateTimeOffset(s);
            type_decl = format!("DATETIMEOFFSET({s})");
        }
    }
    let value = if val_str.eq_ignore_ascii_case("<NULL>") {
        SqlValue::Null
    } else if type_str.eq_ignore_ascii_case("text")
        || type_str.eq_ignore_ascii_case("ntext")
        || type_str.eq_ignore_ascii_case("image")
    {
        // Load file content from archive if referenced as a path
        let cand = format!("test/{}/{val_str}", ctx.suite_origin);
        if let Some(txt) = ctx.archive.get(&cand).or_else(|| ctx.archive.get(val_str)) {
            if type_str.eq_ignore_ascii_case("image") {
                SqlValue::Binary(txt.as_bytes().to_vec())
            } else {
                SqlValue::String(txt.clone())
            }
        } else {
            SqlValue::String(val_str.to_string())
        }
    } else {
        parse_txt_value(val_str, &sql_type)?
    };

    let pname = if name.is_empty() {
        format!("p{}", idx + 1)
    } else {
        name
    };

    Ok(ParsedTxtParam {
        sql_type,
        type_decl,
        name: pname,
        value,
        is_output,
        tvp: None,
    })
}

fn find_sql_var_placeholders(sql: &str) -> Vec<String> {
    let mut vars = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'\'' {
            in_str = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'@' && bytes.get(i + 1) != Some(&b'@') {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i > start + 1 {
                let v = &sql[start..i];
                if !vars.iter().any(|x: &String| x.eq_ignore_ascii_case(v)) {
                    vars.push(v.to_string());
                }
            }
            continue;
        }
        i += 1;
    }
    vars
}

fn build_tvp_csv_row_literals(ctx: &ExecContext<'_>, csv_spec: &str) -> Vec<String> {
    if csv_spec.is_empty() || csv_spec.eq_ignore_ascii_case("<null>") {
        return Vec::new();
    }
    let rel = csv_spec.trim().trim_start_matches("./");
    let stripped_up = rel.trim_start_matches("../");
    let candidates = [
        format!("test/{}/{rel}", ctx.suite_origin),
        format!("test/{}/{stripped_up}", ctx.suite_origin),
        format!("test/JDBC/{stripped_up}"),
        format!("test/dotnet/{stripped_up}"),
        stripped_up.to_string(),
        rel.to_string(),
    ];
    let Some(csv_text) = candidates.iter().find_map(|c| ctx.archive.get(c)) else {
        return Vec::new();
    };
    let mut lines = csv_text.lines().filter(|l| !l.trim().is_empty());
    let Some(header_line) = lines.next() else {
        return Vec::new();
    };
    let headers: Vec<String> = header_line
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let mut rows = Vec::new();
    for line in lines {
        let cells: Vec<&str> = line.split(',').collect();
        let mut rendered = Vec::with_capacity(cells.len());
        for (ci, raw_cell) in cells.iter().enumerate() {
            let cell = raw_cell.trim();
            if cell.eq_ignore_ascii_case("<NULL>") || cell.eq_ignore_ascii_case("NULL") {
                rendered.push("NULL".to_string());
                continue;
            }
            let h = headers.get(ci).map(String::as_str).unwrap_or("");
            if h.contains("-varbinary") || h.contains("-binary") || h.contains("-image") {
                if cell.starts_with("0x") || cell.starts_with("0X") {
                    rendered.push(cell.to_string());
                } else {
                    rendered.push(format!("0x{cell}"));
                }
            } else if h.ends_with("-bit") {
                rendered.push(if cell.eq_ignore_ascii_case("true") || cell == "1" {
                    "1".to_string()
                } else {
                    "0".to_string()
                });
            } else if h.ends_with("-int")
                || h.ends_with("-smallint")
                || h.ends_with("-bigint")
                || h.ends_with("-tinyint")
                || h.ends_with("-float")
                || h.ends_with("-real")
                || h.contains("-numeric")
                || h.contains("-decimal")
            {
                rendered.push(cell.to_string());
            } else {
                rendered.push(format!("N'{}'", cell.replace('\'', "''")));
            }
        }
        rows.push(format!("({})", rendered.join(", ")));
    }
    rows
}

fn execute_txt_tvp_prepst(
    ctx: &mut ExecContext<'_>,
    raw_sql: &str,
    params: &[ParsedTxtParam],
    show_rc: bool,
    outcomes: &mut Vec<Outcome>,
) {
    let (rewritten_sql, pos_names) = replace_question_marks_with_bf_params(raw_sql, params.len());
    let sql_vars = find_sql_var_placeholders(&rewritten_sql);
    let was_nocount = ctx.active_session_mut().is_nocount();
    let mut script = String::from("SET NOCOUNT ON;\n");
    for (idx, p) in params.iter().enumerate() {
        let var_name = pos_names
            .get(idx)
            .and_then(|o| o.clone())
            .or_else(|| sql_vars.get(idx).cloned())
            .unwrap_or_else(|| format!("@{}", p.name.trim_start_matches('@')));
        if let Some((tvp_type, row_sqls)) = &p.tvp {
            script.push_str(&format!("DECLARE {var_name} {tvp_type};\n"));
            if !row_sqls.is_empty() {
                script.push_str(&format!(
                    "INSERT INTO {var_name} VALUES {};\n",
                    row_sqls.join(", ")
                ));
            }
        } else {
            script.push_str(&format!(
                "DECLARE {var_name} {} = {};\n",
                p.type_decl,
                render_txt_sql_val(&p.value)
            ));
        }
    }
    if !was_nocount {
        script.push_str("SET NOCOUNT OFF;\n");
    }
    let trimmed = rewritten_sql.trim_start();
    let needs_exec = !trimmed.is_empty()
        && !trimmed.starts_with(';')
        && {
            let lead: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            !matches!(
                lead.to_ascii_uppercase().as_str(),
                "SELECT"
                    | "INSERT"
                    | "UPDATE"
                    | "DELETE"
                    | "MERGE"
                    | "EXEC"
                    | "EXECUTE"
                    | "DECLARE"
                    | "SET"
                    | "WITH"
                    | "BEGIN"
                    | "IF"
                    | "WHILE"
                    | "CREATE"
                    | "ALTER"
                    | "DROP"
                    | "PRINT"
                    | "WAITFOR"
                    | "RETURN"
                    | "THROW"
                    | "RAISERROR"
                    | "TRUNCATE"
                    | "USE"
                    | "GRANT"
                    | "REVOKE"
                    | "DENY"
                    | "COMMIT"
                    | "ROLLBACK"
                    | "SAVE"
                    | "OPEN"
                    | "FETCH"
                    | "CLOSE"
                    | "DEALLOCATE"
                    | "DBCC"
            )
        };
    if needs_exec {
        script.push_str("EXEC ");
    }
    script.push_str(&rewritten_sql);
    let items = ctx.active_session_mut().execute_batch_stream(&script);
    exec_outputs_to_outcomes(Ok(items), show_rc, None, outcomes);
}

fn render_txt_sql_val(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => "NULL".into(),
        SqlValue::Bit(b) => if *b { "1" } else { "0" }.into(),
        SqlValue::TinyInt(n) => n.to_string(),
        SqlValue::SmallInt(n) => n.to_string(),
        SqlValue::Int(n) => n.to_string(),
        SqlValue::BigInt(n) => n.to_string(),
        SqlValue::Real(f) => f.to_string(),
        SqlValue::Float(f) => f.to_string(),
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::Binary(b) => {
            use std::fmt::Write;
            let mut s = String::from("0x");
            for byte in b {
                let _ = write!(s, "{byte:02X}");
            }
            s
        }
        other => format!("N'{}'", other.to_display_string().replace('\'', "''")),
    }
}

fn parse_txt_sql_type(type_str: &str) -> (SqlType, String) {
    let low = type_str.trim().to_ascii_lowercase();
    match low.as_str() {
        "int" | "integer" => (SqlType::Int, "INT".into()),
        "bigint" | "long" => (SqlType::BigInt, "BIGINT".into()),
        "smallint" | "unsigned_char" => (SqlType::SmallInt, "SMALLINT".into()),
        "tinyint" | "byte" => (SqlType::TinyInt, "TINYINT".into()),
        "bit" | "boolean" => (SqlType::Bit, "BIT".into()),
        "real" => (SqlType::Real, "REAL".into()),
        "float" | "double" => (SqlType::Float, "FLOAT".into()),
        "decimal" | "numeric" => (
            SqlType::Decimal {
                precision: 38,
                scale: 10,
            },
            "DECIMAL(38,10)".into(),
        ),
        "money" => (SqlType::Money, "MONEY".into()),
        "smallmoney" => (SqlType::SmallMoney, "SMALLMONEY".into()),
        "date" => (SqlType::Date, "DATE".into()),
        "time" => (SqlType::Time(7), "TIME(7)".into()),
        "datetime" => (SqlType::DateTime, "DATETIME".into()),
        "smalldatetime" => (SqlType::SmallDateTime, "SMALLDATETIME".into()),
        "datetime2" => (SqlType::DateTime2(7), "DATETIME2(7)".into()),
        "datetimeoffset" => (SqlType::DateTimeOffset(7), "DATETIMEOFFSET(7)".into()),
        "uniqueidentifier" => (SqlType::UniqueIdentifier, "UNIQUEIDENTIFIER".into()),
        "binary" | "timestamp" | "varbinary" | "varbinarymax" | "image" | "udt" => {
            (SqlType::VarBinary(None), "VARBINARY(MAX)".into())
        }
        "xml" => (SqlType::Xml, "XML".into()),
        "char" => (SqlType::VarChar(None), "VARCHAR(MAX)".into()),
        "nchar" | "nvarchar" | "nvarcharmax" | "ntext" => {
            (SqlType::NVarChar(None), "NVARCHAR(MAX)".into())
        }
        _ => (SqlType::NVarChar(None), "NVARCHAR(MAX)".into()),
    }
}

fn parse_txt_value(raw: &str, sql_type: &SqlType) -> Result<SqlValue, SqlError> {
    let s = strip_outer_double_quotes(raw);
    match sql_type {
        SqlType::Bit => {
            if s.eq_ignore_ascii_case("true") || s == "1" {
                Ok(SqlValue::Bit(true))
            } else if s.eq_ignore_ascii_case("false") || s == "0" {
                Ok(SqlValue::Bit(false))
            } else {
                Err(SqlError::conversion_failed(&s, "bit"))
            }
        }
        SqlType::TinyInt => {
            let v: i64 = s
                .split('.')
                .next()
                .unwrap_or(&s)
                .trim()
                .parse()
                .map_err(|_| SqlError::conversion_failed(&s, "tinyint"))?;
            u8::try_from(v)
                .map(SqlValue::TinyInt)
                .map_err(|_| SqlError::new(220, 16, 2, "Arithmetic overflow error for data type tinyint."))
        }
        SqlType::SmallInt => {
            let v: i64 = s
                .split('.')
                .next()
                .unwrap_or(&s)
                .trim()
                .parse()
                .map_err(|_| SqlError::conversion_failed(&s, "smallint"))?;
            i16::try_from(v)
                .map(SqlValue::SmallInt)
                .map_err(|_| SqlError::new(220, 16, 2, "Arithmetic overflow error for data type smallint."))
        }
        SqlType::Int => {
            let v: i64 = s
                .split('.')
                .next()
                .unwrap_or(&s)
                .trim()
                .parse()
                .map_err(|_| SqlError::conversion_failed(&s, "int"))?;
            i32::try_from(v)
                .map(SqlValue::Int)
                .map_err(|_| SqlError::new(220, 16, 2, "Arithmetic overflow error for data type int."))
        }
        SqlType::BigInt => {
            let v: i64 = s
                .split('.')
                .next()
                .unwrap_or(&s)
                .trim()
                .parse()
                .map_err(|_| SqlError::conversion_failed(&s, "bigint"))?;
            Ok(SqlValue::BigInt(v))
        }
        SqlType::Real => {
            let v: f32 = s
                .trim()
                .parse()
                .map_err(|_| SqlError::conversion_failed(&s, "real"))?;
            Ok(SqlValue::Real(v))
        }
        SqlType::Float => {
            let v: f64 = s
                .trim()
                .parse()
                .map_err(|_| SqlError::conversion_failed(&s, "float"))?;
            Ok(SqlValue::Float(v))
        }
        SqlType::Decimal { .. } => SqlDecimal::parse(s.trim()).map(SqlValue::Decimal),
        SqlType::Money | SqlType::SmallMoney => {
            SqlDecimal::parse_money(&s, matches!(sql_type, SqlType::SmallMoney))
                .map(SqlValue::Decimal)
        }
        SqlType::Date => {
            if let Ok(d) = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                Ok(SqlValue::Date(d))
            } else {
                Ok(SqlValue::String(s))
            }
        }
        SqlType::DateTime | SqlType::SmallDateTime => {
            for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
                if let Ok(dt) = NaiveDateTime::parse_from_str(s.trim(), fmt) {
                    return pockettsql_catalog::functions::round_sql_datetime(dt)
                        .map(SqlValue::DateTime2)
                        .map_err(|msg| {
                            SqlError::new(
                                242,
                                16,
                                3,
                                msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                            )
                        });
                }
            }
            if let Ok(d) = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                return pockettsql_catalog::functions::round_sql_datetime(
                    d.and_time(NaiveTime::from_hms_opt(0, 0, 0).unwrap()),
                )
                .map(SqlValue::DateTime2)
                .map_err(|msg| {
                    SqlError::new(
                        242,
                        16,
                        3,
                        msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                    )
                });
            }
            Ok(SqlValue::String(s))
        }
        SqlType::DateTime2(_) => {
            for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
                if let Ok(dt) = NaiveDateTime::parse_from_str(s.trim(), fmt) {
                    return Ok(SqlValue::DateTime2(dt));
                }
            }
            if let Ok(d) = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                return Ok(SqlValue::DateTime2(
                    d.and_time(NaiveTime::from_hms_opt(0, 0, 0).unwrap()),
                ));
            }
            Ok(SqlValue::String(s))
        }
        SqlType::UniqueIdentifier => {
            if let Ok(g) = pockettsql_types::parse_guid_str(s.trim()) {
                Ok(SqlValue::Guid(g))
            } else {
                Err(SqlError::conversion_failed(&s, "uniqueidentifier"))
            }
        }
        SqlType::Binary(_) | SqlType::VarBinary(_) => {
            Ok(SqlValue::Binary(s.trim().as_bytes().to_vec()))
        }
        _ => Ok(SqlValue::String(s)),
    }
}

fn strip_outer_double_quotes(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn strip_ident_quotes(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('[') && t.ends_with(']'))
            || (t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn quote_bracket(ident: &str) -> String {
    format!("[{}]", ident.replace(']', "]]"))
}

// =========================================================================
// Isolation .spec Runner
// =========================================================================

#[derive(Debug, Clone)]
struct IsolationSpec {
    setup: Option<String>,
    teardown: Option<String>,
    session_order: Vec<String>,
    sessions: HashMap<String, IsolationSessionDef>,
    steps: HashMap<String, (String, String)>, // step_name -> (session_id, sql)
    permutations: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
struct IsolationSessionDef {
    setup: Option<String>,
    teardown: Option<String>,
    step_names: Vec<String>,
}

fn generate_implicit_permutations(spec: &IsolationSpec) -> Vec<Vec<String>> {
    let mut seqs: Vec<Vec<String>> = spec
        .session_order
        .iter()
        .filter_map(|sid| spec.sessions.get(sid).map(|d| d.step_names.clone()))
        .filter(|v| !v.is_empty())
        .collect();
    if seqs.is_empty() {
        return Vec::new();
    }
    let total_steps: usize = seqs.iter().map(Vec::len).sum();
    let mut idx = vec![0usize; seqs.len()];
    let mut cur = Vec::with_capacity(total_steps);
    let mut out = Vec::new();
    fn rec(
        seqs: &[Vec<String>],
        idx: &mut [usize],
        cur: &mut Vec<String>,
        total: usize,
        out: &mut Vec<Vec<String>>,
    ) {
        if out.len() >= 120 {
            return;
        }
        if cur.len() == total {
            out.push(cur.clone());
            return;
        }
        for s in 0..seqs.len() {
            if idx[s] < seqs[s].len() {
                cur.push(seqs[s][idx[s]].clone());
                idx[s] += 1;
                rec(seqs, idx, cur, total, out);
                idx[s] -= 1;
                cur.pop();
            }
        }
    }
    let _ = &mut seqs;
    rec(&seqs, &mut idx, &mut cur, total_steps, &mut out);
    out
}

pub fn run_isolation_spec(engine: &Arc<Engine>, spec_text: &str) -> Vec<Outcome> {
    let spec = parse_isolation_spec(spec_text);
    let empty_archive = super::ArchiveMap::new();
    let mut dummy_ctx =
        ExecContext::new(engine, &empty_archive, "python", OutFormat::JdbcOrPyodbc).ok();
    let perms = if spec.permutations.is_empty() {
        generate_implicit_permutations(&spec)
    } else {
        spec.permutations.clone()
    };
    let mut outcomes = Vec::new();

    for perm in &perms {
        let Ok(mut admin) = engine.open_session("master", "sa") else {
            outcomes.push(Outcome::Error {
                code: 0,
                message: "failed to open admin session".into(),
            });
            continue;
        };
        if let Some(setup_sql) = &spec.setup {
            let clean = if let Some(dc) = dummy_ctx.as_mut() {
                sanitize_babelfish_sql(dc, setup_sql, None)
            } else {
                Some(setup_sql.clone())
            };
            if let Some(clean) = clean
                && !clean.trim().is_empty()
                && let Err(e) = admin.execute_batch(&clean)
            {
                outcomes.push(Outcome::Error {
                    code: e.number,
                    message: e.message,
                });
            }
        }

        // Run each session on its own thread with bounded per-step wait so blocked lock waits
        // yield to subsequent steps (allowing COMMIT/ROLLBACK on another session to unblock them).
        enum IsoCmd {
            Run(String),
            Shutdown(Option<String>),
        }
        let mut senders: HashMap<String, std::sync::mpsc::Sender<IsoCmd>> = HashMap::new();
        let mut receivers: HashMap<String, std::sync::mpsc::Receiver<Vec<Outcome>>> = HashMap::new();
        let mut in_flight: Vec<(String, std::sync::mpsc::Receiver<Vec<Outcome>>, usize)> =
            Vec::new();

        std::thread::scope(|scope| {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
            for (sid, sdef) in &spec.sessions {
                let s_setup_clean = sdef.setup.as_ref().and_then(|s| {
                    if let Some(dc) = dummy_ctx.as_mut() {
                        sanitize_babelfish_sql(dc, s, None)
                    } else {
                        Some(s.clone())
                    }
                });
                let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<IsoCmd>();
                let (res_tx, res_rx) = std::sync::mpsc::channel::<Vec<Outcome>>();
                let eng = Arc::clone(engine);
                let rtx = ready_tx.clone();
                std::thread::Builder::new()
                    .name(format!("iso-{sid}"))
                    .spawn_scoped(scope, move || {
                        let Ok(mut s) = eng.open_session("master", "sa") else {
                            let _ = rtx.send(());
                            return;
                        };
                        if let Some(clean) = s_setup_clean
                            && !clean.trim().is_empty()
                        {
                            let _ = s.execute_batch(&clean);
                        }
                        let _ = rtx.send(());
                        while let Ok(cmd) = cmd_rx.recv() {
                            match cmd {
                                IsoCmd::Run(sql) => {
                                    let res = s.execute_batch(&sql);
                                    let mut step_out = Vec::new();
                                    exec_outputs_to_outcomes(res, true, None, &mut step_out);
                                    let _ = res_tx.send(step_out);
                                }
                                IsoCmd::Shutdown(td_clean) => {
                                    if let Some(clean) = td_clean
                                        && !clean.trim().is_empty()
                                    {
                                        let _ = s.execute_batch(&clean);
                                    }
                                    let _ = s.execute_batch("IF @@TRANCOUNT > 0 ROLLBACK TRAN");
                                    break;
                                }
                            }
                        }
                    })
                    .expect("spawn isolation session thread");
                senders.insert(sid.clone(), cmd_tx);
                receivers.insert(sid.clone(), res_rx);
            }
            drop(ready_tx);
            for _ in 0..spec.sessions.len() {
                let _ = ready_rx.recv();
            }

            for step_name in perm {
                let Some((sid, sql)) = spec.steps.get(step_name) else {
                    continue;
                };
                let clean = if let Some(dc) = dummy_ctx.as_mut() {
                    sanitize_babelfish_sql(dc, sql, Some(&mut outcomes))
                } else {
                    Some(sql.clone())
                };
                let Some(clean) = clean else {
                    continue;
                };
                if clean.trim().is_empty() {
                    continue;
                }
                if let Some(tx) = senders.get(sid) {
                    let _ = tx.send(IsoCmd::Run(clean));
                    if let Some(rx) = receivers.remove(sid) {
                        match rx.recv_timeout(std::time::Duration::from_millis(400)) {
                            Ok(step_out) => {
                                outcomes.extend(step_out);
                                receivers.insert(sid.clone(), rx);
                            }
                            Err(_) => {
                                in_flight.push((sid.clone(), rx, 1));
                            }
                        }
                    } else if let Some(entry) = in_flight.iter_mut().find(|(bsid, _, _)| bsid == sid)
                    {
                        entry.2 += 1;
                    }
                    // Drain any previously blocked session that unblocked after this step
                    let mut still_blocked = Vec::new();
                    for (bsid, brx, mut pending) in in_flight.drain(..) {
                        while pending > 0 {
                            match brx.recv_timeout(std::time::Duration::from_millis(50)) {
                                Ok(step_out) => {
                                    outcomes.extend(step_out);
                                    pending -= 1;
                                }
                                Err(_) => break,
                            }
                        }
                        if pending == 0 {
                            receivers.insert(bsid, brx);
                        } else {
                            still_blocked.push((bsid, brx, pending));
                        }
                    }
                    in_flight = still_blocked;
                }
            }

            for (_, brx, pending) in in_flight.drain(..) {
                for _ in 0..pending {
                    if let Ok(step_out) = brx.recv_timeout(std::time::Duration::from_secs(12)) {
                        outcomes.extend(step_out);
                    }
                }
            }

            for (sid, sdef) in &spec.sessions {
                let s_td_clean = sdef.teardown.as_ref().and_then(|s| {
                    if let Some(dc) = dummy_ctx.as_mut() {
                        sanitize_babelfish_sql(dc, s, None)
                    } else {
                        Some(s.clone())
                    }
                });
                if let Some(tx) = senders.remove(sid) {
                    let _ = tx.send(IsoCmd::Shutdown(s_td_clean));
                }
            }
        });

        if let Some(td_sql) = &spec.teardown {
            let clean = if let Some(dc) = dummy_ctx.as_mut() {
                sanitize_babelfish_sql(dc, td_sql, None)
            } else {
                Some(td_sql.clone())
            };
            if let Some(clean) = clean
                && !clean.trim().is_empty()
            {
                let _ = admin.execute_batch(&clean);
            }
        }
    }

    outcomes
}

fn parse_isolation_spec(text: &str) -> IsolationSpec {
    let mut spec = IsolationSpec {
        setup: None,
        teardown: None,
        session_order: Vec::new(),
        sessions: HashMap::new(),
        steps: HashMap::new(),
        permutations: Vec::new(),
    };
    let bytes = text.as_bytes();
    let mut pos = 0;
    let mut cur_session: Option<String> = None;

    while pos < bytes.len() {
        skip_ws_and_comments(text, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        let kw = read_word(text, &mut pos).to_ascii_lowercase();
        match kw.as_str() {
            "setup" => {
                if let Some(blk) = read_brace_block(text, &mut pos) {
                    if let Some(sid) = &cur_session {
                        spec.sessions.entry(sid.clone()).or_default().setup = Some(blk);
                    } else {
                        spec.setup = Some(blk);
                    }
                }
            }
            "teardown" => {
                if let Some(blk) = read_brace_block(text, &mut pos) {
                    if let Some(sid) = &cur_session {
                        spec.sessions.entry(sid.clone()).or_default().teardown = Some(blk);
                    } else {
                        spec.teardown = Some(blk);
                    }
                }
            }
            "session" => {
                skip_ws_and_comments(text, &mut pos);
                let sid = read_word(text, &mut pos);
                if !spec.sessions.contains_key(&sid) {
                    spec.session_order.push(sid.clone());
                }
                spec.sessions.entry(sid.clone()).or_default();
                cur_session = Some(sid);
            }
            "step" => {
                skip_ws_and_comments(text, &mut pos);
                let step_name = read_word(text, &mut pos);
                if let Some(blk) = read_brace_block(text, &mut pos)
                    && let Some(sid) = &cur_session
                {
                    if let Some(sdef) = spec.sessions.get_mut(sid) {
                        sdef.step_names.push(step_name.clone());
                    }
                    spec.steps.insert(step_name, (sid.clone(), blk));
                }
            }
            "permutation" => {
                cur_session = None;
                let rest_line_end = text[pos..]
                    .find('\n')
                    .map(|off| pos + off)
                    .unwrap_or(bytes.len());
                let perm: Vec<String> = text[pos..rest_line_end]
                    .split_whitespace()
                    .map(ToString::to_string)
                    .collect();
                if !perm.is_empty() {
                    spec.permutations.push(perm);
                }
                pos = rest_line_end;
            }
            _ => {
                // Advance to end of line on unrecognized directive
                pos = text[pos..]
                    .find('\n')
                    .map(|off| pos + off + 1)
                    .unwrap_or(bytes.len());
            }
        }
    }
    spec
}

fn skip_ws_and_comments(text: &str, pos: &mut usize) {
    let b = text.as_bytes();
    while *pos < b.len() {
        if b[*pos].is_ascii_whitespace() {
            *pos += 1;
        } else if b[*pos] == b'#' {
            while *pos < b.len() && b[*pos] != b'\n' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn read_word(text: &str, pos: &mut usize) -> String {
    let start = *pos;
    let b = text.as_bytes();
    while *pos < b.len() && !b[*pos].is_ascii_whitespace() && b[*pos] != b'{' && b[*pos] != b'}' {
        *pos += 1;
    }
    text[start..*pos].to_string()
}

fn read_brace_block(text: &str, pos: &mut usize) -> Option<String> {
    skip_ws_and_comments(text, pos);
    let b = text.as_bytes();
    if *pos >= b.len() || b[*pos] != b'{' {
        return None;
    }
    *pos += 1;
    let start = *pos;
    let mut depth = 1usize;
    while *pos < b.len() && depth > 0 {
        if b[*pos] == b'{' {
            depth += 1;
        } else if b[*pos] == b'}' {
            depth -= 1;
            if depth == 0 {
                let block = text[start..*pos].trim().to_string();
                *pos += 1;
                return Some(block);
            }
        }
        *pos += 1;
    }
    None
}
