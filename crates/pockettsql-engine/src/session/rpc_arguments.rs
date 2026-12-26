//! Resolve each supplied argument once, before evaluating defaults or running a body.
use pockettsql_types::collation::Name;
use super::{RpcParam, Session, SqlError, SqlType, SqlValue, coerce_value};
use crate::engine::SignatureKey;

impl Session {
    pub(super) fn signature_key(&self, module: Option<i64>, sql: &str, definition: &str) -> SignatureKey {
        SignatureKey {
            db: (&*self.current_db_lower).into(),
            epoch: self.db_schema_ver.load(std::sync::atomic::Ordering::Acquire),
            options: self.options_bitmask() & (8 | 16 | 32 | 64 | 128 | 256 | 1024 | 4096 | 8192),
            date_first: self.datefirst,
            date_format: self.cold().dateformat.as_str().into(),
            language: self.cold().language.as_str().into(),
            module,
            sql: sql.into(),
            definition: definition.into(),
        }
    }
}

pub(super) fn convert_parameter(value: SqlValue, source: &SqlType, target: &SqlType, state: u8) -> Result<SqlValue, SqlError> {
    source.validate_assignment_pair(target)
        .map_err(|e| e.with_origin(pockettsql_types::error::ErrorOrigin::ParameterBinding))?;
    // A variant keeps the type of the argument.
    if *target == SqlType::SqlVariant && *source != SqlType::Null && !value.is_null() && !matches!(value, SqlValue::Variant { .. })
        && pockettsql_types::variant::validate_source(source, false).is_ok()
    {
        return Ok(SqlValue::Variant { base_type: Box::new(source.clone()), value: Box::new(value) });
    }
    coerce_value(value, target).map_err(|err| {
        if matches!(err.number, 220 | 241 | 242 | 244 | 245 | 248 | 6522 | 8114 | 8115) {
            SqlError::new(8114, 16, state, format!("Error converting data type {} to {}.",
                source.sql_server_name(), target.sql_server_name()))
                .with_origin(pockettsql_types::error::ErrorOrigin::ParameterBinding)
        } else {
            err
        }
    })
}

pub(super) fn input(arg: &RpcParam, target: &SqlType, cached: bool) -> Result<SqlValue, SqlError> {
    convert_parameter(arg.value.clone(), &arg.sql_type, target, if cached { 1 } else { 5 })
}

pub(super) struct Bindings {
    inline: [usize; 32],
    large: Vec<usize>,
}

impl Bindings {
    // Direction precedes conversion for the same formal, but must not
    // mask a conversion failure in an earlier formal.
    pub(super) fn check_direction(&self, index: usize, args: &[RpcParam], name: &str, output: bool) -> Result<(), SqlError> {
        if !output && self.position(index).is_some_and(|pos| args[pos].is_output) {
            let name = name.trim_start_matches('@');
            return Err(SqlError::new(8162, 16, 2, format!(
                r#"The formal parameter "@{name}" was not declared as an OUTPUT parameter, but the actual parameter passed in requested output."#
            )));
        }
        Ok(())
    }

    /// The argument with a value, unlike one that asks for the default.
    pub(super) fn given<'a>(&self, index: usize, args: &'a [RpcParam]) -> Option<&'a RpcParam> {
        self.position(index).map(|pos| &args[pos]).filter(|arg| !arg.use_default)
    }

    pub(super) fn position(&self, index: usize) -> Option<usize> {
        let pos = if self.large.is_empty() {
            self.inline[index]
        } else {
            self.large[index]
        };
        (pos != usize::MAX).then_some(pos)
    }
}

pub(super) fn rpc_name(p: &RpcParam) -> &str {
    p.name.as_deref().unwrap_or("")
}

pub(super) fn bind<'d, 'a, D, A>(
    procedure: &str,
    declarations: &'d [D],
    declared: impl Fn(&'d D) -> &'d str,
    args: &'a [A],
    supplied: impl Fn(&'a A) -> &'a str,
    missing: impl Fn(&D) -> Option<SqlError>,
) -> Result<Bindings, SqlError> {
    // Both live SQL Server profiles check arity before resolving names.
    if declarations.is_empty() && !args.is_empty() {
        // A text has no name.
        return Err(SqlError::new(8146, 16, if procedure.is_empty() { 1 } else { 2 },
            format!("Procedure {procedure} has no parameters and arguments were supplied.")));
    }
    if args.len() > declarations.len() {
        return Err(SqlError::new(8144, 16, 2,
            format!("Procedure or function {procedure} has too many arguments specified.")));
    }
    let procedure = if procedure.is_empty() { "sp_executesql" } else { procedure };
    let mut invalid_name = None;
    let mut bindings = Bindings {
        inline: [usize::MAX; 32],
        large: Vec::new(),
    };
    let slots = if declarations.len() <= bindings.inline.len() {
        &mut bindings.inline[..declarations.len()]
    } else {
        bindings.large.resize(declarations.len(), usize::MAX);
        &mut bindings.large[..]
    };
    let mut named = false;
    for (index, arg) in args.iter().enumerate() {
        let name = supplied(arg);
        let target = if name.is_empty() {
            if named {
                return Err(pockettsql_types::message::unnamed_argument(index + 1));
            }
            index
        } else {
            named = true;
            let clean = name.trim_start_matches('@');
            let matches = |d: &'d D| {
                declared(d)
                    .trim_start_matches('@')
                    .same_name(clean)
            };
            if declarations.get(index).is_some_and(matches) {
                index
            } else {
                let Some(position) = declarations.iter().position(matches) else {
                    invalid_name.get_or_insert_with(|| SqlError::new(8145, 16, 1,
                        format!("@{clean} is not a parameter for procedure {procedure}.")));
                    continue;
                };
                position
            }
        };
        if slots[target] != usize::MAX {
            invalid_name.get_or_insert_with(|| SqlError::new(8143, 16, 1,
                format!("Parameter '@{}' was supplied multiple times.", name.trim_start_matches('@'))));
            continue;
        }
        slots[target] = index;
    }
    if let Some(error) = invalid_name {
        // An invalid assignment can leave a required declaration unbound.
        // Report that first without evaluating defaults or running the body.
        for (slot, decl) in slots.iter().zip(declarations) {
            if *slot == usize::MAX && let Some(required) = missing(decl) {
                return Err(required);
            }
        }
        return Err(error);
    }
    Ok(bindings)
}
