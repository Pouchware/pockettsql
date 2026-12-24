//! The methods of the xml type, and OPENXML.
mod eval;
mod syntax;
mod tree;

use eval::{Arguments, Evaluator, Item};
use rusqlite::Connection;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use syntax::{Change, Expr, Place};
use tree::{DOCUMENT, Kind, Name, NodeId, Scope, Tree};

pub fn escape_xml_text(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;") }

pub fn escape_xml_attr(s: &str) -> String { escape_xml_text(s).replace('"', "&quot;") }

/// A row of nodes() names a node of its document. The mark is no character of
/// XML, so that no document starts with it.
const REFERENCE: char = '\u{1}';

thread_local! {
    /// Methods on the rows of nodes() read the same document again and again.
    static LAST: RefCell<Option<(String, Rc<Tree>)>> = const { RefCell::new(None) };
    static QUERIES: RefCell<Vec<(String, Rc<Expr>)>> = const { RefCell::new(Vec::new()) };
}

fn document(xml: &str) -> Result<(Rc<Tree>, NodeId), String> {
    let (id, text) = match xml.strip_prefix(REFERENCE).and_then(|rest| rest.split_once(REFERENCE)) {
        Some((id, text)) => (id.parse().unwrap_or(DOCUMENT), text),
        None => (DOCUMENT, xml),
    };
    let known = LAST.with_borrow(|last| last.as_ref().filter(|(known, _)| known == text).map(|(_, tree)| Rc::clone(tree)));
    let tree = match known {
        Some(tree) => tree,
        None => {
            let tree = Rc::new(Tree::parse(text, true)?);
            LAST.set(Some((text.to_owned(), Rc::clone(&tree))));
            tree
        }
    };
    if id >= tree.nodes.len() { Err("The reference to an XML node is not valid.".into()) } else { Ok((tree, id)) }
}

fn compiled(query: &str) -> Result<Rc<Expr>, String> {
    if let Some(known) = QUERIES.with_borrow(|all| all.iter().find(|(text, _)| text == query).map(|(_, expr)| Rc::clone(expr))) {
        return Ok(known);
    }
    let expr = Rc::new(syntax::Parser::query(query)?);
    QUERIES.with_borrow_mut(|all| {
        if all.len() >= 16 { all.remove(0); }
        all.push((query.to_owned(), Rc::clone(&expr)));
    });
    Ok(expr)
}

/// Why the text is no query, for the time when a statement is compiled.
/// `single` asks for the rule of value(), which needs one item.
pub fn check_query(query: &str, single: bool) -> Result<(), String> {
    let expr = compiled(query)?;
    if single && syntax::can_be_many(&expr) {
        return Err("TSQL_ERR_2389_16_1:'value()' requires a singleton (or empty sequence), found operand of type 'xdt:untypedAtomic *'".into());
    }
    Ok(())
}

fn xml_value(xml: &str, query: &str, sql_type: &str, arguments: &[Option<Item>]) -> Result<Option<String>, String> {
    let (tree, context) = document(xml)?;
    let mut evaluator = Evaluator::new(tree, Arguments::Listed(arguments));
    let items = evaluator.run(&*compiled(query)?, context)?;
    let text = items.first().map(|item| item.text(&evaluator.tree));
    Ok(text.map(|text| match text.trim() {
        "true" if sql_type.trim().eq_ignore_ascii_case("bit") => "1".into(),
        "false" if sql_type.trim().eq_ignore_ascii_case("bit") => "0".into(),
        _ => text,
    }))
}

fn xml_query(xml: &str, query: &str, arguments: &[Option<Item>]) -> Result<String, String> {
    let (tree, context) = document(xml)?;
    let mut evaluator = Evaluator::new(tree, Arguments::Listed(arguments));
    let items = evaluator.run(&*compiled(query)?, context)?;
    let mut out = String::new();
    let mut after_value = false;
    for item in items {
        if let Item::Node(id) = item {
            if matches!(evaluator.tree.nodes[id].kind, Kind::Attribute) {
                return Err("TSQL_ERR_2396_16_1:XQuery: Attribute may not appear outside of an element".into());
            }
            evaluator.tree.write(id, &mut Scope::new(), &mut out);
            after_value = false;
        } else {
            if std::mem::replace(&mut after_value, true) { out.push(' '); }
            out.push_str(&escape_xml_text(&item.text(&evaluator.tree)));
        }
    }
    Ok(out)
}

fn xml_exist(xml: &str, query: &str, arguments: &[Option<Item>]) -> Result<bool, String> {
    let (tree, context) = document(xml)?;
    Ok(!Evaluator::new(tree, Arguments::Listed(arguments)).run(&*compiled(query)?, context)?.is_empty())
}

/// The numbers of the nodes, as a JSON array.
fn xml_nodes_json(xml: &str, query: &str, arguments: &[Option<Item>]) -> Result<String, String> {
    let (tree, context) = document(xml)?;
    let known = tree.nodes.len();
    let ids = Evaluator::new(tree, Arguments::Listed(arguments)).run(&*compiled(query)?, context)?.into_iter().map(|item| match item {
        Item::Node(id) if id < known => Ok(id),
        _ => Err(syntax::unsupported("nodes() of a constructed value")),
    }).collect::<Result<Vec<_>, _>>()?;
    serde_json::to_string(&ids).map_err(|e| e.to_string())
}

pub fn xml_modify(doc: &str, change: &str, variables: &HashMap<String, String>) -> Result<String, String> {
    let (tree, context) = document(doc)?;
    let change = syntax::Parser::change(change)?;
    let mut evaluator = Evaluator::new(tree, Arguments::Named(variables));
    let target = |evaluator: &mut Evaluator<'_>, expr: &Expr, number: i32, what: &str| {
        let nodes = evaluator.run(expr, context)?;
        if syntax::can_be_many(expr) && nodes.len() > 1 {
            return Err(format!("TSQL_ERR_{number}_16_1:XQuery [modify()]: The target of '{what}' must be {} node.",
                if what == "insert" { "a single" } else { "at most one" }));
        }
        Ok(nodes.into_iter().find_map(|item| if let Item::Node(id) = item { Some(id) } else { None }))
    };
    match change {
        Change::Delete(expr) => for item in evaluator.run(&expr, context)? {
            if let Item::Node(id) = item { remove(Rc::make_mut(&mut evaluator.tree), id); }
        },
        Change::Replace(expr, value) => {
            let Some(id) = target(&mut evaluator, &expr, 2337, "replace")? else { return Ok(written(&evaluator.tree)) };
            let value = evaluator.run(&value, context)?.iter().map(|item| item.text(&evaluator.tree)).collect::<Vec<_>>().join(" ");
            let tree = Rc::make_mut(&mut evaluator.tree);
            if tree.nodes[id].kind == Kind::Element {
                tree.nodes[id].children.clear();
                tree.append(id, Kind::Text, Name::default(), value);
            } else {
                tree.nodes[id].value = value;
            }
        }
        Change::Insert(content, place, expr) => {
            let items = evaluator.run(&content, context)?;
            let Some(id) = target(&mut evaluator, &expr, 2226, "insert")? else { return Ok(written(&evaluator.tree)) };
            let beside = matches!(place, Place::Before | Place::After);
            let parent = if beside { evaluator.tree.nodes[id].parent.unwrap_or(DOCUMENT) } else { id };
            // A variable of the type xml inserts its nodes.
            let mut nodes = Vec::new();
            for item in items {
                match &item {
                    Item::Untyped(text) if text.trim_start().starts_with('<') => {
                        let other = Tree::parse(text, true)?;
                        let tree = Rc::make_mut(&mut evaluator.tree);
                        for &child in &other.nodes[DOCUMENT].children { nodes.push(tree.graft(&other, child, Some(parent))); }
                    }
                    _ => nodes.extend(evaluator.as_nodes(vec![item], parent)),
                }
            }
            let tree = Rc::make_mut(&mut evaluator.tree);
            let (attributes, children): (Vec<_>, Vec<_>) = nodes.into_iter().partition(|&id| tree.nodes[id].kind == Kind::Attribute);
            for &new in &attributes {
                let name = tree.nodes[new].name.clone();
                if tree.nodes[parent].attributes.iter().any(|&old| tree.nodes[old].name == name) {
                    return Err(format!("TSQL_ERR_6308_16_1:XML well-formedness check: Duplicate attribute '{}'. Rewrite your XQuery so it returns well-formed XML.", name.local));
                }
                tree.nodes[parent].attributes.push(new);
            }
            let known = &mut tree.nodes[parent].children;
            let here = known.iter().position(|&child| child == id);
            let at = match place {
                Place::First => 0,
                Place::Last => known.len(),
                Place::Before => here.unwrap_or(0),
                Place::After => here.map_or(known.len(), |at| at + 1),
            };
            known.splice(at..at, children);
        }
    }
    Ok(written(&evaluator.tree))
}

fn remove(tree: &mut Tree, id: NodeId) {
    if let Some(parent) = tree.nodes[id].parent {
        tree.nodes[parent].children.retain(|&child| child != id);
        tree.nodes[parent].attributes.retain(|&attribute| attribute != id);
    }
}

fn written(tree: &Tree) -> String {
    let mut out = String::new();
    tree.write(DOCUMENT, &mut Scope::new(), &mut out);
    out
}

/// Whether the text is a document for sp_xml_preparedocument.
pub fn check_document(xml: &str) -> Result<(), String> {
    let tree = Tree::parse(xml, false)?;
    if tree.nodes[DOCUMENT].children.iter().any(|&id| tree.nodes[id].kind == Kind::Element) {
        Ok(())
    } else {
        Err("XML document must have a top level element.".into())
    }
}

/// The prolog of a query that has the namespaces of the root of a document.
pub fn namespaces_of(xml: &str) -> Result<String, String> {
    let tree = Tree::parse(xml, false)?;
    let Some(&root) = tree.nodes[DOCUMENT].children.iter().find(|&&id| tree.nodes[id].kind == Kind::Element) else { return Ok(String::new()) };
    Ok(tree.nodes[root].attributes.iter().map(|&at| &tree.nodes[at]).filter(|node| node.kind == Kind::Namespace && !node.name.prefix.is_empty())
        .map(|node| namespace_prolog(&node.name.local, &node.value)).collect())
}

fn namespace_prolog(prefix: &str, uri: &str) -> String {
    format!("declare namespace {prefix}=\"{}\";", uri.replace('&', "&amp;").replace('"', "\"\""))
}

/// OPENXML reports what is wrong with a pattern in its own words.
fn pattern(prolog: &str, text: &str) -> Result<Rc<Expr>, String> {
    let text = if text.trim().is_empty() { "/" } else { text };
    compiled(&format!("{prolog}{text}")).map_err(|error| {
        if let Some(prefix) = error.strip_prefix("TSQL_ERR_2229_16_1:The name \"").and_then(|rest| rest.split('"').next()) {
            return format!("TSQL_ERR_6603_16_2:XML parsing error: Reference to undeclared namespace prefix: '{prefix}'.");
        }
        match error.strip_prefix("TSQL_ERR_2370_16_1:") {
            Some(_) => format!("TSQL_ERR_6603_16_2:XML parsing error: Expression does not return a DOM node.\r\n\r\n{text}"),
            None => error,
        }
    })
}

/// The document of a handle. The text of a handle that is not there names it.
fn prepared(xml: &str) -> Result<Rc<Tree>, String> {
    if let Some(handle) = xml.strip_prefix(REFERENCE) {
        return Err(format!("TSQL_ERR_8179_16_5:Could not find prepared statement with handle {handle}."));
    }
    Tree::parse(xml, false).map(Rc::new)
}

fn openxml_extract_json(xml: &str, prolog: &str, row_pattern: &str, flags: i64, cols_json: &str) -> Result<String, String> {
    let tree = prepared(xml)?;
    let mut evaluator = Evaluator::new(Rc::clone(&tree), Arguments::Listed(&[]));
    let specs: Vec<(String, String)> = serde_json::from_str(cols_json).unwrap_or_default();
    let specs = specs.into_iter().map(|(name, path)| {
        let path = if path.trim().is_empty() { None } else { Some(pattern(prolog, &path)?) };
        Ok((name, path))
    }).collect::<Result<Vec<_>, String>>()?;
    let mut rows = Vec::new();
    for row in evaluator.run(&*pattern(prolog, row_pattern)?, DOCUMENT)? {
        let Item::Node(row) = row else { continue };
        let mut object = serde_json::Map::new();
        for (name, path) in &specs {
            let value = match path {
                Some(path) => evaluator.run(path, row)?.first().map(|item| item.text(&tree)),
                None => {
                    let named = |ids: &[NodeId], kind: Kind| ids.iter().find(|&&id| tree.nodes[id].kind == kind && tree.nodes[id].name.local == *name)
                        .map(|&id| tree.text_of(id));
                    let attribute = if flags & 2 == 0 || flags & 1 != 0 { named(&tree.nodes[row].attributes, Kind::Attribute) } else { None };
                    attribute.or_else(|| if flags == 0 || flags & 10 != 0 { named(&tree.nodes[row].children, Kind::Element) } else { None })
                }
            };
            object.insert(name.clone(), value.map_or(serde_json::Value::Null, serde_json::Value::String));
        }
        rows.push(serde_json::Value::Object(object));
    }
    serde_json::to_string(&rows).map_err(|e| e.to_string())
}

/// A row of the edge table: id, parent, type, the parts of the name, the type
/// of the data, the node before it, and the text.
#[derive(serde::Serialize, Default, Clone)]
struct Edge(i64, Option<i64>, u8, String, Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>);

/// OPENXML without WITH. The server gives numbers to nodes while it reads the
/// document: the text of an attribute, and the text that is the only child of
/// an element without attributes, get theirs after everything else.
struct Numbering<'t> {
    tree: &'t Tree,
    next: i64,
    edges: BTreeMap<i64, (NodeId, Edge)>,
    /// The parent, the node and its text.
    later: BTreeMap<i64, (NodeId, String)>,
}

impl Numbering<'_> {
    fn take(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    fn text_edge(&mut self, parent: i64, node: NodeId, text: String) {
        let id = self.take();
        self.edges.insert(id, (node, Edge(id, Some(parent), 3, "#text".into(), None, None, None, None, Some(text))));
    }

    fn visit(&mut self, node: NodeId, parent: Option<i64>, before: Option<NodeId>) {
        let known = &self.tree.nodes[node];
        let some = |s: &str| if s.is_empty() { None } else { Some(s.to_owned()) };
        let (kind, name, text) = match known.kind {
            Kind::Element => (1, known.name.local.clone(), None),
            Kind::Attribute | Kind::Namespace => (2, known.name.local.clone(), None),
            Kind::Text => (3, "#text".into(), Some(known.value.trim().to_owned())),
            Kind::Cdata => (4, "#cdata-section".into(), Some(known.value.clone())),
            Kind::Instruction => (7, known.name.local.clone(), some(&known.value)),
            Kind::Declaration => (7, known.name.local.clone(), None),
            Kind::Comment => (8, "#comment".into(), Some(known.value.trim().to_owned())),
            Kind::Doctype | Kind::Document => {
                self.take();
                return;
            }
        };
        let bare = known.kind == Kind::Text && parent.is_some_and(|parent| self.edges.get(&parent).is_some_and(|(owner, _)| {
            let owner = &self.tree.nodes[*owner];
            owner.attributes.is_empty() && owner.children.first() == Some(&node)
        }));
        if let (true, Some(parent), Some(text)) = (bare, parent, &text) {
            self.later.insert(parent, (node, text.clone()));
            return;
        }
        let id = self.take();
        let prefix = if known.kind == Kind::Namespace { Some("xmlns".to_owned()) } else { some(&known.name.prefix) };
        let uri = if known.kind == Kind::Namespace { None } else { some(&known.name.uri) };
        self.edges.insert(id, (node, Edge(id, parent, kind, name, prefix, uri, None, None, text)));
        // The text that waited gets its number when a second child comes.
        if let Some((waiting, text)) = parent.filter(|_| before.is_some()).and_then(|parent| self.later.remove(&parent)) {
            self.text_edge(parent.unwrap_or_default(), waiting, text);
        }
        let element = known.name.clone();
        for &at in &known.attributes {
            let attribute = &self.tree.nodes[at];
            self.visit(at, Some(id), None);
            let number = self.next;
            let key = |name: &Name| if name.prefix.is_empty() { name.local.clone() } else { format!("{}:{}", name.prefix, name.local) };
            if let Some((_, edge)) = self.edges.get_mut(&number) {
                edge.6 = self.tree.types.get(&(key(&element), key(&attribute.name))).cloned();
            }
            if !attribute.value.is_empty() { self.later.insert(number, (at, attribute.value.clone())); }
        }
        let mut previous = None;
        for &child in &known.children {
            self.visit(child, Some(id), previous);
            previous = Some(child);
        }
    }
}

fn openxml_edges_json(xml: &str, prolog: &str, row_pattern: &str) -> Result<String, String> {
    let tree = prepared(xml)?;
    let mut numbering = Numbering { tree: &tree, next: 0, edges: BTreeMap::new(), later: BTreeMap::new() };
    for &child in &tree.nodes[DOCUMENT].children { numbering.visit(child, None, None); }
    for (parent, (node, text)) in std::mem::take(&mut numbering.later) { numbering.text_edge(parent, node, text); }

    // Only the last part of a union brings the nodes below its own.
    let text = if row_pattern.trim().is_empty() { "/" } else { row_pattern };
    let mut evaluator = Evaluator::new(Rc::clone(&tree), Arguments::Listed(&[]));
    let expr = pattern(prolog, text)?;
    let mut chosen = std::collections::HashSet::new();
    let last = if let Expr::Union(first, last) = &*expr {
        chosen.extend(evaluator.run(first, DOCUMENT)?.into_iter().filter_map(|item| if let Item::Node(id) = item { Some(id) } else { None }));
        last
    } else {
        &*expr
    };
    for item in evaluator.run(last, DOCUMENT)? {
        let Item::Node(id) = item else { continue };
        let mut below = Vec::new();
        tree.descendants(id, &mut below);
        for id in below {
            chosen.insert(id);
            chosen.extend(&tree.nodes[id].attributes);
        }
    }
    let ids: HashMap<NodeId, i64> = numbering.edges.values().filter(|(node, edge)| edge.2 != 3 || tree.nodes[*node].kind == Kind::Text)
        .map(|(node, edge)| (*node, edge.0)).collect();
    // The root element shows the number 0.
    let root = tree.nodes[DOCUMENT].children.iter().find(|&&id| tree.nodes[id].kind == Kind::Element).and_then(|id| ids.get(id)).copied();
    let shown = |id: i64| if Some(id) == root { 0 } else { id };
    // A DOCTYPE has a number, but no row.
    let doctype = tree.nodes[DOCUMENT].children.iter().position(|&id| tree.nodes[id].kind == Kind::Doctype);
    let mut rows: Vec<Edge> = numbering.edges.into_values().filter(|(node, _)| chosen.contains(node)).map(|(node, mut edge)| {
        let known = &tree.nodes[node];
        if !matches!(known.kind, Kind::Attribute | Kind::Namespace)
            && let Some(siblings) = known.parent.map(|parent| &tree.nodes[parent].children)
            && let Some(at) = siblings.iter().position(|&id| id == node).filter(|at| *at > 0)
        {
            edge.7 = ids.get(&siblings[at - 1]).copied().map(shown)
                .or_else(|| doctype.filter(|place| known.parent == Some(DOCUMENT) && place + 1 == at).map(|place| place as i64 + 1));
        }
        edge.0 = shown(edge.0);
        edge.1 = edge.1.map(shown);
        edge
    }).collect();
    rows.sort_by_key(|edge| edge.0);
    serde_json::to_string(&rows).map_err(|e| e.to_string())
}

fn failed(error: String) -> rusqlite::Error { rusqlite::Error::UserFunctionError(error.into()) }

fn text<'c>(ctx: &'c Context<'_>, at: usize) -> Option<&'c str> {
    match ctx.get_raw(at) {
        ValueRef::Text(t) => std::str::from_utf8(t).ok(),
        _ => None,
    }
}

/// Pairs of a kind and a value: `n` is a number, `b` is a bit.
fn arguments(ctx: &Context<'_>, from: usize) -> Vec<Option<Item>> {
    (from..ctx.len()).step_by(2).map(|at| {
        let value = match ctx.get_raw(at + 1) {
            ValueRef::Null | ValueRef::Blob(_) => return None,
            ValueRef::Integer(n) => n.to_string(),
            ValueRef::Real(n) => n.to_string(),
            ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        };
        Some(match text(ctx, at) {
            Some("n") => Item::Number(value.trim().parse().unwrap_or(f64::NAN)),
            Some("b") => Item::Bool(value == "1"),
            _ => Item::String(value),
        })
    }).collect()
}

pub fn register_xml_udfs(conn: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("tsql_xml_value", -1, flags, |ctx| {
        let (Some(xml), Some(query), Some(ty)) = (text(ctx, 0), text(ctx, 1), text(ctx, 2)) else { return Ok(Value::Null) };
        xml_value(xml, query, ty, &arguments(ctx, 3)).map(|value| value.map_or(Value::Null, Value::Text)).map_err(failed)
    })?;
    conn.create_scalar_function("tsql_xml_query", -1, flags, |ctx| {
        let (Some(xml), Some(query)) = (text(ctx, 0), text(ctx, 1)) else { return Ok(Value::Null) };
        xml_query(xml, query, &arguments(ctx, 2)).map(Value::Text).map_err(failed)
    })?;
    conn.create_scalar_function("tsql_xml_exist", -1, flags, |ctx| {
        let (Some(xml), Some(query)) = (text(ctx, 0), text(ctx, 1)) else { return Ok(Value::Null) };
        xml_exist(xml, query, &arguments(ctx, 2)).map(|found| Value::Integer(i64::from(found))).map_err(failed)
    })?;
    conn.create_scalar_function("tsql_xml_nodes_json", -1, flags, |ctx| {
        let (Some(xml), Some(query)) = (text(ctx, 0), text(ctx, 1)) else { return Ok(Value::Text("[]".into())) };
        xml_nodes_json(xml, query, &arguments(ctx, 2)).map(Value::Text).map_err(failed)
    })?;
    conn.create_scalar_function("tsql_xml_node", 2, flags, |ctx| {
        let Some(xml) = text(ctx, 0) else { return Ok(Value::Null) };
        let document = xml.strip_prefix(REFERENCE).and_then(|rest| rest.split_once(REFERENCE)).map_or(xml, |(_, text)| text);
        Ok(match ctx.get::<Option<i64>>(1)? {
            Some(id) => Value::Text(format!("{REFERENCE}{id}{REFERENCE}{document}")),
            None => Value::Null,
        })
    })?;
    conn.create_scalar_function("tsql_openxml_json", 5, flags, |ctx| {
        let (Some(xml), Some(prolog), Some(row)) = (text(ctx, 0), text(ctx, 1), text(ctx, 2)) else { return Ok(Value::Text("[]".into())) };
        openxml_extract_json(xml, prolog, row, ctx.get(3)?, text(ctx, 4).unwrap_or("[]")).map(Value::Text).map_err(failed)
    })?;
    conn.create_scalar_function("tsql_openxml_edges", 3, flags, |ctx| {
        let (Some(xml), Some(prolog)) = (text(ctx, 0), text(ctx, 1)) else { return Ok(Value::Text("[]".into())) };
        openxml_edges_json(xml, prolog, text(ctx, 2).unwrap_or_default()).map(Value::Text).map_err(failed)
    })?;
    conn.create_scalar_function(
        "tsql_for_xml",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let spec_str = match ctx.get_raw(0) {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Null),
            };
            let rows_str = match ctx.get_raw(1) {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                ValueRef::Null => "[]".to_string(),
                _ => "[]".to_string(),
            };
            let spec: crate::for_xml::Spec = serde_json::from_str(&spec_str)
                .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
            let raw_rows: Vec<Vec<serde_json::Value>> = serde_json::from_str(&rows_str)
                .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
            let rows: Vec<Vec<Option<String>>> = raw_rows
                .into_iter()
                .map(|r| {
                    r.into_iter()
                        .map(|v| match v {
                            serde_json::Value::Null => None,
                            serde_json::Value::String(s) => {
                                Some(s)
                            }
                            serde_json::Value::Number(n) => Some(n.to_string()),
                            serde_json::Value::Bool(b) => Some(if b { "1" } else { "0" }.to_string()),
                            other => Some(other.to_string()),
                        })
                        .collect()
                })
                .collect();
            crate::for_xml::render(&spec, &rows)
                .map(|xml| xml.map_or(Value::Null, Value::Text))
                .map_err(|e| crate::functions::tsql_udf_err(e.number, e.severity, e.state, e.message))
        },
    )?;

    Ok(())
}

