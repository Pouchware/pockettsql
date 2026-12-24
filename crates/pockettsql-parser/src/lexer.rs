use logos::Logos;
use pockettsql_types::SqlError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub line: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    pub lexeme: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Ident(String),
    BracketIdent(String),
    QuotedIdent(String),
    Var(String),
    SysVar(String),
    TempTable(String),
    GlobalTempTable(String),
    DollarIdent(String),
    StringLit { value: String, is_unicode: bool },
    HexLit(Vec<u8>),
    IntLit(String),
    /// Includes the currency symbol.
    MoneyLit(String),
    FloatLit(String),
    // Punctuation & Operators
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Neq,      // <> or !=
    Lt,
    Le,
    Gt,
    Ge,
    BangLt,
    BangGt,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    AmpEq,
    PipeEq,
    CaretEq,
    Amp,
    Pipe,
    PipePipe,
    Caret,
    Tilde,
    Colon,
    ColonColon,
    LBrace,
    RBrace,
}

#[derive(Logos, Debug, PartialEq)]
#[logos(skip r"[ \t\r\n\u{00A0}\u{200B}\u{FEFF}]+")]
#[logos(skip(r"--[^\r\n]*", allow_greedy = true))]
enum RawToken {
    #[regex(r"/\*", skip_block_comment)]
    BlockComment,

    #[regex(r"[Nn]'", lex_single_quoted)]
    NString,

    #[token("'", lex_single_quoted)]
    String,

    #[token("[", lex_bracket_ident)]
    BracketIdent,

    #[token("\"", lex_double_quoted)]
    QuotedIdent,

    #[regex(r"@@[\p{L}_][\p{L}0-9_]*")]
    SysVar,

    #[regex(r"@[\p{L}_0-9][\p{L}0-9_]*")]
    Var,

    #[regex(r"##[\p{L}0-9_$#]*")]
    GlobalTemp,

    #[regex(r"#([\p{L}0-9_$][\p{L}0-9_$#]*)?")]
    Temp,

    #[regex(r"\$[\p{L}_][\p{L}0-9_$]*")]
    DollarIdent,

    #[regex(r"[$¢£¤¥\u{09F2}\u{09F3}\u{0E3F}\u{17DB}\u{20A0}-\u{20B1}\u{FDFC}\u{FE69}\u{FF04}\u{FFE0}\u{FFE1}\u{FFE5}\u{FFE6}]( *[+-]?([0-9]+(\.[0-9]*)?|\.[0-9]+))?")]
    CurrencyLit,

    #[regex(r"0[xX]", lex_hex)]
    Hex,

    #[regex(r"[0-9]+\.[0-9]+([eE][+-]?[0-9]*)?")]
    #[regex(r"[0-9]+\.([eE][+-]?[0-9]*)?")]
    #[regex(r"[0-9]+[eE][+-]?[0-9]*")]
    #[regex(r"\.[0-9]+([eE][+-]?[0-9]*)?")]
    Float,

    #[regex(r"[0-9]+")]
    Int,

    #[regex(r"[\p{L}_][\p{L}0-9_$#]*")]
    Ident,

    #[token("{")]
    LBrace,
    #[token("}")]
    RBrace,
    #[token("::")]
    ColonColon,
    #[token(":")]
    Colon,
    // The two characters of a comparison can have blanks between them.
    #[regex(r"<[ \t\r\n]*>")]
    NeqAngle,
    #[regex(r"![ \t\r\n]*=")]
    NeqBang,
    #[regex(r"![ \t\r\n]*<")]
    BangLt,
    #[regex(r"![ \t\r\n]*>")]
    BangGt,
    #[regex(r"<[ \t\r\n]*=")]
    Le,
    #[regex(r">[ \t\r\n]*=")]
    Ge,
    #[token("+=")]
    PlusEq,
    #[token("-=")]
    MinusEq,
    #[token("*=")]
    StarEq,
    #[token("/=")]
    SlashEq,
    #[token("%=")]
    PercentEq,
    #[token("&=")]
    AmpEq,
    #[token("|=")]
    PipeEq,
    #[token("^=")]
    CaretEq,
    #[token("(")]
    LParen,
    #[token(")")]
    RParen,
    #[token(",")]
    Comma,
    #[token(";")]
    Semicolon,
    #[token(".")]
    Dot,
    #[token("*")]
    Star,
    #[token("+")]
    Plus,
    #[token("-")]
    Minus,
    #[token("/")]
    Slash,
    #[token("%")]
    Percent,
    #[token("=")]
    Eq,
    #[token("<")]
    Lt,
    #[token(">")]
    Gt,
    #[token("&")]
    Amp,
    #[token("||")]
    PipePipe,
    #[token("|")]
    Pipe,
    #[token("^")]
    Caret,
    #[token("~")]
    Tilde,
}

/// T-SQL supports nested block comments `/* outer /* inner */ outer */`.
/// A comment without an end is an error that spans the rest of the text.
fn skip_block_comment(lex: &mut logos::Lexer<RawToken>) -> logos::FilterResult<(), ()> {
    let rem = lex.remainder();
    let bytes = rem.as_bytes();
    let mut depth: usize = 1;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                lex.bump(i);
                return logos::FilterResult::Skip;
            }
        } else {
            i += 1;
        }
    }
    lex.bump(bytes.len());
    logos::FilterResult::Error(())
}

/// Scans `'...'`, `N'...'`, `[...]`, or `"..."` iteratively in O(1) stack space so
/// arbitrarily large string/identifier literals never overflow debug stacks.
#[inline]
fn lex_delimited(lex: &mut logos::Lexer<RawToken>, delim: u8) -> bool {
    let bytes = lex.remainder().as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == delim {
            if i + 1 < bytes.len() && bytes[i + 1] == delim {
                i += 2;
                continue;
            }
            lex.bump(i + 1);
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
fn lex_single_quoted(lex: &mut logos::Lexer<RawToken>) -> bool {
    lex_delimited(lex, b'\'')
}

#[inline]
fn lex_bracket_ident(lex: &mut logos::Lexer<RawToken>) -> bool {
    lex_delimited(lex, b']')
}

#[inline]
fn lex_double_quoted(lex: &mut logos::Lexer<RawToken>) -> bool {
    lex_delimited(lex, b'"')
}

#[inline]
fn lex_hex(lex: &mut logos::Lexer<RawToken>) {
    let bytes = lex.remainder().as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
        i += 1;
    }
    lex.bump(i);
}

pub fn tokenize(input: &str) -> Result<Vec<Token>, SqlError> {
    tokenize_with_options(input, true)
}

pub fn tokenize_with_options(input: &str, quoted_identifier: bool) -> Result<Vec<Token>, SqlError> {
    let mut tokens = Vec::new();
    read_tokens(input, quoted_identifier, &mut tokens)?;
    Ok(tokens)
}

/// The tokens up to the first text that is no token, and its error.
pub(crate) fn tokens_before_error(input: &str, quoted_identifier: bool) -> (Vec<Token>, Option<SqlError>) {
    let mut tokens = Vec::new();
    let error = read_tokens(input, quoted_identifier, &mut tokens).err();
    (tokens, error)
}

fn read_tokens(input: &str, quoted_identifier: bool, tokens: &mut Vec<Token>) -> Result<(), SqlError> {
    let line_starts = compute_line_starts(input);
    let mut lexer = RawToken::lexer(input);

    while let Some(res) = lexer.next() {
        let range = lexer.span();
        let line = line_for_offset(&line_starts, range.start);
        let slice = lexer.slice();
        let span = Span {
            start: range.start,
            end: range.end,
            line,
        };

        let tok = match res {
            Ok(raw) => match raw {
                RawToken::BlockComment => continue,
                RawToken::NString => {
                    let inner = &slice[2..slice.len() - 1];
                    TokenKind::StringLit {
                        value: inner.replace("''", "'"),
                        is_unicode: true,
                    }
                }
                RawToken::String => {
                    let inner = &slice[1..slice.len() - 1];
                    TokenKind::StringLit {
                        value: inner.replace("''", "'"),
                        is_unicode: false,
                    }
                }
                RawToken::BracketIdent => {
                    let inner = &slice[1..slice.len() - 1];
                    TokenKind::BracketIdent(inner.replace("]]", "]"))
                }
                RawToken::QuotedIdent => {
                    let inner = &slice[1..slice.len() - 1];
                    let val = inner.replace("\"\"", "\"");
                    if quoted_identifier {
                        TokenKind::QuotedIdent(val)
                    } else {
                        TokenKind::StringLit {
                            value: val,
                            is_unicode: false,
                        }
                    }
                }
                RawToken::SysVar if is_system_function(&slice[2..]) => TokenKind::SysVar(slice[2..].to_string()),
                // Any other name with `@@` is a local variable.
                RawToken::SysVar => TokenKind::Var(slice[1..].to_string()),
                RawToken::Var => TokenKind::Var(slice[1..].to_string()),
                RawToken::GlobalTemp => TokenKind::GlobalTempTable(slice.to_string()),
                RawToken::Temp => TokenKind::TempTable(slice.to_string()),
                RawToken::DollarIdent => TokenKind::DollarIdent(slice.to_string()),
                RawToken::CurrencyLit => {
                    TokenKind::MoneyLit(slice.to_string())
                }
                RawToken::Hex => {
                    let hex = &slice[2..];
                    let bytes = decode_hex(hex, line)?;
                    TokenKind::HexLit(bytes)
                }
                RawToken::Float => {
                    let mut s = slice.replace(".e", ".0e").replace(".E", ".0E");
                    if s.ends_with(['e', 'E', '+', '-']) {
                        s.push('0');
                    }
                    // `0.` has one digit after the point, and `1.` has none.
                    if s.ends_with('.') && s.bytes().all(|b| matches!(b, b'0' | b'.')) {
                        s.push('0');
                    }
                    TokenKind::FloatLit(s)
                }
                RawToken::Int => TokenKind::IntLit(slice.to_string()),
                RawToken::Ident => TokenKind::Ident(slice.to_string()),
                RawToken::LBrace => TokenKind::LBrace,
                RawToken::RBrace => TokenKind::RBrace,
                RawToken::ColonColon => TokenKind::ColonColon,
                RawToken::Colon => TokenKind::Colon,
                RawToken::NeqAngle | RawToken::NeqBang => TokenKind::Neq,
                RawToken::Le => TokenKind::Le,
                RawToken::Ge => TokenKind::Ge,
                RawToken::BangLt => TokenKind::BangLt,
                RawToken::BangGt => TokenKind::BangGt,
                RawToken::PlusEq => TokenKind::PlusEq,
                RawToken::MinusEq => TokenKind::MinusEq,
                RawToken::StarEq => TokenKind::StarEq,
                RawToken::SlashEq => TokenKind::SlashEq,
                RawToken::PercentEq => TokenKind::PercentEq,
                RawToken::AmpEq => TokenKind::AmpEq,
                RawToken::PipeEq => TokenKind::PipeEq,
                RawToken::CaretEq => TokenKind::CaretEq,
                RawToken::LParen => TokenKind::LParen,
                RawToken::RParen => TokenKind::RParen,
                RawToken::Comma => TokenKind::Comma,
                RawToken::Semicolon => TokenKind::Semicolon,
                RawToken::Dot => TokenKind::Dot,
                RawToken::Star => TokenKind::Star,
                RawToken::Plus => TokenKind::Plus,
                RawToken::Minus => TokenKind::Minus,
                RawToken::Slash => TokenKind::Slash,
                RawToken::Percent => TokenKind::Percent,
                RawToken::Eq => TokenKind::Eq,
                RawToken::Lt => TokenKind::Lt,
                RawToken::Gt => TokenKind::Gt,
                RawToken::Amp => TokenKind::Amp,
                RawToken::PipePipe => TokenKind::PipePipe,
                RawToken::Pipe => TokenKind::Pipe,
                RawToken::Caret => TokenKind::Caret,
                RawToken::Tilde => TokenKind::Tilde,
            },
            Err(()) if slice.starts_with("/*") => {
                return Err(SqlError::syntax("Missing end comment mark '*/'.", line_for_offset(&line_starts, input.len())).with_number(113));
            }
            Err(()) if slice.ends_with(['\'', '"', '[']) =>
                return Err(unclosed_text(&input[range.start..], slice, line, tokens.last().map(|t| &t.kind))),
            Err(()) => {
                return Err(SqlError::syntax(
                    format!("Incorrect syntax near '{slice}'."),
                    line,
                ));
            }
        };

        tokens.push(Token {
            kind: tok,
            span,
            lexeme: slice.to_string(),
        });
    }

    Ok(())
}

/// The error of a text without its closing quotation mark. The parser takes
/// the text as a value, and reports it as well where an operator or a further
/// value could follow.
fn unclosed_text(rest: &str, opening: &str, line: i32, before: Option<&TokenKind>) -> SqlError {
    let text = rest.get(opening.len()..).unwrap_or_default();
    let text = match opening.as_bytes().last() {
        Some(b'[') => text.replace("]]", "]"),
        Some(b'"') => text.replace("\"\"", "\""),
        _ => text.replace("''", "'"),
    };
    let error = SqlError::syntax(format!("Unclosed quotation mark after the character string '{text}'."), line).with_number(105);
    let complete = match before {
        None | Some(TokenKind::Semicolon | TokenKind::StringLit { .. } | TokenKind::IntLit(_) | TokenKind::FloatLit(_)
            | TokenKind::RParen | TokenKind::Var(_) | TokenKind::BracketIdent(_) | TokenKind::QuotedIdent(_)) => true,
        Some(TokenKind::Ident(word)) => !crate::parser::is_reserved_word(word),
        _ => false,
    };
    if complete { error } else {
        error.followed_by(SqlError::syntax(format!("Incorrect syntax near '{}'.", text.chars().take(129).collect::<String>()), line))
    }
}

fn decode_hex(hex: &str, line: i32) -> Result<Vec<u8>, SqlError> {
    if hex.is_empty() {
        return Ok(Vec::new());
    }
    let padded;
    let src = if hex.len() % 2 == 1 {
        padded = format!("0{hex}");
        padded.as_str()
    } else {
        hex
    };
    let mut out = Vec::with_capacity(src.len() / 2);
    let bytes = src.as_bytes();
    for chunk in bytes.as_chunks::<2>().0 {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| SqlError::syntax("Invalid hex literal.", line))?;
        let val = u8::from_str_radix(s, 16)
            .map_err(|_| SqlError::syntax("Invalid hex literal.", line))?;
        out.push(val);
    }
    Ok(out)
}

fn compute_line_starts(input: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in input.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn line_for_offset(line_starts: &[usize], offset: usize) -> i32 {
    match line_starts.binary_search(&offset) {
        Ok(idx) => (idx + 1) as i32,
        Err(idx) => idx as i32,
    }
}

fn is_system_function(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "CONNECTIONS", "CPU_BUSY", "CURSOR_ROWS", "DATEFIRST", "DBTS", "ERROR", "FETCH_STATUS", "IDENTITY", "IDLE",
        "IO_BUSY", "LANGID", "LANGUAGE", "LOCK_TIMEOUT", "MAX_CONNECTIONS", "MAX_PRECISION", "MICROSOFTVERSION",
        "NESTLEVEL", "OPTIONS", "PACK_RECEIVED", "PACK_SENT", "PACKET_ERRORS", "PROCID", "REMSERVER", "ROWCOUNT",
        "SERVERNAME", "SERVICENAME", "SPID", "TEXTSIZE", "TIMETICKS", "TOTAL_ERRORS", "TOTAL_READ", "TOTAL_WRITE",
        "TRANCOUNT", "VERSION",
    ];
    NAMES.iter().any(|known| name.eq_ignore_ascii_case(known))
}
