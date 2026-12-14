//! A SQL session: parses statements, owns the (optional) open transaction and
//! talks to a [`TxnManager`] for snapshot points and commits.

use super::ast::Stmt;
use super::exec::{exec_stmt, QueryResult};
use super::parser::parse;
use super::plan::PlanOpts;
use crate::error::{Error, Result};
use crate::mvcc::{Txn, TxnManager};
use std::sync::Arc;

/// Autocommit statements are re-run on a fresh snapshot when they lose a
/// write-write race (a *definite* abort, so retrying cannot double-apply).
const AUTOCOMMIT_RETRIES: usize = 20;

pub struct Session {
    mgr: Arc<dyn TxnManager>,
    txn: Option<Txn>,
    pub opts: PlanOpts,
}

impl Session {
    pub fn new(mgr: Arc<dyn TxnManager>) -> Self {
        Session {
            mgr,
            txn: None,
            opts: PlanOpts::default(),
        }
    }

    pub fn in_transaction(&self) -> bool {
        self.txn.is_some()
    }

    /// Execute every statement in `sql`, stopping at the first error.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let stmts = parse(sql)?;
        let mut out = Vec::new();
        for s in &stmts {
            out.push(self.execute_stmt(s)?);
        }
        Ok(out)
    }

    /// Execute exactly one statement and return its result.
    pub fn execute_one(&mut self, sql: &str) -> Result<QueryResult> {
        let mut v = self.execute(sql)?;
        if v.len() != 1 {
            return Err(Error::Parse("error: expected exactly one statement".into()));
        }
        Ok(v.remove(0))
    }

    pub fn execute_stmt(&mut self, stmt: &Stmt) -> Result<QueryResult> {
        match stmt {
            Stmt::Begin => {
                if self.txn.is_some() {
                    return Err(Error::Txn("already in a transaction".into()));
                }
                let v = self.mgr.begin_version()?;
                self.txn = Some(Txn::new(self.mgr.mvcc().clone(), v));
                Ok(QueryResult::Ack("BEGIN".into()))
            }
            Stmt::Commit => {
                let txn = self
                    .txn
                    .take()
                    .ok_or_else(|| Error::Txn("no transaction in progress".into()))?;
                let start = txn.start;
                if txn.is_read_only() {
                    return Ok(QueryResult::Ack("COMMIT".into()));
                }
                self.mgr.commit(start, txn.into_writes())?;
                Ok(QueryResult::Ack("COMMIT".into()))
            }
            Stmt::Rollback => {
                self.txn
                    .take()
                    .ok_or_else(|| Error::Txn("no transaction in progress".into()))?;
                Ok(QueryResult::Ack("ROLLBACK".into()))
            }
            other => {
                if let Some(txn) = self.txn.as_mut() {
                    // statement-level atomicity inside an explicit transaction
                    let saved = txn.checkpoint();
                    let r = exec_stmt(other, txn, self.opts);
                    if r.is_err() {
                        txn.restore(saved);
                    }
                    return r;
                }
                let mut attempt = 0;
                loop {
                    let v = self.mgr.begin_version()?;
                    let mut txn = Txn::new(self.mgr.mvcc().clone(), v);
                    let res = exec_stmt(other, &mut txn, self.opts)?;
                    if txn.is_read_only() {
                        return Ok(res);
                    }
                    match self.mgr.commit(v, txn.into_writes()) {
                        Ok(_) => return Ok(res),
                        Err(Error::Conflict(_)) if attempt < AUTOCOMMIT_RETRIES => attempt += 1,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }
}
