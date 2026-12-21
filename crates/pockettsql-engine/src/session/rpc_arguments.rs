//! Resolve each supplied argument once, before evaluating defaults or running a body.
use super::{RpcParam, SqlError};

pub(super) struct Bindings {
    inline: [usize; 32],
    large: Vec<usize>,
}

impl Bindings {
    /// Validate every output request before any default or body can run.
    pub(super) fn check_directions<'a, D>(
        &self, declarations: &'a [D], args: &[RpcParam],
        formal: impl Fn(&'a D) -> (&'a str, bool),
    ) -> Result<(), SqlError> {
        for (index, decl) in declarations.iter().enumerate() {
            if self.position(index).is_some_and(|pos| args[pos].is_output) {
                let (name, output) = formal(decl);
                if !output {
                    let name = name.trim_start_matches('@');
                    return Err(SqlError::new(8162, 16, 2, format!(
                        r#"The formal parameter "@{name}" was not declared as an OUTPUT parameter, but the actual parameter passed in requested output."#
                    )));
                }
            }
        }
        Ok(())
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
    if args.len() > declarations.len() {
        return Err(SqlError::new(8144, 16, 2,
            format!("Procedure or function {procedure} has too many arguments specified.")));
    }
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
                return Err(SqlError::new(
                    119,
                    15,
                    1,
                    format!(
                        "Must pass parameter number {} and subsequent parameters as '@name = value'.",
                        index + 1
                    ),
                ));
            }
            index
        } else {
            named = true;
            let clean = name.trim_start_matches('@');
            let matches = |d: &'d D| {
                declared(d)
                    .trim_start_matches('@')
                    .eq_ignore_ascii_case(clean)
            };
            if declarations.get(index).is_some_and(&matches) {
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
