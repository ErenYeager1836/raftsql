//! Recursive-descent statement parser with a Pratt expression parser.
//! Operator precedence follows SQLite (so differential tests do not trip on
//! parsing differences): OR < AND < NOT < (= != <> IS IN BETWEEN LIKE) <
//! (< <= > >=) < (+ -) < (* / %) < || < unary minus.

use super::ast::*;
use super::lexer::{lex, render_error, Span, Tok, Token};
use crate::error::{Error, Result};
use crate::value::{ArithOp, DataType, Value};

const RESERVED: &[&str] = &[
    "select",
    "from",
    "where",
    "group",
    "by",
    "having",
    "order",
    "limit",
    "offset",
    "join",
    "inner",
    "on",
    "as",
    "and",
    "or",
    "not",
    "is",
    "in",
    "between",
    "like",
    "null",
    "true",
    "false",
    "insert",
    "into",
    "values",
    "update",
    "set",
    "delete",
    "create",
    "drop",
    "table",
    "primary",
    "key",
    "begin",
    "commit",
    "rollback",
    "asc",
    "desc",
    "distinct",
    "if",
    "exists",
    "cross",
    "left",
    "right",
    "outer",
    "full",
    "natural",
    "union",
    "intersect",
    "except",
    "using",
    "case",
    "when",
    "then",
    "else",
    "end",
    "transaction",
    "default",
    "unique",
    "references",
    "check",
    "foreign",
    "index",
    "view",
    "alter",
    "with",
    "all",
    "any",
];

pub fn parse(src: &str) -> Result<Vec<Stmt>> {
    let toks = lex(src)?;
    let mut p = Parser { src, toks, pos: 0 };
    let mut out = Vec::new();
    loop {
        while p.eat(&Tok::Semi) {}
        if p.peek() == &Tok::Eof {
            break;
        }
        out.push(p.statement()?);
        if p.peek() != &Tok::Eof && !p.eat(&Tok::Semi) {
            return Err(p.unexpected("end of statement (';')"));
        }
    }
    Ok(out)
}

pub fn parse_one(src: &str) -> Result<Stmt> {
    let mut v = parse(src)?;
    match v.len() {
        1 => Ok(v.remove(0)),
        0 => Err(Error::Parse("error: empty statement".into())),
        _ => Err(Error::Parse("error: expected exactly one statement".into())),
    }
}

struct Parser<'a> {
    src: &'a str,
    toks: Vec<Token>,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.pos + n).min(self.toks.len() - 1)].tok
    }
    fn span(&self) -> Span {
        self.toks[self.pos].span
    }
    fn advance(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == t {
            self.advance();
            true
        } else {
            false
        }
    }
    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Word(w) if w.eq_ignore_ascii_case(kw))
    }
    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Tok::Word(w) if w.eq_ignore_ascii_case(kw))
    }
    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }
    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.unexpected(&kw.to_uppercase()))
        }
    }
    fn expect(&mut self, t: Tok, what: &str) -> Result<()> {
        if self.eat(&t) {
            Ok(())
        } else {
            Err(self.unexpected(what))
        }
    }
    fn describe(&self) -> String {
        match self.peek() {
            Tok::Eof => "end of input".into(),
            Tok::Word(w) => format!("'{w}'"),
            Tok::QuotedIdent(w) => format!("\"{w}\""),
            Tok::Str(_) => "string literal".into(),
            Tok::Int(_) | Tok::Real(_) => "number".into(),
            t => format!("{t:?}"),
        }
    }
    fn err_at(&self, span: Span, msg: &str, note: Option<&str>) -> Error {
        Error::Parse(render_error(self.src, span, msg, note))
    }
    fn unexpected(&self, expected: &str) -> Error {
        self.err_at(
            self.span(),
            &format!("expected {expected}, found {}", self.describe()),
            Some(&format!("expected {expected}")),
        )
    }
    fn unsupported(&self, span: Span, what: &str) -> Error {
        // Rendered as a Parse error with an "unsupported" message so the caret
        // still points at the offending token.
        Error::Parse(render_error(
            self.src,
            span,
            &format!("unsupported SQL: {what}"),
            None,
        ))
    }

    fn ident(&mut self) -> Result<String> {
        match self.peek().clone() {
            Tok::QuotedIdent(s) => {
                self.advance();
                Ok(s.to_lowercase())
            }
            Tok::Word(w) => {
                if RESERVED.contains(&w.to_ascii_lowercase().as_str()) {
                    return Err(self.err_at(
                        self.span(),
                        &format!("'{w}' is a reserved word and cannot be used as a name here"),
                        Some("use \"double quotes\" to quote it"),
                    ));
                }
                self.advance();
                Ok(w.to_lowercase())
            }
            _ => Err(self.unexpected("an identifier")),
        }
    }

    fn statement(&mut self) -> Result<Stmt> {
        let span = self.span();
        let Tok::Word(w) = self.peek().clone() else {
            return Err(self.unexpected("a statement (SELECT, INSERT, ...)"));
        };
        match w.to_ascii_lowercase().as_str() {
            "select" => Ok(Stmt::Select(self.select()?)),
            "insert" => self.insert(),
            "update" => self.update(),
            "delete" => self.delete(),
            "create" => self.create(),
            "drop" => self.drop_table(),
            "begin" => {
                self.advance();
                self.eat_kw("transaction");
                Ok(Stmt::Begin)
            }
            "commit" => {
                self.advance();
                self.eat_kw("transaction");
                Ok(Stmt::Commit)
            }
            "rollback" => {
                self.advance();
                self.eat_kw("transaction");
                Ok(Stmt::Rollback)
            }
            "alter" | "with" | "explain" | "pragma" | "replace" | "truncate" | "savepoint"
            | "release" | "vacuum" | "attach" | "grant" | "analyze" => {
                Err(self.unsupported(span, &format!("statement '{}'", w.to_uppercase())))
            }
            _ => Err(self.unexpected("a statement (SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, BEGIN, COMMIT, ROLLBACK)")),
        }
    }

    fn create(&mut self) -> Result<Stmt> {
        self.expect_kw("create")?;
        if !self.is_kw("table") {
            let sp = self.span();
            return Err(self.unsupported(sp, "only CREATE TABLE is supported"));
        }
        self.advance();
        let mut if_not_exists = false;
        if self.eat_kw("if") {
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
            if_not_exists = true;
        }
        let name = self.ident()?;
        self.expect(Tok::LParen, "'('")?;
        let mut columns: Vec<ColumnDef> = Vec::new();
        let mut table_pk: Option<(String, Span)> = None;
        loop {
            if self.is_kw("primary") {
                self.advance();
                self.expect_kw("key")?;
                self.expect(Tok::LParen, "'('")?;
                let sp = self.span();
                let c = self.ident()?;
                if self.peek() == &Tok::Comma {
                    let sp = self.span();
                    return Err(self.unsupported(sp, "composite PRIMARY KEY"));
                }
                self.expect(Tok::RParen, "')'")?;
                table_pk = Some((c, sp));
            } else {
                let cname = self.ident()?;
                let ty_span = self.span();
                let ty = match self.peek().clone() {
                    Tok::Word(w) => match w.to_ascii_lowercase().as_str() {
                        "integer" | "int" | "bigint" => DataType::Integer,
                        "text" | "varchar" => DataType::Text,
                        "boolean" | "bool" => DataType::Boolean,
                        "real" | "double" | "float" => DataType::Real,
                        _ => {
                            return Err(self.err_at(
                                ty_span,
                                &format!("unsupported column type '{w}'"),
                                Some("supported: INTEGER, TEXT, BOOLEAN, REAL"),
                            ))
                        }
                    },
                    _ => return Err(self.unexpected("a column type")),
                };
                self.advance();
                if self.peek() == &Tok::LParen {
                    // VARCHAR(n): accept and ignore the length
                    self.advance();
                    if !matches!(self.peek(), Tok::Int(_)) {
                        return Err(self.unexpected("a length"));
                    }
                    self.advance();
                    self.expect(Tok::RParen, "')'")?;
                }
                let (mut primary_key, mut not_null) = (false, false);
                loop {
                    if self.is_kw("primary") {
                        self.advance();
                        self.expect_kw("key")?;
                        primary_key = true;
                        not_null = true;
                    } else if self.is_kw("not") {
                        self.advance();
                        self.expect_kw("null")?;
                        not_null = true;
                    } else if self.is_kw("null") {
                        self.advance();
                    } else if self.is_kw("default")
                        || self.is_kw("unique")
                        || self.is_kw("references")
                        || self.is_kw("check")
                    {
                        let sp = self.span();
                        return Err(self.unsupported(
                            sp,
                            "column constraint (only PRIMARY KEY and NOT NULL are supported)",
                        ));
                    } else {
                        break;
                    }
                }
                columns.push(ColumnDef {
                    name: cname,
                    ty,
                    primary_key,
                    not_null,
                });
            }
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(Tok::RParen, "')'")?;
        if let Some((pk, sp)) = table_pk {
            match columns.iter_mut().find(|c| c.name == pk) {
                Some(c) => {
                    c.primary_key = true;
                    c.not_null = true;
                }
                None => {
                    return Err(self.err_at(
                        sp,
                        &format!("PRIMARY KEY column '{pk}' is not defined"),
                        None,
                    ))
                }
            }
        }
        Ok(Stmt::CreateTable {
            name,
            columns,
            if_not_exists,
        })
    }

    fn drop_table(&mut self) -> Result<Stmt> {
        self.expect_kw("drop")?;
        if !self.is_kw("table") {
            let sp = self.span();
            return Err(self.unsupported(sp, "only DROP TABLE is supported"));
        }
        self.advance();
        let mut if_exists = false;
        if self.eat_kw("if") {
            self.expect_kw("exists")?;
            if_exists = true;
        }
        Ok(Stmt::DropTable {
            name: self.ident()?,
            if_exists,
        })
    }

    fn insert(&mut self) -> Result<Stmt> {
        self.expect_kw("insert")?;
        self.expect_kw("into")?;
        let table = self.ident()?;
        let mut columns = None;
        if self.eat(&Tok::LParen) {
            let mut cols = vec![self.ident()?];
            while self.eat(&Tok::Comma) {
                cols.push(self.ident()?);
            }
            self.expect(Tok::RParen, "')'")?;
            columns = Some(cols);
        }
        if self.is_kw("select") {
            let sp = self.span();
            return Err(self.unsupported(sp, "INSERT ... SELECT"));
        }
        self.expect_kw("values")?;
        let mut rows = Vec::new();
        loop {
            self.expect(Tok::LParen, "'('")?;
            let mut row = vec![self.expr()?];
            while self.eat(&Tok::Comma) {
                row.push(self.expr()?);
            }
            self.expect(Tok::RParen, "')'")?;
            rows.push(row);
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        Ok(Stmt::Insert {
            table,
            columns,
            rows,
        })
    }

    fn update(&mut self) -> Result<Stmt> {
        self.expect_kw("update")?;
        let table = self.ident()?;
        self.expect_kw("set")?;
        let mut sets = Vec::new();
        loop {
            let c = self.ident()?;
            self.expect(Tok::Eq, "'='")?;
            sets.push((c, self.expr()?));
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Stmt::Update {
            table,
            sets,
            filter,
        })
    }

    fn delete(&mut self) -> Result<Stmt> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        let table = self.ident()?;
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Stmt::Delete { table, filter })
    }

    fn table_ref(&mut self) -> Result<TableRef> {
        let name = self.ident()?;
        let alias = if self.eat_kw("as") {
            Some(self.ident()?)
        } else if matches!(self.peek(), Tok::QuotedIdent(_))
            || matches!(self.peek(), Tok::Word(w) if !RESERVED.contains(&w.to_ascii_lowercase().as_str()))
        {
            Some(self.ident()?)
        } else {
            None
        };
        Ok(TableRef { name, alias })
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_kw("select")?;
        let distinct = if self.eat_kw("distinct") {
            true
        } else {
            self.eat_kw("all");
            false
        };
        let mut items = Vec::new();
        loop {
            if self.eat(&Tok::Star) {
                items.push(SelectItem::Star);
            } else if matches!(self.peek(), Tok::Word(_) | Tok::QuotedIdent(_))
                && self.peek_at(1) == &Tok::Dot
                && self.peek_at(2) == &Tok::Star
            {
                let q = self.ident()?;
                self.advance();
                self.advance();
                items.push(SelectItem::QualifiedStar(q));
            } else {
                let e = self.expr()?;
                let alias = if self.eat_kw("as") {
                    Some(self.ident()?)
                } else if matches!(self.peek(), Tok::QuotedIdent(_))
                    || matches!(self.peek(), Tok::Word(w) if !RESERVED.contains(&w.to_ascii_lowercase().as_str()))
                {
                    Some(self.ident()?)
                } else {
                    None
                };
                items.push(SelectItem::Expr(e, alias));
            }
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        let mut from = None;
        if self.eat_kw("from") {
            let base = self.table_ref()?;
            let mut joins = Vec::new();
            loop {
                if self.is_kw("inner") || self.is_kw("join") {
                    self.eat_kw("inner");
                    self.expect_kw("join")?;
                    let t = self.table_ref()?;
                    if !self.is_kw("on") {
                        return Err(self.unexpected("ON"));
                    }
                    self.advance();
                    joins.push((t, self.expr()?));
                } else if self.is_kw("left")
                    || self.is_kw("right")
                    || self.is_kw("full")
                    || self.is_kw("outer")
                    || self.is_kw("cross")
                    || self.is_kw("natural")
                {
                    let sp = self.span();
                    return Err(self.unsupported(sp, "only INNER JOIN ... ON is supported"));
                } else if self.peek() == &Tok::Comma {
                    let sp = self.span();
                    return Err(self.unsupported(sp, "comma joins; use INNER JOIN ... ON"));
                } else {
                    break;
                }
            }
            from = Some(FromClause { base, joins });
        }
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_kw("group") {
            self.expect_kw("by")?;
            group_by.push(self.expr()?);
            while self.eat(&Tok::Comma) {
                group_by.push(self.expr()?);
            }
        }
        let having = if self.eat_kw("having") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            loop {
                let e = self.expr()?;
                let desc = if self.eat_kw("desc") {
                    true
                } else {
                    self.eat_kw("asc");
                    false
                };
                if self.is_kw("nulls") {
                    let sp = self.span();
                    return Err(self.unsupported(sp, "NULLS FIRST/LAST"));
                }
                order_by.push((e, desc));
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let (mut limit, mut offset) = (None, None);
        if self.eat_kw("limit") {
            limit = Some(self.expr()?);
            if self.eat_kw("offset") {
                offset = Some(self.expr()?);
            } else if self.eat(&Tok::Comma) {
                let sp = self.span();
                return Err(self.unsupported(sp, "LIMIT a, b; use LIMIT n OFFSET m"));
            }
        }
        if self.is_kw("union") || self.is_kw("intersect") || self.is_kw("except") {
            let sp = self.span();
            return Err(self.unsupported(sp, "compound SELECT (UNION/INTERSECT/EXCEPT)"));
        }
        Ok(Select {
            distinct,
            items,
            from,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    // ---- expressions ----------------------------------------------------

    pub fn expr(&mut self) -> Result<Expr> {
        self.expr_bp(0)
    }

    fn expr_bp(&mut self, min_bp: u8) -> Result<Expr> {
        let mut lhs = self.prefix()?;
        loop {
            let negated_look = self.is_kw("not")
                && (self.is_kw_at(1, "in")
                    || self.is_kw_at(1, "between")
                    || self.is_kw_at(1, "like"));
            // (binding power, kind)
            let bp: u8 = match self.peek() {
                Tok::Word(w) => match w.to_ascii_lowercase().as_str() {
                    "or" => 1,
                    "and" => 2,
                    "is" | "in" | "between" | "like" => 4,
                    "not" if negated_look => 4,
                    _ => break,
                },
                Tok::Eq | Tok::Ne => 4,
                Tok::Lt | Tok::Le | Tok::Gt | Tok::Ge => 5,
                Tok::Plus | Tok::Minus => 6,
                Tok::Star | Tok::Slash | Tok::Percent => 7,
                Tok::Concat => 8,
                _ => break,
            };
            if bp < min_bp {
                break;
            }
            let tok = self.peek().clone();
            match tok {
                Tok::Word(w) => {
                    let w = w.to_ascii_lowercase();
                    match w.as_str() {
                        "or" => {
                            self.advance();
                            let r = self.expr_bp(bp + 1)?;
                            lhs = Expr::Or(Box::new(lhs), Box::new(r));
                        }
                        "and" => {
                            self.advance();
                            let r = self.expr_bp(bp + 1)?;
                            lhs = Expr::And(Box::new(lhs), Box::new(r));
                        }
                        "is" => {
                            self.advance();
                            let neg = self.eat_kw("not");
                            if !self.eat_kw("null") {
                                let sp = self.span();
                                return Err(self.unsupported(sp, "IS only supports [NOT] NULL"));
                            }
                            lhs = Expr::IsNull(Box::new(lhs), neg);
                        }
                        _ => {
                            let neg = self.eat_kw("not");
                            let kw = match self.peek() {
                                Tok::Word(w) => w.to_ascii_lowercase(),
                                _ => unreachable!(),
                            };
                            self.advance();
                            match kw.as_str() {
                                "in" => {
                                    self.expect(Tok::LParen, "'('")?;
                                    if self.is_kw("select") {
                                        let sp = self.span();
                                        return Err(self.unsupported(sp, "subqueries"));
                                    }
                                    let mut list = vec![self.expr()?];
                                    while self.eat(&Tok::Comma) {
                                        list.push(self.expr()?);
                                    }
                                    self.expect(Tok::RParen, "')'")?;
                                    lhs = Expr::InList(Box::new(lhs), list, neg);
                                }
                                "between" => {
                                    let lo = self.expr_bp(bp + 1)?;
                                    self.expect_kw("and")?;
                                    let hi = self.expr_bp(bp + 1)?;
                                    lhs = Expr::Between(
                                        Box::new(lhs),
                                        Box::new(lo),
                                        Box::new(hi),
                                        neg,
                                    );
                                }
                                _ => {
                                    let pat = self.expr_bp(bp + 1)?;
                                    lhs = Expr::Like(Box::new(lhs), Box::new(pat), neg);
                                }
                            }
                        }
                    }
                }
                other => {
                    self.advance();
                    let r = self.expr_bp(bp + 1)?;
                    let (l, r) = (Box::new(lhs), Box::new(r));
                    lhs = match other {
                        Tok::Eq => Expr::Cmp(CmpOp::Eq, l, r),
                        Tok::Ne => Expr::Cmp(CmpOp::Ne, l, r),
                        Tok::Lt => Expr::Cmp(CmpOp::Lt, l, r),
                        Tok::Le => Expr::Cmp(CmpOp::Le, l, r),
                        Tok::Gt => Expr::Cmp(CmpOp::Gt, l, r),
                        Tok::Ge => Expr::Cmp(CmpOp::Ge, l, r),
                        Tok::Plus => Expr::Arith(ArithOp::Add, l, r),
                        Tok::Minus => Expr::Arith(ArithOp::Sub, l, r),
                        Tok::Star => Expr::Arith(ArithOp::Mul, l, r),
                        Tok::Slash => Expr::Arith(ArithOp::Div, l, r),
                        Tok::Percent => Expr::Arith(ArithOp::Rem, l, r),
                        Tok::Concat => Expr::Concat(l, r),
                        _ => unreachable!(),
                    };
                }
            }
        }
        Ok(lhs)
    }

    fn prefix(&mut self) -> Result<Expr> {
        let span = self.span();
        match self.peek().clone() {
            Tok::Int(i) => {
                self.advance();
                Ok(Expr::Lit(Value::Int(i)))
            }
            Tok::Real(r) => {
                self.advance();
                Ok(Expr::Lit(Value::Real(r)))
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Expr::Lit(Value::Text(s)))
            }
            Tok::LParen => {
                self.advance();
                if self.is_kw("select") {
                    return Err(self.unsupported(span, "subqueries"));
                }
                let e = self.expr()?;
                self.expect(Tok::RParen, "')'")?;
                Ok(e)
            }
            Tok::Minus => {
                self.advance();
                let e = self.expr_bp(9)?;
                Ok(match e {
                    Expr::Lit(Value::Int(i)) => match i.checked_neg() {
                        Some(n) => Expr::Lit(Value::Int(n)),
                        None => return Err(self.err_at(span, "integer overflow", None)),
                    },
                    Expr::Lit(Value::Real(r)) => Expr::Lit(Value::Real(-r)),
                    e => Expr::Neg(Box::new(e)),
                })
            }
            Tok::Plus => {
                self.advance();
                self.expr_bp(9)
            }
            Tok::Word(w) => {
                let lw = w.to_ascii_lowercase();
                match lw.as_str() {
                    "not" => {
                        self.advance();
                        let e = self.expr_bp(3)?;
                        Ok(Expr::Not(Box::new(e)))
                    }
                    "null" => {
                        self.advance();
                        Ok(Expr::Lit(Value::Null))
                    }
                    "true" => {
                        self.advance();
                        Ok(Expr::Lit(Value::Bool(true)))
                    }
                    "false" => {
                        self.advance();
                        Ok(Expr::Lit(Value::Bool(false)))
                    }
                    "case" | "exists" | "cast" => {
                        Err(self.unsupported(span, &format!("expression '{}'", w.to_uppercase())))
                    }
                    _ if self.peek_at(1) == &Tok::LParen => self.call(lw, span),
                    _ => self.column(),
                }
            }
            Tok::QuotedIdent(_) => self.column(),
            _ => Err(self.unexpected("an expression")),
        }
    }

    fn column(&mut self) -> Result<Expr> {
        let first = self.ident()?;
        if self.eat(&Tok::Dot) {
            let second = self.ident()?;
            Ok(Expr::Col(Some(first), second))
        } else {
            Ok(Expr::Col(None, first))
        }
    }

    fn call(&mut self, name: String, span: Span) -> Result<Expr> {
        self.advance();
        self.expect(Tok::LParen, "'('")?;
        let agg = match name.as_str() {
            "count" => Some(AggFn::Count),
            "sum" => Some(AggFn::Sum),
            "min" => Some(AggFn::Min),
            "max" => Some(AggFn::Max),
            "avg" => Some(AggFn::Avg),
            _ => None,
        };
        if let Some(f) = agg {
            if self.eat(&Tok::Star) {
                if f != AggFn::Count {
                    return Err(self.err_at(span, "only COUNT accepts *", None));
                }
                self.expect(Tok::RParen, "')'")?;
                return Ok(Expr::Agg(f, None));
            }
            if self.is_kw("distinct") {
                let sp = self.span();
                return Err(self.unsupported(sp, "DISTINCT inside aggregates"));
            }
            let a = self.expr()?;
            self.expect(Tok::RParen, "')'")?;
            return Ok(Expr::Agg(f, Some(Box::new(a))));
        }
        let (min, max) = match name.as_str() {
            "abs" | "length" | "upper" | "lower" => (1, 1),
            "coalesce" => (2, usize::MAX),
            _ => return Err(self.unsupported(span, &format!("function '{name}'"))),
        };
        let mut args = Vec::new();
        if self.peek() != &Tok::RParen {
            args.push(self.expr()?);
            while self.eat(&Tok::Comma) {
                args.push(self.expr()?);
            }
        }
        self.expect(Tok::RParen, "')'")?;
        if args.len() < min || args.len() > max {
            return Err(self.err_at(
                span,
                &format!("wrong number of arguments to {name}()"),
                None,
            ));
        }
        Ok(Expr::Func(name, args))
    }
}
