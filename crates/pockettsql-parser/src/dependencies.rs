//! The objects and types that the text of a module or of an expression uses,
//! for `sys.sql_expression_dependencies`.
use crate::ast::*;
use crate::relations::Relations;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub server: Option<String>,
    pub database: Option<String>,
    pub schema: Option<String>,
    pub name: String,
    pub is_type: bool,
    /// `EXEC name`: the schema of the caller decides the procedure.
    pub caller_dependent: bool,
    /// `a.b(...)` beside a table can also be a method of a column.
    pub ambiguous: bool,
}

/// Methods that look like a function of a schema.
const METHODS: [&str; 5] = ["nodes", "value", "query", "exist", "modify"];

/// Read a module that `CREATE` or `ALTER` defines. Text that does not parse
/// has no dependencies.
pub fn module_dependencies(definition: &str) -> Vec<Dependency> {
    let Ok(batch) = crate::parse_batch(definition) else { return Vec::new() };
    let mut found = Collector::default();
    for stmt in batch.statements.iter() {
        found.module(stmt);
    }
    found.list
}

/// Read a CHECK, DEFAULT or computed expression. The names of its columns
/// come second.
pub fn expression_dependencies(text: &str) -> (Vec<Dependency>, Vec<String>) {
    // A CHECK holds a condition, the others a value.
    let parsed = crate::parse_batch(&format!("SELECT 1 WHERE {text}")).or_else(|_| crate::parse_batch(&format!("SELECT {text}")));
    let Ok(batch) = parsed else { return Default::default() };
    let mut found = Collector::default();
    let mut columns: Vec<String> = Vec::new();
    for stmt in batch.statements.iter() {
        found.statement(stmt);
        for name in stmt.reads().scopes.iter().flat_map(|s| &s.columns).filter_map(|parts| parts.last()) {
            if !columns.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                columns.push((*name).to_owned());
            }
        }
    }
    (found.list, columns)
}

#[derive(Default)]
struct Collector {
    list: Vec<Dependency>,
}

impl Collector {
    fn add(&mut self, name: &ObjectName, is_type: bool, caller_dependent: bool, ambiguous: bool) {
        let part = |back: usize| name.parts.len().checked_sub(back).and_then(|i| name.parts.get(i)).cloned();
        let Some(object) = part(1) else { return };
        let schema = part(2);
        let system = schema.as_deref().is_some_and(|s| ["sys", "information_schema"].iter().any(|n| s.eq_ignore_ascii_case(n)));
        if system || object.is_empty() || object.starts_with(['#', '@']) {
            return;
        }
        let new = Dependency {
            server: part(4), database: part(3).filter(|d| !d.is_empty()), schema, name: object,
            is_type, caller_dependent, ambiguous,
        };
        let same = |a: &Option<String>, b: &Option<String>| a.as_deref().map(str::to_lowercase) == b.as_deref().map(str::to_lowercase);
        let known = self.list.iter_mut().find(|d| d.is_type == is_type && d.name.eq_ignore_ascii_case(&new.name)
            && same(&d.schema, &new.schema) && same(&d.database, &new.database) && same(&d.server, &new.server));
        match known {
            Some(known) => known.ambiguous |= ambiguous,
            None => self.list.push(new),
        }
    }

    fn module(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::CreateProcedure(p) => {
                self.parameters(&p.params);
                self.body(&p.body);
            }
            Stmt::CreateTrigger(t) => self.body(&t.body),
            Stmt::CreateView(v) => self.query(&v.query),
            Stmt::CreateFunction(f) => {
                self.parameters(&f.params);
                match &f.kind {
                    FunctionKind::InlineTable { query } => self.query(query),
                    FunctionKind::Scalar { body, .. } | FunctionKind::MultiStatementTable { body, .. } => self.body(body),
                }
            }
            _ => {}
        }
    }

    fn parameters(&mut self, params: &[ProcParam]) {
        for name in params.iter().filter_map(|p| p.table_type.as_ref()) {
            self.add(name, true, false, false);
        }
    }

    fn query(&mut self, query: &SelectStmt) {
        let mut relations = Relations::default();
        relations.select(query);
        self.relations(relations);
    }

    fn relations(&mut self, found: Relations<'_>) {
        for name in found.names() {
            self.add(name, false, false, false);
        }
        for (name, in_from, beside_table) in found.functions() {
            let method = METHODS.iter().any(|m| name.table_name().eq_ignore_ascii_case(m));
            if name.parts.len() > 1 && !method {
                self.add(name, false, false, !in_from && beside_table);
            }
        }
        for (name, _, _) in &found.sequences {
            self.add(name, false, false, false);
        }
    }

    fn call(&mut self, call: &ExecStmt) {
        if !call.dynamic && call.name_variable.is_none() && call.at_server.is_none() {
            self.add(&call.proc_name, false, call.proc_name.parts.len() == 1, false);
        }
    }

    fn body(&mut self, body: &StmtList) {
        for stmt in body.iter() {
            self.statement(stmt);
        }
    }

    fn statement(&mut self, stmt: &Stmt) {
        self.relations(Relations::of(stmt));
        match stmt {
            Stmt::BeginEnd(body) | Stmt::While { body, .. } => self.body(body),
            Stmt::If { then_branch, else_branch, .. } => {
                self.body(then_branch);
                if let Some(body) = else_branch {
                    self.body(body);
                }
            }
            Stmt::TryCatch { try_body, catch_body } => {
                self.body(try_body);
                self.body(catch_body);
            }
            Stmt::Declare(items) => {
                for name in items.iter().filter_map(|d| d.table_type.as_ref()) {
                    self.add(name, true, false, false);
                }
            }
            Stmt::Exec(call) => self.call(call),
            Stmt::Insert(InsertStmt { source: InsertSource::Exec(call), .. }) => self.call(call),
            Stmt::TruncateTable { name, .. } => self.add(name, false, false, false),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(definition: &str) -> Vec<String> {
        let show = |d: Dependency| {
            let parts = [d.server, d.database, d.schema, Some(d.name)];
            let mut text = parts.into_iter().flatten().collect::<Vec<_>>().join(".");
            for (flag, mark) in [(d.is_type, "type"), (d.caller_dependent, "caller"), (d.ambiguous, "ambiguous")] {
                if flag {
                    text.push(' ');
                    text.push_str(mark);
                }
            }
            text
        };
        let mut names: Vec<String> = module_dependencies(definition).into_iter().map(show).collect();
        names.sort();
        names
    }

    #[test]
    fn a_module_depends_on_what_its_statements_name() {
        assert_eq!(names(
            "CREATE PROC dbo.p @x dbo.ty READONLY, @text INT = 0 AS
             BEGIN TRY WITH c AS (SELECT id FROM dbo.v1) SELECT dbo.f1(1), NEXT VALUE FOR dbo.sq FROM c JOIN dbo.sy ON 1 = 1 END TRY
             BEGIN CATCH EXEC pp END CATCH;
             SELECT i INTO #z FROM @x; EXEC dbo.p0; EXEC ('SELECT * FROM dbo.tt'); UPDATE q SET nm = 'zz' FROM dbo.T q;
             SELECT * FROM sys.objects; SELECT * FROM master..t; TRUNCATE TABLE tr; SELECT COUNT(*) FROM dbo.t"),
            ["dbo.T", "dbo.f1 ambiguous", "dbo.p0", "dbo.sq", "dbo.sy", "dbo.ty type", "dbo.v1", "master.dbo.t", "pp caller", "tr"]);
    }

    #[test]
    fn an_expression_names_columns_and_functions() {
        let (found, columns) = expression_dependencies("([a]>[B] AND [dbo].[f]([a])>(0))");
        assert_eq!(found.iter().map(|d| (d.name.as_str(), d.ambiguous)).collect::<Vec<_>>(), [("f", false)]);
        assert_eq!(columns, ["a", "B"]);
        assert_eq!(expression_dependencies("([id]>(0))").1, ["id"]);
        assert_eq!(expression_dependencies("([id]+(1))").1, ["id"]);
    }
}
