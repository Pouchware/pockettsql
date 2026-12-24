//! The methods of the xml type and OPENXML.
use pockettsql_catalog::Instance;
use pockettsql_engine::{Engine, Session};
use pockettsql_types::ExecOutput;

fn session() -> Session {
    Engine::new(Instance::in_memory().unwrap()).open_session("master", "sa").unwrap()
}

/// The rows and errors of a batch.
fn run(s: &mut Session, sql: &str) -> String {
    let out = match s.execute_batch(sql) {
        Ok(out) => out,
        Err(e) => return format!("E{}.{}", e.number, e.state),
    };
    out.into_iter().flat_map(|o| match o {
        ExecOutput::ResultSet(r) => r.rows.iter().map(|row| {
            row.iter().map(|v| if v.is_null() { "NULL".into() } else { v.to_display_string() }).collect::<Vec<_>>().join("|")
        }).collect(),
        ExecOutput::Error(e) => vec![format!("E{}.{}", e.number, e.state)],
        _ => Vec::new(),
    }).collect::<Vec<_>>().join(";")
}

/// The answers that SQL Server 2022 gave.
#[test]
fn names_belong_to_their_namespaces() {
    let mut s = session();
    let ns = "WITH XMLNAMESPACES('http://e/1' AS ns1)";
    let doc = "DECLARE @x XML = '<root xmlns:ns1=\"http://e/1\"><ns1:item>a</ns1:item><ns1:item>b</ns1:item></root>';";
    let item = |text: &str| format!("<ns1:item xmlns:ns1=\"http://e/1\">{text}</ns1:item>");
    for (query, answer) in [
        ("@x.query('/root/ns1:item')", item("a") + &item("b")),
        ("@x.query('/root/ns1:item[2]')", item("b")),
        ("@x.query('/root/ns1:*')", item("a") + &item("b")),
        ("@x.query('/root/item')", String::new()),
        ("@x.exist('/root/ns1:item')", "1".into()),
        ("@x.value('(/root/ns1:item)[1]', 'varchar(50)')", "a".into()),
    ] {
        assert_eq!(run(&mut s, &format!("{doc} {ns} SELECT {query}")), answer, "{query}");
    }
    assert_eq!(run(&mut s, &format!("{doc} DECLARE @r XML; {ns} SELECT @r = @x.query('/root/ns1:item[1]'); SELECT @r")), item("a"));
    assert_eq!(run(&mut s, &format!("{doc} SELECT n.c.value('.', 'varchar(20)') FROM @x.nodes('/root/ns1:item') AS n(c)")), "E2229.1");
    let inner = "DECLARE @x XML = '<r xmlns:p=\"http://p\"><p:i xmlns:p=\"http://o\">inner</p:i><p:i>outer</p:i></r>';";
    assert_eq!(run(&mut s, &format!("{inner} WITH XMLNAMESPACES('http://p' AS p) SELECT n.c.value('.','varchar(20)') FROM @x.nodes('/r/p:i') AS n(c)")), "outer");
    for (declared, error) in [("'http://a' AS p, 'http://b' AS p", "E6869.1"), ("'' AS p", "E6874.1"), ("'http://a' AS xmlns", "E6871.1"), ("'http://a' AS xml", "E6872.1")] {
        assert_eq!(run(&mut s, &format!("DECLARE @x XML = '<a/>'; WITH XMLNAMESPACES({declared}) SELECT @x.query('/a')")), error);
    }
}

#[test]
fn predicates_compare_values() {
    let mut s = session();
    let doc = "DECLARE @x XML = '<r><i a=\"1\" b=\"x\" p=\"29.99\">A</i><i a=\"2\" b=\"x\" p=\"9.5\">B</i><i a=\"1\" b=\"y\" p=\"49.99\">C</i></r>';";
    for (path, answer) in [
        ("/r/i[@a=\"1\"][@b=\"x\"]", "A"), ("/r/i[@p>20]", "A;C"), ("/r/i[@p>20 and @p<40]", "A"), ("/r/i[@a=\"2\" or @b=\"y\"]", "B;C"),
        ("/r/i[last()]", "C"), ("/r/i[position()<3]", "A;B"), ("(/r/i)[2]", "B"), ("//i[contains(@b, \"y\")]", "C"), ("/r/i[not(@a=\"1\")]", "B"),
        ("/r/i[.=\"B\"]/..", "ABC"), ("/r/i[@a=sql:variable(\"@v\")]", "B"), ("/r/x", ""),
    ] {
        assert_eq!(run(&mut s, &format!("{doc} DECLARE @v INT = 2; SELECT n.c.value('.', 'varchar(20)') FROM @x.nodes('{path}') AS n(c)")), answer, "{path}");
    }
    for (query, answer) in [
        ("count(/r/i)", "3"), ("sum(/r/i/@a)", "4"), ("max(/r/i/@p)", "49.99"), ("local-name((/r/*)[1])", "i"), ("concat(\"a\", string(/r[1]/i[1]/@a))", "a1"),
        ("(/r/i/@p)[3]", "49.99"), ("(for $i in /r/i where $i/@a=\"1\" order by $i/@b descending return string($i))[1]", "C"),
    ] {
        assert_eq!(run(&mut s, &format!("{doc} SELECT @x.value('{query}', 'varchar(20)')")), answer, "{query}");
    }
    assert_eq!(run(&mut s, &format!("{doc} SELECT @x.value('/r/i', 'varchar(20)')")), "E2389.1");
    assert_eq!(run(&mut s, &format!("{doc} SELECT @x.query('for $i in /r/i[@a=\"1\"] return <v n=\"{{$i/@b}}\">{{data($i)}}</v>')")), "<v n=\"x\">A</v><v n=\"y\">C</v>");
}

#[test]
fn rows_of_nodes_know_their_document() {
    let mut s = session();
    let doc = "DECLARE @x XML = '<o id=\"7\"><l n=\"1\"><q>5</q></l><l n=\"2\"><q>6</q><q>8</q></l></o>';";
    assert_eq!(run(&mut s, &format!("{doc} SELECT l.c.value('../@id', 'int'), l.c.value('@n', 'int'), q.c.value('.', 'int') \
        FROM @x.nodes('/o/l') l(c) CROSS APPLY l.c.nodes('q') q(c)")), "7|1|5;7|2|6;7|2|8");
    assert_eq!(run(&mut s, &format!("{doc} SELECT l.c.query('q') FROM @x.nodes('/o/l') l(c)")), "<q>5</q>;<q>6</q><q>8</q>");
    assert_eq!(run(&mut s, &format!("{doc} SELECT l.c FROM @x.nodes('/o/l') l(c)")), "E493.1");
    assert_eq!(run(&mut s, &format!("{doc} SELECT * FROM @x.nodes('/o/l') l(c)")), "E493.1");
    assert_eq!(run(&mut s, &format!("{doc} SELECT COUNT(*) FROM @x.nodes('/o/l') l(c) WHERE l.c IS NOT NULL")), "2");
    run(&mut s, "CREATE TABLE xt (id INT, x XML); INSERT INTO xt VALUES (1, '<a><b k=\"1\">x</b><b k=\"2\">y</b></a>'), (2, NULL)");
    assert_eq!(run(&mut s, "SELECT id, x.value('(/a/b[@k=sql:column(\"xt.id\")])[1]', 'varchar(9)') FROM xt ORDER BY id"), "1|x;2|NULL");
}

#[test]
fn modify_changes_the_chosen_nodes() {
    let mut s = session();
    for (change, answer) in [
        ("insert <c/> into (/a)[1]", "<a><b k=\"1\">x</b><b k=\"2\">y</b><c/></a>"),
        ("insert (<c/>, <d>1</d>) as first into (/a)[1]", "<a><c/><d>1</d><b k=\"1\">x</b><b k=\"2\">y</b></a>"),
        ("insert <c/> before (/a/b[@k=\"2\"])[1]", "<a><b k=\"1\">x</b><c/><b k=\"2\">y</b></a>"),
        ("insert attribute m {\"3\"} into (/a/b)[2]", "<a><b k=\"1\">x</b><b k=\"2\" m=\"3\">y</b></a>"),
        ("insert <v>{sql:variable(\"@v\")}</v> into (/a)[1]", "<a><b k=\"1\">x</b><b k=\"2\">y</b><v>9</v></a>"),
        ("delete /a/b[@k=\"1\"]", "<a><b k=\"2\">y</b></a>"),
        ("delete //@k", "<a><b>x</b><b>y</b></a>"),
        ("replace value of (/a/b[2]/text())[1] with \"z\"", "<a><b k=\"1\">x</b><b k=\"2\">z</b></a>"),
        ("replace value of (/a/b/@k)[1] with sql:variable(\"@v\")", "<a><b k=\"9\">x</b><b k=\"2\">y</b></a>"),
        ("replace value of (/a/q/text())[1] with \"z\"", "<a><b k=\"1\">x</b><b k=\"2\">y</b></a>"),
    ] {
        assert_eq!(run(&mut s, &format!("DECLARE @v INT = 9, @x XML = '<a><b k=\"1\">x</b><b k=\"2\">y</b></a>'; SET @x.modify('{change}'); SELECT @x")), answer, "{change}");
    }
}

/// The rows that SQL Server 2022 gave.
#[test]
fn openxml_without_columns_gives_the_edge_table() {
    let mut s = session();
    let mut edges = |doc: &str, path: &str| run(&mut s, &format!("DECLARE @h INT; EXEC sp_xml_preparedocument @h OUTPUT, N'{doc}'; \
        SELECT id, parentid, nodetype, localname, prefix, namespaceuri, prev, text FROM OPENXML(@h, '{path}') ORDER BY id; EXEC sp_xml_removedocument @h"));
    assert_eq!(edges("<root id=\"123\">content</root>", "/"),
        "0|NULL|1|root|NULL|NULL|NULL|NULL;2|0|2|id|NULL|NULL|NULL|NULL;3|0|3|#text|NULL|NULL|NULL|content;4|2|3|#text|NULL|NULL|NULL|123");
    assert_eq!(edges("<root>Text before<child>Child content</child>Text after</root>", "/"),
        "0|NULL|1|root|NULL|NULL|NULL|NULL;2|0|1|child|NULL|NULL|3|NULL;3|0|3|#text|NULL|NULL|NULL|Text before;\
         4|0|3|#text|NULL|NULL|2|Text after;5|2|3|#text|NULL|NULL|NULL|Child content");
    assert_eq!(edges("<?xml version=\"1.0\"?><root>test</root>", "/"),
        "0|NULL|1|root|NULL|NULL|1|NULL;1|NULL|7|xml|NULL|NULL|NULL|NULL;2|1|2|version|NULL|NULL|NULL|NULL;\
         4|2|3|#text|NULL|NULL|NULL|1.0;5|0|3|#text|NULL|NULL|NULL|test");
    assert_eq!(edges("<root><target>found</target><other>no</other></root>", "/root/target"),
        "2|0|1|target|NULL|NULL|NULL|NULL;4|2|3|#text|NULL|NULL|NULL|found");
    assert_eq!(edges("<root xmlns:n=\"http://n\"><n:c>v</n:c></root>", "/root/n:c"), "E6603.2");
    assert_eq!(run(&mut s, "SELECT * FROM OPENXML(999999, '/')"), "E8179.5");
}
