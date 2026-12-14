//! Name binding and expression evaluation (with SQL three-valued logic).

use super::ast::*;
use crate::error::{Error, Result};
use crate::value::*;
use std::cmp::Ordering;

#[derive(Debug, Clone)]
pub struct ScopeCol {
    pub table: String,
    pub name: String,
    pub ty: DataType,
}

#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub cols: Vec<ScopeCol>,
}

impl Scope {
    pub fn resolve(&self, qual: Option<&str>, name: &str) -> Result<usize> {
        let mut found = None;
        for (i, c) in self.cols.iter().enumerate() {
            if c.name == name && qual.is_none_or(|q| q == c.table) {
                if found.is_some() {
                    return Err(Error::Semantic(format!("ambiguous column name: {name}")));
                }
                found = Some(i);
            }
        }
        found.ok_or_else(|| {
            Error::Semantic(match qual {
                Some(q) => format!("no such column: {q}.{name}"),
                None => format!("no such column: {name}"),
            })
        })
    }
}

impl Expr {
    /// Rebuild this node with `f` applied to each direct child.
    pub fn map_children(self, f: &mut dyn FnMut(Expr) -> Result<Expr>) -> Result<Expr> {
        let mut b = |e: Box<Expr>| -> Result<Box<Expr>> { Ok(Box::new(f(*e)?)) };
        Ok(match self {
            e @ (Expr::Lit(_) | Expr::Col(..) | Expr::Slot(_)) => e,
            Expr::Neg(a) => Expr::Neg(b(a)?),
            Expr::Not(a) => Expr::Not(b(a)?),
            Expr::IsNull(a, n) => Expr::IsNull(b(a)?, n),
            Expr::Arith(o, x, y) => Expr::Arith(o, b(x)?, b(y)?),
            Expr::Cmp(o, x, y) => Expr::Cmp(o, b(x)?, b(y)?),
            Expr::And(x, y) => Expr::And(b(x)?, b(y)?),
            Expr::Or(x, y) => Expr::Or(b(x)?, b(y)?),
            Expr::Concat(x, y) => Expr::Concat(b(x)?, b(y)?),
            Expr::Like(x, y, n) => Expr::Like(b(x)?, b(y)?, n),
            Expr::Between(x, y, z, n) => Expr::Between(b(x)?, b(y)?, b(z)?, n),
            Expr::InList(x, l, n) => {
                let x = b(x)?;
                let l = l.into_iter().map(&mut *f).collect::<Result<Vec<_>>>()?;
                Expr::InList(x, l, n)
            }
            Expr::Func(n, args) => Expr::Func(
                n,
                args.into_iter().map(&mut *f).collect::<Result<Vec<_>>>()?,
            ),
            Expr::Agg(a, arg) => Expr::Agg(a, arg.map(|x| f(*x).map(Box::new)).transpose()?),
        })
    }
}

/// Replace column references with positional slots.
pub fn bind(e: Expr, scope: &Scope) -> Result<Expr> {
    match e {
        Expr::Col(q, n) => Ok(Expr::Slot(scope.resolve(q.as_deref(), &n)?)),
        other => other.map_children(&mut |c| bind(c, scope)),
    }
}

fn cmp_result(op: CmpOp, o: Ordering) -> bool {
    match op {
        CmpOp::Eq => o == Ordering::Equal,
        CmpOp::Ne => o != Ordering::Equal,
        CmpOp::Lt => o == Ordering::Less,
        CmpOp::Le => o != Ordering::Greater,
        CmpOp::Gt => o == Ordering::Greater,
        CmpOp::Ge => o != Ordering::Less,
    }
}

fn truth(e: &Expr, row: &[Value]) -> Result<Option<bool>> {
    eval(e, row)?.truth()
}

pub fn eval(e: &Expr, row: &[Value]) -> Result<Value> {
    Ok(match e {
        Expr::Lit(v) => v.clone(),
        Expr::Slot(i) => row[*i].clone(),
        Expr::Col(_, n) => return Err(Error::Internal(format!("unbound column {n}"))),
        Expr::Neg(a) => match eval(a, row)? {
            Value::Null => Value::Null,
            Value::Int(i) => Value::Int(
                i.checked_neg()
                    .ok_or_else(|| Error::Semantic("integer overflow".into()))?,
            ),
            Value::Real(r) => Value::Real(-r),
            v => return Err(Error::Semantic(format!("cannot negate {}", v.type_name()))),
        },
        Expr::Not(a) => from3(not3(truth(a, row)?)),
        Expr::And(a, b) => {
            let l = truth(a, row)?;
            if l == Some(false) {
                return Ok(Value::Bool(false));
            }
            from3(and3(l, truth(b, row)?))
        }
        Expr::Or(a, b) => {
            let l = truth(a, row)?;
            if l == Some(true) {
                return Ok(Value::Bool(true));
            }
            from3(or3(l, truth(b, row)?))
        }
        Expr::Arith(op, a, b) => arith(*op, &eval(a, row)?, &eval(b, row)?)?,
        Expr::Cmp(op, a, b) => {
            let (x, y) = (eval(a, row)?, eval(b, row)?);
            from3(x.sql_cmp(&y)?.map(|o| cmp_result(*op, o)))
        }
        Expr::Concat(a, b) => match (eval(a, row)?, eval(b, row)?) {
            (Value::Null, _) | (_, Value::Null) => Value::Null,
            (Value::Text(x), Value::Text(y)) => Value::Text(x + &y),
            (x, y) => {
                return Err(Error::Semantic(format!(
                    "|| requires TEXT operands, found {} and {}",
                    x.type_name(),
                    y.type_name()
                )))
            }
        },
        Expr::IsNull(a, neg) => Value::Bool(eval(a, row)?.is_null() != *neg),
        Expr::InList(a, list, neg) => {
            let x = eval(a, row)?;
            if x.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            let mut hit = false;
            for item in list {
                let y = eval(item, row)?;
                match x.sql_cmp(&y)? {
                    None => saw_null = true,
                    Some(Ordering::Equal) => {
                        hit = true;
                        break;
                    }
                    Some(_) => {}
                }
            }
            let r = if hit {
                Some(true)
            } else if saw_null {
                None
            } else {
                Some(false)
            };
            from3(if *neg { not3(r) } else { r })
        }
        Expr::Between(a, lo, hi, neg) => {
            let x = eval(a, row)?;
            let ge = x.sql_cmp(&eval(lo, row)?)?.map(|o| o != Ordering::Less);
            let le = x.sql_cmp(&eval(hi, row)?)?.map(|o| o != Ordering::Greater);
            let r = and3(ge, le);
            from3(if *neg { not3(r) } else { r })
        }
        Expr::Like(a, p, neg) => match (eval(a, row)?, eval(p, row)?) {
            (Value::Null, _) | (_, Value::Null) => Value::Null,
            (Value::Text(t), Value::Text(p)) => Value::Bool(like(&t, &p) != *neg),
            (x, y) => {
                return Err(Error::Semantic(format!(
                    "LIKE requires TEXT operands, found {} and {}",
                    x.type_name(),
                    y.type_name()
                )))
            }
        },
        Expr::Func(name, args) => {
            let vals = args
                .iter()
                .map(|a| eval(a, row))
                .collect::<Result<Vec<_>>>()?;
            match (name.as_str(), vals.as_slice()) {
                ("coalesce", vs) => vs
                    .iter()
                    .find(|v| !v.is_null())
                    .cloned()
                    .unwrap_or(Value::Null),
                (_, [Value::Null]) => Value::Null,
                ("abs", [Value::Int(i)]) => Value::Int(
                    i.checked_abs()
                        .ok_or_else(|| Error::Semantic("integer overflow".into()))?,
                ),
                ("abs", [Value::Real(r)]) => Value::Real(r.abs()),
                ("length", [Value::Text(s)]) => Value::Int(s.chars().count() as i64),
                ("upper", [Value::Text(s)]) => Value::Text(s.to_ascii_uppercase()),
                ("lower", [Value::Text(s)]) => Value::Text(s.to_ascii_lowercase()),
                (n, [v]) => {
                    return Err(Error::Semantic(format!(
                        "{n}() does not accept {}",
                        v.type_name()
                    )))
                }
                _ => return Err(Error::Internal("bad function call".into())),
            }
        }
        Expr::Agg(..) => {
            return Err(Error::Semantic(
                "aggregate function used outside an aggregate context".into(),
            ))
        }
    })
}
