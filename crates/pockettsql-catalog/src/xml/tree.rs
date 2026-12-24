//! The nodes of an XML document, with the namespaces of their names.
use std::collections::HashMap;

pub(crate) type NodeId = usize;

pub(crate) const DOCUMENT: NodeId = 0;

/// Deeper documents do not fit into the xml type.
const MAX_DEPTH: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind { Document, Element, Attribute, Namespace, Text, Cdata, Comment, Instruction, Declaration, Doctype }

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Name {
    pub prefix: String,
    pub local: String,
    pub uri: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub kind: Kind,
    pub parent: Option<NodeId>,
    pub name: Name,
    pub value: String,
    /// Attributes and declarations of namespaces, in the order of the text.
    pub attributes: Vec<NodeId>,
    pub children: Vec<NodeId>,
}

#[derive(Debug, Clone)]
pub(crate) struct Tree {
    pub nodes: Vec<Node>,
    /// The types that a DTD gives to attributes, by element and attribute.
    pub types: HashMap<(String, String), String>,
}

pub(crate) type Scope = Vec<(String, String)>;

pub(crate) const XML_URI: &str = "http://www.w3.org/XML/1998/namespace";

pub(crate) fn uri_of<'a>(scope: &'a [(String, String)], prefix: &str) -> Option<&'a str> {
    if prefix == "xml" {
        return Some(XML_URI);
    }
    scope.iter().rev().find(|(p, _)| p == prefix).map(|(_, uri)| uri.as_str())
}

pub(crate) fn split_name(name: &str) -> (&str, &str) { name.split_once(':').unwrap_or(("", name)) }

impl Tree {
    pub fn new() -> Self {
        let mut tree = Self { nodes: Vec::new(), types: HashMap::new() };
        tree.add(None, Kind::Document, Name::default(), String::new());
        tree
    }

    /// A node that no list of its parent holds yet.
    pub fn add(&mut self, parent: Option<NodeId>, kind: Kind, name: Name, value: String) -> NodeId {
        self.nodes.push(Node { kind, parent, name, value, attributes: Vec::new(), children: Vec::new() });
        self.nodes.len() - 1
    }

    pub fn append(&mut self, parent: NodeId, kind: Kind, name: Name, value: String) -> NodeId {
        let id = self.add(Some(parent), kind, name, value);
        if matches!(kind, Kind::Attribute | Kind::Namespace) {
            self.nodes[parent].attributes.push(id);
        } else {
            self.nodes[parent].children.push(id);
        }
        id
    }

    /// `blanks` keeps text that is only white space.
    pub fn parse(text: &str, blanks: bool) -> Result<Self, String> {
        let mut parser = Parser {
            rest: text, tree: Self::new(), open: vec![(DOCUMENT, String::new(), 0)], scope: Scope::new(),
            entities: HashMap::new(), blanks,
        };
        parser.content()?;
        Ok(parser.tree)
    }

    pub fn text_of(&self, id: NodeId) -> String {
        let node = &self.nodes[id];
        match node.kind {
            Kind::Document | Kind::Element => {
                let mut out = String::new();
                self.collect_text(id, &mut out);
                out
            }
            _ => node.value.clone(),
        }
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        for &child in &self.nodes[id].children {
            match self.nodes[child].kind {
                Kind::Text | Kind::Cdata => out.push_str(&self.nodes[child].value),
                Kind::Element => self.collect_text(child, out),
                _ => {}
            }
        }
    }

    /// The node and everything below it, in the order of the document.
    pub fn descendants(&self, id: NodeId, out: &mut Vec<NodeId>) {
        out.push(id);
        for &child in &self.nodes[id].children {
            self.descendants(child, out);
        }
    }

    /// The text of the node. A name whose namespace is not declared inside the
    /// text gets a declaration.
    pub fn write(&self, id: NodeId, scope: &mut Scope, out: &mut String) {
        let node = &self.nodes[id];
        match node.kind {
            Kind::Document => for &child in &node.children { self.write(child, scope, out); },
            Kind::Text | Kind::Cdata => write_text(&node.value, out),
            Kind::Comment => out.push_str(&format!("<!--{}-->", node.value)),
            Kind::Instruction => out.push_str(&format!("<?{} {}?>", node.name.local, node.value)),
            Kind::Attribute | Kind::Namespace => write_text(&node.value, out),
            Kind::Declaration | Kind::Doctype => {}
            Kind::Element => {
                let depth = scope.len();
                for &at in &node.attributes {
                    let own = &self.nodes[at];
                    if own.kind == Kind::Namespace {
                        scope.push((declared_prefix(&own.name).to_owned(), own.value.clone()));
                    }
                }
                out.push('<');
                write_name(&node.name, out);
                let names = std::iter::once((&node.name, true))
                    .chain(node.attributes.iter().map(|&at| &self.nodes[at]).filter(|a| a.kind == Kind::Attribute).map(|a| (&a.name, false)));
                for (name, element) in names {
                    let known = uri_of(scope, &name.prefix).unwrap_or_default();
                    let missing = known != name.uri && if name.prefix.is_empty() { element } else { !name.uri.is_empty() };
                    if missing {
                        out.push_str(if name.prefix.is_empty() { " xmlns" } else { " xmlns:" });
                        out.push_str(&name.prefix);
                        write_value(&name.uri, out);
                        scope.push((name.prefix.clone(), name.uri.clone()));
                    }
                }
                for &at in &node.attributes {
                    out.push(' ');
                    write_name(&self.nodes[at].name, out);
                    write_value(&self.nodes[at].value, out);
                }
                if node.children.is_empty() {
                    out.push_str("/>");
                } else {
                    out.push('>');
                    for &child in &node.children { self.write(child, scope, out); }
                    out.push_str("</");
                    write_name(&node.name, out);
                    out.push('>');
                }
                scope.truncate(depth);
            }
        }
    }

    /// Copy a node of this tree, so that it can stand at another place.
    pub fn copy(&mut self, id: NodeId, parent: Option<NodeId>) -> NodeId {
        let node = self.nodes[id].clone();
        let new = self.add(parent, node.kind, node.name, node.value);
        self.nodes[new].attributes = node.attributes.iter().map(|&at| self.copy(at, Some(new))).collect();
        self.nodes[new].children = node.children.iter().map(|&at| self.copy(at, Some(new))).collect();
        new
    }

    /// Put the nodes of a document below a node of this tree.
    pub fn graft(&mut self, other: &Self, id: NodeId, parent: Option<NodeId>) -> NodeId {
        let node = &other.nodes[id];
        let new = self.add(parent, node.kind, node.name.clone(), node.value.clone());
        self.nodes[new].attributes = node.attributes.iter().map(|&at| self.graft(other, at, Some(new))).collect();
        self.nodes[new].children = node.children.iter().map(|&at| self.graft(other, at, Some(new))).collect();
        new
    }
}

/// The prefix that `xmlns:p` or `xmlns` declares.
pub(crate) fn declared_prefix(name: &Name) -> &str { if name.prefix.is_empty() { "" } else { &name.local } }

fn write_name(name: &Name, out: &mut String) {
    if !name.prefix.is_empty() {
        out.push_str(&name.prefix);
        out.push(':');
    }
    out.push_str(&name.local);
}

fn write_text(text: &str, out: &mut String) {
    let blank = text.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n'));
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#x0D;"),
            c if blank => out.push_str(&format!("&#x{:02X};", u32::from(c))),
            c => out.push(c),
        }
    }
}

fn write_value(value: &str, out: &mut String) {
    out.push_str("=\"");
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push_str(&format!("&#x{:02X};", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    rest: &'a str,
    tree: Tree,
    /// The open elements with their names and the namespaces around them.
    open: Vec<(NodeId, String, usize)>,
    scope: Scope,
    entities: HashMap<String, String>,
    blanks: bool,
}

fn is_blank(c: char) -> bool { matches!(c, ' ' | '\t' | '\r' | '\n') }

impl<'a> Parser<'a> {
    fn until(&mut self, token: &str, what: &str) -> Result<&'a str, String> {
        let (found, rest) = self.rest.split_once(token).ok_or_else(|| format!("XML parsing: unterminated {what}"))?;
        self.rest = rest;
        Ok(found)
    }

    fn name(&mut self) -> &'a str {
        let end = self.rest.find(|c| is_blank(c) || matches!(c, '=' | '>' | '/' | '<' | '?' | '[' | '"' | '\'')).unwrap_or(self.rest.len());
        let (name, rest) = self.rest.split_at(end);
        self.rest = rest;
        name
    }

    fn append(&mut self, kind: Kind, name: Name, value: String) -> NodeId {
        let parent = self.open.last().map_or(DOCUMENT, |open| open.0);
        self.tree.append(parent, kind, name, value)
    }

    fn content(&mut self) -> Result<(), String> {
        while !self.rest.is_empty() {
            if let Some(rest) = self.rest.strip_prefix("</") {
                self.rest = rest;
                let name = self.until(">", "end tag")?.trim_end();
                let (_, expected, scope) = self.open.pop().filter(|_| !self.open.is_empty())
                    .ok_or_else(|| format!("End tag '{name}' does not match any start tag."))?;
                if name != expected {
                    return Err(format!("End tag '{name}' does not match the start tag '{expected}'."));
                }
                self.scope.truncate(scope);
            } else if let Some(rest) = self.rest.strip_prefix("<!--") {
                self.rest = rest;
                let comment = self.until("-->", "comment")?;
                self.append(Kind::Comment, Name::default(), comment.to_owned());
            } else if let Some(rest) = self.rest.strip_prefix("<![CDATA[") {
                self.rest = rest;
                let data = self.until("]]>", "CDATA")?;
                self.append(Kind::Cdata, Name::default(), data.to_owned());
            } else if let Some(rest) = self.rest.strip_prefix("<?") {
                self.rest = rest;
                let instruction = self.until("?>", "processing instruction")?;
                let (target, data) = instruction.split_once(is_blank).unwrap_or((instruction, ""));
                let name = Name { local: target.to_owned(), ..Name::default() };
                if target == "xml" {
                    let id = self.append(Kind::Declaration, name, String::new());
                    let after = std::mem::replace(&mut self.rest, data);
                    self.attributes(id)?;
                    self.rest = after;
                } else {
                    self.append(Kind::Instruction, name, data.trim_start().to_owned());
                }
            } else if let Some(rest) = self.rest.strip_prefix("<!DOCTYPE") {
                self.rest = rest;
                self.doctype()?;
            } else if let Some(rest) = self.rest.strip_prefix('<') {
                self.rest = rest;
                self.element()?;
            } else {
                let end = self.rest.find('<').unwrap_or(self.rest.len());
                let (raw, rest) = self.rest.split_at(end);
                self.rest = rest;
                if self.blanks || !raw.chars().all(is_blank) {
                    let text = self.unescape(raw);
                    self.append(Kind::Text, Name::default(), text);
                }
            }
        }
        match self.open.last() {
            Some((id, name, _)) if *id != DOCUMENT => Err(format!("The following tags were not closed: {name}.")),
            _ => Ok(()),
        }
    }

    fn element(&mut self) -> Result<(), String> {
        let raw = self.name();
        if raw.is_empty() {
            return Err("XML parsing: empty tag name".into());
        }
        if self.open.len() > MAX_DEPTH {
            return Err(format!("TSQL_ERR_6335_16_1:XML datatype instance has too many levels of nested nodes. Maximum allowed depth is {MAX_DEPTH} levels."));
        }
        let (prefix, local) = split_name(raw);
        let id = self.append(Kind::Element, Name { prefix: prefix.to_owned(), local: local.to_owned(), uri: String::new() }, String::new());
        let depth = self.scope.len();
        self.attributes(id)?;
        for at in std::iter::once(id).chain(self.tree.nodes[id].attributes.clone()) {
            let node = &mut self.tree.nodes[at];
            if node.kind == Kind::Namespace || (at != id && node.name.prefix.is_empty()) {
                continue;
            }
            uri_of(&self.scope, &node.name.prefix).unwrap_or_default().clone_into(&mut node.name.uri);
        }
        if let Some(rest) = self.rest.strip_prefix("/>") {
            self.rest = rest;
            self.scope.truncate(depth);
        } else {
            self.rest = self.rest.strip_prefix('>').ok_or_else(|| format!("XML parsing: unclosed start tag <{raw}>"))?;
            self.open.push((id, raw.to_owned(), depth));
        }
        Ok(())
    }

    fn attributes(&mut self, element: NodeId) -> Result<(), String> {
        loop {
            self.rest = self.rest.trim_start_matches(is_blank);
            if self.rest.is_empty() || self.rest.starts_with(['>', '/']) {
                return Ok(());
            }
            let raw = self.name();
            self.rest = self.rest.trim_start_matches(is_blank);
            let quoted = self.rest.strip_prefix('=').map(|rest| rest.trim_start_matches(is_blank)).filter(|_| !raw.is_empty());
            let quote = quoted.and_then(|rest| rest.chars().next()).filter(|c| matches!(c, '"' | '\''));
            let (Some(quoted), Some(quote)) = (quoted, quote) else {
                return Err("XML parsing: a string literal was expected".into());
            };
            self.rest = &quoted[1..];
            let value = self.until(quote.encode_utf8(&mut [0; 4]), "attribute value")?;
            let value = self.unescape(value);
            let (prefix, local) = split_name(raw);
            let name = Name { prefix: prefix.to_owned(), local: local.to_owned(), uri: String::new() };
            let kind = if raw == "xmlns" || prefix == "xmlns" { Kind::Namespace } else { Kind::Attribute };
            if kind == Kind::Namespace {
                self.scope.push((declared_prefix(&name).to_owned(), value.clone()));
            }
            self.tree.append(element, kind, name, value);
        }
    }

    /// Entities and the types of attributes are all that has a use.
    fn doctype(&mut self) -> Result<(), String> {
        self.append(Kind::Doctype, Name::default(), String::new());
        let end = self.rest.find(['[', '>']).ok_or("XML parsing: unterminated DOCTYPE")?;
        let subset = self.rest[end..].starts_with('[');
        self.rest = &self.rest[end + 1..];
        if !subset {
            return Ok(());
        }
        let body = self.until("]", "DOCTYPE")?;
        self.until(">", "DOCTYPE")?;
        for declaration in body.split("<!").skip(1) {
            let declaration = declaration.rsplit_once('>').map_or(declaration, |(text, _)| text);
            let mut words = declaration.split(is_blank).filter(|w| !w.is_empty());
            match words.next() {
                Some("ENTITY") => if let (Some(name), Some(at)) = (words.next(), declaration.find(['"', '\''])) {
                    let quote = &declaration[at..=at];
                    if let Some((value, _)) = declaration[at + 1..].split_once(quote) {
                        let value = self.unescape(value);
                        self.entities.insert(name.to_owned(), value);
                    }
                },
                Some("ATTLIST") => {
                    let Some(element) = words.next() else { continue };
                    self.attribute_types(element, words);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn attribute_types<'w>(&mut self, element: &str, mut words: impl Iterator<Item = &'w str>) {
        while let Some(attribute) = words.next() {
            let Some(mut ty) = words.next() else { return };
            let name = match ty {
                "CDATA" => "string".to_owned(),
                _ if ty.starts_with('(') => "enumeration".to_owned(),
                _ => ty.to_ascii_lowercase(),
            };
            if ty == "NOTATION" {
                ty = words.next().unwrap_or_default();
            }
            while ty.starts_with('(') && !ty.ends_with(')') {
                let Some(next) = words.next() else { return };
                ty = if next.ends_with(')') { ")" } else { ty };
            }
            // The default: a keyword, a value, or #FIXED with a value.
            if words.next() == Some("#FIXED") {
                words.next();
            }
            self.tree.types.insert((element.to_owned(), attribute.to_owned()), name);
        }
    }

    fn unescape(&self, raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some((before, after)) = rest.split_once('&') {
            out.push_str(before);
            let Some((name, next)) = after.split_once(';') else {
                rest = &rest[before.len()..];
                break;
            };
            let code = name.strip_prefix("#x").map(|hex| u32::from_str_radix(hex, 16))
                .or_else(|| name.strip_prefix('#').map(str::parse));
            match (name, code) {
                (_, Some(code)) => out.extend(code.ok().and_then(char::from_u32)),
                ("lt", _) => out.push('<'),
                ("gt", _) => out.push('>'),
                ("amp", _) => out.push('&'),
                ("quot", _) => out.push('"'),
                ("apos", _) => out.push('\''),
                _ => match self.entities.get(name) {
                    Some(value) => out.push_str(value),
                    None => out.push_str(&rest[before.len()..=before.len() + 1 + name.len()]),
                },
            }
            rest = next;
        }
        out.push_str(rest);
        out
    }
}
