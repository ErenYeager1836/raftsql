//! Error type shared by every layer. It is `Serialize` so errors cross the
//! wire unchanged, and the variants are what clients branch on (for example
//! `NotLeader` carries the leader address so a client can redirect).

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Error {
    /// Lexing/parsing failure. The string is already rendered with
    /// `line:col` and a caret snippet.
    Parse(String),
    /// Syntactically valid SQL outside the documented subset.
    Unsupported(String),
    /// Unknown table/column, type errors, bad arguments.
    Semantic(String),
    /// PRIMARY KEY / NOT NULL violation.
    Constraint(String),
    /// Snapshot-isolation write-write conflict at commit (first committer wins).
    Conflict(String),
    /// Transaction state misuse (COMMIT without BEGIN, ...).
    Txn(String),
    /// This node is not the leader; the payload is the leader's client address if known.
    NotLeader(Option<String>),
    /// Storage or network failure.
    Io(String),
    /// The outcome of a write is unknown (timeout / leadership lost mid-flight).
    /// The write may or may not have been applied.
    Indeterminate(String),
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Parse(s) => write!(f, "{s}"),
            Error::Unsupported(s) => write!(f, "unsupported: {s}"),
            Error::Semantic(s) => write!(f, "error: {s}"),
            Error::Constraint(s) => write!(f, "constraint violation: {s}"),
            Error::Conflict(s) => write!(f, "serialization failure: {s}"),
            Error::Txn(s) => write!(f, "transaction error: {s}"),
            Error::NotLeader(Some(a)) => write!(f, "not leader; leader is {a}"),
            Error::NotLeader(None) => write!(f, "not leader; leader unknown"),
            Error::Io(s) => write!(f, "i/o error: {s}"),
            Error::Indeterminate(s) => write!(f, "outcome unknown: {s}"),
            Error::Internal(s) => write!(f, "internal error: {s}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}
