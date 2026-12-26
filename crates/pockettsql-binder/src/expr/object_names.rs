//! `OBJECT_ID`, `OBJECT_NAME`, `OBJECT_SCHEMA_NAME` and `OBJECTPROPERTY`.
use super::*;

/// The text of an argument that is known before the query runs.
fn known_text(arg: &Expr, ctx: &mut BindContext<'_>) -> Option<String> {
    match arg {
        Expr::String { value, .. } => Some(value.clone()),
        Expr::Var(name) => {
            // The next value of the variable can name another database.
            ctx.has_volatile_sysvar = true;
            ctx.resolve_var(name).ok().map(|(_, value)| value.to_display_string())
        }
        _ => None,
    }
}

/// The storage prefix of another database, or `None` when `database` is the
/// current one or does not exist.
fn other_database(database: &str, ctx: &mut BindContext<'_>) -> Option<String> {
    if database.same_name(&ctx.vars.current_database()) {
        return None;
    }
    // It can be created or dropped before the statement runs again.
    ctx.has_volatile_sysvar = true;
    let alias = ctx.vars.attach_external_db(database).ok().flatten()?;
    (alias != "main").then(|| format!("{}.", sqlite_ident(&alias)))
}

/// Look up a type by its name. `value` reads the row `v` of sys.types. A name
/// without a schema is a system type or a type of the default schema.
fn find_type(name: &str, value: &str, ctx: &mut BindContext<'_>) -> String {
    ctx.mark_storage_statement();
    let default_schema = ctx.push_param(SqlValue::String(ctx.vars.user_schema().0.to_owned()));
    format!("(WITH __pql_type_arg AS MATERIALIZED (SELECT ({name}) AS raw_name),
        __pql_type_parts AS MATERIALIZED (
            SELECT tsql_parsename(raw_name, 1) AS obj, tsql_parsename(raw_name, 2) AS sch,
                   tsql_parsename(raw_name, 3) AS db FROM __pql_type_arg)
        SELECT {value} FROM __pql_type_parts a
          JOIN __view_sys_types v ON v.name = a.obj COLLATE SQL_Latin1_General_CP1_CI_AS
          JOIN __sys_schemas s ON s.schema_id = v.schema_id
         WHERE a.db IS NULL AND (s.name = a.sch COLLATE SQL_Latin1_General_CP1_CI_AS OR a.sch IS NULL
           AND (v.schema_id = 4 OR s.name = ?{default_schema} COLLATE SQL_Latin1_General_CP1_CI_AS))
         ORDER BY v.schema_id <> 4 LIMIT 1)")
}

/// `TYPE_ID(name)`
pub(super) fn type_id(name: &str, ctx: &mut BindContext<'_>) -> BoundExpr {
    BoundExpr { sql: find_type(name, "v.user_type_id", ctx), sql_type: SqlType::Int, nullable: true }
}

/// `TYPE_NAME(id)`
pub(super) fn type_name(id: &str, ctx: &mut BindContext<'_>) -> BoundExpr {
    ctx.mark_storage_statement();
    let sql = format!("(WITH __pql_type_arg AS MATERIALIZED (SELECT ({id}) AS id)
        SELECT COALESCE(tsql_type_name(a.id),
            (SELECT v.name FROM __sys_alias_types v WHERE v.user_type_id = a.id),
            (SELECT v.name FROM __sys_table_types v WHERE v.type_table_object_id = a.id)) FROM __pql_type_arg a)");
    BoundExpr { sql, sql_type: SqlType::NVarChar(Some(128)), nullable: true }
}

/// `TYPEPROPERTY(name, property)`
pub(super) fn type_property(name: &str, property: &str, ctx: &mut BindContext<'_>) -> BoundExpr {
    let value = format!("CASE UPPER(RTRIM({property}))
        WHEN 'PRECISION' THEN CASE WHEN v.precision > 0 THEN v.precision
            WHEN v.system_type_id IN (34, 35) THEN 2147483647 WHEN v.system_type_id = 99 THEN 1073741823
            WHEN v.system_type_id IN (98, 243) THEN 0
            WHEN v.system_type_id IN (231, 239) AND v.max_length > 0 THEN v.max_length / 2 ELSE v.max_length END
        WHEN 'SCALE' THEN CASE WHEN v.system_type_id IN (40, 41, 42, 43, 48, 52, 56, 58, 60, 61, 106, 108, 122, 127) THEN v.scale END
        WHEN 'ALLOWSNULL' THEN v.is_nullable
        WHEN 'USESANSITRIM' THEN CASE WHEN v.system_type_id IN (98, 165, 167, 173, 175) THEN 1 END
        WHEN 'OWNERID' THEN CASE WHEN v.schema_id = 4 THEN 4 ELSE 1 END END");
    BoundExpr { sql: find_type(name, &value, ctx), sql_type: SqlType::Int, nullable: true }
}

/// `OBJECT_ID(name [, type])`
pub(super) fn object_id(
    name: &Expr, kind: Option<&Expr>, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    Ok(find_object(name, kind, ctx, scope)?.0)
}

/// The id of an object, and the prefix of the tables in its catalog.
fn find_object(
    name: &Expr, kind: Option<&Expr>, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<(BoundExpr, String), SqlError> {
    ctx.mark_storage_statement();
    let database: Option<String> = match known_text(name, ctx) {
        Some(text) if text.matches('.').count() >= 2 => ctx.conn
            .query_row("SELECT tsql_parsename(?1, 3)", [&text], |r| r.get(0))
            .map_err(|e| SqlError::internal(e.to_string()))?,
        _ => None,
    };
    let other = database.and_then(|database| Some((other_database(&database, ctx)?, database)));
    let name = lower_expr(name, ctx, scope)?;
    name.sql_type.validate_assignment_pair(&SqlType::NVarChar(Some(128)))?;
    let name = name.sql;
    let kind = match kind {
        Some(kind) => lower_expr(kind, ctx, scope)?.sql,
        None => "NULL".to_owned(),
    };
    let default_schema = ctx.push_param(SqlValue::String(ctx.vars.user_schema().0.to_owned()));
    let (at, in_database) = match other {
        Some((prefix, database)) => {
            let database = ctx.push_param(SqlValue::String(database));
            (prefix, format!("db = ?{database} COLLATE SQL_Latin1_General_CP1_CI_AS"))
        }
        None => (String::new(), "(db IS NULL OR db = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS)".to_owned()),
    };
    let own = format!("COALESCE(sch, ?{default_schema}) COLLATE SQL_Latin1_General_CP1_CI_AS");
    // A name without a schema can also stand for an object of dbo.
    let (schema, order) = if ctx.vars.user_schema().0.same_name("dbo") { (format!("= {own}"), String::new()) } else {
        (format!("COLLATE SQL_Latin1_General_CP1_CI_AS IN (COALESCE(sch, ?{default_schema}), COALESCE(sch, 'dbo'))"),
            format!("ORDER BY s.name = {own} DESC"))
    };
    let vis = if at.is_empty() { " AND tsql_can_see_object(" } else { "" };
    let find = |id: &str, source: &str, alias: &str, kind: &str| {
        let vis_cond = if at.is_empty() {
            format!(" AND tsql_can_see_object({alias}.{id}) = 1")
        } else {
            String::new()
        };
        format!(
            "(SELECT {alias}.{id} FROM {at}{source} {alias} JOIN {at}__sys_schemas s ON s.schema_id = {alias}.schema_id
               WHERE {alias}.name = obj COLLATE SQL_Latin1_General_CP1_CI_AS
                 AND s.name {schema}
                 AND (kind IS NULL OR {kind} = kind COLLATE NOCASE){vis_cond} {order} LIMIT 1)"
        )
    };
    let _ = vis;
    // Evaluate arguments once, outside the catalog aliases. The lookup
    // must never capture an outer column named t.name or m.name.
    let sql = format!("(WITH __pql_oid_arg AS MATERIALIZED (
            SELECT ({name}) AS raw_name, RTRIM({kind}) AS kind
        ), __pql_oid_parts AS MATERIALIZED (
            SELECT tsql_parsename(raw_name, 1) AS obj,
                   tsql_parsename(raw_name, 2) AS sch,
                   tsql_parsename(raw_name, 3) AS db,
                   tsql_parsename(raw_name, 4) AS srv, kind FROM __pql_oid_arg
        )
        SELECT CASE
          WHEN srv IS NOT NULL OR obj IS NULL THEN NULL
          WHEN substr(obj,1,1) = '#' AND (substr(obj,1,2) <> '##' OR tsql_temp_object_id(obj) IS NOT NULL) THEN
            CASE WHEN COALESCE(db, tsql_db_name()) = 'tempdb' COLLATE NOCASE
                   AND (kind IS NULL OR kind = 'U' COLLATE NOCASE)
                 THEN tsql_temp_object_id(obj) END
          WHEN {in_database} THEN COALESCE({}, {}, {}, tsql_system_object_id(
                CASE WHEN sch = 'dbo' COLLATE NOCASE AND COALESCE(db, tsql_db_name()) = 'master' COLLATE NOCASE THEN NULL ELSE sch END, obj, kind))
        END FROM __pql_oid_parts)",
        find("object_id", "__sys_tables", "t", "'U'"),
        find("object_id", "__sys_modules", "m", "m.object_type"),
        find("object_id", "__view_sys_objects", "o", "RTRIM(o.type)"));
    Ok((BoundExpr { sql, sql_type: SqlType::Int, nullable: true }, at))
}

/// `INDEX_COL(table, index id, key id)`
pub(super) fn index_column(
    table: &Expr, index: &Expr, key: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let (id, at) = find_object(table, None, ctx, scope)?;
    let index = lower_expr(index, ctx, scope)?.sql;
    let key = lower_expr(key, ctx, scope)?.sql;
    Ok(BoundExpr {
        sql: format!("(SELECT c.name FROM {at}__sys_index_columns ic
            JOIN {at}__sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
            WHERE ic.object_id = {} AND ic.index_id = ({index}) AND ic.key_ordinal = ({key}) AND ic.is_included_column = 0 LIMIT 1)", id.sql),
        sql_type: SqlType::NVarChar(Some(128)),
        nullable: true,
    })
}

/// `COL_LENGTH(table, column)`, `IDENT_CURRENT(table)`, `IDENT_SEED(table)` and
/// `IDENT_INCR(table)`.
pub(super) fn table_property(
    function: &str, name: &Expr, column: Option<&Expr>, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let known = known_text(name, ctx).and_then(|text| pockettsql_parser::parse_object_name(&text).ok());
    let (id, at) = find_object(name, None, ctx, scope)?;
    let bound = |sql: String| BoundExpr {
        sql,
        sql_type: if column.is_some() { SqlType::SmallInt } else { SqlType::Decimal { precision: 38, scale: 0 } },
        nullable: true,
    };
    let temporary = known.as_ref().filter(|name| name.table_name().starts_with('#'));
    if let Some(column) = column {
        let wanted = lower_expr(column, ctx, scope)?.sql;
        // The catalog tables have neither temporary tables nor system views.
        let columns = match &known {
            Some(name) if temporary.is_some() => name.db_name().filter(|db| db.same_name("tempdb"))
                .and_then(|_| ctx.vars.find_temp_table(name.table_name())).map(|table| table.columns),
            Some(name) if name.parts.len() == 2 => name.schema_name()
                .and_then(|schema| pockettsql_catalog::schema::resolve_system_view(schema, name.table_name())).map(|(_, columns)| columns),
            _ => None,
        };
        if let Some(columns) = columns {
            ctx.has_volatile_sysvar |= temporary.is_some();
            let mut lengths = String::new();
            for column in columns {
                let name = ctx.push_param(SqlValue::String(column.name));
                lengths.push_str(&format!(" WHEN ?{name} THEN {}", column.sql_type.max_length_bytes()));
            }
            return Ok(bound(format!("(CASE ({wanted}) COLLATE SQL_Latin1_General_CP1_CI_AS{lengths} END)")));
        }
        let db_alias = at
            .strip_suffix('.')
            .map(|q| q.trim_matches('"').replace("\"\"", "\""));
        let cols_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
            ctx.conn,
            "__view_sys_all_columns",
            db_alias.as_deref(),
        )?;
        return Ok(bound(format!("(SELECT c.max_length FROM {cols_src} c WHERE c.object_id = {}
            AND c.name = ({wanted}) COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)", id.sql)));
    }
    if let Some(name) = temporary {
        // Another table can have this name when the statement runs again.
        ctx.has_volatile_sysvar = true;
        let table = ctx.vars.find_temp_table(name.table_name());
        let identity = table.as_ref().and_then(|t| t.columns.iter().find(|c| c.is_identity).map(|c| (t.object_id, c)));
        return Ok(bound(match (identity, function) {
            (None, _) => "NULL".into(),
            (Some((_, c)), "IDENT_SEED") => c.identity_seed.to_string(),
            (Some((_, c)), "IDENT_INCR") => c.identity_increment.to_string(),
            (Some((id, c)), _) => format!(
                "COALESCE((SELECT last_value FROM temp.__pql_temp_identity_state WHERE object_id = {id}), {})", c.identity_seed),
        }));
    }
    let target_id = if at.is_empty() {
        format!("tsql_view_identity_table({})", id.sql)
    } else {
        id.sql.clone()
    };
    Ok(bound(match function {
        "IDENT_CURRENT" => format!("(SELECT COALESCE(CASE WHEN i.object_id IS NOT NULL THEN i.last_value ELSE sq.seq END
                + CASE WHEN st.seq = CASE WHEN i.object_id IS NOT NULL THEN i.last_value ELSE sq.seq END THEN c.identity_increment ELSE 0 END, c.identity_seed)
            FROM {at}__sys_tables t JOIN {at}__sys_columns c ON c.object_id = t.object_id AND c.is_identity = 1
            LEFT JOIN {at}sqlite_sequence sq ON sq.name = t.physical_name
            LEFT JOIN {at}sqlite_sequence st ON st.name = '#start' || t.object_id
            LEFT JOIN {at}__sys_identity_state i ON i.object_id = t.object_id WHERE t.object_id = {target_id} LIMIT 1)"),
        _ => format!("(SELECT c.{} FROM {at}__sys_columns c WHERE c.object_id = {target_id} AND c.is_identity = 1 LIMIT 1)",
            if function == "IDENT_SEED" { "identity_seed" } else { "identity_increment" }),
    }))
}

/// The database in `OBJECT_NAME(id, DB_ID('name'))`.
fn known_database(args: &[FunctionArg], ctx: &mut BindContext<'_>) -> Option<String> {
    match args.get(1)? {
        FunctionArg::Expr(Expr::FunctionCall { name, args, .. }) if name.table_name().eq_ignore_ascii_case("DB_ID") =>
            match args.as_slice() {
                [FunctionArg::Expr(database)] => known_text(database, ctx),
                _ => None,
            },
        _ => None,
    }
}

/// `OBJECT_NAME` or `OBJECT_SCHEMA_NAME`. The name of another database is
/// known only for `DB_ID('name')`.
pub(super) fn object_name(schema: bool, args: &[FunctionArg], arg_sqls: &[String], ctx: &mut BindContext<'_>) -> BoundExpr {
    let id = &arg_sqls[0];
    // The argument can hold a column of the outer query, so no alias here may
    // have a name that a user would choose.
    let find = |at: &str, source: &str| {
        let vis = if at.is_empty() { " AND tsql_can_see_object(__pql_o.object_id) = 1" } else { "" };
        if schema {
            format!("(SELECT __pql_s.name FROM {at}{source} __pql_o JOIN {at}__sys_schemas __pql_s ON __pql_s.schema_id = __pql_o.schema_id
                WHERE __pql_o.object_id = ({id}){vis} LIMIT 1)")
        } else {
            format!("(SELECT __pql_o.name FROM {at}{source} __pql_o WHERE __pql_o.object_id = ({id}){vis} LIMIT 1)")
        }
    };
    let name = |at: &str| format!("COALESCE({}, {}, {}, {}({id}))",
        find(at, "__sys_tables"), find(at, "__sys_modules"), find(at, "__view_sys_objects"),
        if schema { "tsql_system_object_schema" } else { "tsql_system_object_name" });
    let other = known_database(args, ctx).and_then(|database| other_database(&database, ctx));
    let sql = match (other, arg_sqls.get(1)) {
        (Some(at), _) if !schema && known_database(args, ctx).is_some_and(|db| db.same_name("tempdb")) =>
            format!("COALESCE(tsql_temp_object_name({id}), {})", name(&at)),
        (Some(at), _) => name(&at),
        (None, Some(database)) => format!(
            "(CASE WHEN ({database}) = (SELECT database_id FROM __sys_databases_cache WHERE name = tsql_db_name() COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1) THEN {} END)",
            name("")),
        (None, None) => name(""),
    };
    BoundExpr { sql, sql_type: SqlType::NVarChar(Some(128)), nullable: true }
}

/// Each property has a value for some kinds of objects, and is NULL for the others.
pub(super) fn object_property(
    conn: &rusqlite::Connection,
    id: &str,
    property: &str,
    extended: bool,
) -> String {
    const MODULES: &str = "'V','P','FN','IF','TF','TR'";
    const CONSTRAINTS: &str = "'PK','UQ','D','C','F'";
    let mut branches = String::new();
    let mut add = |name: &str, value: String| {
        if extended {
            branches.push_str(&format!(" WHEN '{name}' THEN tsql_variant_pack('INT', ({value}))"));
        } else {
            branches.push_str(&format!(" WHEN '{name}' THEN {value}"));
        }
    };
    let is = |kinds: &str| format!("kind IN ({kinds})");
    let has = |source: &str, test: &str| format!(
        "CASE WHEN kind = 'U' THEN EXISTS(SELECT 1 FROM {source} x WHERE {test}) WHEN kind IN ('IF','TF') THEN 0 END");
    let of_constraint = |key: &str, other: &str| format!(
        "CASE kind WHEN 'F' THEN (SELECT {key} FROM __sys_fks x WHERE x.object_id = id) {other} WHEN 'PK' THEN 0 WHEN 'UQ' THEN 0 WHEN 'D' THEN 0 END");
    let of_check = |column: &str| format!("WHEN 'C' THEN (SELECT x.{column} FROM __sys_check_constraints x WHERE x.object_id = id)");
    let of_key = |clustered: i32| format!(
        "CASE WHEN kind IN ('PK','UQ') THEN (SELECT COALESCE(x.is_clustered, x.is_primary_key) = {clustered} FROM __sys_indexes x
            WHERE 500000000 + x.object_id * 100 + x.index_id = id LIMIT 1) WHEN kind IN ({CONSTRAINTS}) THEN 0 END");
    let of_trigger = |test: &str| format!(
        "CASE WHEN kind = 'TR' THEN (SELECT {test} FROM __sys_triggers x WHERE x.object_id = id) WHEN kind IN ({MODULES}) THEN 0 END");
    for (name, kinds) in [
        ("ISUSERTABLE", "'U'"), ("ISTABLE", "'U'"), ("ISVIEW", "'V'"), ("ISPROCEDURE", "'P'"), ("ISSCALARFUNCTION", "'FN'"),
        ("ISINLINEFUNCTION", "'IF'"), ("ISTABLEFUNCTION", "'IF','TF'"), ("ISTRIGGER", "'TR'"), ("ISQUEUE", "'SQ'"),
        ("ISCONSTRAINT", CONSTRAINTS), ("ISPRIMARYKEY", "'PK'"), ("ISUNIQUECNST", "'UQ'"), ("ISDEFAULTCNST", "'D'"),
        ("ISCHECKCNST", "'C'"), ("ISFOREIGNKEY", "'F'"), ("ISEXECUTED", MODULES),
    ] {
        add(name, is(kinds));
    }
    add("ISMSSHIPPED", "id < 0 OR EXISTS(SELECT 1 FROM __sys_shipped p WHERE p.object_id = id)".into());
    for name in ["ISSYSTEMTABLE", "ISDEFAULT", "ISRULE"] {
        add(name, "0".into());
    }
    add("OWNERID", "CASE WHEN schema_id IN (3, 4) THEN schema_id ELSE 1 END".into());
    add("SCHEMAID", "schema_id".into());
    add("ISEXTENDEDPROC", is("'X'"));
    for (name, source, test) in [
        ("TABLEHASPRIMARYKEY", "__sys_indexes", "x.object_id = id AND x.is_primary_key = 1"),
        ("TABLEHASUNIQUECNST", "__sys_indexes", "x.object_id = id AND x.is_unique_constraint = 1"),
        ("TABLEHASINDEX", "__sys_indexes", "x.object_id = id"),
        ("TABLEHASCLUSTINDEX", "__sys_indexes", "x.object_id = id AND x.index_id = 1"),
        ("TABLEHASNONCLUSTINDEX", "__sys_indexes", "x.object_id = id AND x.index_id > 1"),
        ("TABLEHASIDENTITY", "__sys_columns", "x.object_id = id AND x.is_identity = 1"),
        ("TABLEHASROWGUIDCOL", "__sys_columns", "x.object_id = id AND x.is_rowguidcol = 1"),
        ("TABLEHASTIMESTAMP", "__sys_columns", "x.object_id = id AND x.system_type_id = 189"),
        ("TABLEHASDEFAULTCNST", "__sys_columns", "x.object_id = id AND x.default_expr IS NOT NULL AND x.is_computed = 0"),
        ("TABLEHASCHECKCNST", "__sys_check_constraints", "x.parent_object_id = id"),
        ("TABLEHASFOREIGNKEY", "__sys_fks", "x.parent_object_id = id"),
        ("TABLEHASFOREIGNREF", "__sys_fks", "x.referenced_object_id = id"),
        ("TABLEHASINSERTTRIGGER", "__sys_triggers", "x.parent_object_id = id AND x.on_insert = 1"),
        ("TABLEHASUPDATETRIGGER", "__sys_triggers", "x.parent_object_id = id AND x.on_update = 1"),
        ("TABLEHASDELETETRIGGER", "__sys_triggers", "x.parent_object_id = id AND x.on_delete = 1"),
    ] {
        add(name, has(source, test));
    }
    let tables_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
        conn,
        "__view_sys_tables",
        None,
    )
    .unwrap_or_else(|_| "__view_sys_tables".to_string());
    let all_objects_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
        conn,
        "__view_sys_all_objects",
        None,
    )
    .unwrap_or_else(|_| "__view_sys_all_objects".to_string());
    add("TABLETEMPORALTYPE", format!("(SELECT x.temporal_type FROM {tables_src} x WHERE x.object_id = id)"));
    add("ISINDEXED", "EXISTS(SELECT 1 FROM __sys_indexes x WHERE x.object_id = id)".into());
    for name in ["EXECISQUOTEDIDENTON", "EXECISANSINULLSON"] {
        add(name, format!("CASE WHEN {} THEN 1 END", is(MODULES)));
    }
    add("EXECISSTARTUP", format!("CASE WHEN {} THEN 0 END", is(MODULES)));
    for (name, test) in [
        ("EXECISTRIGGERDISABLED", "x.is_disabled"), ("EXECISINSTEADOFTRIGGER", "x.is_instead_of"), ("EXECISAFTERTRIGGER", "x.is_instead_of = 0"),
        ("EXECISINSERTTRIGGER", "x.on_insert"), ("EXECISUPDATETRIGGER", "x.on_update"), ("EXECISDELETETRIGGER", "x.on_delete"),
    ] {
        add(name, of_trigger(test));
    }
    let option = |name: &str| format!("(SELECT tsql_module_option(x.definition, '{name}') FROM __sys_modules x WHERE x.object_id = id)");
    add("ISSCHEMABOUND", format!("CASE WHEN kind IN ('V','P','FN','IF','TF') THEN {} END", option("SCHEMABINDING")));
    add("ISENCRYPTED", format!("CASE WHEN kind IN ({MODULES}) THEN {} WHEN kind IN ('D','C') THEN 0 END", option("ENCRYPTION")));
    add("ISDETERMINISTIC", "CASE WHEN kind IN ('V','FN','IF','TF') THEN tsql_module_is_deterministic(id) END".into());
    add("CNSTISDISABLED", of_constraint("x.is_disabled", &of_check("is_disabled")));
    add("CNSTISNOTTRUSTED", of_constraint("x.is_not_trusted", &of_check("is_not_trusted")));
    add("CNSTISDELETECASCADE", of_constraint("x.delete_referential_action = 1", "WHEN 'C' THEN 0"));
    add("CNSTISUPDATECASCADE", of_constraint("x.update_referential_action = 1", "WHEN 'C' THEN 0"));
    let single = "SELECT COUNT(*) = 1 FROM json_each(tsql_expression_dependencies(x.tsql_definition)) d WHERE d.value ->> 0 = 0";
    add("CNSTISCOLUMN", format!(
        "CASE kind WHEN 'D' THEN 1 WHEN 'PK' THEN 0 WHEN 'UQ' THEN 0
            WHEN 'F' THEN (SELECT instr(x.parent_columns, ',') = 0 FROM __sys_fks x WHERE x.object_id = id)
            WHEN 'C' THEN (SELECT ({single}) FROM __sys_check_constraints x WHERE x.object_id = id) END"));
    add("CNSTISCLUSTKEY", of_key(1));
    add("CNSTISNONCLUSTKEY", of_key(0));
    if extended {
        branches.push_str(
            " WHEN 'BASETYPE' THEN tsql_variant_pack('CHAR(2)', CASE WHEN kind = 'SN' THEN tsql_synonym_base_type(id) ELSE substr(kind || ' ', 1, 2) END)",
        );
    }
    format!("(SELECT CASE UPPER(TRIM(({property}))){branches} END
        FROM (SELECT __pql_o.object_id AS id, RTRIM(__pql_o.type) AS kind, __pql_o.schema_id FROM {all_objects_src} __pql_o WHERE __pql_o.object_id = ({id}) LIMIT 1))")
}
