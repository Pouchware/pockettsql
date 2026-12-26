//! Which writes the shared writer of a database on disk can take.
//!
//! That thread has a connection of its own. It does not know the settings,
//! the user, the clock or the functions of the session.

use super::Session;

/// Functions whose value depends only on their arguments, with the settings
/// that `Session::has_writer_settings` checks.
const INDEPENDENT: [&str; 18] = [
    "tsql_bin_cmp", "tsql_bin_key", "tsql_bin_text", "tsql_text_bin", "tsql_convert", "tsql_datalength", "tsql_fit", "tsql_guid_key",
    "tsql_guid_value", "tsql_idiv", "tsql_imod", "tsql_len", "tsql_lower", "tsql_missing", "tsql_newid", "tsql_round",
    "tsql_upper", "tsql_variant_pack",
];
const INDEPENDENT_GROUPS: [&str; 3] = ["tsql_check_", "tsql_checked_", "tsql_dec_"];

/// Functions of SQLite that read the state of a connection.
const CONNECTION: [&str; 3] = ["changes", "total_changes", "last_insert_rowid"];

pub(super) fn is_independent(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            quote @ (b'\'' | b'"') => {
                at += 1;
                while at < bytes.len() && bytes[at] != quote {
                    at += 1;
                }
                at += 1;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = at;
                while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                    at += 1;
                }
                if bytes.get(at) != Some(&b'(') {
                    continue;
                }
                let name = &sql[start..at];
                let own = name.starts_with("tsql_") || name.starts_with("__");
                if CONNECTION.contains(&name)
                    || own && !INDEPENDENT.contains(&name) && !INDEPENDENT_GROUPS.iter().any(|group| name.starts_with(group))
                {
                    return false;
                }
            }
            _ => at += 1,
        }
    }
    true
}

impl Session {
    /// The settings that change the conversions and the arithmetic of a write.
    pub(super) fn has_writer_settings(&self) -> bool {
        let runtime = self.runtime.read();
        runtime.ansi_warnings && !runtime.numeric_roundabort && runtime.dateformat == "mdy"
            && self.cold().language.eq_ignore_ascii_case("us_english")
            && !self.instance.database_options.is_on(&runtime.db_name, "is_read_only")
    }
}

#[cfg(test)]
mod tests {
    use super::is_independent;

    #[test]
    fn only_known_functions_are_independent() {
        assert!(is_independent(r#"INSERT INTO "dbo__t" ("a") VALUES (tsql_convert('INT', ?1, 0, 0), max(1, 2))"#));
        assert!(is_independent(r#"UPDATE "tsql_getdate(" SET a = 'tsql_getdate()'"#));
        assert!(!is_independent("UPDATE t SET a = tsql_getdate()"));
        assert!(!is_independent("UPDATE t SET a = tsql_len(tsql_eval_scalar_udf('dbo', 'f'))"));
        assert!(!is_independent("UPDATE t SET a = last_insert_rowid()"));
    }
}
