//! The part of XQuery that the methods of the xml type and OPENXML use.
use super::tree::{Scope, XML_URI, split_name, uri_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Axis { Child, Descendant, DescendantOrSelf, Parent, Ancestor, AncestorOrSelf, SelfNode, Attribute, Following, Preceding }

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Test {
    Node,
    Text,
    Comment,
    Instruction(Option<String>),
    /// The namespace and the name, where None stands for `*`.
    Name(Option<String>, Option<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Step {
    pub axis: Axis,
    pub test: Test,
    pub predicates: Vec<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op { Eq, Ne, Lt, Le, Gt, Ge, Add, Subtract, Multiply, Divide, Modulo }

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Clause {
    For(String, Option<String>, Expr),
    Let(String, Expr),
    Where(Expr),
    /// The keys, with true for descending.
    Order(Vec<(Expr, bool)>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Start { Root, Context, Expr(Box<Expr>) }

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Expr {
    String(String),
    Number(f64),
    Variable(String),
    Sequence(Vec<Expr>),
    Or(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    /// `true` for the operators of one value, such as `eq`.
    Compare(Op, bool, Box<Expr>, Box<Expr>),
    Arithmetic(Op, Box<Expr>, Box<Expr>),
    Negate(Box<Expr>),
    Union(Box<Expr>, Box<Expr>),
    Path(Start, Vec<Step>),
    Filter(Box<Expr>, Vec<Expr>),
    Call(String, Vec<Expr>),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    Flwor(Vec<Clause>, Box<Expr>),
    /// `every` is true, `some` is false.
    Quantified(bool, String, Box<Expr>, Box<Expr>),
    Element { name: (String, String, String), namespaces: Scope, attributes: Vec<((String, String, String), Vec<Expr>)>, content: Vec<Expr> },
    /// Text inside a constructor.
    Text(String),
    Attribute(String, Box<Expr>),
    ComputedText(Box<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place { First, Last, Before, After }

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Change {
    Insert(Expr, Place, Expr),
    Delete(Expr),
    Replace(Expr, Expr),
}

const MAX_NESTING: usize = 64;

pub(crate) struct Parser<'a> {
    text: &'a str,
    at: usize,
    pub scope: Scope,
    default_element: String,
    /// The names of OPENXML ignore the default namespace.
    nesting: usize,
}

fn is_name_start(c: char) -> bool { c.is_alphabetic() || c == '_' }

fn is_name_char(c: char) -> bool { c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '\u{b7}') }

/// The error for a query that PocketTSQL cannot run. It must not look like an
/// empty answer.
pub(crate) fn unsupported(what: &str) -> String {
    format!("TSQL_ERR_40510_16_1:The XQuery syntax '{what}' is not supported by PocketTSQL.")
}

type Parsed<T> = Result<T, String>;

impl<'a> Parser<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text, at: 0, scope: Scope::new(), default_element: String::new(), nesting: 0 }
    }

    pub fn query(text: &'a str) -> Parsed<Expr> {
        let mut parser = Self::new(text);
        parser.prolog()?;
        let expr = parser.sequence()?;
        parser.end()?;
        Ok(expr)
    }

    pub fn change(text: &'a str) -> Parsed<Change> {
        let mut parser = Self::new(text);
        parser.prolog()?;
        let change = if parser.word("delete") {
            Change::Delete(parser.sequence()?)
        } else if parser.words(&["replace", "value", "of"]) {
            let target = parser.single()?;
            if !parser.word("with") {
                return Err(parser.syntax());
            }
            Change::Replace(target, parser.single()?)
        } else if parser.word("insert") {
            let content = parser.single()?;
            let place = if parser.words(&["as", "first", "into"]) {
                Place::First
            } else if parser.words(&["as", "last", "into"]) || parser.word("into") {
                Place::Last
            } else if parser.word("before") {
                Place::Before
            } else if parser.word("after") {
                Place::After
            } else {
                return Err(parser.syntax());
            };
            Change::Insert(content, place, parser.single()?)
        } else {
            return Err(parser.syntax());
        };
        parser.end()?;
        Ok(change)
    }

    fn rest(&self) -> &'a str { &self.text[self.at..] }

    fn peek(&self) -> Option<char> { self.rest().chars().next() }

    fn syntax(&self) -> String {
        let rest = self.rest().trim();
        let near: String = if rest.is_empty() { "<eof>".into() } else { rest.chars().take(20).collect() };
        format!("TSQL_ERR_2370_16_1:XQuery: No more tokens expected at the end of the XQuery expression. Found '{near}'.")
    }

    fn end(&mut self) -> Parsed<()> {
        self.space();
        if self.rest().is_empty() { Ok(()) } else { Err(self.syntax()) }
    }

    fn space(&mut self) {
        loop {
            self.at = self.text.len() - self.rest().trim_start().len();
            if !self.rest().starts_with("(:") {
                return;
            }
            self.at += self.rest().find(":)").map_or(self.rest().len(), |end| end + 2);
        }
    }

    fn eat(&mut self, token: &str) -> bool {
        self.space();
        let found = self.rest().starts_with(token);
        if found { self.at += token.len(); }
        found
    }

    fn expect(&mut self, token: &str) -> Parsed<()> { if self.eat(token) { Ok(()) } else { Err(self.syntax()) } }

    /// A keyword that no name character follows.
    fn word(&mut self, word: &str) -> bool {
        self.space();
        let found = self.rest().strip_prefix(word).is_some_and(|rest| !rest.starts_with(|c| is_name_char(c) || c == ':'));
        if found { self.at += word.len(); }
        found
    }

    fn words(&mut self, words: &[&str]) -> bool {
        let start = self.at;
        let found = words.iter().all(|word| self.word(word));
        if !found { self.at = start; }
        found
    }

    fn name(&mut self) -> Option<&'a str> {
        let rest = self.rest();
        if !rest.starts_with(is_name_start) {
            return None;
        }
        let mut end = rest.find(|c| !is_name_char(c)).unwrap_or(rest.len());
        if let Some(local) = rest[end..].strip_prefix(':').filter(|local| local.starts_with(is_name_start)) {
            end += 1 + local.find(|c| !is_name_char(c)).unwrap_or(local.len());
        }
        self.at += end;
        Some(&rest[..end])
    }

    fn literal(&mut self) -> Parsed<String> {
        self.space();
        let quote = self.peek().filter(|c| matches!(c, '"' | '\'')).ok_or_else(|| self.syntax())?;
        self.at += 1;
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or_else(|| self.syntax())?;
            self.at += c.len_utf8();
            if c == quote {
                if self.peek() != Some(quote) { return Ok(out); }
                self.at += 1;
                out.push(quote);
            } else if c == '&' {
                out.push(self.reference()?);
            } else {
                out.push(c);
            }
        }
    }

    fn reference(&mut self) -> Parsed<char> {
        let (name, _) = self.rest().split_once(';').ok_or_else(|| self.syntax())?;
        let code = name.strip_prefix("#x").map(|hex| u32::from_str_radix(hex, 16)).or_else(|| name.strip_prefix('#').map(str::parse));
        let c = match name {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => code.and_then(Result::ok).and_then(char::from_u32),
        }.ok_or_else(|| self.syntax())?;
        self.at += name.len() + 1;
        Ok(c)
    }

    fn prolog(&mut self) -> Parsed<()> {
        while self.word("declare") {
            if self.words(&["default", "element", "namespace"]) {
                self.eat("=");
                self.default_element = self.literal()?;
            } else if self.word("namespace") {
                self.space();
                let prefix = self.name().ok_or_else(|| self.syntax())?.to_owned();
                self.expect("=")?;
                let uri = self.literal()?;
                self.scope.push((prefix, uri));
            } else {
                return Err(self.syntax());
            }
            self.expect(";")?;
        }
        Ok(())
    }

    fn uri(&self, prefix: &str) -> Parsed<String> {
        uri_of(&self.scope, prefix).map(str::to_owned).or_else(|| match prefix {
            "xs" => Some("http://www.w3.org/2001/XMLSchema".into()),
            "xsi" => Some("http://www.w3.org/2001/XMLSchema-instance".into()),
            "fn" => Some("http://www.w3.org/2004/07/xpath-functions".into()),
            _ => None,
        }).ok_or_else(|| format!("TSQL_ERR_2229_16_1:The name \"{prefix}\" does not denote a namespace."))
    }

    fn sequence(&mut self) -> Parsed<Expr> {
        let first = self.single()?;
        if !self.eat(",") {
            return Ok(first);
        }
        let mut all = vec![first];
        loop {
            all.push(self.single()?);
            if !self.eat(",") { return Ok(Expr::Sequence(all)); }
        }
    }

    fn variable(&mut self) -> Parsed<String> {
        self.expect("$")?;
        self.name().map(str::to_owned).ok_or_else(|| self.syntax())
    }

    fn followed_by_variable(&mut self, word: &str) -> bool {
        let start = self.at;
        let found = self.word(word) && self.eat("$");
        self.at = start;
        found && self.word(word)
    }

    fn single(&mut self) -> Parsed<Expr> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            return Err(unsupported("too many levels"));
        }
        let expr = self.single_inner();
        self.nesting -= 1;
        expr
    }

    fn single_inner(&mut self) -> Parsed<Expr> {
        let mut clauses = Vec::new();
        loop {
            if self.followed_by_variable("for") {
                loop {
                    let name = self.variable()?;
                    let position = if self.word("at") { Some(self.variable()?) } else { None };
                    if !self.word("in") { return Err(self.syntax()); }
                    clauses.push(Clause::For(name, position, self.single()?));
                    if !self.eat(",") { break; }
                }
            } else if self.followed_by_variable("let") {
                loop {
                    let name = self.variable()?;
                    self.expect(":=")?;
                    clauses.push(Clause::Let(name, self.single()?));
                    if !self.eat(",") { break; }
                }
            } else if !clauses.is_empty() && self.word("where") {
                clauses.push(Clause::Where(self.single()?));
            } else if !clauses.is_empty() && self.words(&["order", "by"]) {
                let mut keys = Vec::new();
                loop {
                    let key = self.single()?;
                    let descending = self.word("descending");
                    if !descending { self.word("ascending"); }
                    keys.push((key, descending));
                    if !self.eat(",") { break; }
                }
                clauses.push(Clause::Order(keys));
            } else {
                break;
            }
        }
        if !clauses.is_empty() {
            return if self.word("return") { Ok(Expr::Flwor(clauses, Box::new(self.single()?))) } else { Err(self.syntax()) };
        }
        for (word, every) in [("some", false), ("every", true)] {
            if self.followed_by_variable(word) {
                let name = self.variable()?;
                if !self.word("in") { return Err(self.syntax()); }
                let source = self.single()?;
                if !self.word("satisfies") { return Err(self.syntax()); }
                return Ok(Expr::Quantified(every, name, Box::new(source), Box::new(self.single()?)));
            }
        }
        let start = self.at;
        if self.word("if") {
            if self.eat("(") {
                let condition = self.sequence()?;
                self.expect(")")?;
                if !self.word("then") { return Err(self.syntax()); }
                let yes = self.single()?;
                if !self.word("else") { return Err(self.syntax()); }
                return Ok(Expr::If(Box::new(condition), Box::new(yes), Box::new(self.single()?)));
            }
            self.at = start;
        }
        self.or()
    }

    fn or(&mut self) -> Parsed<Expr> {
        let mut left = self.and()?;
        while self.word("or") { left = Expr::Or(Box::new(left), Box::new(self.and()?)); }
        Ok(left)
    }

    fn and(&mut self) -> Parsed<Expr> {
        let mut left = self.comparison()?;
        while self.word("and") { left = Expr::And(Box::new(left), Box::new(self.comparison()?)); }
        Ok(left)
    }

    fn comparison(&mut self) -> Parsed<Expr> {
        let left = self.additive()?;
        self.space();
        if self.rest().starts_with("<<") || self.rest().starts_with(">>") || self.word("is") {
            return Err(unsupported("order of nodes"));
        }
        let mut found = [("!=", Op::Ne), ("<=", Op::Le), (">=", Op::Ge), ("=", Op::Eq), ("<", Op::Lt), (">", Op::Gt)]
            .into_iter().find(|(token, _)| self.eat(token)).map(|(_, op)| (op, false));
        if found.is_none() {
            found = [("eq", Op::Eq), ("ne", Op::Ne), ("lt", Op::Lt), ("le", Op::Le), ("gt", Op::Gt), ("ge", Op::Ge)]
                .into_iter().find(|(word, _)| self.word(word)).map(|(_, op)| (op, true));
        }
        Ok(match found {
            Some((op, single)) => Expr::Compare(op, single, Box::new(left), Box::new(self.additive()?)),
            None => left,
        })
    }

    fn additive(&mut self) -> Parsed<Expr> {
        let mut left = self.multiplicative()?;
        loop {
            let op = if self.eat("+") { Op::Add } else if self.eat("-") { Op::Subtract } else { return Ok(left) };
            left = Expr::Arithmetic(op, Box::new(left), Box::new(self.multiplicative()?));
        }
    }

    fn multiplicative(&mut self) -> Parsed<Expr> {
        let mut left = self.unary()?;
        loop {
            let op = if self.eat("*") { Op::Multiply } else if self.word("div") { Op::Divide } else if self.word("mod") { Op::Modulo } else { return Ok(left) };
            left = Expr::Arithmetic(op, Box::new(left), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Parsed<Expr> {
        let mut negative = false;
        loop {
            if self.eat("-") { negative = !negative; } else if !self.eat("+") { break; }
        }
        let mut left = self.path()?;
        while self.eat("|") || self.word("union") { left = Expr::Union(Box::new(left), Box::new(self.path()?)); }
        let start = self.at;
        if self.words(&["cast", "as"]) {
            self.space();
            let ty = self.name().ok_or_else(|| self.syntax())?.to_owned();
            self.eat("?");
            left = Expr::Call(ty, vec![left]);
        } else if self.words(&["instance", "of"]) || self.words(&["treat", "as"]) || self.word("intersect") || self.word("except") {
            return Err(unsupported(self.text[start..self.at].trim()));
        }
        Ok(if negative { Expr::Negate(Box::new(left)) } else { left })
    }

    fn path(&mut self) -> Parsed<Expr> {
        self.space();
        let deep = Step { axis: Axis::DescendantOrSelf, test: Test::Node, predicates: Vec::new() };
        let (start, mut steps) = if self.eat("//") {
            (Start::Root, vec![deep.clone(), self.step()?.ok_or_else(|| self.syntax())?])
        } else if self.eat("/") {
            match self.step()? {
                Some(step) => (Start::Root, vec![step]),
                None => return Ok(Expr::Path(Start::Root, Vec::new())),
            }
        } else if let Some(step) = self.step()? {
            (Start::Context, vec![step])
        } else {
            let primary = self.primary()?;
            let predicates = self.predicates()?;
            let primary = if predicates.is_empty() { primary } else { Expr::Filter(Box::new(primary), predicates) };
            self.space();
            if !self.rest().starts_with('/') {
                return Ok(primary);
            }
            (Start::Expr(Box::new(primary)), Vec::new())
        };
        loop {
            if self.eat("//") { steps.push(deep.clone()); } else if !self.eat("/") { return Ok(Expr::Path(start, steps)); }
            steps.push(self.step()?.ok_or_else(|| self.syntax())?);
        }
    }

    fn predicates(&mut self) -> Parsed<Vec<Expr>> {
        let mut out = Vec::new();
        while self.eat("[") {
            out.push(self.sequence()?);
            self.expect("]")?;
        }
        Ok(out)
    }

    /// A step of a path, or None when another expression starts here.
    fn step(&mut self) -> Parsed<Option<Step>> {
        self.space();
        let start = self.at;
        let (axis, test) = if self.eat("..") {
            (Axis::Parent, Test::Node)
        } else if self.rest().starts_with('.') && !self.rest()[1..].starts_with(|c: char| c.is_ascii_digit()) {
            self.at += 1;
            (Axis::SelfNode, Test::Node)
        } else {
            let mut axis = if self.eat("@") { Axis::Attribute } else { Axis::Child };
            for (name, named) in [
                ("child", Axis::Child), ("descendant-or-self", Axis::DescendantOrSelf), ("descendant", Axis::Descendant),
                ("parent", Axis::Parent), ("ancestor-or-self", Axis::AncestorOrSelf), ("ancestor", Axis::Ancestor),
                ("self", Axis::SelfNode), ("attribute", Axis::Attribute), ("following-sibling", Axis::Following),
                ("preceding-sibling", Axis::Preceding),
            ] {
                if let Some(rest) = self.rest().strip_prefix(name).map(str::trim_start).and_then(|rest| rest.strip_prefix("::")) {
                    axis = named;
                    self.at = self.text.len() - rest.len();
                    self.space();
                    break;
                }
            }
            match self.test(axis)? {
                Some(test) => (axis, test),
                None if self.at == start => return Ok(None),
                None => return Err(self.syntax()),
            }
        };
        Ok(Some(Step { axis, test, predicates: self.predicates()? }))
    }

    fn test(&mut self, axis: Axis) -> Parsed<Option<Test>> {
        let start = self.at;
        if self.rest().starts_with("*:") {
            self.at += 2;
            return self.name().map(|local| Some(Test::Name(None, Some(local.to_owned())))).ok_or_else(|| self.syntax());
        }
        if self.eat("*") {
            return Ok(Some(Test::Name(None, None)));
        }
        let Some(name) = self.name() else { return Ok(None) };
        if self.rest().starts_with(":*") {
            let uri = self.uri(name)?;
            self.at += 2;
            return Ok(Some(Test::Name(Some(uri), None)));
        }
        let after = self.at;
        if self.eat("(") {
            let kind = match name {
                "node" => Test::Node,
                "text" => Test::Text,
                "comment" => Test::Comment,
                "processing-instruction" => {
                    self.space();
                    Test::Instruction(if self.rest().starts_with(')') { None } else { Some(self.literal()?) })
                }
                "element" | "attribute" | "document-node" => return Err(unsupported(name)),
                _ => {
                    self.at = start;
                    return Ok(None);
                }
            };
            self.expect(")")?;
            return Ok(Some(kind));
        }
        // `attribute name {…}` and `text {…}` construct a node.
        if matches!(name, "attribute" | "text" | "element" | "comment") {
            self.space();
            self.name();
            if self.eat("{") {
                self.at = start;
                return Ok(None);
            }
        }
        self.at = after;
        let (prefix, local) = split_name(name);
        let uri = if !prefix.is_empty() {
            self.uri(prefix)?
        } else if axis == Axis::Attribute {
            String::new()
        } else {
            self.default_element.clone()
        };
        Ok(Some(Test::Name(Some(uri), Some(local.to_owned()))))
    }

    fn primary(&mut self) -> Parsed<Expr> {
        self.space();
        match self.peek() {
            Some('"' | '\'') => self.literal().map(Expr::String),
            Some('$') => self.variable().map(Expr::Variable),
            Some('(') => {
                self.at += 1;
                if self.eat(")") { return Ok(Expr::Sequence(Vec::new())); }
                let inner = self.sequence()?;
                self.expect(")")?;
                Ok(Expr::Sequence(vec![inner]))
            }
            Some('<') => self.constructor(),
            Some(c) if c.is_ascii_digit() || c == '.' => {
                let rest = self.rest();
                let mut end = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
                if rest[end..].starts_with(['e', 'E']) {
                    let digits = rest[end + 1..].trim_start_matches(['+', '-']);
                    let start = rest.len() - digits.len();
                    end = start + digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
                }
                let number = rest[..end].parse().map_err(|_| self.syntax())?;
                self.at += end;
                Ok(Expr::Number(number))
            }
            _ => {
                let name = self.name().ok_or_else(|| self.syntax())?;
                if self.eat("(") {
                    let mut arguments = Vec::new();
                    if !self.eat(")") {
                        loop {
                            arguments.push(self.single()?);
                            if !self.eat(",") { break; }
                        }
                        self.expect(")")?;
                    }
                    return Ok(Expr::Call(name.strip_prefix("fn:").unwrap_or(name).to_owned(), arguments));
                }
                self.space();
                let computed = match name {
                    "attribute" => Some(self.name().ok_or_else(|| self.syntax())?.to_owned()),
                    "text" => None,
                    _ => return Err(unsupported(name)),
                };
                self.expect("{")?;
                let value = Box::new(if self.eat("}") { Expr::Sequence(Vec::new()) } else {
                    let value = self.sequence()?;
                    self.expect("}")?;
                    value
                });
                Ok(match computed {
                    Some(name) => Expr::Attribute(name, value),
                    None => Expr::ComputedText(value),
                })
            }
        }
    }

    /// `<a b="{…}">text{…}</a>`
    fn constructor(&mut self) -> Parsed<Expr> {
        for token in ["<!--", "<?", "<![CDATA["] {
            if self.rest().starts_with(token) { return Err(unsupported(token)); }
        }
        self.at += 1;
        let raw = self.name().ok_or_else(|| self.syntax())?;
        let depth = self.scope.len();
        let outer = self.default_element.clone();
        let (mut namespaces, mut attributes) = (Scope::new(), Vec::new());
        loop {
            self.space();
            let Some(name) = self.name() else { break };
            self.expect("=")?;
            self.space();
            let quote = self.peek().filter(|c| matches!(c, '"' | '\'')).ok_or_else(|| self.syntax())?;
            self.at += 1;
            let value = self.parts(Some(quote))?;
            self.at += 1;
            let (prefix, local) = split_name(name);
            if prefix == "xmlns" || name == "xmlns" {
                let uri = match value.first() {
                    None => String::new(),
                    Some(Expr::Text(uri)) if value.len() == 1 => uri.clone(),
                    Some(_) => return Err(self.syntax()),
                };
                if prefix.is_empty() { self.default_element.clone_from(&uri); }
                let prefix = if prefix.is_empty() { "" } else { local };
                self.scope.push((prefix.to_owned(), uri.clone()));
                namespaces.push((prefix.to_owned(), uri));
            } else {
                attributes.push((prefix.to_owned(), local.to_owned(), value));
            }
        }
        let resolve = |parser: &Self, prefix: &str| if prefix == "xml" { Ok(XML_URI.to_owned()) } else { parser.uri(prefix) };
        let attributes = attributes.into_iter().map(|(prefix, local, value)| {
            let uri = if prefix.is_empty() { String::new() } else { resolve(self, &prefix)? };
            Ok(((prefix, local, uri), value))
        }).collect::<Parsed<Vec<_>>>()?;
        let (prefix, local) = split_name(raw);
        let uri = if prefix.is_empty() { self.default_element.clone() } else { resolve(self, prefix)? };
        let content = if self.eat("/>") {
            Vec::new()
        } else {
            self.expect(">")?;
            let content = self.parts(None)?;
            self.expect("</")?;
            if self.name() != Some(raw) { return Err(self.syntax()); }
            self.expect(">")?;
            content
        };
        self.scope.truncate(depth);
        self.default_element = outer;
        Ok(Expr::Element { name: (prefix.to_owned(), local.to_owned(), uri), namespaces, attributes, content })
    }

    /// Text and enclosed expressions, up to the quote or the end tag.
    fn parts(&mut self, quote: Option<char>) -> Parsed<Vec<Expr>> {
        let (mut out, mut text) = (Vec::new(), String::new());
        // White space alone between tags has no meaning, but a reference has.
        let mut marked = quote.is_some();
        loop {
            let rest = self.rest();
            let c = self.peek().ok_or_else(|| self.syntax())?;
            let done = match quote {
                Some(quote) => c == quote,
                None => rest.starts_with("</"),
            };
            let nested = c == '{' && !rest.starts_with("{{") || quote.is_none() && c == '<';
            if done || nested {
                if !text.is_empty() && (marked || !text.trim().is_empty()) {
                    out.push(Expr::Text(std::mem::take(&mut text)));
                }
                text.clear();
                marked = quote.is_some();
            }
            if done { return Ok(out); }
            if nested && c == '{' {
                self.at += 1;
                out.push(self.sequence()?);
                self.expect("}")?;
            } else if nested {
                self.nesting += 1;
                if self.nesting > MAX_NESTING { return Err(unsupported("too many levels")); }
                out.push(self.constructor()?);
                self.nesting -= 1;
            } else {
                self.at += c.len_utf8();
                match c {
                    '{' | '}' if self.peek() == Some(c) => {
                        self.at += 1;
                        text.push(c);
                    }
                    '{' | '}' => return Err(self.syntax()),
                    '&' => {
                        text.push(self.reference()?);
                        marked = true;
                    }
                    c => text.push(c),
                }
            }
        }
    }
}

/// Whether the expression can have more than one item, as far as its text
/// says. The server refuses such an expression where it needs one value.
pub(crate) fn can_be_many(expr: &Expr) -> bool {
    let one = |predicates: &[Expr]| predicates.iter().any(|p| matches!(p, Expr::Number(_)) || matches!(p, Expr::Call(name, _) if name == "last"));
    match expr {
        Expr::Sequence(items) => items.len() > 1 || items.first().is_some_and(can_be_many),
        Expr::Path(start, steps) => {
            let mut many = matches!(start, Start::Expr(expr) if can_be_many(expr));
            for step in steps {
                many |= match (step.axis, &step.test) {
                    (Axis::Parent | Axis::SelfNode, _) | (Axis::Attribute, Test::Name(Some(_), Some(_))) => false,
                    (Axis::DescendantOrSelf | Axis::Descendant, _) => true,
                    _ => !one(&step.predicates),
                };
            }
            many
        }
        Expr::Filter(inner, predicates) => !one(predicates) && can_be_many(inner),
        Expr::Union(..) => true,
        Expr::Flwor(clauses, result) => can_be_many(result) || clauses.iter().any(|c| matches!(c, Clause::For(_, _, source) if can_be_many(source))),
        Expr::If(_, yes, no) => can_be_many(yes) || can_be_many(no),
        Expr::Call(name, arguments) => matches!(name.as_str(), "data" | "distinct-values") && arguments.first().is_some_and(can_be_many),
        _ => false,
    }
}
