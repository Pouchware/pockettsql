//! sp_addextendedproperty, sp_updateextendedproperty and sp_dropextendedproperty.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change { Add, Update, Drop }

const OBJECTS: &[&str] = &[
    "AGGREGATE", "DEFAULT", "FUNCTION", "PROCEDURE", "QUEUE", "RULE", "SEQUENCE", "SYNONYM", "TABLE", "TYPE", "VIEW", "XML SCHEMA COLLECTION",
];

struct Level { kind: String, name: String }

struct Target { class: i64, major: i64, minor: i64 }

fn named(params: &[RpcParam], number: usize, at: usize) -> (Option<String>, Option<String>) {
    let kind = s_opt(find_param(params, &format!("level{number}type"), at));
    (kind.map(|kind| kind.trim_end().to_ascii_uppercase()), s_opt(find_param(params, &format!("level{number}name"), at + 1)))
}

impl Session {
    pub(crate) fn run_sp_extendedproperty(&mut self, params: &[RpcParam], change: Change) -> Result<(), SqlError> {
        let procedure = match change {
            Change::Add => "sp_addextendedproperty",
            Change::Update => "sp_updateextendedproperty",
            Change::Drop => "sp_dropextendedproperty",
        };
        let max_params = if change == Change::Drop { 7 } else { 8 };
        if params.len() > max_params {
            return Err(SqlError::new(
                8144,
                16,
                2,
                format!("Procedure or function {procedure} has too many arguments specified."),
            ));
        }
        let name_param = find_param(params, "name", 0);
        let Some(name_param) = name_param else {
            return Err(SqlError::new(
                201,
                16,
                4,
                format!(
                    "Procedure or function '{procedure}' expects parameter '@name', which was not supplied."
                ),
            ));
        };
        let valid_names: &[&str] = if change == Change::Drop {
            &["name", "level0type", "level0name", "level1type", "level1name", "level2type", "level2name"]
        } else {
            &["name", "value", "level0type", "level0name", "level1type", "level1name", "level2type", "level2name"]
        };
        for p in params {
            if let Some(pname) = p.name.as_deref() {
                let stripped = pname.trim_start_matches('@');
                if !valid_names.iter().any(|v| v.eq_ignore_ascii_case(stripped)) {
                    return Err(SqlError::new(
                        8145,
                        16,
                        1,
                        format!("@{stripped} is not a parameter for procedure {procedure}."),
                    ));
                }
            }
        }
        let invalid = |severity, state, procedure: &str| SqlError::new(15600, severity, state, format!(
            "An invalid parameter or option was specified for procedure '{procedure}'."));
        let value = find_param(params, "value", 1).filter(|_| change != Change::Drop);
        if let Some(value) = value {
            pockettsql_types::variant::validate_source(&value.sql_type, false)?;
        }
        let raw_name = s_opt(Some(name_param));
        let proc_name_for_invalid = if change == Change::Drop { "sp_dropeextendedproperty" } else { procedure };
        let name = match raw_name {
            None => {
                // The server spells the name of the procedure this way.
                return Err(invalid(15, 1, proc_name_for_invalid));
            }
            Some(s) if s.is_empty() => {
                return Err(
                    SqlError::new(15004, 16, 1, "Name cannot be NULL.")
                        .followed_by(invalid(15, 1, proc_name_for_invalid)),
                );
            }
            Some(s) => s,
        };
        let first = if change == Change::Drop { 1 } else { 2 };
        let levels = [0, 1, 2].map(|number| named(params, number, first + 2 * number));
        let result = self.change_property(change, &name, value, levels, &|state| invalid(16, state, procedure));
        if result.is_err() && self.trancount() > 0 {
            self.rollback_tx(None)?;
        }
        result.map_err(|error| SqlError { aborts_batch: true, ..error }.in_module(Some(procedure.into())))
    }

    fn change_property(
        &self, change: Change, name: &str, value: Option<&RpcParam>, levels: [(Option<String>, Option<String>); 3],
        invalid: &dyn Fn(u8) -> SqlError,
    ) -> Result<(), SqlError> {
        let mut path = Vec::new();
        let mut ended = false;
        for level in levels {
            match level {
                (Some(kind), Some(name)) if !ended => path.push(Level { kind, name }),
                (Some(_), Some(_)) => return Err(invalid(1)),
                (None, None) => ended = true,
                _ => return Err(invalid(2)),
            }
        }
        let target = self.property_target(&path, invalid)?;
        let place = if path.is_empty() { "object specified".to_owned() } else {
            path.iter().skip(usize::from(path.len() > 1 && path[0].kind != "SCHEMA")).map(|level| level.name.as_str()).collect::<Vec<_>>().join(".")
        };
        let failed = |e: rusqlite::Error| self.map_sqlite_err(e);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_extended_properties WHERE class = ?1 AND major_id = ?2 AND minor_id = ?3 AND name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS)",
            params![target.class, target.major, target.minor, name], |r| r.get(0)).map_err(failed)?;
        match change {
            Change::Add if exists => return Err(SqlError::new(15233, 16, 1, format!(
                "Property cannot be added. Property '{name}' already exists for '{place}'.")).with_line(37)),
            Change::Update | Change::Drop if !exists => return Err(SqlError::new(15217, 16, if change == Change::Update { 2 } else { 1 }, format!(
                "Property cannot be updated or deleted. Property '{name}' does not exist for '{place}'."))),
            _ => {}
        }
        if change == Change::Drop {
            return drop_extended_property(&self.conn, target.class, target.major, target.minor, name);
        }
        let value = value.filter(|value| !value.value.is_null()).map(|value| SqlValue::encode_variant_json(&value.sql_type, &value.value));
        upsert_extended_property(&self.conn, target.class, target.major, target.minor, name, value.as_deref())
    }

    fn property_target(&self, path: &[Level], invalid: &dyn Fn(u8) -> SqlError) -> Result<Target, SqlError> {
        let depth = path.len();
        let level = |at: usize| path.get(at).map(|level| (level.kind.as_str(), level.name.as_str())).unzip();
        let ((kind0, name0), (kind1, name1), (kind2, name2)) = (level(0), level(1), level(2));
        let found = self.conn.query_row(
            "SELECT class, major_id, minor_id FROM __pql_property_targets
             WHERE level0type IS ?1 AND level0name IS ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
               AND level1type IS ?3 AND level1name IS ?4 COLLATE SQL_Latin1_General_CP1_CI_AS
               AND level2type IS ?5 AND level2name IS ?6 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
            params![kind0, name0, kind1, name1, kind2, name2],
            |r| Ok(Target { class: r.get(0)?, major: r.get(1)?, minor: r.get(2)? }),
        ).optional().map_err(|e| self.map_sqlite_err(e))?;
        if let Some(target) = found { return Ok(target) }
        let missing = |state| {
            let place = path.iter().map(|level| level.name.as_str()).collect::<Vec<_>>().join(".");
            SqlError::new(15135, 16, state, format!(
                "Object is invalid. Extended properties are not permitted on '{place}', or the object does not exist."))
        };
        let schema = kind0 == Some("SCHEMA");
        let known = |upto: usize| self.property_target(&path[..upto], invalid);
        match (kind0, kind1, kind2) {
            (_, _, Some(kind)) => {
                let parent = kind1.unwrap_or_default();
                if schema && !OBJECTS.contains(&parent) { return known(2) }
                let fits = match kind {
                    "COLUMN" => matches!(parent, "TABLE" | "VIEW" | "FUNCTION"),
                    "PARAMETER" => matches!(parent, "PROCEDURE" | "FUNCTION" | "AGGREGATE"),
                    "CONSTRAINT" => matches!(parent, "TABLE" | "FUNCTION"),
                    "INDEX" | "TRIGGER" => matches!(parent, "TABLE" | "VIEW"),
                    "EVENT NOTIFICATION" => parent == "QUEUE",
                    _ => return Err(invalid(11)),
                };
                if !fits { return Err(invalid(12)) }
                known(2)?;
                Err(match kind {
                    "COLUMN" => missing(15),
                    "PARAMETER" => missing(16),
                    "TRIGGER" => missing(17),
                    "INDEX" => invalid(17),
                    _ => missing(19),
                })
            }
            (_, Some(kind), None) => {
                if kind == "LOGICAL FILE NAME" { return Err(invalid(6)) }
                if !OBJECTS.contains(&kind) { return Err(invalid(5)) }
                if !schema { return Err(invalid(6)) }
                known(1)?;
                let other: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM __pql_property_targets WHERE level0name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                         AND level1name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND level2type IS NULL AND class = 1)",
                    params![name0, name1], |r| r.get(0)).map_err(|e| self.map_sqlite_err(e))?;
                Err(missing(match kind {
                    "XML SCHEMA COLLECTION" => 11,
                    "TYPE" => 10,
                    _ if other => 9,
                    _ => 8,
                }))
            }
            (Some(kind), None, None) => {
                debug_assert_eq!(depth, 1);
                let name = name0.unwrap_or_default();
                Err(match kind {
                    "SCHEMA" if name.same_name("sys") || name.same_name("INFORMATION_SCHEMA") => missing(5),
                    "SCHEMA" => missing(4),
                    "USER" => missing(2),
                    "TRIGGER" | "TYPE" | "FILEGROUP" | "ASSEMBLY" | "CONTRACT" | "EVENT NOTIFICATION" | "MESSAGE TYPE" | "PARTITION FUNCTION"
                    | "PARTITION SCHEME" | "PLAN GUIDE" | "REMOTE SERVICE BINDING" | "ROUTE" | "SERVICE" =>
                        SqlError::new(15096, 16, if kind == "TRIGGER" { 10 } else { 1 }, format!(
                            "Could not find object '{name}' or you do not have required permission or the object is not valid for adding extended property.")),
                    _ => invalid(3),
                })
            }
            _ => Err(SqlError::internal("The database has no target for its properties.")),
        }
    }
}
