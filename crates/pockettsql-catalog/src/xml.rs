use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};

#[derive(Debug, Clone)]
pub enum XmlNode {
    Element {
        name: String,
        attrs: Vec<(String, String)>,
        children: Vec<XmlNode>,
    },
    Text(String),
}

impl XmlNode {
    pub fn text_content(&self) -> String {
        match self {
            XmlNode::Text(s) => s.clone(),
            XmlNode::Element { children, .. } => {
                let mut out = String::new();
                for c in children {
                    out.push_str(&c.text_content());
                }
                out
            }
        }
    }

    pub fn to_xml_string(&self) -> String {
        match self {
            XmlNode::Text(s) => escape_xml_text(s),
            XmlNode::Element {
                name,
                attrs,
                children,
            } => {
                let mut out = format!("<{name}");
                for (k, v) in attrs {
                    out.push_str(&format!(" {k}=\"{}\"", escape_xml_attr(v)));
                }
                if children.is_empty() {
                    out.push_str("/>");
                } else {
                    out.push('>');
                    for c in children {
                        out.push_str(&c.to_xml_string());
                    }
                    out.push_str(&format!("</{name}>"));
                }
                out
            }
        }
    }
}

pub fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

pub fn escape_xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';') {
            let ent = &after[1..semi];
            match ent {
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "amp" => out.push('&'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Ok(cp) = u32::from_str_radix(&ent[2..], 16)
                        && let Some(c) = char::from_u32(cp)
                    {
                        out.push(c);
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Ok(cp) = ent[1..].parse::<u32>()
                        && let Some(c) = char::from_u32(cp)
                    {
                        out.push(c);
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push_str(after);
            break;
        }
    }
    out.push_str(rest);
    out
}

pub fn parse_xml(input: &str) -> Result<Vec<XmlNode>, String> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    parse_nodes(bytes, &mut pos, None)
}

fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && b[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_nodes(b: &[u8], pos: &mut usize, close_tag: Option<&str>) -> Result<Vec<XmlNode>, String> {
    let mut nodes = Vec::new();
    while *pos < b.len() {
        if b[*pos] == b'<' {
            // Closing tag
            if b[*pos..].starts_with(b"</") {
                *pos += 2;
                let start = *pos;
                while *pos < b.len() && b[*pos] != b'>' && !b[*pos].is_ascii_whitespace() {
                    *pos += 1;
                }
                let tag = std::str::from_utf8(&b[start..*pos]).unwrap_or("").trim();
                while *pos < b.len() && b[*pos] != b'>' {
                    *pos += 1;
                }
                if *pos < b.len() {
                    *pos += 1;
                }
                if let Some(expected) = close_tag {
                    if tag == expected {
                        return Ok(nodes);
                    }
                    return Err(format!("XML parsing: mismatched closing tag </{tag}> expected </{expected}>"));
                }
                continue;
            }
            // Processing instruction <?...?>
            if b[*pos..].starts_with(b"<?") {
                if let Some(end) = find_subslice(&b[*pos + 2..], b"?>") {
                    *pos += 2 + end + 2;
                    continue;
                }
                return Err("XML parsing: unterminated processing instruction".into());
            }
            // Comment <!--...-->
            if b[*pos..].starts_with(b"<!--") {
                if let Some(end) = find_subslice(&b[*pos + 4..], b"-->") {
                    *pos += 4 + end + 3;
                    continue;
                }
                return Err("XML parsing: unterminated comment".into());
            }
            // CDATA <![CDATA[...]]>
            if b[*pos..].starts_with(b"<![CDATA[") {
                if let Some(end) = find_subslice(&b[*pos + 9..], b"]]>") {
                    let raw = std::str::from_utf8(&b[*pos + 9..*pos + 9 + end]).unwrap_or("");
                    nodes.push(XmlNode::Text(raw.to_string()));
                    *pos += 9 + end + 3;
                    continue;
                }
                return Err("XML parsing: unterminated CDATA".into());
            }

            // Open tag
            *pos += 1;
            skip_ws(b, pos);
            let nstart = *pos;
            while *pos < b.len()
                && !b[*pos].is_ascii_whitespace()
                && b[*pos] != b'>'
                && b[*pos] != b'/'
            {
                *pos += 1;
            }
            let name = std::str::from_utf8(&b[nstart..*pos])
                .map_err(|_| "Invalid UTF-8 in XML tag".to_string())?
                .to_string();
            if name.is_empty() {
                return Err("XML parsing: empty tag name".into());
            }

            let mut attrs = Vec::new();
            loop {
                skip_ws(b, pos);
                if *pos >= b.len() {
                    return Err(format!("XML parsing: unclosed start tag <{name}>"));
                }
                if b[*pos..].starts_with(b"/>") {
                    *pos += 2;
                    nodes.push(XmlNode::Element {
                        name,
                        attrs,
                        children: Vec::new(),
                    });
                    break;
                }
                if b[*pos] == b'>' {
                    *pos += 1;
                    let children = parse_nodes(b, pos, Some(&name))?;
                    nodes.push(XmlNode::Element {
                        name,
                        attrs,
                        children,
                    });
                    break;
                }
                let astart = *pos;
                while *pos < b.len()
                    && b[*pos] != b'='
                    && !b[*pos].is_ascii_whitespace()
                    && b[*pos] != b'>'
                    && b[*pos] != b'/'
                {
                    *pos += 1;
                }
                let aname = std::str::from_utf8(&b[astart..*pos]).unwrap_or("").to_string();
                skip_ws(b, pos);
                let aval = if *pos < b.len() && b[*pos] == b'=' {
                    *pos += 1;
                    skip_ws(b, pos);
                    if *pos < b.len() && (b[*pos] == b'"' || b[*pos] == b'\'') {
                        let q = b[*pos];
                        *pos += 1;
                        let vstart = *pos;
                        while *pos < b.len() && b[*pos] != q {
                            *pos += 1;
                        }
                        let raw_v = std::str::from_utf8(&b[vstart..*pos]).unwrap_or("");
                        if *pos < b.len() {
                            *pos += 1;
                        }
                        unescape_xml(raw_v)
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                if !aname.is_empty() {
                    attrs.push((aname, aval));
                }
            }
        } else {
            let tstart = *pos;
            while *pos < b.len() && b[*pos] != b'<' {
                *pos += 1;
            }
            let raw = std::str::from_utf8(&b[tstart..*pos]).unwrap_or("");
            if !raw.trim().is_empty() {
                nodes.push(XmlNode::Text(unescape_xml(raw)));
            }
        }
    }
    if let Some(expected) = close_tag {
        return Err(format!("XML parsing: missing closing tag </{expected}>"));
    }
    Ok(nodes)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[derive(Debug, Clone)]
pub enum XPathMatch<'a> {
    Node(&'a XmlNode),
    Attr(String),
    Text(String),
}

impl<'a> XPathMatch<'a> {
    pub fn as_text(&self) -> String {
        match self {
            XPathMatch::Node(n) => n.text_content(),
            XPathMatch::Attr(s) | XPathMatch::Text(s) => s.clone(),
        }
    }

    pub fn as_xml(&self) -> String {
        match self {
            XPathMatch::Node(n) => n.to_xml_string(),
            XPathMatch::Attr(s) | XPathMatch::Text(s) => escape_xml_text(s),
        }
    }
}

pub fn eval_xpath<'a>(roots: &'a [XmlNode], expr: &str) -> Vec<XPathMatch<'a>> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    // Handle function wrappers like count(...), string(...)
    if let Some(inner) = trimmed.strip_prefix("count(").and_then(|r| r.strip_suffix(')')) {
        let m = eval_xpath(roots, inner);
        return vec![XPathMatch::Text(m.len().to_string())];
    }
    if let Some(inner) = trimmed.strip_prefix("local-name(").and_then(|r| r.strip_suffix(')')) {
        let m = eval_xpath(roots, inner);
        let ln = match m.first() {
            Some(XPathMatch::Node(XmlNode::Element { name, .. })) => local_name(name).to_string(),
            _ => String::new(),
        };
        return vec![XPathMatch::Text(ln)];
    }
    if let Some(inner) = trimmed.strip_prefix("string(").and_then(|r| r.strip_suffix(')')) {
        let m = eval_xpath(roots, inner);
        return vec![XPathMatch::Text(
            m.first().map(|x| x.as_text()).unwrap_or_default(),
        )];
    }

    // Handle parenthesized `(path)[N]`
    eval_xpath_no_synth(roots, trimmed)
}

fn eval_xpath_no_synth<'a>(roots: &'a [XmlNode], trimmed: &str) -> Vec<XPathMatch<'a>> {
    if let Some((base_expr, idx_opt)) = split_outer_paren_index(trimmed) {
        let matches = eval_xpath_no_synth(roots, base_expr);
        if let Some(idx) = idx_opt {
            if idx == 0 || idx > matches.len() {
                return Vec::new();
            }
            return vec![matches[idx - 1].clone()];
        }
        return matches;
    }

    let steps = split_xpath_steps(trimmed);
    let is_abs = trimmed.starts_with('/');
    let mut iter = steps.into_iter().peekable();
    let mut current: Vec<XPathMatch<'a>> = Vec::new();

    if is_abs {
        if let Some((deep, first_step)) = iter.next() {
            let (node_test, pred) = parse_step_predicate(&first_step);
            if deep {
                for r in roots {
                    match_step_on_node(r, node_test, &mut current);
                    let mut desc = Vec::new();
                    collect_descendants(r, &mut desc);
                    for d in desc {
                        match_step_on_node(d, node_test, &mut current);
                    }
                }
            } else {
                for r in roots {
                    match_step_on_node(r, node_test, &mut current);
                }
            }
            if let Some(p) = pred {
                current = apply_predicate(current, p);
            }
        }
    } else {
        current = roots.iter().map(XPathMatch::Node).collect();
    }

    for (deep, step_raw) in iter {
        if step_raw.is_empty() || step_raw == "." {
            continue;
        }
        let (node_test, pred) = parse_step_predicate(&step_raw);
        let mut next: Vec<XPathMatch<'a>> = Vec::new();
        for cur in &current {
            let XPathMatch::Node(node) = cur else {
                continue;
            };
            if deep {
                if let Some(aname) = node_test.strip_prefix('@')
                    && let XmlNode::Element { attrs, .. } = node
                {
                    for (k, v) in attrs {
                        if aname == "*" || local_name(k) == local_name(aname) {
                            next.push(XPathMatch::Attr(v.clone()));
                        }
                    }
                }
                let mut desc = Vec::new();
                collect_descendants(node, &mut desc);
                for d in desc {
                    match_step_on_node(d, node_test, &mut next);
                }
            } else if node_test == "." {
                next.push(XPathMatch::Node(node));
            } else if let Some(aname) = node_test.strip_prefix('@') {
                if let XmlNode::Element { attrs, .. } = node {
                    for (k, v) in attrs {
                        if aname == "*" || local_name(k) == local_name(aname) {
                            next.push(XPathMatch::Attr(v.clone()));
                        }
                    }
                }
            } else if node_test == "text()" {
                if let XmlNode::Element { children, .. } = node {
                    for c in children {
                        if let XmlNode::Text(t) = c {
                            next.push(XPathMatch::Text(t.clone()));
                        }
                    }
                }
            } else if let XmlNode::Element { children, .. } = node {
                for c in children {
                    match_step_on_node(c, node_test, &mut next);
                }
            }
        }
        if let Some(p) = pred {
            next = apply_predicate(next, p);
        }
        current = next;
    }

    current
}

fn local_name(s: &str) -> &str {
    s.rsplit(':').next().unwrap_or(s)
}

fn match_step_on_node<'a>(node: &'a XmlNode, node_test: &str, out: &mut Vec<XPathMatch<'a>>) {
    if node_test == "node()" {
        out.push(XPathMatch::Node(node));
        return;
    }
    if let XmlNode::Element { name, .. } = node
        && (node_test == "*" || local_name(name) == local_name(node_test))
    {
        out.push(XPathMatch::Node(node));
    }
}

fn collect_descendants<'a>(node: &'a XmlNode, out: &mut Vec<&'a XmlNode>) {
    if let XmlNode::Element { children, .. } = node {
        for c in children {
            out.push(c);
            collect_descendants(c, out);
        }
    }
}

fn split_outer_paren_index(expr: &str) -> Option<(&str, Option<usize>)> {
    if !expr.starts_with('(') {
        return None;
    }
    let bytes = expr.as_bytes();
    let mut depth = 0usize;
    let mut close_idx = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                close_idx = Some(i);
                break;
            }
        }
    }
    let ci = close_idx?;
    let inner = expr[1..ci].trim();
    let rest = expr[ci + 1..].trim();
    if rest.is_empty() {
        return Some((inner, None));
    }
    if let Some(idx_str) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']'))
        && let Ok(n) = idx_str.trim().parse::<usize>()
    {
        return Some((inner, Some(n)));
    }
    None
}

fn split_xpath_steps(path: &str) -> Vec<(bool, String)> {
    let mut steps = Vec::new();
    let chars: Vec<char> = path.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let mut deep = false;
        if chars[i] == '/' {
            if i + 1 < chars.len() && chars[i + 1] == '/' {
                deep = true;
                i += 2;
            } else {
                i += 1;
            }
        }
        let start = i;
        let mut bracket_depth = 0usize;
        let mut paren_depth = 0usize;
        let mut quote: Option<char> = None;
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
            } else if c == '"' || c == '\'' {
                quote = Some(c);
            } else if c == '[' {
                bracket_depth += 1;
            } else if c == ']' {
                bracket_depth = bracket_depth.saturating_sub(1);
            } else if c == '(' {
                paren_depth += 1;
            } else if c == ')' {
                paren_depth = paren_depth.saturating_sub(1);
            } else if c == '/' && bracket_depth == 0 && paren_depth == 0 {
                break;
            }
            i += 1;
        }
        let s: String = chars[start..i].iter().collect();
        if !s.is_empty() {
            steps.push((deep, s));
        }
    }
    steps
}

fn parse_step_predicate(step: &str) -> (&str, Option<&str>) {
    if let Some(b) = step.find('[')
        && step.ends_with(']')
    {
        (&step[..b], Some(&step[b + 1..step.len() - 1]))
    } else {
        (step, None)
    }
}

fn apply_predicate<'a>(items: Vec<XPathMatch<'a>>, pred: &str) -> Vec<XPathMatch<'a>> {
    let p = pred.trim();
    if let Ok(n) = p.parse::<usize>() {
        return items.into_iter().nth(n.saturating_sub(1)).into_iter().collect();
    }
    if p.eq_ignore_ascii_case("last()") {
        return items.into_iter().last().into_iter().collect();
    }
    for op in ["!=", ">=", "<=", "=", ">", "<"] {
        if let Some((lhs, rhs)) = p.split_once(op) {
            let l = lhs.trim();
            let r = rhs.trim().trim_matches('"').trim_matches('\'');
            return items
                .into_iter()
                .filter(|item| {
                    let XPathMatch::Node(n) = item else {
                        return false;
                    };
                    let val = eval_node_rel(n, l);
                    match op {
                        "=" => val.as_deref() == Some(r),
                        "!=" => val.as_deref() != Some(r),
                        ">" | "<" | ">=" | "<=" => {
                            let a: f64 = val.as_deref().and_then(|x| x.parse().ok()).unwrap_or(f64::NAN);
                            let b: f64 = r.parse().unwrap_or(f64::NAN);
                            match op {
                                ">" => a > b,
                                "<" => a < b,
                                ">=" => a >= b,
                                "<=" => a <= b,
                                _ => false,
                            }
                        }
                        _ => false,
                    }
                })
                .collect();
        }
    }
    items
}

fn eval_node_rel(node: &XmlNode, rel: &str) -> Option<String> {
    if rel == "." || rel == "text()" {
        return Some(node.text_content());
    }
    if let Some(attr) = rel.strip_prefix('@') {
        if let XmlNode::Element { attrs, .. } = node {
            return attrs
                .iter()
                .find(|(k, _)| local_name(k) == local_name(attr))
                .map(|(_, v)| v.clone());
        }
        return None;
    }
    if let XmlNode::Element { children, .. } = node {
        for c in children {
            if let XmlNode::Element { name, .. } = c
                && local_name(name) == local_name(rel)
            {
                return Some(c.text_content());
            }
        }
    }
    None
}

pub fn xml_value(xml: &str, xpath: &str, sql_type: &str) -> Result<Option<String>, String> {
    let nodes = parse_xml(xml)?;
    let matches = eval_xpath(&nodes, xpath);
    let Some(first) = matches.first() else {
        return Ok(None);
    };
    let text = first.as_text();
    let ty = sql_type.trim().to_ascii_uppercase();
    if ty == "BIT" {
        return Ok(Some(
            if text.eq_ignore_ascii_case("true") || text == "1" {
                "1".into()
            } else {
                "0".into()
            },
        ));
    }
    Ok(Some(text))
}

pub fn xml_query(xml: &str, xpath: &str) -> Result<Option<String>, String> {
    let nodes = parse_xml(xml)?;
    let matches = eval_xpath(&nodes, xpath);
    let mut out = String::new();
    for m in &matches {
        out.push_str(&m.as_xml());
    }
    Ok(Some(out))
}

pub fn xml_exist(xml: &str, xpath: &str) -> Result<bool, String> {
    let nodes = parse_xml(xml)?;
    let matches = eval_xpath(&nodes, xpath);
    Ok(!matches.is_empty())
}

pub fn xml_nodes_json(xml: &str, xpath: &str) -> Result<String, String> {
    let nodes = parse_xml(xml)?;
    let matches = eval_xpath(&nodes, xpath);
    let items: Vec<String> = matches.iter().map(|m| m.as_xml()).collect();
    serde_json::to_string(&items).map_err(|e| e.to_string())
}

pub fn openxml_extract_json(
    xml: &str,
    row_pattern: &str,
    flags: i64,
    cols_json: &str,
) -> Result<String, String> {
    let nodes = parse_xml(xml)?;
    let matches = eval_xpath(&nodes, row_pattern);
    let specs: Vec<(String, String)> = serde_json::from_str(cols_json).unwrap_or_default();
    let mut rows_out = Vec::with_capacity(matches.len());

    for m in matches {
        let XPathMatch::Node(row_node) = m else {
            continue;
        };
        let row_slice = std::slice::from_ref(row_node);
        let mut obj = serde_json::Map::new();
        for (cname, cpat) in &specs {
            let pat = cpat.trim();
            let extracted = if !pat.is_empty() {
                eval_xpath(row_slice, pat).first().map(|x| x.as_text())
            } else {
                let attr_first = flags == 0 || (flags & 1) != 0;
                let elem_ok = (flags & 2) != 0 || (flags & 8) != 0;
                let mut found = None;
                if attr_first {
                    found = eval_node_rel(row_node, &format!("@{cname}"));
                }
                if found.is_none() && (elem_ok || !attr_first) {
                    found = eval_node_rel(row_node, cname);
                }
                if found.is_none() && flags == 0 {
                    found = eval_node_rel(row_node, cname);
                }
                found
            };
            let v = match extracted {
                Some(s) => serde_json::Value::String(s),
                None => serde_json::Value::Null,
            };
            obj.insert(cname.clone(), v);
        }
        rows_out.push(serde_json::Value::Object(obj));
    }
    serde_json::to_string(&rows_out).map_err(|e| e.to_string())
}

pub fn register_xml_udfs(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "tsql_xml_value",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let xml_raw = ctx.get_raw(0);
            if matches!(xml_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let xml = match xml_raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Null),
            };
            let xpath: String = ctx.get(1)?;
            let sql_type: String = ctx.get(2)?;
            match xml_value(&xml, &xpath, &sql_type) {
                Ok(Some(s)) => Ok(Value::Text(s)),
                Ok(None) => Ok(Value::Null),
                Err(e) => Err(rusqlite::Error::UserFunctionError(e.into())),
            }
        },
    )?;

    conn.create_scalar_function(
        "tsql_xml_query",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let xml_raw = ctx.get_raw(0);
            if matches!(xml_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let xml = match xml_raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Null),
            };
            let xpath: String = ctx.get(1)?;
            match xml_query(&xml, &xpath) {
                Ok(Some(s)) => Ok(Value::Text(s)),
                Ok(None) => Ok(Value::Null),
                Err(e) => Err(rusqlite::Error::UserFunctionError(e.into())),
            }
        },
    )?;

    conn.create_scalar_function(
        "tsql_xml_exist",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let xml_raw = ctx.get_raw(0);
            if matches!(xml_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let xml = match xml_raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Integer(0)),
            };
            let xpath: String = ctx.get(1)?;
            match xml_exist(&xml, &xpath) {
                Ok(b) => Ok(Value::Integer(if b { 1 } else { 0 })),
                Err(e) => Err(rusqlite::Error::UserFunctionError(e.into())),
            }
        },
    )?;

    conn.create_scalar_function(
        "tsql_xml_nodes_json",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let xml_raw = ctx.get_raw(0);
            if matches!(xml_raw, ValueRef::Null) {
                return Ok(Value::Text("[]".into()));
            }
            let xml = match xml_raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Text("[]".into())),
            };
            let xpath: String = ctx.get(1)?;
            match xml_nodes_json(&xml, &xpath) {
                Ok(j) => Ok(Value::Text(j)),
                Err(e) => Err(rusqlite::Error::UserFunctionError(e.into())),
            }
        },
    )?;

    conn.create_scalar_function(
        "tsql_openxml_json",
        4,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let xml_raw = ctx.get_raw(0);
            if matches!(xml_raw, ValueRef::Null) {
                return Ok(Value::Text("[]".into()));
            }
            let xml = match xml_raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Text("[]".into())),
            };
            let pat: String = ctx.get(1)?;
            let flags: i64 = ctx.get(2)?;
            let cols_json: String = ctx.get(3)?;
            match openxml_extract_json(&xml, &pat, flags, &cols_json) {
                Ok(j) => Ok(Value::Text(j)),
                Err(e) => Err(rusqlite::Error::UserFunctionError(e.into())),
            }
        },
    )?;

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
            let spec_val: serde_json::Value = serde_json::from_str(&spec_str)
                .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
            let row_tag = spec_val.get("row_tag").and_then(|v| v.as_str()).map(str::to_string);
            let root = spec_val.get("root").and_then(|v| v.as_str()).map(str::to_string);
            let use_elements = spec_val.get("use_elements").and_then(|v| v.as_bool()).unwrap_or(false);
            let xsinil = spec_val.get("xsinil").and_then(|v| v.as_bool()).unwrap_or(false);
            let cols: Vec<String> = spec_val
                .get("cols")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|c| c.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            let raw_rows: Vec<Vec<serde_json::Value>> = serde_json::from_str(&rows_str)
                .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
            let rows: Vec<Vec<Option<String>>> = raw_rows
                .into_iter()
                .map(|r| {
                    r.into_iter()
                        .map(|v| match v {
                            serde_json::Value::Null => None,
                            serde_json::Value::String(s) => {
                                Some(crate::functions::decode_json_safe_display(&s))
                            }
                            serde_json::Value::Number(n) => Some(n.to_string()),
                            serde_json::Value::Bool(b) => Some(if b { "1" } else { "0" }.to_string()),
                            other => Some(other.to_string()),
                        })
                        .collect()
                })
                .collect();
            let xml = format_rows_as_xml(
                &cols,
                &rows,
                row_tag.as_deref(),
                root.as_deref(),
                use_elements,
                xsinil,
            );
            Ok(Value::Text(xml))
        },
    )?;

    Ok(())
}

#[derive(Default)]
struct XmlElemBuild {
    attrs: Vec<(String, String)>,
    children: Vec<(String, XmlElemBuild)>,
    raw_children: Vec<String>,
    text: Option<String>,
}

impl XmlElemBuild {
    fn insert_path(&mut self, segments: &[&str], val: Option<&str>, xsinil: bool) {
        if segments.is_empty() {
            return;
        }
        let head = segments[0];
        if segments.len() == 1 {
            if let Some(attr) = head.strip_prefix('@') {
                if let Some(v) = val {
                    self.attrs.push((attr.to_string(), v.to_string()));
                }
            } else if let Some(v) = val {
                let child = self.get_or_create_child(head);
                child.text = Some(v.to_string());
            } else if xsinil {
                let child = self.get_or_create_child(head);
                child.attrs.push(("xsi:nil".into(), "true".into()));
            }
            return;
        }
        let child = self.get_or_create_child(head);
        child.insert_path(&segments[1..], val, xsinil);
    }

    fn get_or_create_child(&mut self, name: &str) -> &mut XmlElemBuild {
        if let Some(idx) = self.children.iter().position(|(n, _)| n == name) {
            &mut self.children[idx].1
        } else {
            self.children.push((name.to_string(), XmlElemBuild::default()));
            let last = self.children.len() - 1;
            &mut self.children[last].1
        }
    }

    fn write_children(&self, out: &mut String) {
        for (name, child) in &self.children {
            child.write_element(name, "", out);
        }
        for raw in &self.raw_children {
            out.push_str(raw);
        }
    }

    fn write_element(&self, tag: &str, extra_xmlns: &str, out: &mut String) {
        out.push('<');
        out.push_str(tag);
        out.push_str(extra_xmlns);
        for (k, v) in &self.attrs {
            out.push(' ');
            out.push_str(k);
            out.push_str("=\"");
            out.push_str(&escape_xml_attr(v));
            out.push('"');
        }
        if self.children.is_empty() && self.raw_children.is_empty() && self.text.is_none() {
            out.push_str("/>");
        } else {
            out.push('>');
            if let Some(t) = &self.text {
                out.push_str(&escape_xml_text(t));
            }
            self.write_children(out);
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
        }
    }
}

pub fn format_rows_as_xml(
    col_names: &[String],
    rows: &[Vec<Option<String>>],
    row_tag: Option<&str>,
    root: Option<&str>,
    use_elements: bool,
    elements_xsinil: bool,
) -> String {
    format_rows_as_xml_with_ns(col_names, rows, row_tag, root, use_elements, elements_xsinil, &[])
}

fn build_xmlns_attr(elements_xsinil: bool, xml_namespaces: &[(Option<String>, String)]) -> String {
    let mut out = String::new();
    if elements_xsinil {
        out.push_str(" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"");
    }
    for (prefix_opt, uri) in xml_namespaces {
        match prefix_opt {
            Some(p) => {
                out.push_str(&format!(" xmlns:{p}=\"{}\"", escape_xml_attr(uri)));
            }
            None => {
                out.push_str(&format!(" xmlns=\"{}\"", escape_xml_attr(uri)));
            }
        }
    }
    out
}

pub fn format_rows_as_xml_with_ns(
    col_names: &[String],
    rows: &[Vec<Option<String>>],
    row_tag: Option<&str>,
    root: Option<&str>,
    use_elements: bool,
    elements_xsinil: bool,
    xml_namespaces: &[(Option<String>, String)],
) -> String {
    let mut out = String::new();
    let xmlns_attr = build_xmlns_attr(elements_xsinil, xml_namespaces);

    for row in rows {
        let mut root_elem = XmlElemBuild::default();
        for (idx, val_opt) in row.iter().enumerate() {
            let col_name = col_names
                .get(idx)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("col_{}", idx + 1));
            let val = val_opt.as_deref();
            if use_elements {
                let segs: Vec<&str> = col_name.split('/').collect();
                root_elem.insert_path(&segs, val, elements_xsinil);
            } else if let Some(v) = val {
                let attr_name = col_name.strip_prefix('@').unwrap_or(&col_name);
                root_elem.attrs.push((attr_name.to_string(), v.to_string()));
            }
        }
        if let Some(tag) = row_tag {
            let row_xmlns = if root.is_none() { &xmlns_attr } else { "" };
            root_elem.write_element(tag, row_xmlns, &mut out);
        } else {
            root_elem.write_children(&mut out);
        }
    }

    if let Some(root_name) = root {
        format!("<{root_name}{xmlns_attr}>{out}</{root_name}>")
    } else {
        out
    }
}

pub fn format_rows_as_xml_auto(
    col_names: &[String],
    col_tables: &[String],
    rows: &[Vec<Option<String>>],
    root: Option<&str>,
    use_elements: bool,
    elements_xsinil: bool,
) -> String {
    format_rows_as_xml_auto_with_ns(
        col_names,
        col_tables,
        rows,
        root,
        use_elements,
        elements_xsinil,
        &[],
    )
}

pub fn format_rows_as_xml_auto_with_ns(
    col_names: &[String],
    col_tables: &[String],
    rows: &[Vec<Option<String>>],
    root: Option<&str>,
    use_elements: bool,
    elements_xsinil: bool,
    xml_namespaces: &[(Option<String>, String)],
) -> String {
    let mut groups: Vec<(String, Vec<(usize, String)>)> = Vec::new();
    for (idx, cname) in col_names.iter().enumerate() {
        let tbl = col_tables
            .get(idx)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "row".into());
        let label = if cname.is_empty() {
            format!("col_{}", idx + 1)
        } else {
            cname.clone()
        };
        if let Some(last) = groups.last_mut()
            && last.0.eq_ignore_ascii_case(&tbl)
        {
            last.1.push((idx, label));
        } else {
            groups.push((tbl, vec![(idx, label)]));
        }
    }
    let xmlns_attr = build_xmlns_attr(elements_xsinil, xml_namespaces);
    let mut out = String::new();
    if !groups.is_empty() && !rows.is_empty() {
        let built = build_xml_auto_level(&groups, 0, rows, use_elements, elements_xsinil);
        for (idx, (tag, elem)) in built.into_iter().enumerate() {
            let x = if idx == 0 && root.is_none() {
                xmlns_attr.as_str()
            } else {
                ""
            };
            elem.write_element(&tag, x, &mut out);
        }
    }
    if let Some(root_name) = root {
        format!("<{root_name}{xmlns_attr}>{out}</{root_name}>")
    } else {
        out
    }
}

fn build_xml_auto_level(
    groups: &[(String, Vec<(usize, String)>)],
    depth: usize,
    rows: &[Vec<Option<String>>],
    use_elements: bool,
    xsinil: bool,
) -> Vec<(String, XmlElemBuild)> {
    let (tag, cols) = &groups[depth];
    let has_child = depth + 1 < groups.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < rows.len() {
        let first_row = &rows[i];
        let mut end = i + 1;
        if has_child {
            while end < rows.len()
                && cols
                    .iter()
                    .all(|(ci, _)| first_row.get(*ci) == rows[end].get(*ci))
            {
                end += 1;
            }
        }
        let all_null = cols
            .iter()
            .all(|(ci, _)| first_row.get(*ci).is_none_or(|v| v.is_none()));
        if all_null && has_child {
            out.extend(build_xml_auto_level(
                groups,
                depth + 1,
                &rows[i..end],
                use_elements,
                xsinil,
            ));
            i = end;
            continue;
        }
        let mut elem = XmlElemBuild::default();
        for (ci, cname) in cols {
            let val = first_row.get(*ci).and_then(|o| o.as_deref());
            if use_elements {
                elem.insert_path(&[cname.as_str()], val, xsinil);
            } else if let Some(v) = val {
                elem.attrs.push((cname.clone(), v.to_string()));
            }
        }
        if has_child {
            let child_elems =
                build_xml_auto_level(groups, depth + 1, &rows[i..end], use_elements, xsinil);
            elem.children.extend(child_elems);
        }
        out.push((tag.clone(), elem));
        i = end;
    }
    out
}

pub fn format_rows_as_xml_explicit(
    col_names: &[String],
    rows: &[Vec<Option<String>>],
    root: Option<&str>,
    elements_xsinil: bool,
) -> String {
    struct ExplicitCol<'a> {
        elem_name: &'a str,
        tag_num: i64,
        attr_name: Option<&'a str>,
        directive: Option<&'a str>,
    }
    let parsed_cols: Vec<Option<ExplicitCol<'_>>> = col_names
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            if i < 2 {
                return None;
            }
            let parts: Vec<&str> = raw.split('!').collect();
            if parts.len() < 2 {
                return None;
            }
            let tag_num = parts[1].trim().parse::<i64>().ok()?;
            Some(ExplicitCol {
                elem_name: parts[0].trim(),
                tag_num,
                attr_name: parts.get(2).map(|s| s.trim()).filter(|s| !s.is_empty()),
                directive: parts.get(3).map(|s| s.trim()),
            })
        })
        .collect();

    let xmlns_attr = if elements_xsinil {
        " xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\""
    } else {
        ""
    };
    let mut out = String::new();
    let mut stack: Vec<(i64, String, XmlElemBuild)> = Vec::new();
    let flush_to_parent = |stack: &mut Vec<(i64, String, XmlElemBuild)>,
                           target_parent: Option<i64>,
                           out: &mut String| {
        while let Some((top_tag, _, _)) = stack.last() {
            if target_parent.is_some_and(|p| *top_tag == p) {
                break;
            }
            let (_, name, elem) = stack.pop().unwrap();
            if let Some((_, _, parent_elem)) = stack.last_mut() {
                parent_elem.children.push((name, elem));
            } else {
                elem.write_element(&name, "", out);
            }
        }
    };

    for row in rows {
        let tag_num = row
            .first()
            .and_then(|o| o.as_deref())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(1);
        let parent_num = row
            .get(1)
            .and_then(|o| o.as_deref())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|&p| p > 0);
        flush_to_parent(&mut stack, parent_num, &mut out);

        let mut elem_tag = col_names
            .iter()
            .zip(parsed_cols.iter())
            .find_map(|(_, pc)| {
                pc.as_ref()
                    .filter(|c| c.tag_num == tag_num)
                    .map(|c| c.elem_name.to_string())
            })
            .unwrap_or_else(|| format!("tag_{tag_num}"));
        let mut node = XmlElemBuild::default();
        for (idx, col_opt) in parsed_cols.iter().enumerate() {
            let Some(ec) = col_opt else {
                continue;
            };
            if ec.tag_num != tag_num {
                continue;
            }
            elem_tag = ec.elem_name.to_string();
            let val_opt = row.get(idx).and_then(|o| o.as_deref());
            let dir = ec.directive.map(|d| d.to_ascii_lowercase());
            if dir.as_deref() == Some("hide") {
                continue;
            }
            match (ec.attr_name, dir.as_deref(), val_opt) {
                (_, Some("cdata"), Some(v)) => {
                    let cdata = format!("<![CDATA[{v}]]>");
                    if let Some(a) = ec.attr_name {
                        let mut c = XmlElemBuild::default();
                        c.raw_children.push(cdata);
                        node.children.push((a.to_string(), c));
                    } else {
                        node.raw_children.push(cdata);
                    }
                }
                (_, Some("xml"), Some(v)) => {
                    if let Some(a) = ec.attr_name {
                        let mut c = XmlElemBuild::default();
                        c.raw_children.push(v.to_string());
                        node.children.push((a.to_string(), c));
                    } else {
                        node.raw_children.push(v.to_string());
                    }
                }
                (Some(a), Some("element") | Some("elementxsinil"), val) => {
                    node.insert_path(
                        &[a],
                        val,
                        elements_xsinil || dir.as_deref() == Some("elementxsinil"),
                    );
                }
                (None, _, Some(v)) => {
                    node.text = Some(v.to_string());
                }
                (Some(a), _, Some(v)) => {
                    node.attrs.push((a.to_string(), v.to_string()));
                }
                _ => {}
            }
        }
        stack.push((tag_num, elem_tag, node));
    }
    flush_to_parent(&mut stack, None, &mut out);
    if let Some(root_name) = root {
        format!("<{root_name}{xmlns_attr}>{out}</{root_name}>")
    } else {
        out
    }
}

/// Execute SQL Server XQuery DML (`insert`, `replace value of`, `delete`) via `.modify()`.
pub fn xml_modify(
    doc: &str,
    dml: &str,
    vars: &std::collections::HashMap<String, String>,
) -> Result<String, String> {
    let mut nodes = parse_xml(doc)?;
    let trimmed = dml.trim();
    let lower = trimmed.to_ascii_lowercase();

    if let Some(rest) = strip_prefix_ci(trimmed, &lower, "delete ") {
        let (path_str, nth) = unwrap_xpath_index(rest.trim());
        let steps = split_xpath_steps(path_str);
        if steps.is_empty() {
            return Err("XML modify delete requires non-empty XPath.".into());
        }
        let mut seen = 0usize;
        for root in &mut nodes {
            modify_delete_walk(root, &steps, 0, nth, &mut seen);
        }
        return Ok(nodes.iter().map(|n| n.to_xml_string()).collect());
    }

    if let Some(rest) = strip_prefix_ci(trimmed, &lower, "replace value of ") {
        let rest_low = rest.to_ascii_lowercase();
        let Some(with_idx) = rest_low.find(" with ") else {
            return Err("XML modify replace requires WITH clause.".into());
        };
        let target_raw = rest[..with_idx].trim();
        let rhs_raw = rest[with_idx + 6..].trim();
        let new_val = eval_xquery_rhs(rhs_raw, vars);
        let (path_str, nth) = unwrap_xpath_index(target_raw);
        let steps = split_xpath_steps(path_str);
        if steps.is_empty() {
            return Err("XML modify replace requires non-empty XPath.".into());
        }
        let mut seen = 0usize;
        for root in &mut nodes {
            modify_replace_walk(root, &steps, 0, nth, &mut seen, &new_val);
        }
        return Ok(nodes.iter().map(|n| n.to_xml_string()).collect());
    }

    if let Some(rest) = strip_prefix_ci(trimmed, &lower, "insert ") {
        let rest_low = rest.to_ascii_lowercase();
        let (frag_raw, mode, target_raw) = if let Some(idx) = rest_low.find(" as first into ") {
            (&rest[..idx], InsertMode::FirstInto, &rest[idx + 15..])
        } else if let Some(idx) = rest_low.find(" as last into ") {
            (&rest[..idx], InsertMode::LastInto, &rest[idx + 14..])
        } else if let Some(idx) = rest_low.find(" into ") {
            (&rest[..idx], InsertMode::LastInto, &rest[idx + 6..])
        } else if let Some(idx) = rest_low.find(" before ") {
            (&rest[..idx], InsertMode::Before, &rest[idx + 8..])
        } else if let Some(idx) = rest_low.find(" after ") {
            (&rest[..idx], InsertMode::After, &rest[idx + 7..])
        } else {
            return Err("XML modify insert requires target clause (into/before/after).".into());
        };

        let frag_str = eval_xquery_rhs(frag_raw.trim(), vars);
        let new_nodes = parse_xml(&frag_str).unwrap_or_else(|_| vec![XmlNode::Text(frag_str.clone())]);
        let new_node = new_nodes
            .into_iter()
            .next()
            .unwrap_or(XmlNode::Text(frag_str));
        let (path_str, nth) = unwrap_xpath_index(target_raw.trim());
        let steps = split_xpath_steps(path_str);
        let mut seen = 0usize;
        for root in &mut nodes {
            modify_insert_walk(root, &steps, 0, nth, &mut seen, mode, &new_node);
        }
        return Ok(nodes.iter().map(|n| n.to_xml_string()).collect());
    }

    Err(format!("Unsupported XML modify operation: '{trimmed}'."))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InsertMode {
    FirstInto,
    LastInto,
    Before,
    After,
}

fn strip_prefix_ci<'a>(orig: &'a str, lower: &str, prefix: &str) -> Option<&'a str> {
    if lower.starts_with(prefix) {
        Some(&orig[prefix.len()..])
    } else {
        None
    }
}

fn unwrap_xpath_index(raw: &str) -> (&str, Option<usize>) {
    let t = raw.trim();
    if t.starts_with('(')
        && t.ends_with(']')
        && let Some(rp) = t.rfind(")[")
    {
        let idx_str = t[rp + 2..t.len() - 1].trim();
        if let Ok(n) = idx_str.parse::<usize>() {
            return (t[1..rp].trim(), Some(n));
        }
    }
    (t, None)
}

fn eval_xquery_rhs(raw: &str, vars: &std::collections::HashMap<String, String>) -> String {
    let t = raw.trim();
    let t_low = t.to_ascii_lowercase();
    if let Some(pos) = t_low.find("sql:variable(")
        && let Some(end) = t[pos..].find(')')
    {
        let vname = t[pos + 13..pos + end]
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim_start_matches('@')
            .to_ascii_lowercase();
        return vars.get(&vname).cloned().unwrap_or_default();
    }
    if (t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')) {
        return t[1..t.len() - 1].to_string();
    }
    t.to_string()
}

fn node_matches_step(node: &XmlNode, step: &str) -> bool {
    let (name_pat, pred) = parse_step_predicate(step);
    let XmlNode::Element { name, .. } = node else {
        return false;
    };
    if name_pat != "*" && name != name_pat {
        return false;
    }
    if let Some(p) = pred {
        let p_trim = p.trim();
        if p_trim.chars().all(|c| c.is_ascii_digit()) {
            return true; // index predicate handled per sibling list if needed
        }
        for op in ["!=", ">=", "<=", "=", ">", "<"] {
            if let Some((lhs, rhs)) = p_trim.split_once(op) {
                let l = lhs.trim();
                let r = rhs.trim().trim_matches('"').trim_matches('\'');
                let Some(val) = eval_node_rel(node, l) else {
                    return op == "!=";
                };
                return match op {
                    "=" => val == r,
                    "!=" => val != r,
                    ">" => val.parse::<f64>().ok().zip(r.parse::<f64>().ok()).is_some_and(|(a, b)| a > b),
                    ">=" => val.parse::<f64>().ok().zip(r.parse::<f64>().ok()).is_some_and(|(a, b)| a >= b),
                    "<" => val.parse::<f64>().ok().zip(r.parse::<f64>().ok()).is_some_and(|(a, b)| a < b),
                    "<=" => val.parse::<f64>().ok().zip(r.parse::<f64>().ok()).is_some_and(|(a, b)| a <= b),
                    _ => false,
                };
            }
        }
    }
    true
}

fn step_nth(step: &str) -> Option<usize> {
    let (_, pred) = parse_step_predicate(step);
    pred.and_then(|p| p.trim().parse::<usize>().ok())
}

fn modify_delete_walk(
    node: &mut XmlNode,
    steps: &[(bool, String)],
    idx: usize,
    outer_nth: Option<usize>,
    seen: &mut usize,
) {
    if idx >= steps.len() {
        return;
    }
    if idx == 0 && node_matches_step(node, &steps[0].1) {
        if steps.len() == 1 {
            return;
        }
        modify_delete_children(node, steps, 1, outer_nth, seen);
        return;
    }
    if steps[idx].0 {
        modify_delete_children(node, steps, idx, outer_nth, seen);
    }
}

fn modify_delete_children(
    parent: &mut XmlNode,
    steps: &[(bool, String)],
    idx: usize,
    outer_nth: Option<usize>,
    seen: &mut usize,
) {
    let XmlNode::Element { attrs, children, .. } = parent else {
        return;
    };
    let step = &steps[idx].1;
    let is_last = idx + 1 == steps.len();
    if is_last && let Some(attr_name) = step.strip_prefix('@') {
        attrs.retain(|(k, _)| k != attr_name);
        return;
    }
    if is_last && step == "text()" {
        children.retain(|c| !matches!(c, XmlNode::Text(_)));
        return;
    }
    let local_nth = step_nth(step);
    let mut sibling_pos = 0usize;
    let mut keep = Vec::with_capacity(children.len());
    for mut ch in children.drain(..) {
        if node_matches_step(&ch, step) {
            sibling_pos += 1;
            let pass_local = local_nth.is_none_or(|n| sibling_pos == n);
            if pass_local {
                if is_last {
                    *seen += 1;
                    if outer_nth.is_some_and(|n| *seen != n) {
                        keep.push(ch);
                    }
                    continue;
                }
                modify_delete_children(&mut ch, steps, idx + 1, outer_nth, seen);
            }
        } else if steps[idx].0 {
            modify_delete_children(&mut ch, steps, idx, outer_nth, seen);
        }
        keep.push(ch);
    }
    *children = keep;
}

fn modify_replace_walk(
    node: &mut XmlNode,
    steps: &[(bool, String)],
    idx: usize,
    outer_nth: Option<usize>,
    seen: &mut usize,
    new_val: &str,
) {
    if idx >= steps.len() {
        return;
    }
    let step = &steps[idx].1;
    if idx + 1 < steps.len()
        && steps[idx + 1].1 == "text()"
        && node_matches_step(node, step)
        && let XmlNode::Element { children, .. } = node
    {
        *seen += 1;
        if outer_nth.is_none_or(|n| *seen == n) {
            *children = vec![XmlNode::Text(new_val.to_string())];
            return;
        }
    }
    if idx == 0 && node_matches_step(node, step) {
        if idx + 1 == steps.len() {
            *seen += 1;
            if outer_nth.is_none_or(|n| *seen == n)
                && let XmlNode::Element { children, .. } = node
            {
                *children = vec![XmlNode::Text(new_val.to_string())];
            }
            return;
        }
        if let XmlNode::Element { attrs, children, .. } = node {
            let next_step = &steps[idx + 1].1;
            if let Some(attr_name) = next_step.strip_prefix('@')
                && idx + 2 == steps.len()
            {
                *seen += 1;
                if outer_nth.is_none_or(|n| *seen == n) {
                    if let Some((_, v)) = attrs.iter_mut().find(|(k, _)| k == attr_name) {
                        *v = new_val.to_string();
                    } else {
                        attrs.push((attr_name.to_string(), new_val.to_string()));
                    }
                }
                return;
            }
            let local_nth = step_nth(next_step);
            let mut sib = 0usize;
            for ch in children.iter_mut() {
                if node_matches_step(ch, next_step) {
                    sib += 1;
                    if local_nth.is_none_or(|n| sib == n) {
                        modify_replace_walk(ch, steps, idx + 1, outer_nth, seen, new_val);
                    }
                } else if steps[idx + 1].0 {
                    modify_replace_walk(ch, steps, idx + 1, outer_nth, seen, new_val);
                }
            }
        }
    } else if steps[idx].0
        && let XmlNode::Element { children, .. } = node
    {
        for ch in children.iter_mut() {
            modify_replace_walk(ch, steps, idx, outer_nth, seen, new_val);
        }
    }
}

fn modify_insert_walk(
    node: &mut XmlNode,
    steps: &[(bool, String)],
    idx: usize,
    outer_nth: Option<usize>,
    seen: &mut usize,
    mode: InsertMode,
    new_node: &XmlNode,
) {
    if idx >= steps.len() {
        return;
    }
    let step = &steps[idx].1;
    if idx == 0 && node_matches_step(node, step) {
        if idx + 1 == steps.len() {
            *seen += 1;
            if outer_nth.is_none_or(|n| *seen == n)
                && let XmlNode::Element { children, .. } = node
            {
                match mode {
                    InsertMode::FirstInto => children.insert(0, new_node.clone()),
                    InsertMode::LastInto => children.push(new_node.clone()),
                    InsertMode::Before | InsertMode::After => children.push(new_node.clone()),
                }
            }
            return;
        }
        if matches!(mode, InsertMode::Before | InsertMode::After)
            && idx + 2 == steps.len()
            && let XmlNode::Element { children, .. } = node
        {
            let target_step = &steps[idx + 1].1;
            let local_nth = step_nth(target_step);
            let mut sib = 0usize;
            let mut out_children = Vec::with_capacity(children.len() + 1);
            for ch in children.drain(..) {
                let matches_t = node_matches_step(&ch, target_step);
                if matches_t {
                    sib += 1;
                }
                if matches_t && local_nth.is_none_or(|n| sib == n) {
                    *seen += 1;
                    if outer_nth.is_none_or(|n| *seen == n) {
                        if mode == InsertMode::Before {
                            out_children.push(new_node.clone());
                            out_children.push(ch);
                        } else {
                            out_children.push(ch);
                            out_children.push(new_node.clone());
                        }
                        continue;
                    }
                }
                out_children.push(ch);
            }
            *children = out_children;
            return;
        }
        if let XmlNode::Element { children, .. } = node {
            let next_step = &steps[idx + 1].1;
            let local_nth = step_nth(next_step);
            let mut sib = 0usize;
            for ch in children.iter_mut() {
                if node_matches_step(ch, next_step) {
                    sib += 1;
                    if local_nth.is_none_or(|n| sib == n) {
                        modify_insert_walk(ch, steps, idx + 1, outer_nth, seen, mode, new_node);
                    }
                } else if steps[idx + 1].0 {
                    modify_insert_walk(ch, steps, idx + 1, outer_nth, seen, mode, new_node);
                }
            }
        }
    }
}
