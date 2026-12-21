//! Resolve each supplied argument once, before evaluating defaults or running a body.
use super::{RpcParam, SqlError};

pub(super) struct Bindings {
    inline: [usize; 32],
    large: Vec<usize>,
}

impl Bindings {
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
) -> Result<Bindings, SqlError> {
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
            if index >= slots.len() {
                return Err(SqlError::new(
                    8144,
                    16,
                    2,
                    format!("Procedure or function {procedure} has too many arguments specified."),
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
                declarations.iter().position(matches).ok_or_else(|| {
                    SqlError::new(
                        8145,
                        16,
                        1,
                        format!("@{clean} is not a parameter for procedure {procedure}."),
                    )
                })?
            }
        };
        if slots[target] != usize::MAX {
            return Err(SqlError::new(
                8143,
                16,
                1,
                format!(
                    "Parameter '@{}' was supplied multiple times.",
                    name.trim_start_matches('@')
                ),
            ));
        }
        slots[target] = index;
    }
    Ok(bindings)
}
