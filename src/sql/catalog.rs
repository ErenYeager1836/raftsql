//! Table schemas and the row/key encodings stored in the MVCC key space.
//!
//! Key space (user keys, before MVCC versioning):
//!   `c/<table>`                 -> bincode(Table)
//!   `r/<table>/<encoded pk>`    -> bincode(Vec<Value>)

use super::ast::ColumnDef;
use crate::error::{Error, Result};
use crate::mvcc::Txn;
use crate::value::{DataType, Value};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Table {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub pk: usize,
}

impl Table {
    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    pub fn row_key(&self, pk: &Value) -> Result<Vec<u8>> {
        let mut k = row_prefix(&self.name);
        encode_pk(pk, &mut k)?;
        Ok(k)
    }
}

pub fn schema_key(name: &str) -> Vec<u8> {
    format!("c/{name}").into_bytes()
}

pub fn row_prefix(name: &str) -> Vec<u8> {
    format!("r/{name}/").into_bytes()
}

/// Order-preserving primary-key encoding (INTEGER and TEXT keys only).
pub fn encode_pk(v: &Value, out: &mut Vec<u8>) -> Result<()> {
    match v {
        Value::Int(i) => {
            out.push(1);
            out.extend_from_slice(&((*i as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Text(s) => {
            out.push(2);
            for &b in s.as_bytes() {
                out.push(b);
                if b == 0 {
                    out.push(0xFF);
                }
            }
        }
        other => {
            return Err(Error::Semantic(format!(
                "{} cannot be used as a PRIMARY KEY value",
                other.type_name()
            )))
        }
    }
    Ok(())
}

pub fn load_table(txn: &Txn, name: &str) -> Result<Table> {
    match txn.get(&schema_key(name))? {
        Some(raw) => bincode::deserialize(&raw).map_err(|e| Error::Internal(e.to_string())),
        None => Err(Error::Semantic(format!("no such table: {name}"))),
    }
}

pub fn table_exists(txn: &Txn, name: &str) -> Result<bool> {
    Ok(txn.get(&schema_key(name))?.is_some())
}

pub fn encode_row(row: &[Value]) -> Vec<u8> {
    bincode::serialize(row).expect("row serialization cannot fail")
}

pub fn decode_row(raw: &[u8]) -> Result<Vec<Value>> {
    bincode::deserialize(raw).map_err(|e| Error::Internal(format!("corrupt row: {e}")))
}

/// Validate a CREATE TABLE definition and produce the stored schema.
pub fn build_table(name: &str, columns: Vec<ColumnDef>) -> Result<Table> {
    let ok_name =
        |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok_name(name) {
        return Err(Error::Semantic(format!(
            "invalid table name '{name}' (use letters, digits, underscore)"
        )));
    }
    if columns.is_empty() {
        return Err(Error::Semantic("a table needs at least one column".into()));
    }
    for (i, c) in columns.iter().enumerate() {
        if columns[..i].iter().any(|o| o.name == c.name) {
            return Err(Error::Semantic(format!(
                "duplicate column name '{}'",
                c.name
            )));
        }
    }
    let pks: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.primary_key)
        .map(|(i, _)| i)
        .collect();
    match pks.as_slice() {
        [i] => {
            if !matches!(columns[*i].ty, DataType::Integer | DataType::Text) {
                return Err(Error::Unsupported(
                    "PRIMARY KEY columns must be INTEGER or TEXT".into(),
                ));
            }
            Ok(Table {
                name: name.to_string(),
                columns,
                pk: *i,
            })
        }
        [] => Err(Error::Unsupported(
            "every table must declare exactly one PRIMARY KEY column".into(),
        )),
        _ => Err(Error::Unsupported("composite PRIMARY KEY".into())),
    }
}
