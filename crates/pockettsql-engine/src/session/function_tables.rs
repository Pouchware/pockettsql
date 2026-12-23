//! The table variables of a function that runs inside a query. Their rows are
//! in memory, so this module applies the rules that a stored table has.
use std::cmp::Ordering;

use pockettsql_parser::OutputClause;
use pockettsql_types::Collation;
use pockettsql_types::collation::Name;

use super::format_mstvf::coerce_value;
use super::udf_vm::{ScalarUdfVm, normalize_tv_name, sql_value_to_expr};
use super::*;

pub(super) type FunctionTables = HashMap<String, FunctionTable>;

/// The position of a row, for the statements that change it.
pub(super) const ROW_INDEX: &str = "__tv_idx";

#[derive(Clone)]
pub(super) struct FunctionTable {
    /// The name in the messages of keys and NULLs.
    name: String,
    /// The name in the message of a truncation.
    full_name: String,
    database: String,
    /// CHECK messages name the column only for the result of a function.
    is_result: bool,
    pub(super) columns: Vec<ColumnDef>,
    pub(super) rows: Vec<Vec<SqlValue>>,
    checks: Vec<(String, Expr)>,
    keys: Vec<Key>,
    next_identity: Option<i64>,
}

#[derive(Clone)]
struct Key {
    name: String,
    primary: bool,
    columns: Vec<usize>,
    ignore_repeated: bool,
}

/// A row before the statement and after it.
pub(super) type Change = (Option<Vec<SqlValue>>, Option<Vec<SqlValue>>);

/// Give the constraints of the result of a function the names that a table
/// with the name of the function has.
pub(super) fn name_constraints(
    table: &str, columns: &mut [ColumnDef], constraints: &mut [TableConstraint], conn: &Connection,
) {
    let mut next = table.to_lowercase().bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    let mut name = |kind: &str, column: Option<&str>| {
        next = next.wrapping_add(0x9e37_79b9_7f4a_7c15);
        Some(pockettsql_binder::ddl::generated_name(kind, table, column, next ^ (next >> 32)))
    };
    let all = columns.to_vec();
    for c in columns.iter_mut() {
        if c.is_primary_key && c.pk_constraint_name.is_none() {
            c.pk_constraint_name = name("PK", None);
        }
        if c.is_unique && c.uq_constraint_name.is_none() {
            c.uq_constraint_name = name("UQ", None);
        }
        if c.check_expr.is_some() && c.check_constraint_name.is_none() {
            c.check_constraint_name = name("CK", Some(&c.name));
        }
    }
    for constraint in constraints {
        match constraint {
            TableConstraint::PrimaryKey { name: own @ None, .. } => *own = name("PK", None),
            TableConstraint::Unique { name: own @ None, .. } => *own = name("UQ", None),
            TableConstraint::Check { name: own @ None, expr } => *own = name("CK", only_column(expr, &all, conn)),
            _ => {}
        }
    }
}

/// The table of a function is temporary while the function runs as a batch.
/// Its messages have the database and the name of the function.
pub(super) fn describe_as_result(error: &mut SqlError, variable: &str, columns: &[ColumnDef], names: [&str; 3]) {
    let [database, schema, function] = names;
    let message = &mut error.message;
    match error.number {
        547 => {
            let place = format!("database \"tempdb\", table \"{variable}\"");
            let Some(at) = message.find(&place) else { return };
            // The generated name of a CHECK over one column contains the column.
            let column = columns.iter().find(|c| c.check_constraint_name.as_deref()
                .is_some_and(|name| message.contains(&format!("\"{name}\""))))
                .map(|c| format!(", column '{}'", c.name)).unwrap_or_default();
            message.replace_range(at..at + place.len(), &format!("database \"{database}\", table \"{variable}\"{column}"));
        }
        2628 => {
            let start = "String or binary data would be truncated in table '";
            if let Some(rest) = message.strip_prefix(start)
                && let Some((table, rest)) = rest.split_once('\'')
                && (table.contains(".#") || table.trim_start_matches("tempdb.dbo.").starts_with('@'))
                && columns.iter().any(|c| rest.contains(&format!(", column '{}'", c.name)))
            {
                *message = format!("{start}{database}.{schema}.{function}'{rest}");
            }
        }
        _ => {}
    }
}

/// The column that a CHECK expression uses, when it uses exactly one.
fn only_column<'a>(expr: &Expr, columns: &'a [ColumnDef], conn: &Connection) -> Option<&'a str> {
    let mut used = columns.iter().filter(|c| {
        let others: Vec<ColumnDef> = columns.iter().filter(|o| o.name != c.name).cloned().collect();
        pockettsql_binder::ddl::temp_expression_sql(expr, &others, conn).is_err()
    });
    used.next().filter(|_| used.next().is_none()).map(|c| c.name.as_str())
}

impl FunctionTable {
    /// `result` has the database, the schema and the name of the function
    /// that returns the table.
    pub(super) fn new(
        name: &str, columns: &[ColumnDef], constraints: &[TableConstraint], result: Option<(&str, &str, &str)>,
        conn: &Connection,
    ) -> Result<Self, SqlError> {
        let mut columns = pockettsql_binder::ddl::declared_columns(columns, constraints, conn)?;
        let mut constraints = constraints.to_vec();
        let (table, full_name, database) = match result {
            Some((database, schema, function)) =>
                (function.to_owned(), format!("{database}.{schema}.{function}"), database.to_owned()),
            None => {
                let id = name.name_key().bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
                let table = format!("#{id:08X}");
                (table.clone(), format!("tempdb.dbo.{table}"), "tempdb".to_owned())
            }
        };
        name_constraints(&table, &mut columns, &mut constraints, conn);
        let position = |name: &str| columns.iter().position(|c| c.name.same_name(name))
            .ok_or_else(|| SqlError::invalid_column(name));
        let mut keys = Vec::new();
        let mut checks = Vec::new();
        for (i, c) in columns.iter().enumerate() {
            for (primary, name) in [(true, &c.pk_constraint_name), (false, &c.uq_constraint_name)] {
                if if primary { c.is_primary_key } else { c.is_unique } {
                    keys.push(Key {
                        name: name.clone().unwrap_or_default(), primary, columns: vec![i], ignore_repeated: c.ignore_dup_key,
                    });
                }
            }
            if let Some(expr) = &c.check_expr {
                checks.push((c.check_constraint_name.clone().unwrap_or_default(), expr.clone()));
            }
        }
        for constraint in constraints {
            let primary = matches!(constraint, TableConstraint::PrimaryKey { .. });
            match constraint {
                TableConstraint::PrimaryKey { name, columns, ignore_dup_key, .. }
                | TableConstraint::Unique { name, columns, ignore_dup_key, .. } => keys.push(Key {
                    name: name.unwrap_or_default(), primary, ignore_repeated: ignore_dup_key,
                    columns: columns.iter().map(|c| position(c)).collect::<Result<_, _>>()?,
                }),
                TableConstraint::Check { name, expr } => checks.push((name.unwrap_or_default(), expr)),
                _ => {}
            }
        }
        // The key that the others refer to comes first.
        keys.sort_by_key(|key| !key.primary);
        let next_identity = columns.iter().find_map(|c| c.identity).map(|(seed, _)| seed);
        Ok(Self {
            name: name.to_owned(), full_name, database, is_result: result.is_some(),
            columns, rows: Vec::new(), checks, keys, next_identity,
        })
    }

    fn with_rows(&self, rows: Vec<Vec<SqlValue>>) -> Self {
        Self { rows, ..self.clone() }
    }

    /// The rows as a relation with the types of the columns.
    pub(super) fn relation(&self, qualifier: &str, with_index: bool) -> TableFactor {
        let names = || with_index.then(|| ROW_INDEX.to_owned()).into_iter().chain(self.columns.iter().map(|c| c.name.clone()));
        let index = with_index.then_some(SqlType::Int);
        let types = index.iter().chain(self.columns.iter().map(|c| &c.sql_type));
        let collations = index.iter().map(|_| None).chain(self.columns.iter().map(|c| c.collation.clone()));
        let empty = self.rows.is_empty();
        let projection = names().zip(types).zip(collations).map(|((name, ty), collation)| {
            let value = if empty { Expr::Null } else { Expr::QuotedIdent(name.clone()) };
            let mut expr = Expr::Cast { expr: Box::new(value), sql_type: ty.clone(), is_try: false };
            if let Some(collation) = collation {
                expr = Expr::Collate { expr: Box::new(expr), collation };
            }
            SelectItem::Expr { expr, alias: Some(name) }
        }).collect();
        let number = |n: &str| Box::new(Expr::Int(n.to_owned()));
        let from = if empty {
            Vec::new()
        } else {
            let rows = self.rows.iter().enumerate().map(|(i, row)| {
                with_index.then(|| Expr::Int(i.to_string())).into_iter().chain(row.iter().map(sql_value_to_expr)).collect()
            }).collect();
            vec![TableRef {
                factor: TableFactor::Values { rows, alias: "v".to_owned(), columns: names().collect() },
                joins: Vec::new(),
            }]
        };
        let where_clause = empty.then(|| Expr::BinaryOp {
            op: pockettsql_parser::BinaryOp::Eq, left: number("1"), right: number("0"),
        });
        TableFactor::Derived {
            query: Box::new(query(projection, from, where_clause)),
            alias: qualifier.to_owned(),
            columns: Vec::new(),
        }
    }

    /// The columns that INSERT fills when it does not name any.
    fn writable(&self) -> impl Iterator<Item = usize> {
        self.columns.iter().enumerate()
            .filter(|(_, c)| c.identity.is_none() && c.computed_expr.is_none())
            .map(|(i, _)| i)
    }

    pub(super) fn positions(&self, names: &[String]) -> Result<Vec<usize>, SqlError> {
        if names.is_empty() {
            return Ok(self.writable().collect());
        }
        names.iter().map(|name| self.columns.iter().position(|c| c.name.same_name(name))
            .ok_or_else(|| SqlError::invalid_column(name))).collect()
    }

    fn rules(&self, column: usize) -> Collation {
        let column = &self.columns[column];
        column.collation.as_deref().and_then(Collation::from_name)
            .or_else(|| Collation::from_name(pockettsql_types::collation::database_collation().name))
            .unwrap_or_default().for_type(&column.sql_type)
    }

    /// Find the first row, in the order of the rows, that repeats the key of
    /// an earlier one. A row that comes from `added` on is the only candidate.
    fn repeated(&self, key: &Key, rows: &[Vec<SqlValue>], added: usize) -> Option<usize> {
        let rules: Vec<_> = key.columns.iter().map(|&c| self.rules(c)).collect();
        let order = |a: &[SqlValue], b: &[SqlValue]| key.columns.iter().zip(&rules)
            .map(|(&c, rules)| value_order(&a[c], &b[c], *rules))
            .find(|o| o.is_ne()).unwrap_or(Ordering::Equal);
        if rows.len() == added + 1 {
            return rows[..added].iter().any(|row| order(row, &rows[added]).is_eq()).then_some(added);
        }
        let mut sorted: Vec<usize> = (0..rows.len()).collect();
        sorted.sort_by(|&a, &b| order(&rows[a], &rows[b]).then(a.cmp(&b)));
        sorted.windows(2).filter(|w| w[1] >= added && order(&rows[w[0]], &rows[w[1]]).is_eq()).map(|w| w[1]).min()
    }

    fn duplicate(&self, key: &Key, row: &[SqlValue]) -> SqlError {
        let kind = if key.primary { "PRIMARY" } else { "UNIQUE" };
        let values: Vec<String> = key.columns.iter().map(|&c| match &row[c] {
            SqlValue::Null => "<NULL>".to_owned(),
            value => value.to_display_string(),
        }).collect();
        SqlError::unique_violation(format!(
            "Violation of {kind} KEY constraint '{}'. Cannot insert duplicate key in object 'dbo.{}'. The duplicate key value is ({}).",
            key.name, self.name, values.join(", ")))
    }

    fn check_violation(&self, verb: &str, name: &str, expr: &Expr, conn: &Connection) -> SqlError {
        let column = only_column(expr, &self.columns, conn).filter(|_| self.is_result)
            .map(|c| format!(", column '{c}'")).unwrap_or_default();
        SqlError::new(547, 16, 0, format!(
            "The {verb} statement conflicted with the CHECK constraint \"{name}\". The conflict occurred in database \"{}\", table \"{}\"{column}.",
            self.database, self.name))
    }
}

fn value_order(a: &SqlValue, b: &SqlValue, rules: Collation) -> Ordering {
    match (a, b) {
        (SqlValue::String(a), SqlValue::String(b)) => rules.compare(a, b),
        _ if a == b => Ordering::Equal,
        (SqlValue::Int(a), SqlValue::Int(b)) => a.cmp(b),
        (SqlValue::BigInt(a), SqlValue::BigInt(b)) => a.cmp(b),
        _ => a.to_display_string().cmp(&b.to_display_string()),
    }
}

pub(super) fn query(projection: Vec<SelectItem>, from: Vec<TableRef>, where_clause: Option<Expr>) -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(),
        xml_namespaces: Vec::new(),
        body: SetExpr::Query(QuerySpec {
            distinct: false,
            top: None,
            projection,
            into: None,
            from,
            where_clause,
            group_by: Vec::new(),
            group_by_sets: None,
            group_all: false,
            having: None,
            window_defs: Vec::new(),
        }),
        order_by: Vec::new(),
        offset: None,
        fetch: None,
        for_json: None,
        for_xml: None,
        max_recursion: None,
        query_hints: Default::default(),
    }
}

impl ScalarUdfVm<'_> {
    /// The value of a column in an INSERT or UPDATE. `value` has its own type,
    /// so text that is too long is still complete.
    pub(super) fn stored(&self, table: &FunctionTable, column: usize, value: SqlValue) -> Result<SqlValue, SqlError> {
        let target = &table.columns[column];
        let (strict, compatibility) = {
            let runtime = self.runtime.read();
            (runtime.ansi_warnings, runtime.compat_level)
        };
        let cut = |prefix: &str| SqlError::truncation(compatibility, &table.full_name, &target.name, prefix);
        let bounded = match target.sql_type {
            SqlType::Char(n) | SqlType::VarChar(Some(n)) => Some((n, false)),
            SqlType::NChar(n) | SqlType::NVarChar(Some(n)) => Some((n, true)),
            _ => None,
        };
        match (&value, bounded, &target.sql_type) {
            (SqlValue::String(text), Some((limit, unicode)), ty) if strict => {
                let held = ty.held_text(text);
                let fixed = matches!(ty, SqlType::Char(_) | SqlType::NChar(_));
                SqlType::checked_text_width(&held, limit, unicode, fixed)
                    .map(|text| SqlValue::String(text.into_owned())).map_err(cut)
            }
            (SqlValue::Binary(bytes), _, SqlType::Binary(limit) | SqlType::VarBinary(Some(limit)))
                if strict && bytes.len() > usize::from(*limit) => Err(cut("")),
            (_, _, ty) => coerce_value(value, ty),
        }
    }

    /// Evaluate the value that a statement gives to a column.
    pub(super) fn assigned(&self, table: &FunctionTable, column: usize, expr: &Expr) -> Result<SqlValue, SqlError> {
        let target = &table.columns[column];
        let expr = match (expr, &target.default) {
            (Expr::Default, Some(default)) => default,
            (Expr::Default, None) => return Ok(SqlValue::Null),
            _ => expr,
        };
        let bounded = matches!(target.sql_type,
            SqlType::Char(_) | SqlType::VarChar(Some(_)) | SqlType::NChar(_) | SqlType::NVarChar(Some(_))
            | SqlType::Binary(_) | SqlType::VarBinary(Some(_)));
        if bounded {
            let value = self.eval_expr(expr, None)?;
            let same_kind = match value {
                SqlValue::Null => true,
                SqlValue::String(_) => target.sql_type.is_string(),
                SqlValue::Binary(_) => !target.sql_type.is_string(),
                _ => false,
            };
            if same_kind {
                return self.stored(table, column, value);
            }
        }
        self.eval_expr(expr, Some(&target.sql_type))
    }

    /// Add rows. `supplied` has a value for each column in `positions`.
    pub(super) fn insert_rows(
        &mut self, key: &str, positions: &[usize], supplied: Vec<Vec<SqlValue>>,
    ) -> Result<Vec<Change>, SqlError> {
        let mut table = self.table_vars.remove(key).ok_or_else(|| SqlError::invalid_object(key))?;
        let result = self.add_rows(&mut table, positions, supplied);
        self.table_vars.insert(key.to_owned(), table);
        result
    }

    fn add_rows(
        &self, table: &mut FunctionTable, positions: &[usize], supplied: Vec<Vec<SqlValue>>,
    ) -> Result<Vec<Change>, SqlError> {
        let mut missing = vec![SqlValue::Null; table.columns.len()];
        for (i, column) in table.columns.iter().enumerate() {
            if !positions.contains(&i) && column.default.is_some() {
                missing[i] = self.assigned(table, i, &Expr::Default)?;
            }
        }
        let identity = table.columns.iter().position(|c| c.identity.is_some());
        let mut rows = Vec::with_capacity(supplied.len());
        for values in supplied {
            let mut row = missing.clone();
            for (&i, value) in positions.iter().zip(values) {
                row[i] = value;
            }
            if let (Some(i), Some(next)) = (identity, table.next_identity) {
                let column = &table.columns[i];
                let step = column.identity.map_or(1, |(_, step)| step);
                // A failed statement does not give its numbers back.
                table.next_identity = Some(next.checked_add(step).ok_or_else(|| SqlError::arithmetic_overflow("IDENTITY"))?);
                row[i] = SqlValue::BigInt(next).coerce_numeric(&column.sql_type)?;
            }
            rows.push(row);
        }
        self.complete(table, "INSERT", &mut rows)?;
        let added = table.rows.len();
        table.rows.append(&mut rows);
        let keys = std::mem::take(&mut table.keys);
        let result = keys.iter().try_for_each(|key| {
            if table.rows.len() == added || identity.is_some_and(|i| key.columns == [i]) {
                return Ok(());
            }
            while let Some(row) = table.repeated(key, &table.rows, added) {
                if !key.ignore_repeated {
                    return Err(table.duplicate(key, &table.rows[row]));
                }
                table.rows.remove(row);
            }
            Ok(())
        });
        table.keys = keys;
        if let Err(error) = result {
            table.rows.truncate(added);
            return Err(error);
        }
        Ok(table.rows[added..].iter().map(|row| (None, Some(row.clone()))).collect())
    }

    /// Replace rows by their position.
    pub(super) fn replace_rows(
        &mut self, key: &str, changed: Vec<(usize, Vec<SqlValue>)>,
    ) -> Result<Vec<Change>, SqlError> {
        let table = self.table_vars.get(key).ok_or_else(|| SqlError::invalid_object(key))?;
        let (at, mut rows): (Vec<_>, Vec<_>) = changed.into_iter().unzip();
        self.complete(table, "UPDATE", &mut rows)?;
        let mut all = table.rows.clone();
        let mut changes = Vec::with_capacity(rows.len());
        for (i, row) in at.into_iter().zip(rows) {
            let old = std::mem::replace(&mut all[i], row.clone());
            changes.push((Some(old), Some(row)));
        }
        for key in &table.keys {
            if let Some(row) = table.repeated(key, &all, 0) {
                return Err(table.duplicate(key, &all[row]));
            }
        }
        if let Some(table) = self.table_vars.get_mut(key) {
            table.rows = all;
        }
        Ok(changes)
    }

    /// Fill the computed columns, then apply NOT NULL and CHECK.
    fn complete(&self, table: &FunctionTable, verb: &str, rows: &mut [Vec<SqlValue>]) -> Result<(), SqlError> {
        let computed: Vec<(usize, &Expr)> = table.columns.iter().enumerate()
            .filter_map(|(i, c)| c.computed_expr.as_ref().map(|e| (i, e))).collect();
        if !computed.is_empty() && !rows.is_empty() {
            let values = self.over_rows(table, rows, computed.iter().map(|(_, e)| (*e).clone()).collect())?;
            for (row, values) in rows.iter_mut().zip(values) {
                for ((i, _), value) in computed.iter().zip(values) {
                    row[*i] = coerce_value(value, &table.columns[*i].sql_type)?;
                }
            }
        }
        for row in rows.iter() {
            if let Some((column, _)) = table.columns.iter().zip(row)
                .find(|(c, value)| c.nullable == Some(false) && value.is_null() && c.sql_type != SqlType::RowVersion)
            {
                return Err(SqlError::new(515, 16, 2, format!(
                    "Cannot insert the value NULL into column '{}', table '{}'; column does not allow nulls. {verb} fails.",
                    column.name, table.name)));
            }
        }
        if table.checks.is_empty() || rows.is_empty() {
            return Ok(());
        }
        // An unknown result satisfies a CHECK.
        let failed = table.checks.iter().map(|(_, expr)| Expr::Case {
            operand: None,
            when_clauses: vec![(
                Expr::Unary { op: pockettsql_parser::UnaryOp::Not, expr: Box::new(expr.clone()) },
                Expr::Int("1".into()),
            )],
            else_clause: Some(Box::new(Expr::Int("0".into()))),
        }).collect();
        for values in self.over_rows(table, rows, failed)? {
            if let Some((_, (name, expr))) = values.iter().zip(&table.checks)
                .find(|(value, _)| matches!(value.as_i64(), Ok(Some(1))))
            {
                return Err(table.check_violation(verb, name, expr, self.conn));
            }
        }
        Ok(())
    }

    /// Evaluate expressions over the columns of each row.
    fn over_rows(&self, table: &FunctionTable, rows: &[Vec<SqlValue>], exprs: Vec<Expr>) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        let items = exprs.into_iter().enumerate()
            .map(|(i, expr)| SelectItem::Expr { expr, alias: Some(format!("c{i}")) }).collect();
        let from = vec![TableRef { factor: table.with_rows(rows.to_vec()).relation(&table.name, true), joins: Vec::new() }];
        self.by_index(items, from)
    }

    /// The rows of a query in the order of the row index.
    fn by_index(&self, mut items: Vec<SelectItem>, from: Vec<TableRef>) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        let index = match from.first().map(|t| &t.factor) {
            Some(TableFactor::Derived { alias, .. }) => Expr::CompoundIdent(vec![alias.clone(), ROW_INDEX.to_owned()]),
            _ => Expr::Ident(ROW_INDEX.to_owned()),
        };
        items.push(SelectItem::Expr { expr: index, alias: Some(ROW_INDEX.to_owned()) });
        let mut rows = self.run_query_raw(&query(items, from, None))?.rows;
        rows.sort_by_key(|row| row.last().and_then(|v| v.as_i64().ok().flatten()));
        for row in &mut rows {
            row.pop();
        }
        Ok(rows)
    }

    /// Write the OUTPUT rows of a statement into their target.
    pub(super) fn output_into(
        &mut self, source: &str, output: Option<&OutputClause>, changes: &[Change],
    ) -> Result<(), SqlError> {
        let Some(OutputClause { items, into_table: Some((target, names)), .. }) = output else { return Ok(()) };
        if changes.is_empty() {
            return Ok(());
        }
        let table = self.table_vars.get(source).ok_or_else(|| SqlError::invalid_object(source))?;
        let mut from: Vec<TableRef> = Vec::new();
        for (qualifier, rows) in [
            ("deleted", changes.iter().map(|c| c.0.clone()).collect::<Option<Vec<_>>>()),
            ("inserted", changes.iter().map(|c| c.1.clone()).collect::<Option<Vec<_>>>()),
        ] {
            let Some(rows) = rows else { continue };
            let factor = table.with_rows(rows).relation(qualifier, true);
            match from.first_mut() {
                None => from.push(TableRef { factor, joins: Vec::new() }),
                Some(first) => {
                    let index = |q: &str| Box::new(Expr::CompoundIdent(vec![q.to_owned(), ROW_INDEX.to_owned()]));
                    first.joins.push(pockettsql_parser::Join {
                        join_type: pockettsql_parser::JoinType::Inner,
                        hint: None,
                        right: factor,
                        on: Some(Expr::BinaryOp {
                            op: pockettsql_parser::BinaryOp::Eq, left: index("deleted"), right: index("inserted"),
                        }),
                    });
                }
            }
        }
        let items = items.iter().flat_map(|item| match item {
            SelectItem::QualifiedWildcard(name) => table.columns.iter().map(|c| SelectItem::Expr {
                expr: Expr::CompoundIdent(vec![name.table_name().to_owned(), c.name.clone()]), alias: None,
            }).collect(),
            other => vec![other.clone()],
        }).collect();
        let rows = self.by_index(items, from)?;
        let key = normalize_tv_name(target.table_name());
        let into = self.table_vars.get(&key).ok_or_else(|| SqlError::invalid_object(&target.display()))?;
        let positions = into.positions(names)?;
        if rows.iter().any(|row| row.len() != positions.len()) {
            return Err(SqlError::new(213, 16, 1, "Column name or number of supplied values does not match table definition."));
        }
        let rows = rows.into_iter().map(|row| positions.iter().zip(row)
            .map(|(&i, value)| self.stored(into, i, value)).collect()).collect::<Result<Vec<_>, _>>()?;
        self.insert_rows(&key, &positions, rows)?;
        Ok(())
    }
}
