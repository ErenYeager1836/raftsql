//! Hand-written SQL lexer. Every token carries a byte span so the parser can
//! report `line:col` with a caret, following the conventions of the author's
//! `emberlang` lexer/diagnostics (spans + caret rendering).

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// Bare word (keyword or identifier); original case preserved.
    Word(String),
    /// "double quoted" identifier.
    QuotedIdent(String),
    Int(i64),
    Real(f64),
    Str(String),
    LParen,
    RParen,
    Comma,
    Semi,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Concat,
    Eof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub span: Span,
}

/// Render `msg` with line:col and a caret under `span`.
pub fn render_error(src: &str, span: Span, msg: &str, note: Option<&str>) -> String {
    let start = span.start.min(src.len());
    let before = &src[..start];
    let line_no = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line_end = src[start..].find('\n').map_or(src.len(), |i| start + i);
    let line = &src[line_start..line_end];
    let col = src[line_start..start].chars().count() + 1;
    let width = src[start..span.end.min(line_end).max(start)]
        .chars()
        .count()
        .max(1);
    let mut out = format!("error: {msg}\n --> {line_no}:{col}\n  | {line}\n  | ");
    out.push_str(&" ".repeat(col - 1));
    out.push_str(&"^".repeat(width));
    if let Some(n) = note {
        out.push(' ');
        out.push_str(n);
    }
    out
}

pub fn lex(src: &str) -> Result<Vec<Token>> {
    let b = src.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    let err = |start: usize, end: usize, msg: &str| {
        Error::Parse(render_error(src, Span { start, end }, msg, None))
    };
    while i < b.len() {
        let c = b[i];
        let start = i;
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
                continue;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'(' | b')' | b',' | b';' | b'.' | b'*' | b'+' | b'-' | b'/' | b'%' | b'=' => {
                // '.' followed by digit is a number like .5
                if c == b'.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
                    // fallthrough to number lexing below
                } else {
                    let tok = match c {
                        b'(' => Tok::LParen,
                        b')' => Tok::RParen,
                        b',' => Tok::Comma,
                        b';' => Tok::Semi,
                        b'.' => Tok::Dot,
                        b'*' => Tok::Star,
                        b'+' => Tok::Plus,
                        b'-' => Tok::Minus,
                        b'/' => Tok::Slash,
                        b'%' => Tok::Percent,
                        _ => {
                            if b.get(i + 1) == Some(&b'=') {
                                i += 1; // '==' accepted like SQLite
                            }
                            Tok::Eq
                        }
                    };
                    i += 1;
                    out.push(Token {
                        tok,
                        span: Span { start, end: i },
                    });
                    continue;
                }
            }
            b'<' => {
                let (tok, n) = match b.get(i + 1) {
                    Some(b'=') => (Tok::Le, 2),
                    Some(b'>') => (Tok::Ne, 2),
                    _ => (Tok::Lt, 1),
                };
                i += n;
                out.push(Token {
                    tok,
                    span: Span { start, end: i },
                });
                continue;
            }
            b'>' => {
                let (tok, n) = if b.get(i + 1) == Some(&b'=') {
                    (Tok::Ge, 2)
                } else {
                    (Tok::Gt, 1)
                };
                i += n;
                out.push(Token {
                    tok,
                    span: Span { start, end: i },
                });
                continue;
            }
            b'!' => {
                if b.get(i + 1) == Some(&b'=') {
                    i += 2;
                    out.push(Token {
                        tok: Tok::Ne,
                        span: Span { start, end: i },
                    });
                    continue;
                }
                return Err(err(i, i + 1, "unexpected character '!'"));
            }
            b'|' => {
                if b.get(i + 1) == Some(&b'|') {
                    i += 2;
                    out.push(Token {
                        tok: Tok::Concat,
                        span: Span { start, end: i },
                    });
                    continue;
                }
                return Err(err(
                    i,
                    i + 1,
                    "unexpected character '|' (did you mean '||'?)",
                ));
            }
            b'\'' => {
                i += 1;
                let mut s = Vec::new();
                loop {
                    match b.get(i) {
                        None => return Err(err(start, b.len(), "unterminated string literal")),
                        Some(b'\'') => {
                            if b.get(i + 1) == Some(&b'\'') {
                                s.push(b'\'');
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        Some(&ch) => {
                            s.push(ch);
                            i += 1;
                        }
                    }
                }
                let s =
                    String::from_utf8(s).map_err(|_| err(start, i, "invalid UTF-8 in string"))?;
                out.push(Token {
                    tok: Tok::Str(s),
                    span: Span { start, end: i },
                });
                continue;
            }
            b'"' => {
                i += 1;
                let s0 = i;
                while i < b.len() && b[i] != b'"' {
                    i += 1;
                }
                if i >= b.len() {
                    return Err(err(start, b.len(), "unterminated quoted identifier"));
                }
                let name = src[s0..i].to_string();
                i += 1;
                out.push(Token {
                    tok: Tok::QuotedIdent(name),
                    span: Span { start, end: i },
                });
                continue;
            }
            _ => {}
        }
        if c.is_ascii_digit() || c == b'.' {
            let mut is_real = false;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i < b.len() && b[i] == b'.' {
                is_real = true;
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                    is_real = true;
                }
            }
            let text = &src[start..i];
            let tok = if is_real {
                Tok::Real(
                    text.parse()
                        .map_err(|_| err(start, i, "invalid real literal"))?,
                )
            } else {
                match text.parse::<i64>() {
                    Ok(v) => Tok::Int(v),
                    Err(_) => return Err(err(start, i, "integer literal out of range")),
                }
            };
            out.push(Token {
                tok,
                span: Span { start, end: i },
            });
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Token {
                tok: Tok::Word(src[start..i].to_string()),
                span: Span { start, end: i },
            });
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        return Err(err(
            i,
            i + ch.len_utf8(),
            &format!("unexpected character '{ch}'"),
        ));
    }
    out.push(Token {
        tok: Tok::Eof,
        span: Span {
            start: src.len(),
            end: src.len(),
        },
    });
    Ok(out)
}
