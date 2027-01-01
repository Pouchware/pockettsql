//! Conditions that reach into views, and the other rewrites of joins and groups,
//! keep the results. The same query over a stored copy of the view, which none
//! of them can change, gives the expected rows.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    let mut s = Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap();
    for sql in [
        "CREATE TABLE dbo.customers(id int NOT NULL PRIMARY KEY, region int NULL, name varchar(20) NOT NULL, since date NULL, big bigint NOT NULL)",
        "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT dbo.customers SELECT i, NULLIF(i % 7, 0), CONCAT('s', i % 5), DATEADD(day, i % 9, '2024-01-01'), i % 4 FROM n",
        "CREATE TABLE dbo.orders(id int NOT NULL PRIMARY KEY, customer int NULL, kind int NOT NULL, day date NOT NULL, status varchar(10) NOT NULL)",
        "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
         INSERT dbo.orders SELECT i, NULLIF(i * 7 % 61, 0), i % 3, DATEADD(day, i % 40, '2024-01-01'), IIF(i % 4 = 0, 'Open', 'Shipped')
         FROM n OPTION (MAXRECURSION 0)",
        "CREATE INDEX ix_orders ON dbo.orders(customer)",
        "CREATE VIEW dbo.joined AS SELECT l.id, l.customer, l.kind, l.day, s.region, s.since, s.name FROM dbo.orders l JOIN dbo.customers s ON s.id = l.customer",
        "CREATE VIEW dbo.united AS SELECT id, customer, kind AS k FROM dbo.orders WHERE kind = 1
            UNION ALL SELECT id, customer, 10 + kind FROM dbo.orders WHERE kind = 2",
        "CREATE VIEW dbo.distincts AS SELECT customer, kind FROM dbo.orders UNION SELECT id, region FROM dbo.customers",
        "CREATE VIEW dbo.minus AS SELECT customer, kind FROM dbo.orders EXCEPT SELECT id, region FROM dbo.customers",
        "CREATE VIEW dbo.grouped AS SELECT customer, kind, COUNT(*) n, MAX(day) last FROM dbo.joined GROUP BY customer, kind HAVING COUNT(*) > 1",
        "CREATE VIEW dbo.numbered AS SELECT ROW_NUMBER() OVER (ORDER BY customer, day, id) AS no, customer, id FROM dbo.orders",
        "CREATE VIEW dbo.backwards AS SELECT ROW_NUMBER() OVER (ORDER BY customer DESC, id) AS no, customer, id FROM dbo.orders WHERE kind < 2",
        "CREATE VIEW dbo.parted AS SELECT ROW_NUMBER() OVER (PARTITION BY customer ORDER BY id) AS no, COUNT(*) OVER () AS total, customer, id FROM dbo.orders",
        "CREATE VIEW dbo.ranked AS SELECT RANK() OVER (ORDER BY customer) AS no, customer, id FROM dbo.orders",
        "CREATE VIEW dbo.numbered_groups AS SELECT ROW_NUMBER() OVER (ORDER BY s.id, l.kind) AS no, s.id AS customer, s.name, l.kind, COUNT(x.id) AS n
            FROM dbo.customers s JOIN dbo.orders l ON l.customer = s.id LEFT JOIN dbo.united x ON x.customer = s.id AND x.k = l.kind
            GROUP BY s.id, s.name, l.kind",
        "CREATE VIEW dbo.firsts AS SELECT TOP 40 id, customer FROM dbo.orders ORDER BY id",
        "CREATE VIEW dbo.paged AS SELECT id, customer FROM dbo.orders ORDER BY id OFFSET 10 ROWS FETCH NEXT 50 ROWS ONLY",
        "CREATE VIEW dbo.total AS SELECT MAX(customer) AS customer, COUNT(*) AS n FROM dbo.orders",
        "CREATE VIEW dbo.renamed(a, b) AS SELECT customer, id FROM dbo.orders",
        "CREATE VIEW dbo.wide AS SELECT CAST(customer AS bigint) AS customer, id FROM dbo.orders",
    ] {
        s.execute_batch(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    s
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let out = s.execute_batch(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let Some(ExecOutput::ResultSet(set)) = out.iter().rev().find(|o| matches!(o, ExecOutput::ResultSet(_))) else { panic!("{sql}") };
    let mut rows: Vec<Vec<String>> = set.rows.iter()
        .map(|r| r.iter().map(|v| if v.is_null() { "NULL".into() } else { v.to_display_string() }).collect()).collect();
    rows.sort();
    rows
}

fn plan(s: &mut Session, sql: &str) -> String {
    s.execute_batch("SET SHOWPLAN_TEXT ON").unwrap();
    let out = s.execute_batch(sql).unwrap();
    s.execute_batch("SET SHOWPLAN_TEXT OFF").unwrap();
    let Some(ExecOutput::ResultSet(set)) = out.first() else { panic!("{sql}") };
    set.rows.iter().map(|r| r[0].to_display_string()).collect::<Vec<_>>().join("\n")
}

/// `{v}` stands for the view, and then for a table with its rows.
fn same_as_stored(s: &mut Session, view: &str, queries: &[&str]) {
    s.execute_batch(&format!("SELECT * INTO dbo.stored FROM dbo.{view}")).unwrap();
    for sql in queries {
        let expected = rows(s, &sql.replace("{v}", "dbo.stored"));
        assert_eq!(rows(s, &sql.replace("{v}", &format!("dbo.{view}"))), expected, "{view}: {sql}");
    }
    s.execute_batch("DROP TABLE dbo.stored").unwrap();
}

#[test]
fn conditions_reach_a_view_behind_an_outer_join() {
    let mut s = session();
    let queries = [
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id = 7",
        "DECLARE @s int = 7; SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id = @s",
        "DECLARE @s int; SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id = @s",
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id IN (3, 7, 1000)",
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id IN (3, NULL)",
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id NOT IN (3, 7)",
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.region = 2",
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id AND s.region = 2 WHERE s.id < 9",
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id = 7 OR s.region = 1",
        "SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE v.customer IS NULL",
        "SELECT s.id, v.* FROM {v} v RIGHT JOIN dbo.customers s ON v.customer = s.id WHERE s.id = 7",
        "SELECT s.id, v.* FROM {v} v FULL JOIN dbo.customers s ON v.customer = s.id WHERE v.customer = 7",
        "SELECT s.id, v.customer FROM dbo.customers s JOIN {v} v ON v.customer = s.id WHERE v.customer = 7",
        "SELECT s.id, v.customer FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.big WHERE s.big = 3",
        "SELECT a.id, v.* FROM dbo.customers a LEFT JOIN dbo.customers b ON b.id = a.id LEFT JOIN {v} v ON v.customer = b.id WHERE a.id = 8",
        "SELECT a.id, v.* FROM dbo.customers a LEFT JOIN dbo.customers b ON b.id = a.id AND b.region = 3 LEFT JOIN {v} v ON v.customer = b.id WHERE a.id IN (8, 10)",
        "SELECT * FROM {v} WHERE customer = 7",
        "SELECT * FROM {v} WHERE customer IN (7, 9) AND customer <> 9",
        "SELECT * FROM {v} WHERE 7 = customer",
        "SELECT * FROM {v} WHERE customer IS NULL",
        "SELECT v.customer, COUNT(*) FROM {v} v WHERE v.customer = 7 GROUP BY v.customer",
        "SELECT x.customer, x.r FROM (SELECT customer, ROW_NUMBER() OVER (ORDER BY customer) r FROM {v}) x WHERE x.customer = 7",
    ];
    for view in ["joined", "united", "distincts", "minus", "grouped", "firsts", "paged", "total", "wide"] {
        same_as_stored(&mut s, view, &queries);
    }
    same_as_stored(&mut s, "renamed", &["SELECT s.id, v.* FROM dbo.customers s LEFT JOIN {v} v ON v.a = s.id WHERE s.id = 7", "SELECT * FROM {v} WHERE a IN (7, 8)"]);
    let sql = "SELECT s.id, v.last FROM dbo.customers s LEFT JOIN dbo.grouped v ON v.customer = s.id WHERE s.id = 7";
    assert!(plan(&mut s, sql).contains("SEARCH l USING INDEX dbo__orders__ix_orders (customer=?)"), "{}", plan(&mut s, sql));
}

/// A row number still counts the rows that the condition leaves out.
#[test]
fn row_numbers_do_not_change_with_the_condition() {
    let mut s = session();
    for view in ["numbered", "backwards", "parted", "ranked", "numbered_groups"] {
        let queries: Vec<String> = ["customer = 7", "customer = 60", "customer = 1", "customer = 1000", "customer IS NULL", "customer IN (7, 8)", "customer = 7 AND no > 0", "no = 5"]
            .iter().map(|c| format!("SELECT * FROM {{v}} WHERE {c}")).collect();
        let mut queries: Vec<&str> = queries.iter().map(String::as_str).collect();
        queries.extend([
            "SELECT s.id, v.no FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id = 7",
            "SELECT s.id, v.no FROM dbo.customers s LEFT JOIN {v} v ON v.customer = s.id WHERE s.id IN (7, 9)",
            // Nobody reads the number here, or only one part of the query does.
            "SELECT v.customer FROM {v} v WHERE v.customer = 7",
            "SELECT COUNT(*) FROM {v}",
            "SELECT v.customer FROM {v} v WHERE v.customer = 7 ORDER BY v.no",
            "SELECT s.id FROM dbo.customers s JOIN {v} v ON v.no = s.id",
            "SELECT v.customer FROM {v} v WHERE EXISTS (SELECT 1 FROM dbo.customers s WHERE s.id = v.no)",
            "SELECT s.id, a.x FROM dbo.customers s CROSS APPLY (SELECT MAX(v.no) AS x FROM {v} v WHERE v.customer = s.id) a WHERE s.id < 5",
            "SELECT v.customer, MAX(v.no) FROM {v} v GROUP BY v.customer HAVING MIN(v.no) > 9",
            "SELECT [no], customer FROM {v} WHERE customer = 7",
        ]);
        same_as_stored(&mut s, view, &queries);
    }
}

#[test]
fn an_update_takes_its_values_from_the_right_rows() {
    let mut s = session();
    for (view, value) in [("grouped", "n"), ("numbered", "id"), ("united", "k")] {
        let update = |from: &str| format!(
            "BEGIN TRAN; UPDATE s SET big = ISNULL(v.x, -1) FROM dbo.customers s LEFT JOIN (SELECT customer, SUM({value}) x FROM {from} GROUP BY customer) v
             ON v.customer = s.id WHERE s.region = 3; SELECT id, big FROM dbo.customers; ROLLBACK");
        s.execute_batch(&format!("SELECT * INTO dbo.stored FROM dbo.{view}")).unwrap();
        let expected = rows(&mut s, &update("dbo.stored"));
        assert_eq!(rows(&mut s, &update(&format!("dbo.{view}"))), expected, "{view}");
        s.execute_batch("DROP TABLE dbo.stored").unwrap();
    }
}

/// The columns that the primary key determines do not divide a group.
#[test]
fn keys_that_others_determine_change_no_group() {
    let mut s = session();
    for keys in ["s.id, s.name, s.region", "s.name, s.id, s.region", "s.name, s.region", "l.customer, s.name, s.since", "s.id, l.kind, s.name, YEAR(s.since)",
        "s.name, UPPER(s.name)", "l.id, s.name, l.day, DATEADD(day, 1, l.day)", "s.big, s.region, s.name"]
    {
        for join in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
            let sql = |from: &str| format!("SELECT {keys}, COUNT(*), MIN(l.id), MAX(s.id) FROM {from} GROUP BY {keys}")
                .replace("UPPER(s.name),", "UPPER(s.name) AS u,").replace("YEAR(s.since), C", "YEAR(s.since) AS y, C").replace("1, l.day), C", "1, l.day) AS d, C");
            let from = format!("dbo.orders l {join} dbo.customers s ON s.id = l.customer");
            // Without their keys the tables determine nothing.
            let expected = rows(&mut s, &sql(&from.replace("dbo.orders l", "(SELECT TOP 100000 * FROM dbo.orders) l")
                .replace("dbo.customers s", "(SELECT TOP 100000 * FROM dbo.customers) s")));
            assert_eq!(rows(&mut s, &sql(&from)), expected, "{keys} {join}");
        }
    }
}

#[test]
fn the_last_row_of_every_group() {
    let mut s = session();
    s.execute_batch("INSERT dbo.orders SELECT 1000 + id, customer, kind, day, status FROM dbo.orders WHERE id % 5 = 0").unwrap();
    for total in ["MAX", "MIN"] {
        for column in ["day", "id"] {
            for more in ["", " AND a.status <> 'Open'", " AND a.customer IS NOT NULL", " AND a.customer = 9", " AND a.kind > 0"] {
                let sql = |of: &str| format!("SELECT a.* FROM dbo.orders a WHERE a.{column} = (SELECT {total}({of}) FROM dbo.orders b WHERE b.customer = a.customer){more}");
                // An aggregate over an expression is left alone.
                let hidden = if column == "day" { "DATEADD(day, 0, b.day)" } else { "b.id + 0" };
                let expected = rows(&mut s, &sql(hidden));
                assert!(!expected.is_empty());
                assert_eq!(rows(&mut s, &sql(&format!("b.{column}"))), expected, "{total} {column}{more}");
            }
        }
    }
    // This aggregate belongs to the outer query, and the subquery has many rows.
    assert!(s.execute_batch("SELECT a.region, (SELECT MAX(a.id) FROM dbo.orders b) FROM dbo.customers a GROUP BY a.region")
        .is_err_and(|error| error.to_string().contains("more than 1 value")));
}

/// Numeric columns meet integers and each other with their index.
#[test]
fn a_numeric_column_uses_its_index() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.sources(id int NOT NULL PRIMARY KEY, a numeric(18, 0) NULL, b decimal(9, 2) NULL, m money NULL)").unwrap();
    s.execute_batch("CREATE INDEX ix_a ON dbo.sources(a); CREATE INDEX ix_b ON dbo.sources(b)").unwrap();
    s.execute_batch("INSERT dbo.sources VALUES (1, 5, 5, 5), (2, -5, 5.01, 5.0001), (3, 100, 20.5, 20.5), (4, NULL, NULL, NULL), (5, 0, 0, 0),
        (6, 999999999999999999, 9999999.99, 1000), (7, 20, -0.01, -0.01)").unwrap();
    for left in ["a", "b", "m"] {
        for right in ["CAST(5 AS int)", "CAST(5.01 AS decimal(5, 2))", "CAST(NULL AS int)", "CAST(-1 AS bigint)", "CAST(5.0001 AS money)", "q.a", "q.b", "q.m", "q.id"] {
            for op in ["=", "<>", "<", "<=", ">", ">="] {
                let sql = |l: &str, not: &str| format!("SELECT p.id, q.id FROM dbo.sources p CROSS JOIN dbo.sources q WHERE {not}({l} {op} {right})");
                for not in ["", "NOT "] {
                    let expected = rows(&mut s, &sql(&format!("(p.{left} + 0)"), not));
                    assert_eq!(rows(&mut s, &sql(&format!("p.{left}"), not)), expected, "{not}{left} {op} {right}");
                }
            }
        }
    }
    let sql = "SELECT p.id FROM dbo.sources p WHERE p.a = CAST(5 AS int) AND EXISTS (SELECT 1 FROM dbo.customers)";
    assert!(plan(&mut s, sql).contains("ix_a (a=?"), "{}", plan(&mut s, sql));
}

/// SQL Server compares a date that a datetime cannot hold.
#[test]
fn an_early_date_meets_a_datetime() {
    let mut s = session();
    s.execute_batch("INSERT dbo.customers VALUES (900, 1, 'old', '0001-01-01', 1), (901, 1, 'old', '1700-01-01', 1)").unwrap();
    for (condition, expected) in [("since < CAST('2024-01-01' AS datetime)", 2), ("since >= CAST('2024-01-01' AS datetime)", 0),
        ("CAST('2024-01-01' AS smalldatetime) > since", 2), ("since = CAST('2024-01-01' AS datetime)", 0), ("since <> CAST('2024-01-01' AS datetime)", 2),
        ("CAST('2024-01-01' AS datetime) NOT BETWEEN since AND since", 2)]
    {
        assert_eq!(rows(&mut s, &format!("SELECT id FROM dbo.customers WHERE id >= 900 AND {condition}")).len(), expected, "{condition}");
    }
}

/// With statistics the integer reaches the conversion as text.
#[test]
fn a_datetime_column_meets_an_integer_variable() {
    let mut s = session();
    s.execute_batch("CREATE TABLE dbo.stamps(id int NOT NULL PRIMARY KEY, start datetime NOT NULL)").unwrap();
    s.execute_batch("CREATE INDEX ix_stamps ON dbo.stamps(start)").unwrap();
    s.execute_batch("INSERT dbo.stamps SELECT id, DATEADD(day, id, '1900-01-01') FROM dbo.customers").unwrap();
    s.execute_batch("EXEC sp_updatestats").unwrap();
    for ty in ["int", "bigint", "smallint", "float", "decimal(9, 2)"] {
        assert_eq!(rows(&mut s, &format!("DECLARE @a {ty} = 10; SELECT COUNT(*) FROM dbo.stamps WHERE start <= @a")), [["10"]], "{ty}");
    }
}

/// A row number over an aggregate makes the whole table one group.
#[test]
fn an_unread_number_keeps_the_group_that_it_makes() {
    let mut s = session();
    for (name, number) in [
        ("counted", "ROW_NUMBER() OVER (ORDER BY COUNT(*))"),
        ("parted_by", "RANK() OVER (PARTITION BY MAX(customer) ORDER BY MIN(id))"),
        ("nested", "DENSE_RANK() OVER (ORDER BY 1 + ABS(SUM(kind)))"),
    ] {
        s.execute_batch(&format!("CREATE VIEW dbo.{name} AS SELECT {number} AS no, 'x' AS x FROM dbo.orders")).unwrap();
        for sql in [format!("SELECT COUNT(*) FROM dbo.{name}"), format!("SELECT COUNT(*) FROM dbo.{name} WHERE x = 'x'")] {
            assert_eq!(rows(&mut s, &sql), [["1"]], "{sql}");
        }
        assert_eq!(rows(&mut s, &format!("SELECT x FROM dbo.{name}")), [["x"]], "{name}");
    }
    s.execute_batch("CREATE VIEW dbo.of_groups AS SELECT ROW_NUMBER() OVER (ORDER BY COUNT(*)) AS no, kind FROM dbo.orders GROUP BY kind").unwrap();
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM dbo.of_groups"), [["3"]]);
}
