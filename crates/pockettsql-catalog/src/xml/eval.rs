//! Values of XQuery expressions over the nodes of one document.
use super::syntax::{Axis, Clause, Expr, Op, Start, Step, Test, unsupported};
use super::tree::{DOCUMENT, Kind, Name, Node, NodeId, Tree};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    Node(NodeId),
    /// The value of a node, which takes the type of what it meets.
    Untyped(String),
    String(String),
    Number(f64),
    Bool(bool),
}

pub(crate) type Items = Vec<Item>;

/// The values that `sql:variable` and `sql:column` name.
pub(crate) enum Arguments<'a> {
    Listed(&'a [Option<Item>]),
    Named(&'a HashMap<String, String>),
}

#[derive(Clone, Copy)]
struct Focus<'f> {
    item: Option<&'f Item>,
    position: usize,
    size: usize,
}

pub(crate) struct Evaluator<'a> {
    pub tree: Rc<Tree>,
    pub arguments: Arguments<'a>,
    variables: Vec<(String, Items)>,
}

fn number_text(n: f64) -> String {
    if n.is_nan() { "NaN".into() } else if n.is_infinite() { if n > 0.0 { "INF" } else { "-INF" }.into() } else { n.to_string() }
}

impl Item {
    pub fn text(&self, tree: &Tree) -> String {
        match self {
            Self::Node(id) => tree.text_of(*id),
            Self::Untyped(s) | Self::String(s) => s.clone(),
            Self::Number(n) => number_text(*n),
            Self::Bool(b) => b.to_string(),
        }
    }

    fn number(&self, tree: &Tree) -> f64 {
        match self {
            Self::Number(n) => *n,
            Self::Bool(b) => f64::from(u8::from(*b)),
            other => other.text(tree).trim().parse().unwrap_or(f64::NAN),
        }
    }
}

fn holds(op: Op, order: Option<Ordering>) -> bool {
    match op {
        Op::Eq => order == Some(Ordering::Equal),
        Op::Ne => order != Some(Ordering::Equal),
        Op::Lt => order == Some(Ordering::Less),
        Op::Le => matches!(order, Some(Ordering::Less | Ordering::Equal)),
        Op::Gt => order == Some(Ordering::Greater),
        Op::Ge => matches!(order, Some(Ordering::Greater | Ordering::Equal)),
        _ => false,
    }
}

type Evaluated<T> = Result<T, String>;

impl<'a> Evaluator<'a> {
    pub fn new(tree: Rc<Tree>, arguments: Arguments<'a>) -> Self { Self { tree, arguments, variables: Vec::new() } }

    /// The value of `expr` where `context` is the item `.`.
    pub fn run(&mut self, expr: &Expr, context: NodeId) -> Evaluated<Items> {
        self.eval(expr, Focus { item: Some(&Item::Node(context)), position: 1, size: 1 })
    }

    fn node(&self, id: NodeId) -> &Node { &self.tree.nodes[id] }

    pub fn atoms(&self, items: Items) -> Items {
        items.into_iter().map(|item| match item {
            Item::Node(id) => Item::Untyped(self.tree.text_of(id)),
            other => other,
        }).collect()
    }

    fn truth(&self, items: &Items) -> bool {
        match items.first() {
            None => false,
            Some(Item::Node(_)) => true,
            Some(Item::Bool(b)) => *b,
            Some(Item::Number(n)) => *n != 0.0 && !n.is_nan(),
            Some(Item::Untyped(s) | Item::String(s)) => !s.is_empty(),
        }
    }

    fn compare(&self, op: Op, left: &Item, right: &Item) -> bool {
        let order = match (left, right) {
            (Item::Number(_), _) | (_, Item::Number(_)) => {
                let (left, right) = (left.number(&self.tree), right.number(&self.tree));
                // The value of a node that is no number gives no answer.
                if left.is_nan() || right.is_nan() { return false; }
                left.partial_cmp(&right)
            }
            (Item::Bool(b), other) | (other, Item::Bool(b)) => {
                let text = other.text(&self.tree);
                let other = match text.trim() { "true" | "1" => true, "false" | "0" => false, _ => return false };
                Some(if matches!(left, Item::Bool(_)) { b.cmp(&other) } else { other.cmp(b) })
            }
            _ => Some(left.text(&self.tree).cmp(&right.text(&self.tree))),
        };
        holds(op, order)
    }

    fn eval(&mut self, expr: &Expr, focus: Focus<'_>) -> Evaluated<Items> {
        Ok(match expr {
            Expr::String(s) => vec![Item::String(s.clone())],
            Expr::Number(n) => vec![Item::Number(*n)],
            Expr::Variable(name) => self.variables.iter().rev().find(|(n, _)| n == name).map(|(_, items)| items.clone())
                .ok_or_else(|| format!("TSQL_ERR_2227_16_1:XQuery: The variable '${name}' was not found in the scope in which it was referenced."))?,
            Expr::Sequence(all) => {
                let mut out = Items::new();
                for one in all { out.extend(self.eval(one, focus)?); }
                out
            }
            Expr::Or(left, right) => vec![Item::Bool(self.test(left, focus)? || self.test(right, focus)?)],
            Expr::And(left, right) => vec![Item::Bool(self.test(left, focus)? && self.test(right, focus)?)],
            Expr::Compare(op, single, left, right) => {
                let left = self.eval(left, focus)?;
                let left = self.atoms(left);
                let right = self.eval(right, focus)?;
                let right = self.atoms(right);
                if *single && (left.is_empty() || right.is_empty()) { return Ok(Items::new()); }
                vec![Item::Bool(left.iter().any(|l| right.iter().any(|r| self.compare(*op, l, r))))]
            }
            Expr::Arithmetic(op, left, right) => {
                let (left, right) = (self.eval(left, focus)?, self.eval(right, focus)?);
                let (Some(left), Some(right)) = (left.first(), right.first()) else { return Ok(Items::new()) };
                let (left, right) = (left.number(&self.tree), right.number(&self.tree));
                vec![Item::Number(match op {
                    Op::Add => left + right,
                    Op::Subtract => left - right,
                    Op::Multiply => left * right,
                    Op::Divide => left / right,
                    _ => left % right,
                })]
            }
            Expr::Negate(inner) => self.eval(inner, focus)?.first().map(|item| Item::Number(-item.number(&self.tree))).into_iter().collect(),
            Expr::Union(left, right) => {
                let mut out = self.eval(left, focus)?;
                out.extend(self.eval(right, focus)?);
                in_order(out)
            }
            Expr::Path(start, steps) => self.path(start, steps, focus)?,
            Expr::Filter(inner, predicates) => {
                let items = self.eval(inner, focus)?;
                self.filter(items, predicates)?
            }
            Expr::Call(name, arguments) => self.call(name, arguments, focus)?,
            Expr::If(condition, yes, no) => {
                let chosen = if self.test(condition, focus)? { yes } else { no };
                self.eval(chosen, focus)?
            }
            Expr::Flwor(clauses, result) => {
                let depth = self.variables.len();
                let mut rows = vec![Vec::new()];
                for clause in clauses { rows = self.clause(clause, rows, depth, focus)?; }
                let mut out = Items::new();
                for row in rows {
                    self.variables.extend(row);
                    let items = self.eval(result, focus);
                    self.variables.truncate(depth);
                    out.extend(items?);
                }
                out
            }
            Expr::Quantified(every, name, source, condition) => {
                let mut answer = *every;
                for item in self.eval(source, focus)? {
                    self.variables.push((name.clone(), vec![item]));
                    let holds = self.test(condition, focus);
                    self.variables.pop();
                    if holds? != *every {
                        answer = !*every;
                        break;
                    }
                }
                vec![Item::Bool(answer)]
            }
            Expr::Text(s) => vec![self.new_node(Kind::Text, Name::default(), s.clone())],
            Expr::ComputedText(value) => {
                let text = self.joined(std::slice::from_ref(&**value), focus)?;
                if text.is_empty() { Items::new() } else { vec![self.new_node(Kind::Text, Name::default(), text)] }
            }
            Expr::Attribute(name, value) => {
                let text = self.joined(std::slice::from_ref(&**value), focus)?;
                let (prefix, local) = super::tree::split_name(name);
                let name = Name { prefix: prefix.to_owned(), local: local.to_owned(), uri: String::new() };
                vec![self.new_node(Kind::Attribute, name, text)]
            }
            Expr::Element { name, namespaces, attributes, content } => {
                let name_of = |(prefix, local, uri): &(String, String, String)| Name { prefix: prefix.clone(), local: local.clone(), uri: uri.clone() };
                let element = Rc::make_mut(&mut self.tree).add(None, Kind::Element, name_of(name), String::new());
                for (prefix, uri) in namespaces {
                    let name = if prefix.is_empty() {
                        Name { local: "xmlns".into(), ..Name::default() }
                    } else {
                        Name { prefix: "xmlns".into(), local: prefix.clone(), uri: String::new() }
                    };
                    Rc::make_mut(&mut self.tree).append(element, Kind::Namespace, name, uri.clone());
                }
                for (name, value) in attributes {
                    let text = self.joined(value, focus)?;
                    Rc::make_mut(&mut self.tree).append(element, Kind::Attribute, name_of(name), text);
                }
                for part in content {
                    let items = self.eval(part, focus)?;
                    let nodes = self.as_nodes(items, element);
                    let tree = Rc::make_mut(&mut self.tree);
                    for id in nodes {
                        if tree.nodes[id].kind == Kind::Attribute { tree.nodes[element].attributes.push(id); } else { tree.nodes[element].children.push(id); }
                    }
                }
                vec![Item::Node(element)]
            }
        })
    }

    fn new_node(&mut self, kind: Kind, name: Name, value: String) -> Item {
        Item::Node(Rc::make_mut(&mut self.tree).add(None, kind, name, value))
    }

    /// The text of an attribute: every part, with blanks inside a part.
    fn joined(&mut self, parts: &[Expr], focus: Focus<'_>) -> Evaluated<String> {
        let mut out = String::new();
        for part in parts {
            if let Expr::Text(s) = part {
                out.push_str(s);
            } else {
                let items = self.eval(part, focus)?;
                out.push_str(&items.iter().map(|item| item.text(&self.tree)).collect::<Vec<_>>().join(" "));
            }
        }
        Ok(out)
    }

    /// Copies of nodes, and text for the other values, below `parent`.
    pub fn as_nodes(&mut self, items: Items, parent: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut text: Option<String> = None;
        let tree = Rc::make_mut(&mut self.tree);
        for item in items {
            if let Item::Node(id) = item {
                if let Some(text) = text.take() { out.push(tree.add(Some(parent), Kind::Text, Name::default(), text)); }
                if tree.nodes[id].kind == Kind::Document {
                    for child in tree.nodes[id].children.clone() { out.push(tree.copy(child, Some(parent))); }
                } else {
                    out.push(tree.copy(id, Some(parent)));
                }
            } else {
                let value = item.text(tree);
                text = Some(match text { Some(before) => format!("{before} {value}"), None => value });
            }
        }
        if let Some(text) = text { out.push(tree.add(Some(parent), Kind::Text, Name::default(), text)); }
        out
    }

    fn test(&mut self, expr: &Expr, focus: Focus<'_>) -> Evaluated<bool> {
        let items = self.eval(expr, focus)?;
        Ok(self.truth(&items))
    }

    fn clause(&mut self, clause: &Clause, rows: Vec<Vec<(String, Items)>>, depth: usize, focus: Focus<'_>) -> Evaluated<Vec<Vec<(String, Items)>>> {
        let mut out = Vec::new();
        let mut keyed = Vec::new();
        for row in rows {
            self.variables.extend(row.iter().cloned());
            let found = match clause {
                Clause::For(_, _, source) | Clause::Let(_, source) | Clause::Where(source) => self.eval(source, focus).map(|items| vec![items]),
                Clause::Order(keys) => keys.iter().map(|(key, _)| self.eval(key, focus).map(|items| self.atoms(items))).collect(),
            };
            self.variables.truncate(depth);
            let mut found = found?;
            match clause {
                Clause::For(name, position, _) => for (at, item) in found.remove(0).into_iter().enumerate() {
                    let mut next = row.clone();
                    next.push((name.clone(), vec![item]));
                    if let Some(position) = position { next.push((position.clone(), vec![Item::Number((at + 1) as f64)])); }
                    out.push(next);
                },
                Clause::Let(name, _) => {
                    let mut next = row;
                    next.push((name.clone(), found.remove(0)));
                    out.push(next);
                }
                Clause::Where(_) => if self.truth(&found[0]) { out.push(row); },
                Clause::Order(_) => keyed.push((found, row)),
            }
        }
        if let Clause::Order(keys) = clause {
            keyed.sort_by(|(left, _), (right, _)| {
                for ((left, right), (_, descending)) in left.iter().zip(right).zip(keys) {
                    let order = match (left.first(), right.first()) {
                        (Some(left), Some(right)) if matches!(left, Item::Number(_)) || matches!(right, Item::Number(_)) =>
                            left.number(&self.tree).total_cmp(&right.number(&self.tree)),
                        (Some(left), Some(right)) => left.text(&self.tree).cmp(&right.text(&self.tree)),
                        (left, right) => left.is_some().cmp(&right.is_some()),
                    };
                    if order != Ordering::Equal { return if *descending { order.reverse() } else { order }; }
                }
                Ordering::Equal
            });
            out = keyed.into_iter().map(|(_, row)| row).collect();
        }
        Ok(out)
    }

    fn path(&mut self, start: &Start, steps: &[Step], focus: Focus<'_>) -> Evaluated<Items> {
        let mut current = match start {
            Start::Root => vec![Item::Node(DOCUMENT)],
            Start::Context => focus.item.cloned().into_iter().collect(),
            Start::Expr(expr) => self.eval(expr, focus)?,
        };
        for step in steps {
            let mut next = Items::new();
            for item in &current {
                let Item::Node(id) = item else {
                    // `.` of a value is the value.
                    if step.axis == Axis::SelfNode && step.test == Test::Node { next.push(item.clone()); }
                    continue;
                };
                let found = self.axis(*id, step);
                next.extend(self.filter(found, &step.predicates)?);
            }
            current = if current.len() > 1 || matches!(step.axis, Axis::Ancestor | Axis::AncestorOrSelf | Axis::Preceding) { in_order(next) } else { next };
        }
        Ok(current)
    }

    fn matches(&self, id: NodeId, step: &Step) -> bool {
        let node = self.node(id);
        match &step.test {
            Test::Node => true,
            Test::Text => matches!(node.kind, Kind::Text | Kind::Cdata),
            Test::Comment => node.kind == Kind::Comment,
            Test::Instruction(name) => node.kind == Kind::Instruction && name.as_ref().is_none_or(|name| *name == node.name.local),
            Test::Name(uri, local) => {
                let kind = if step.axis == Axis::Attribute { Kind::Attribute } else { Kind::Element };
                node.kind == kind && uri.as_ref().is_none_or(|uri| *uri == node.name.uri) && local.as_ref().is_none_or(|local| *local == node.name.local)
            }
        }
    }

    fn axis(&self, id: NodeId, step: &Step) -> Items {
        let node = self.node(id);
        let siblings = |after: bool| {
            let Some(all) = node.parent.map(|parent| &self.node(parent).children) else { return Vec::new() };
            let at = all.iter().position(|&other| other == id);
            match at {
                Some(at) if after => all[at + 1..].to_vec(),
                Some(at) => all[..at].iter().rev().copied().collect(),
                None => Vec::new(),
            }
        };
        let ancestors = |own: bool| {
            let mut out = if own { vec![id] } else { Vec::new() };
            let mut at = node.parent;
            while let Some(parent) = at {
                out.push(parent);
                at = self.node(parent).parent;
            }
            out
        };
        let nodes = match step.axis {
            Axis::Child => node.children.clone(),
            Axis::Attribute => node.attributes.iter().copied().filter(|&at| self.node(at).kind == Kind::Attribute).collect(),
            Axis::SelfNode => vec![id],
            Axis::Parent => node.parent.into_iter().collect(),
            Axis::Ancestor => ancestors(false),
            Axis::AncestorOrSelf => ancestors(true),
            Axis::Following => siblings(true),
            Axis::Preceding => siblings(false),
            Axis::Descendant | Axis::DescendantOrSelf => {
                let mut out = Vec::new();
                self.tree.descendants(id, &mut out);
                if step.axis == Axis::Descendant { out.remove(0); }
                out
            }
        };
        nodes.into_iter().filter(|&at| self.matches(at, step)).map(Item::Node).collect()
    }

    fn filter(&mut self, mut items: Items, predicates: &[Expr]) -> Evaluated<Items> {
        for predicate in predicates {
            let size = items.len();
            let mut kept = Items::new();
            for (at, item) in items.into_iter().enumerate() {
                let found = match predicate {
                    Expr::Number(n) => vec![Item::Number(*n)],
                    _ => self.eval(predicate, Focus { item: Some(&item), position: at + 1, size })?,
                };
                let keep = match found.as_slice() {
                    [Item::Number(n)] => *n == (at + 1) as f64,
                    _ => self.truth(&found),
                };
                if keep { kept.push(item); }
            }
            items = kept;
        }
        Ok(items)
    }

    fn argument(&self, name: &str, arguments: &[Expr]) -> Evaluated<Items> {
        match (&self.arguments, arguments) {
            (Arguments::Listed(all), [Expr::Number(at)]) => Ok(all.get(*at as usize).cloned().flatten().into_iter().collect()),
            (Arguments::Named(all), [Expr::String(variable)]) if name == "sql:variable" =>
                Ok(all.get(&variable.trim_start_matches('@').to_lowercase()).map(|value| Item::Untyped(value.clone())).into_iter().collect()),
            _ => Err(unsupported(name)),
        }
    }

    fn call(&mut self, name: &str, arguments: &[Expr], focus: Focus<'_>) -> Evaluated<Items> {
        match name {
            "sql:variable" | "sql:column" => return self.argument(name, arguments),
            "position" => return Ok(vec![Item::Number(focus.position as f64)]),
            "last" => return Ok(vec![Item::Number(focus.size as f64)]),
            "true" => return Ok(vec![Item::Bool(true)]),
            "false" => return Ok(vec![Item::Bool(false)]),
            _ => {}
        }
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments { values.push(self.eval(argument, focus)?); }
        // These functions take the item `.` when they have no argument.
        if values.is_empty() && matches!(name, "string" | "number" | "string-length" | "local-name" | "namespace-uri" | "data") {
            values.push(focus.item.cloned().into_iter().collect());
        }
        let first = values.first().and_then(|items| items.first());
        let text = |at: usize| values.get(at).and_then(|items| items.first()).map(|item| item.text(&self.tree)).unwrap_or_default();
        let number = |at: usize| values.get(at).and_then(|items| items.first()).map_or(f64::NAN, |item| item.number(&self.tree));
        let numbers = || values[0].iter().map(|item| item.number(&self.tree)).collect::<Vec<_>>();
        let string = |s: String| Ok(vec![Item::String(s)]);
        let one = |n: f64| Ok(vec![Item::Number(n)]);
        match (name, values.len()) {
            ("count", 1) => one(values[0].len() as f64),
            ("sum", 1) => one(numbers().iter().sum()),
            ("avg" | "min" | "max", 1) if values[0].is_empty() => Ok(Items::new()),
            ("avg", 1) => one(numbers().iter().sum::<f64>() / values[0].len() as f64),
            ("min" | "max", 1) => {
                let numbers = numbers();
                let better = |a: Ordering| if name == "min" { a == Ordering::Less } else { a == Ordering::Greater };
                if numbers.iter().any(|n| n.is_nan()) {
                    let texts = values[0].iter().map(|item| item.text(&self.tree));
                    return string(texts.reduce(|a, b| if better(b.cmp(&a)) { b } else { a }).unwrap_or_default());
                }
                one(numbers.into_iter().reduce(|a, b| if better(b.total_cmp(&a)) { b } else { a }).unwrap_or(f64::NAN))
            }
            ("floor" | "ceiling" | "round" | "number" | "abs", 1) => {
                if first.is_none() && name != "number" { return Ok(Items::new()); }
                let n = number(0);
                one(match name { "floor" => n.floor(), "ceiling" => n.ceil(), "round" => (n + 0.5).floor(), "abs" => n.abs(), _ => n })
            }
            ("empty", 1) => Ok(vec![Item::Bool(values[0].is_empty())]),
            ("exists", 1) => Ok(vec![Item::Bool(!values[0].is_empty())]),
            ("not", 1) => Ok(vec![Item::Bool(!self.truth(&values[0]))]),
            ("boolean", 1) => Ok(vec![Item::Bool(self.truth(&values[0]))]),
            ("string", 1) => string(text(0)),
            ("data", 1) => Ok(self.atoms(values.remove(0))),
            ("string-length", 1) => one(text(0).encode_utf16().count() as f64),
            ("upper-case", 1) => string(text(0).to_uppercase()),
            ("lower-case", 1) => string(text(0).to_lowercase()),
            ("normalize-space", 1) => string(text(0).split_whitespace().collect::<Vec<_>>().join(" ")),
            ("concat", 2..) => string((0..values.len()).map(text).collect()),
            ("contains", 2) => Ok(vec![Item::Bool(text(0).contains(&text(1)))]),
            ("starts-with", 2) => Ok(vec![Item::Bool(text(0).starts_with(&text(1)))]),
            ("substring", 2 | 3) => {
                let start = (number(1) + 0.5).floor();
                let end = if values.len() == 3 { start + (number(2) + 0.5).floor() } else { f64::INFINITY };
                string(text(0).chars().enumerate().filter(|(at, _)| (*at as f64 + 1.0) >= start && (*at as f64 + 1.0) < end).map(|(_, c)| c).collect())
            }
            ("distinct-values", 1) => {
                let mut out = Items::new();
                for item in self.atoms(values.remove(0)) { if !out.contains(&item) { out.push(item); } }
                Ok(out)
            }
            ("local-name" | "namespace-uri", 1) => string(match first {
                Some(Item::Node(id)) if name == "local-name" => self.node(*id).name.local.clone(),
                Some(Item::Node(id)) => self.node(*id).name.uri.clone(),
                _ => String::new(),
            }),
            (_, 1) if name.starts_with("xs:") => {
                let Some(first) = first else { return Ok(Items::new()) };
                let value = first.text(&self.tree);
                Ok(match &name[3..] {
                    "string" | "untypedAtomic" => vec![Item::String(value)],
                    "boolean" => match value.trim() {
                        "true" | "1" => vec![Item::Bool(true)],
                        "false" | "0" => vec![Item::Bool(false)],
                        _ => Items::new(),
                    },
                    "integer" | "int" | "long" | "short" | "byte" | "unsignedInt" | "unsignedLong" | "unsignedShort" | "unsignedByte" | "decimal"
                    | "double" | "float" => {
                        let n = first.number(&self.tree);
                        let whole = !matches!(&name[3..], "decimal" | "double" | "float");
                        if n.is_nan() || (whole && !matches!(first, Item::Number(_)) && n.fract() != 0.0) { Items::new() } else { vec![Item::Number(if whole { n.trunc() } else { n })] }
                    }
                    // Their text compares in the order of time.
                    "date" | "dateTime" | "time" => vec![Item::String(value.trim().to_owned())],
                    _ => return Err(unsupported(name)),
                })
            }
            _ => Err(format!("TSQL_ERR_2395_16_1:XQuery: There is no function '{name}()'")),
        }
    }
}

/// Every node once, in the order of the document.
fn in_order(mut items: Items) -> Items {
    if items.iter().all(|item| matches!(item, Item::Node(_))) {
        let key = |item: &Item| if let Item::Node(id) = item { *id } else { 0 };
        items.sort_by_key(key);
        items.dedup();
    }
    items
}
