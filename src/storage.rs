//! Storage abstraction. The MVCC layer only needs ordered keys, batched
//! writes and range scans, so any engine implementing [`Storage`] can sit
//! underneath. Two implementations ship: [`LsmStorage`] (the author's
//! `minilsm` LSM-tree) and [`MemStorage`] (an in-memory `BTreeMap`, used by
//! fast unit tests and as a cross-check engine).

use crate::error::{Error, Result};
use std::collections::BTreeMap;
use std::path::Path;

pub type KvPair = (Vec<u8>, Vec<u8>);
pub type BatchOp = (Vec<u8>, Option<Vec<u8>>);

pub trait Storage: Send + Sync {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    /// Live keys in `[start, end)` ascending; `end = None` is unbounded. At most `limit` pairs.
    fn scan(&self, start: &[u8], end: Option<&[u8]>, limit: usize) -> Result<Vec<KvPair>>;
    /// Apply puts (`Some`) and deletes (`None`) in order.
    fn write_batch(&mut self, ops: Vec<BatchOp>) -> Result<()>;
    /// Force durable (fsync) state.
    fn sync(&mut self) -> Result<()>;
    fn name(&self) -> &'static str;
}

#[derive(Default)]
pub struct MemStorage {
    map: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl MemStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Storage for MemStorage {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.map.get(key).cloned())
    }
    fn scan(&self, start: &[u8], end: Option<&[u8]>, limit: usize) -> Result<Vec<KvPair>> {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let hi = end.map_or(Unbounded, |e| Excluded(e.to_vec()));
        Ok(self
            .map
            .range((Included(start.to_vec()), hi))
            .take(limit)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }
    fn write_batch(&mut self, ops: Vec<BatchOp>) -> Result<()> {
        for (k, v) in ops {
            match v {
                Some(v) => {
                    self.map.insert(k, v);
                }
                None => {
                    self.map.remove(&k);
                }
            }
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn name(&self) -> &'static str {
        "memory"
    }
}

/// Adapter over the author's `minilsm` engine.
pub struct LsmStorage {
    db: minilsm::LsmEngine,
}

fn io<E: std::fmt::Display>(e: E) -> Error {
    Error::Io(e.to_string())
}

impl LsmStorage {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            db: minilsm::LsmEngine::open(dir).map_err(io)?,
        })
    }
}

impl Storage for LsmStorage {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.db.get(key).map_err(io)
    }
    fn scan(&self, start: &[u8], end: Option<&[u8]>, limit: usize) -> Result<Vec<KvPair>> {
        self.db.scan_limit(start, end, limit).map_err(io)
    }
    fn write_batch(&mut self, ops: Vec<BatchOp>) -> Result<()> {
        for (k, v) in ops {
            match v {
                Some(v) => self.db.put(&k, &v).map_err(io)?,
                None => self.db.delete(&k).map_err(io)?,
            }
        }
        // minilsm has no background compaction; bound read amplification.
        if self.db.sstable_count() > 8 {
            self.db.compact().map_err(io)?;
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.db.sync().map_err(io)
    }
    fn name(&self) -> &'static str {
        "minilsm"
    }
}
