use pockettsql_binder::EmptySessionVars;
use pockettsql_parser::{Expr, FunctionArg, ObjectName};
use pockettsql_planner::executor::{RowSchema, eval_expr};
use pockettsql_planner::plan::RowColMeta;
use pockettsql_types::{Collation, SqlType, SqlValue};

fn call(name: &str, arg: Expr) -> Expr {
    Expr::FunctionCall {
        name: ObjectName::single(name),
        distinct: false,
        args: vec![FunctionArg::Expr(arg)],
        within_group: None,
        over: None,
        ignore_nulls: false,
    }
}

#[test]
fn native_case_mapping_uses_input_locale_through_nested_calls() {
    for collation in [Collation::turkish(), Collation::from_name("Turkish_CS_AS").unwrap()] {
        let schema = RowSchema::from_vec(vec![RowColMeta {
            rel_idx: 0,
            alias_lower: "t".into(),
            col_name: "k".into(),
            col_lower: "k".into(),
            sql_type: SqlType::NVarChar(Some(16)),
            nullable: true,
            collation,
        }]);
        let k = Expr::Ident("k".into());
        let upper = call("UPPER", k.clone());
        let lower = call("LOWER", k);
        for (expr, expected) in [
            (upper.clone(), "IIİİŞ "),
            (lower.clone(), "ııiiş "),
            (call("UPPER", lower), "IIİİŞ "),
            (call("LOWER", upper), "ııiiş "),
        ] {
            let run = |v| eval_expr(&expr, &[v], &schema, &EmptySessionVars).unwrap();
            assert_eq!(
                run(SqlValue::String("IıİiŞ ".into())),
                SqlValue::String(expected.into())
            );
            assert_eq!(run(SqlValue::Null), SqlValue::Null);
            assert_eq!(schema.col_collation(&expr), collation);
        }
    }
}

#[test]
fn native_charindex_uses_declared_source_width_and_collation() {
    for (ty, expected) in [
        (SqlType::NVarChar(Some(8)), SqlValue::Int(2)),
        (SqlType::NVarChar(None), SqlValue::BigInt(2)),
    ] {
        let schema = RowSchema::from_vec(vec![RowColMeta {
            rel_idx: 0,
            alias_lower: "t".into(),
            col_name: "k".into(),
            col_lower: "k".into(),
            sql_type: ty,
            nullable: true,
            collation: Collation::turkish(),
        }]);
        let mut expr = call("CHARINDEX", Expr::String { value: "I".into(), is_unicode: true });
        if let Expr::FunctionCall { args, .. } = &mut expr {
            args.push(FunctionArg::Expr(Expr::Ident("k".into())));
        }
        let row = [SqlValue::String("iı".into())];
        assert_eq!(eval_expr(&expr, &row, &schema, &EmptySessionVars).unwrap(), expected);
    }
}

#[test]
fn native_replacement_preserves_original_unmatched_text() {
    for (collation, expected) in [
        (Collation::turkish(), "xxiİ "),
        (Collation::binary(), "xıiİ "),
    ] {
        let schema = RowSchema::from_vec(vec![RowColMeta {
            rel_idx: 0,
            alias_lower: "t".into(),
            col_name: "k".into(),
            col_lower: "k".into(),
            sql_type: SqlType::NVarChar(Some(20)),
            nullable: true,
            collation,
        }]);
        let mut expr = call("REPLACE", Expr::Ident("k".into()));
        if let Expr::FunctionCall { args, .. } = &mut expr {
            for v in ["I", "x"] {
                args.push(FunctionArg::Expr(Expr::String { value: v.into(), is_unicode: true }));
            }
        }
        let row = [SqlValue::String("Iıiİ ".into())];
        assert_eq!(eval_expr(&expr, &row, &schema, &EmptySessionVars).unwrap(), SqlValue::String(expected.into()));
    }
}
