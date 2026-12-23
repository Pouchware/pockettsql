//! System procedures that are written in T-SQL, as the server does. The
//! results were measured on SQL Server 2022.

/// The definition of the procedure with this name in upper case.
pub(crate) fn definition(name: &str, arguments: usize) -> Option<&'static str> {
    Some(match name {
        "SP_HELPTEXT" => include_str!("scripts/sp_helptext.sql"),
        "SP_HELPTRIGGER" => include_str!("scripts/sp_helptrigger.sql"),
        "SP_HELPINDEX" => include_str!("scripts/sp_helpindex.sql"),
        "SP_HELPSTATS" => include_str!("scripts/sp_helpstats.sql"),
        "SP_HELPCONSTRAINT" => include_str!("scripts/sp_helpconstraint.sql"),
        // Without a name it lists all objects.
        "SP_HELP" if arguments > 0 => include_str!("scripts/sp_help.sql"),
        "SP_RECOMPILE" => include_str!("scripts/sp_recompile.sql"),
        _ => return None,
    })
}

/// The procedures that do not count the rows of their results.
pub(crate) fn sends_no_counts(name: &str) -> bool {
    matches!(name, "SP_FKEYS" | "SP_STATISTICS" | "SP_STATISTICS_100" | "SP_SPACEUSED" | "SP_HELPUSER" | "SP_LOCK"
        | "SP_CONFIGURE" | "SP_DATABASES")
}
