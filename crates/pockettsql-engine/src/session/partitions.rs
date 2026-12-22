//! Statements on partition functions, partition schemes and partitions. The
//! session evaluates their expressions, the binder changes the catalog.

use pockettsql_binder::ddl::partitions;
use pockettsql_parser::{AlterTableAction, PartitionRange};
use pockettsql_types::SqlType;

use super::*;

impl Session {
    /// The value of a boundary in the type of its function.
    fn boundary_value(&self, expr: &Expr, ty: &SqlType) -> Result<SqlValue, SqlError> {
        let cast = Expr::Cast { expr: Box::new(expr.clone()), sql_type: ty.clone(), is_try: false };
        self.eval_expr_typed(&cast, Some(ty))
    }

    fn partition_number(&self, expr: &Expr) -> Result<i64, SqlError> {
        match self.boundary_value(expr, &SqlType::Int)? {
            SqlValue::Int(n) => Ok(i64::from(n)),
            SqlValue::BigInt(n) => Ok(n),
            _ => Ok(0),
        }
    }

    pub(super) fn exec_partition_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::CreatePartitionFunction { name, input_type, range_right, values } => {
                partitions::check_function_type(input_type)?;
                let values = values.iter().map(|v| self.boundary_value(v, input_type)).collect::<Result<_, _>>()?;
                if !partitions::create_partition_function(&self.conn, name, input_type, *range_right, values)? {
                    outputs.push(ExecOutput::info(7709, 0, 1, format!(
                        "Warning: Range value list for partition function '{name}' is not sorted by value. Mapping of partitions to filegroups during CREATE PARTITION SCHEME will use the sorted boundary values if the function '{name}' is referenced in CREATE PARTITION SCHEME.")));
                }
            }
            Stmt::DropPartitionFunction { name } => partitions::drop_partition_function(&self.conn, name)?,
            Stmt::CreatePartitionScheme { name, function_name, all, filegroups } => {
                if let Some(next) = partitions::create_partition_scheme(&self.conn, name, function_name, *all, filegroups)? {
                    outputs.push(ExecOutput::info(7712, 0, 1, format!(
                        "Partition scheme '{name}' has been created successfully. '{next}' is marked as the next used filegroup in partition scheme '{name}'.")));
                }
            }
            Stmt::DropPartitionScheme { name } => partitions::drop_partition_scheme(&self.conn, name)?,
            Stmt::AlterPartitionScheme { name, next_used } => partitions::set_next_used(&self.conn, name, next_used.as_deref())?,
            Stmt::AlterPartitionFunction { name, split_value, merge_value } => {
                let ty = partitions::partition_function_type(&self.conn, name)?;
                if let Some(expr) = split_value.as_ref().or(merge_value.as_ref()) {
                    let value = self.boundary_value(expr, &ty)?;
                    partitions::alter_partition_function(&self.conn, name, &value, split_value.is_some(),
                        |e| self.boundary_value(e, &ty))?;
                }
            }
            _ => unreachable!(),
        }
        Ok(FlowSignal::None)
    }

    pub(super) fn truncate_partitions(&self, table: &TableMeta, written: &str, ranges: &[PartitionRange]) -> Result<(), SqlError> {
        let ranges = ranges.iter().map(|(first, last)| {
            let first = self.partition_number(first)?;
            Ok((first, last.as_ref().map_or(Ok(first), |last| self.partition_number(last))?))
        }).collect::<Result<Vec<_>, SqlError>>()?;
        partitions::truncate_partitions(&self.conn, table, written, &ranges)
    }

    /// Check the partition number of ALTER INDEX ... REBUILD or REORGANIZE.
    pub(super) fn require_index_partition(&self, table: &ObjectName, index: Option<&str>, reorganize: bool, number: &Expr) -> Result<(), SqlError> {
        let Ok(meta) = self.resolve_user_table(table) else { return Ok(()) };
        partitions::require_index_partition(&self.conn, &meta, index, reorganize, self.partition_number(number)?)
    }

    /// Check the partition number of ALTER TABLE ... REBUILD, if it has one.
    pub(super) fn check_rebuilt_partition(&self, stmt: &pockettsql_parser::AlterTableStmt) -> Result<(), SqlError> {
        for action in &stmt.actions {
            let AlterTableAction::Rebuild { partition: Some(number) } = action else { continue };
            let Ok(meta) = self.resolve_user_table(&stmt.name) else { continue };
            partitions::require_table_partition(&self.conn, &meta, self.partition_number(number)?)?;
        }
        Ok(())
    }

    /// Run the SWITCH of an ALTER TABLE, if it has one.
    pub(super) fn switch_partitions(&self, stmt: &pockettsql_parser::AlterTableStmt) -> Result<(), SqlError> {
        self.check_rebuilt_partition(stmt)?;
        for action in &stmt.actions {
            let AlterTableAction::SwitchPartition { source, target, target_partition } = action else { continue };
            let number = |expr: &Option<Expr>| expr.as_ref().map(|e| self.partition_number(e)).transpose();
            let from = self.resolve_user_table(&stmt.name)?;
            let to = self.resolve_user_table(target).map_err(|e| match e.number {
                208 => SqlError::new(1088, 16, 29, format!(
                    "Cannot find the object \"{}\" because it does not exist or you do not have permissions.", target.display())),
                _ => e,
            })?;
            partitions::switch_partition(&self.conn, &self.current_db(),
                &partitions::SwitchSide { table: &from, partition: number(source)? },
                &partitions::SwitchSide { table: &to, partition: number(target_partition)? })?;
        }
        Ok(())
    }
}
