//! FOR XML serialization shared by result sets and scalar subqueries.
use pockettsql_types::SqlError;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    /// Element that owns the column in AUTO mode.
    pub table: String,
    /// Two tables with the same name have different elements.
    pub place: usize,
    /// XML values are inserted as markup, everything else is escaped.
    pub xml: bool,
    pub binary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Raw(String),
    Auto,
    Path(String),
    Explicit,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Spec {
    pub mode: Mode,
    pub root: Option<String>,
    pub elements: bool,
    pub xsinil: bool,
    pub base64: bool,
    pub namespaces: Vec<(Option<String>, String)>,
    pub columns: Vec<Column>,
}

impl Spec {
    /// Argument of the `tsql_for_xml` SQL function.
    pub fn encode(&self) -> Result<String, SqlError> {
        serde_json::to_string(self).map_err(|e| SqlError::internal(e.to_string()))
    }
}

type Row = Vec<Option<String>>;

#[derive(Default)]
struct Element {
    attrs: Vec<(String, String)>,
    content: Vec<Node>,
    // The last value came from data(), so the next one needs a separator.
    atom: bool,
    // The next column begins a new element.
    closed: bool,
}

enum Node {
    Markup(String),
    Element(String, Element),
}

impl Element {
    fn markup(&mut self, text: String) {
        self.atom = false;
        self.content.push(Node::Markup(text));
    }

    fn atom(&mut self, text: &str) {
        if self.atom {
            self.content.push(Node::Markup(" ".into()));
        }
        self.content.push(Node::Markup(escape_text(text)));
        self.atom = true;
    }

    /// A column without a value stands between its neighbours all the same.
    fn pass(&mut self, path: &[&str]) {
        let Some((name, rest)) = path.split_first() else { return };
        match self.content.last_mut() {
            Some(Node::Element(last, element)) if last == name => element.pass(rest),
            _ => self.closed = true,
        }
    }

    /// Only directly adjacent columns share an element.
    fn child(&mut self, name: &str) -> &mut Self {
        self.atom = false;
        if std::mem::take(&mut self.closed) || !matches!(self.content.last(), Some(Node::Element(n, _)) if n == name) {
            self.content.push(Node::Element(name.to_owned(), Self::default()));
        }
        match self.content.last_mut() {
            Some(Node::Element(_, element)) => element,
            _ => unreachable!("an element was just pushed"),
        }
    }

    fn write(&self, name: &str, declarations: &str, out: &mut String) {
        out.push('<');
        out.push_str(name);
        out.push_str(declarations);
        for (key, value) in &self.attrs {
            out.push_str(&format!(" {key}=\"{}\"", escape_attribute(value)));
        }
        if self.content.is_empty() {
            out.push_str("/>");
            return;
        }
        out.push('>');
        self.write_content("", out);
        out.push_str(&format!("</{name}>"));
    }

    fn write_content(&self, declarations: &str, out: &mut String) {
        for node in &self.content {
            match node {
                Node::Markup(text) => out.push_str(text),
                Node::Element(name, element) => element.write(name, declarations, out),
            }
        }
    }
}

/// `None` stands for a query without rows, which yields no document at all.
pub fn render(spec: &Spec, rows: &[Row]) -> Result<Option<String>, SqlError> {
    validate(spec)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let declarations = declarations(spec);
    let inner = if spec.root.is_some() { "" } else { declarations.as_str() };
    let mut out = String::new();
    match &spec.mode {
        Mode::Explicit => explicit(spec, rows, inner, &mut out),
        Mode::Auto => {
            let groups = auto_groups(spec.columns.iter().map(|column| (column.table.as_str(), column.place)));
            for (name, element) in auto_level(spec, &groups, rows) {
                element.write(&name, inner, &mut out);
            }
        }
        Mode::Raw(tag) => {
            for row in rows {
                let mut element = Element::default();
                for (column, value) in spec.columns.iter().zip(row) {
                    plain_column(spec, column, value.as_deref(), &mut element);
                }
                if tag.is_empty() {
                    element.write_content(inner, &mut out);
                } else {
                    element.write(&encode_name(tag), inner, &mut out);
                }
            }
        }
        Mode::Path(tag) => {
            // Without a row element the rows share one content sequence.
            let mut shared = Element::default();
            for row in rows {
                let mut element = Element::default();
                let target = if tag.is_empty() { &mut shared } else { &mut element };
                for (column, value) in spec.columns.iter().zip(row) {
                    path_column(spec, column, value.as_deref(), target);
                }
                if tag.is_empty() {
                    // Elements of different rows never merge.
                    let atom = shared.atom;
                    shared.write_content(inner, &mut out);
                    shared = Element { atom, ..Element::default() };
                } else {
                    element.write(tag, inner, &mut out);
                }
            }
        }
    }
    Ok(Some(match &spec.root {
        Some(root) => format!("<{root}{declarations}>{out}</{root}>"),
        None => out,
    }))
}

pub fn validate(spec: &Spec) -> Result<(), SqlError> {
    let path = matches!(spec.mode, Mode::Path(_));
    if spec.mode == Mode::Explicit && spec.columns.len() < 3 {
        return Err(SqlError::new(6801, 16, 1, "FOR XML EXPLICIT requires at least three columns, including the tag column, the parent column, and at least one data column."));
    }
    if matches!(&spec.mode, Mode::Raw(tag) if tag.is_empty()) && !spec.elements {
        return Err(SqlError::new(6864, 16, 1, "Row tag omission (empty row tag name) cannot be used with attribute-centric FOR XML serialization."));
    }
    if let Mode::Path(tag) | Mode::Raw(tag) = &spec.mode {
        check_identifier("Row name", tag, tag)?;
        if let Some((prefix, _)) = tag.split_once(':')
            && prefix != "xml" && !spec.namespaces.iter().any(|(name, _)| name.as_deref() == Some(prefix))
        {
            return Err(SqlError::new(6846, 16, 4, format!(
                "XML name space prefix '{prefix}' declaration is missing for FOR XML row name '{tag}'.")));
        }
    }
    if let Some(root) = &spec.root {
        if root.is_empty() {
            return Err(SqlError::new(6861, 16, 1, "Empty root tag name can't be specified with FOR XML."));
        }
        check_identifier("ROOT name", root, root)?;
    }
    let mut open: Vec<&str> = Vec::new();
    // Paths whose element already has content other than attributes.
    let mut filled: Vec<Vec<&str>> = Vec::new();
    for column in &spec.columns {
        if column.binary && !spec.base64 && matches!(spec.mode, Mode::Raw(_) | Mode::Explicit) {
            return Err(SqlError::new(6829, 16, 1, format!(
                "FOR XML EXPLICIT and RAW modes currently do not support addressing binary data as URLs in column '{}'. Remove the column, or use the BINARY BASE64 mode, or create the URL directly using the 'dbobject/TABLE[@PK1=\"V1\"]/@COLUMN' syntax.",
                column.name)));
        }
        if !path {
            if column.name.is_empty() && !column.xml && spec.mode != Mode::Explicit {
                return Err(SqlError::new(6809, 16, 1, "Unnamed tables cannot be used as XML identifiers as well as unnamed columns cannot be used for attribute names. Name unnamed columns/tables using AS in the SELECT statement."));
            }
            continue;
        }
        let segments: Vec<&str> = column.name.split('/').collect();
        let (last, parents) = segments.split_last().unwrap_or((&"", &[]));
        for part in parents {
            check_identifier("Column name", part, &column.name)?;
        }
        // An element that is left cannot be reopened by a later column.
        let shared = open.iter().zip(parents).take_while(|(a, b)| a == b).count();
        filled.retain(|p| p.len() <= shared);
        open = parents.to_vec();
        for depth in 0..parents.len() {
            let above = parents[..depth].to_vec();
            if !filled.contains(&above) {
                filled.push(above);
            }
        }
        if let Some(name) = last.strip_prefix('@') {
            check_identifier("Column name", name, &column.name)?;
            if parents.is_empty() && matches!(&spec.mode, Mode::Path(tag) if tag.is_empty()) {
                return Err(SqlError::new(6864, 16, 1, "Row tag omission (empty row tag name) cannot be used with attribute-centric FOR XML serialization."));
            }
            if filled.iter().any(|p| p == parents) {
                return Err(SqlError::new(6852, 16, 1, format!(
                    "Attribute-centric column '{}' must not come after a non-attribute-centric sibling in XML hierarchy in FOR XML PATH.",
                    column.name)));
            }
            continue;
        }
        if !is_node_test(last) {
            check_identifier("Column name", last, &column.name)?;
        }
        if !filled.iter().any(|p| p == parents) {
            filled.push(parents.to_vec());
        }
    }
    Ok(())
}

fn is_node_test(name: &str) -> bool {
    matches!(name, "" | "*" | "text()" | "node()" | "data()" | "comment()") || instruction(name).is_some()
}

fn instruction(name: &str) -> Option<&str> {
    name.strip_prefix("processing-instruction(")?.strip_suffix(')')
}

fn name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn name_char(c: char) -> bool {
    name_start(c) || c.is_numeric() || matches!(c, '-' | '.' | '\u{b7}')
}

fn check_identifier(kind: &str, name: &str, full: &str) -> Result<(), SqlError> {
    let fault = name.chars().enumerate().find(|(i, c)| {
        if *i == 0 { !name_start(*c) } else { !name_char(*c) && *c != ':' }
    });
    let Some((_, c)) = fault else { return Ok(()) };
    Err(SqlError::new(6850, 16, 1, format!(
        "{kind} '{full}' contains an invalid XML identifier as required by FOR XML; '{c}'(0x{:04X}) is the first character at fault.",
        u32::from(c))))
}

/// RAW and AUTO accept any column name and encode what XML does not allow.
fn encode_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, c) in name.char_indices() {
        // Text that looks like such a code is written as one.
        let coded = c == '_' && name[i..].starts_with("_x");
        let valid = !coded && if i == 0 { name_start(c) } else { name_char(c) || c == ':' };
        if valid {
            out.push(c);
        } else {
            out.push_str(&format!("_x{:04X}_", u32::from(c)));
        }
    }
    out
}

fn declarations(spec: &Spec) -> String {
    let mut out = String::new();
    if spec.xsinil {
        out.push_str(" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"");
    }
    for (prefix, uri) in &spec.namespaces {
        let uri = escape_attribute(uri);
        match prefix {
            Some(prefix) => out.push_str(&format!(" xmlns:{prefix}=\"{uri}\"")),
            None => out.push_str(&format!(" xmlns=\"{uri}\"")),
        }
    }
    out
}

fn value_markup(column: &Column, value: &str) -> String {
    if column.xml { value.to_owned() } else { escape_text(value) }
}

fn plain_column(spec: &Spec, column: &Column, value: Option<&str>, element: &mut Element) {
    let name = encode_name(&column.name);
    match value {
        Some(value) if column.name.is_empty() => element.markup(value_markup(column, value)),
        Some(value) if spec.elements || column.xml => {
            let mut child = Element::default();
            child.markup(value_markup(column, value));
            element.content.push(Node::Element(name, child));
        }
        Some(value) => element.attrs.push((name, value.to_owned())),
        None if spec.xsinil => {
            let nil = Element { attrs: vec![("xsi:nil".into(), "true".into())], ..Element::default() };
            element.content.push(Node::Element(name, nil));
        }
        None => {}
    }
}

fn path_column(spec: &Spec, column: &Column, value: Option<&str>, row: &mut Element) {
    let segments: Vec<&str> = column.name.split('/').collect();
    let (last, parents) = segments.split_last().unwrap_or((&"", &[]));
    if value.is_none() && (!spec.xsinil || is_node_test(last) || last.starts_with('@')) {
        row.pass(&segments);
        return;
    }
    let target = parents.iter().fold(row, |element, name| element.child(name));
    let Some(value) = value else {
        target.child(last).attrs.push(("xsi:nil".into(), "true".into()));
        return;
    };
    if let Some(name) = last.strip_prefix('@') {
        target.attrs.push((name.to_owned(), value.to_owned()));
    } else if *last == "data()" {
        target.atom(value);
    } else if *last == "comment()" {
        target.markup(format!("<!--{value}-->"));
    } else if let Some(name) = instruction(last) {
        target.markup(format!("<?{name} {value}?>"));
    } else if is_node_test(last) {
        target.markup(value_markup(column, value));
    } else {
        target.child(last).markup(value_markup(column, value));
    }
}

/// Consecutive rows with equal columns share the element of their table.
/// The columns of every table in AUTO mode. The first table is the outermost.
pub(crate) fn auto_groups<'a>(tables: impl IntoIterator<Item = (&'a str, usize)>) -> Vec<(&'a str, Vec<usize>)> {
    let mut places: Vec<usize> = Vec::new();
    let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
    for (i, (table, place)) in tables.into_iter().enumerate() {
        match places.iter().position(|known| *known == place) {
            Some(at) => groups[at].1.push(i),
            None => {
                places.push(place);
                groups.push((table, vec![i]));
            }
        }
    }
    groups
}

fn auto_level(spec: &Spec, groups: &[(&str, Vec<usize>)], rows: &[Row]) -> Vec<(String, Element)> {
    let Some(((table, columns), nested)) = groups.split_first() else { return Vec::new() };
    let mut out = Vec::new();
    let mut start = 0;
    while start < rows.len() {
        let first = &rows[start];
        let mut end = start + 1;
        while !nested.is_empty() && end < rows.len() && columns.iter().all(|c| first[*c] == rows[end][*c]) {
            end += 1;
        }
        let mut element = Element::default();
        for index in columns {
            plain_column(spec, &spec.columns[*index], first[*index].as_deref(), &mut element);
        }
        for (name, child) in auto_level(spec, nested, &rows[start..end]) {
            element.content.push(Node::Element(name, child));
        }
        out.push((encode_name(table), element));
        start = end;
    }
    out
}

/// Universal table: `Tag`, `Parent`, then `element!tag!attribute!directive`.
fn explicit(spec: &Spec, rows: &[Row], declarations: &str, out: &mut String) {
    struct Target<'a> {
        element: &'a str,
        tag: i64,
        attribute: &'a str,
        directive: String,
    }
    let targets: Vec<Option<Target<'_>>> = spec.columns.iter().enumerate().map(|(i, column)| {
        let mut parts = column.name.split('!').map(str::trim);
        let (element, tag) = (parts.next()?, parts.next()?.parse().ok()?);
        (i >= 2).then(|| Target {
            element, tag,
            attribute: parts.next().unwrap_or(""),
            directive: parts.next().unwrap_or("").to_ascii_lowercase(),
        })
    }).collect();
    let number = |row: &Row, i: usize| row.get(i)?.as_deref()?.trim().parse::<i64>().ok();
    let mut stack: Vec<(i64, String, Element)> = Vec::new();
    let close = |stack: &mut Vec<(i64, String, Element)>, parent: Option<i64>, out: &mut String| {
        while stack.last().is_some_and(|(tag, _, _)| Some(*tag) != parent) {
            let Some((_, name, element)) = stack.pop() else { break };
            match stack.last_mut() {
                Some((_, _, above)) => above.content.push(Node::Element(name, element)),
                None => element.write(&name, declarations, out),
            }
        }
    };
    for row in rows {
        let tag = number(row, 0).unwrap_or(1);
        close(&mut stack, number(row, 1).filter(|p| *p > 0), out);
        let mut name = format!("tag_{tag}");
        let mut element = Element::default();
        for (index, target) in targets.iter().enumerate() {
            let Some(target) = target.as_ref().filter(|t| t.tag == tag) else { continue };
            name = target.element.to_owned();
            let nil = spec.xsinil || target.directive == "elementxsinil";
            let markup = match (row[index].as_deref(), target.directive.as_str()) {
                (_, "hide") => continue,
                (None, "element" | "elementxsinil") if nil && !target.attribute.is_empty() => {
                    element.child(target.attribute).attrs.push(("xsi:nil".into(), "true".into()));
                    continue;
                }
                (None, _) => continue,
                (Some(value), "cdata") => format!("<![CDATA[{value}]]>"),
                (Some(value), "xml") => value.to_owned(),
                (Some(value), "element" | "elementxsinil") => value_markup(&spec.columns[index], value),
                (Some(value), _) if target.attribute.is_empty() => value_markup(&spec.columns[index], value),
                (Some(value), _) => {
                    element.attrs.push((target.attribute.to_owned(), value.to_owned()));
                    continue;
                }
            };
            if target.attribute.is_empty() {
                element.markup(markup);
            } else {
                let mut child = Element::default();
                child.markup(markup);
                element.content.push(Node::Element(target.attribute.to_owned(), child));
            }
        }
        stack.push((tag, name, element));
    }
    close(&mut stack, None, out);
}

fn escape_text(text: &str) -> String {
    // A parser would lose whitespace alone, so its last character is a code.
    let blank = text.chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
    let written = escape(text, |c| c < ' ' && !matches!(c, '\t' | '\n'));
    match text.chars().last() {
        Some(last) if blank && !matches!(last, '\r') => format!("{}&#x{:02X};", &written[..written.len() - 1], u32::from(last)),
        _ => written,
    }
}

fn escape_attribute(text: &str) -> String {
    escape(text, |c| c < ' ').replace('"', "&quot;")
}

fn escape(text: &str, numeric: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c if numeric(c) => out.push_str(&format!("&#x{:02X};", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(names: &[&str], rows: &[&[Option<&str>]], tag: &str) -> Result<Option<String>, i32> {
        let spec = Spec {
            mode: Mode::Path(tag.into()), root: None, elements: false, xsinil: false, base64: false, namespaces: vec![],
            columns: names.iter().map(|n| Column { name: (*n).into(), table: String::new(), place: 0, xml: false, binary: false }).collect(),
        };
        let rows: Vec<Row> = rows.iter().map(|r| r.iter().map(|v| v.map(str::to_owned)).collect()).collect();
        render(&spec, &rows).map_err(|e| e.number)
    }

    // Expected documents and errors were read from SQL Server 2022.
    #[test]
    fn path_columns_build_the_server_document() {
        let one = |names: &[&str], values: &[&str], tag| {
            let row: Vec<_> = values.iter().map(|v| Some(*v)).collect();
            path(names, &[&row], tag).map(Option::unwrap)
        };
        assert_eq!(one(&["a", "a"], &["1", "2"], "row").unwrap(), "<row><a>12</a></row>");
        assert_eq!(one(&["a/b", "x", "a/c"], &["1", "2", "3"], "row").unwrap(), "<row><a><b>1</b></a><x>2</x><a><c>3</c></a></row>");
        assert_eq!(one(&["", "b", ""], &["1", "2", "x"], "row").unwrap(), "<row>1<b>2</b>x</row>");
        assert_eq!(one(&["@id", "text()", "q"], &["z", "b", "q"], "w").unwrap(), "<w id=\"z\">b<q>q</q></w>");
        assert_eq!(one(&["comment()", "processing-instruction(p)"], &["1", "2"], "row").unwrap(), "<row><!--1--><?p 2?></row>");
        assert_eq!(one(&["a"], &[" "], "row").unwrap(), "<row><a>&#x20;</a></row>");
        assert_eq!(one(&["a", "@b"], &["1", "2"], "row"), Err(6852));
        assert_eq!(one(&["@b"], &["1"], ""), Err(6864));
        assert_eq!(one(&["a b"], &["1"], "row"), Err(6850));
        assert_eq!(path(&["data()"], &[&[Some("p")], &[Some("q")]], "").unwrap().unwrap(), "p q");
        assert_eq!(path(&["a"], &[&[None]], "row").unwrap().unwrap(), "<row/>");
        assert_eq!(path(&["a"], &[], "row").unwrap(), None);
    }

    #[test]
    fn plain_modes_encode_names() {
        assert_eq!(encode_name("#x"), "_x0023_x");
        assert_eq!(encode_name("a b"), "a_x0020_b");
        assert_eq!(encode_name("1a"), "_x0031_a");
    }
}
