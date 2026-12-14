//! SQL values, three-valued logic helpers and the comparison/arithmetic rules.
//!
//! Deliberate differences from SQLite are listed in the README. In short: this
//! engine is statically typed per column (no type affinity), booleans are a
//! real type, integer overflow is an error (SQLite silently goes to REAL), and
//! comparing values of unrelated types is an error (SQLite orders by type class).

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataType {
    Integer,
    Text,
    Boolean,
    Real,
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DataType::Integer => "INTEGER",
            DataType::Text => "TEXT",
            DataType::Boolean => "BOOLEAN",
            DataType::Real => "REAL",
        })
    }
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOLEAN",
            Value::Int(_) => "INTEGER",
            Value::Real(_) => "REAL",
            Value::Text(_) => "TEXT",
        }
    }

    fn as_num(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Real(r) => Some(*r),
            _ => None,
        }
    }

    /// SQL comparison. `Ok(None)` means UNKNOWN (a NULL operand).
    pub fn sql_cmp(&self, other: &Value) -> Result<Option<Ordering>> {
        use Value::*;
        Ok(match (self, other) {
            (Null, _) | (_, Null) => None,
            (Int(a), Int(b)) => Some(a.cmp(b)),
            (Bool(a), Bool(b)) => Some(a.cmp(b)),
            (Text(a), Text(b)) => Some(a.as_bytes().cmp(b.as_bytes())),
            (a, b) if a.as_num().is_some() && b.as_num().is_some() => {
                let (x, y) = (a.as_num().unwrap(), b.as_num().unwrap());
                x.partial_cmp(&y)
            }
            (a, b) => {
                return Err(Error::Semantic(format!(
                    "cannot compare {} with {}",
                    a.type_name(),
                    b.type_name()
                )))
            }
        })
    }

    /// Total order used by ORDER BY / MIN / MAX / DISTINCT: NULL first, then
    /// booleans and numbers numerically, then text bytewise (same as SQLite's
    /// ordering for well-typed data).
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        fn class(v: &Value) -> u8 {
            match v {
                Value::Null => 0,
                Value::Bool(_) | Value::Int(_) | Value::Real(_) => 1,
                Value::Text(_) => 2,
            }
        }
        let (ca, cb) = (class(self), class(other));
        if ca != cb {
            return ca.cmp(&cb);
        }
        match (self, other) {
            (Value::Text(a), Value::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Value::Null, Value::Null) => Ordering::Equal,
            (a, b) => {
                let f = |v: &Value| match v {
                    Value::Bool(b) => *b as i64 as f64,
                    other => other.as_num().unwrap_or(0.0),
                };
                if let (Value::Int(x), Value::Int(y)) = (a, b) {
                    return x.cmp(y);
                }
                f(a).partial_cmp(&f(b)).unwrap_or(Ordering::Equal)
            }
        }
    }

    /// Coerce for storing in a column of type `ty` (INTEGER literal into a REAL
    /// column is the only implicit conversion).
    pub fn coerce_to(self, ty: DataType) -> Result<Value> {
        Ok(match (self, ty) {
            (Value::Null, _) => Value::Null,
            (v @ Value::Int(_), DataType::Integer) => v,
            (v @ Value::Real(_), DataType::Real) => v,
            (Value::Int(i), DataType::Real) => Value::Real(i as f64),
            (v @ Value::Text(_), DataType::Text) => v,
            (v @ Value::Bool(_), DataType::Boolean) => v,
            (v, ty) => {
                return Err(Error::Semantic(format!(
                    "cannot store {} value in {} column",
                    v.type_name(),
                    ty
                )))
            }
        })
    }

    /// Interpret as a WHERE/HAVING/ON condition: Some(true/false) or None (NULL).
    pub fn truth(&self) -> Result<Option<bool>> {
        match self {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(*b)),
            v => Err(Error::Semantic(format!(
                "expected a boolean expression, found {}",
                v.type_name()
            ))),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Bool(b) => f.write_str(if *b { "true" } else { "false" }),
            Value::Int(i) => write!(f, "{i}"),
            Value::Real(r) => {
                if r.is_finite() && r.fract() == 0.0 && r.abs() < 1e15 {
                    write!(f, "{r:.1}")
                } else {
                    write!(f, "{r}")
                }
            }
            Value::Text(s) => f.write_str(s),
        }
    }
}

// ---- three-valued logic -------------------------------------------------

pub fn and3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

pub fn or3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

pub fn not3(a: Option<bool>) -> Option<bool> {
    a.map(|b| !b)
}

pub fn from3(a: Option<bool>) -> Value {
    a.map_or(Value::Null, Value::Bool)
}

// ---- arithmetic -----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

pub fn arith(op: ArithOp, a: &Value, b: &Value) -> Result<Value> {
    use Value::*;
    if a.is_null() || b.is_null() {
        return Ok(Null);
    }
    match (a, b) {
        (Int(x), Int(y)) => {
            let r = match op {
                ArithOp::Add => x.checked_add(*y),
                ArithOp::Sub => x.checked_sub(*y),
                ArithOp::Mul => x.checked_mul(*y),
                // SQLite: division / modulo by zero yields NULL; truncating division.
                ArithOp::Div => {
                    if *y == 0 {
                        return Ok(Null);
                    }
                    x.checked_div(*y)
                }
                ArithOp::Rem => {
                    if *y == 0 {
                        return Ok(Null);
                    }
                    x.checked_rem(*y)
                }
            };
            r.map(Int)
                .ok_or_else(|| Error::Semantic("integer overflow".into()))
        }
        (a, b) => match (a.as_num(), b.as_num()) {
            (Some(x), Some(y)) => {
                let r = match op {
                    ArithOp::Add => x + y,
                    ArithOp::Sub => x - y,
                    ArithOp::Mul => x * y,
                    ArithOp::Div => {
                        if y == 0.0 {
                            return Ok(Null);
                        }
                        x / y
                    }
                    ArithOp::Rem => {
                        // SQLite casts both operands to integers for %.
                        let (xi, yi) = (x as i64, y as i64);
                        if yi == 0 {
                            return Ok(Null);
                        }
                        return Ok(Real(xi.wrapping_rem(yi) as f64));
                    }
                };
                Ok(Real(r))
            }
            _ => Err(Error::Semantic(format!(
                "arithmetic on {} and {}",
                a.type_name(),
                b.type_name()
            ))),
        },
    }
}

/// SQL LIKE: `%` any sequence, `_` any single char, ASCII case-insensitive
/// (the SQLite default).
pub fn like(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fn go(t: &[char], p: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('%') => (0..=t.len()).any(|i| go(&t[i..], &p[1..])),
            Some('_') => !t.is_empty() && go(&t[1..], &p[1..]),
            Some(c) => {
                !t.is_empty()
                    && t[0].to_ascii_lowercase() == c.to_ascii_lowercase()
                    && go(&t[1..], &p[1..])
            }
        }
    }
    go(&t, &p)
}
