use pockettsql_types::collation::Name;
use super::{ParsedBatchEntry, Session, Stmt};
use std::borrow::Cow;

const OPTIONS: [&str; 5] = [
    "PARSEONLY",
    "NOEXEC",
    "SHOWPLAN_TEXT",
    "SHOWPLAN_XML",
    "SHOWPLAN_ALL",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dispatch {
    Execute,
    Skip,
    Explain,
    UnsupportedPlan,
}

#[derive(Clone, Copy)]
pub(super) struct ExecutionMode([bool; 5]);

impl ExecutionMode {
    pub(super) fn dispatch(self, stmt: &Stmt) -> Dispatch {
        for (index, option) in OPTIONS[..2].iter().enumerate() {
            if self.0[index]
                && !matches!(stmt, Stmt::SetOption(opt)
                if opt.option.same_name(option) && opt.value.eq_ignore_ascii_case("OFF"))
            {
                return Dispatch::Skip;
            }
        }
        if self.0[2..].contains(&true) {
            return match stmt {
                Stmt::SetOption(_) | Stmt::NoOp => Dispatch::Execute,
                Stmt::Select(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) => {
                    Dispatch::Explain
                }
                _ => Dispatch::UnsupportedPlan,
            };
        }
        Dispatch::Execute
    }

    fn set(&mut self, option: &str, on: bool) -> bool {
        if let Some(index) = OPTIONS
            .iter()
            .position(|name| option.same_name(name))
        {
            self.0[index] = on;
            true
        } else {
            false
        }
    }

    // A later SET ... OFF may be omitted as a non-writing request.
    // Each recorded request re-establishes its own entry mode.
    pub(super) fn reset_after_request(self, sql: &mut String) {
        if self.0.contains(&true) {
            sql.push_str("\nGO\n");
            for (name, enabled) in OPTIONS.into_iter().zip(self.0) {
                if enabled {
                    sql.push_str("SET ");
                    sql.push_str(name);
                    sql.push_str(" OFF;\n");
                }
            }
        }
    }

    // Replay starts with a fresh session. Establish the entry mode before
    // replaying the first statement, including a later SET ... OFF.
    pub(super) fn replay_sql(self, sql: &str) -> Cow<'_, str> {
        if !self.0.contains(&true) {
            return Cow::Borrowed(sql);
        }
        let mut text = String::new();
        for (active, name) in self.0.into_iter().zip(OPTIONS).rev() {
            if active {
                text.push_str("SET ");
                text.push_str(name);
                text.push_str(" ON;\n");
            }
        }
        text.push_str(sql);
        Cow::Owned(text)
    }
}

impl Session {
    pub(super) fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode([
            self.parseonly,
            self.noexec,
            self.showplan_text,
            self.showplan_xml,
            self.showplan_all,
        ])
    }

    pub(super) fn set_execution_mode(&mut self, option: &str, on: bool) -> bool {
        let mut mode = self.execution_mode();
        if !mode.set(option, on) {
            return false;
        }
        [
            self.parseonly,
            self.noexec,
            self.showplan_text,
            self.showplan_xml,
            self.showplan_all,
        ] = mode.0;
        true
    }

    // Follow top-level mode transitions in the same order as dispatch.
    // Nested control flow remains conservatively classified by the parser.
    pub(super) fn skips_request(&self, parsed: &ParsedBatchEntry) -> bool {
        let mut mode = self.execution_mode();
        for (batch, stmt) in parsed.batches.iter().flat_map(|b| b.statements.iter().map(move |stmt| (b, stmt))) {
            if let Some(on) = batch.parse_only {
                mode.0[0] = on;
            }
            if mode.dispatch(stmt) != Dispatch::Execute {
                continue;
            }
            if let Stmt::SetOption(opt) = stmt {
                mode.set(&opt.option, opt.value.eq_ignore_ascii_case("ON"));
            } else if crate::engine::stmt_contains_write(stmt)
                || matches!(
                    stmt,
                    Stmt::CommitTran { .. }
                        | Stmt::BeginTran { .. }
                        | Stmt::RollbackTran { .. }
                        | Stmt::SaveTran { .. }
                )
            {
                return false;
            }
        }
        true
    }
}
