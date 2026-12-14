//! Multi-version concurrency control over an ordered KV store.
//!
//! * Every committed write is stored under `esc(user_key) ++ 00 00 ++ !version`
//!   so versions of one key sort newest-first.
//! * A transaction reads at a fixed `start` version (its snapshot) and buffers
//!   writes locally; nothing is visible to others until commit.
//! * Commit is first-committer-wins on **write-write** conflicts: it aborts
//!   if any written key has a committed version in `(start, commit_version)`.
//!   Reads are NOT validated, so this is snapshot isolation, not
//!   serializability (write skew is possible; see `tests/mvcc.rs`).
//! * Commit versions are assigned by the caller. In a cluster the version is
//!   the Raft log index, which makes applying an entry idempotent and
//!   deterministic on every replica.

use crate::error::{Error, Result};
use crate::storage::{BatchOp, Storage};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

pub type Version = u64;
pub type WriteSet = Vec<(Vec<u8>, Option<Vec<u8>>)>;

const META_APPLIED: &[u8] = b"\xffmeta/applied";

fn esc(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 2);
    for &b in key {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

fn unesc(esc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(esc.len());
    let mut i = 0;
    while i < esc.len() {
        out.push(esc[i]);
        if esc[i] == 0 {
            i += 1; // skip the 0xFF escape byte
        }
        i += 1;
    }
    out
}

fn vkey(key: &[u8], version: Version) -> Vec<u8> {
    let mut k = esc(key);
    k.extend_from_slice(&(!version).to_be_bytes());
    k
}

/// Split a versioned key into (user key, version).
fn split_vkey(vk: &[u8]) -> Option<(Vec<u8>, Version)> {
    if vk.len() < 10 {
        return None;
    }
    let (head, ver) = vk.split_at(vk.len() - 8);
    let version = !u64::from_be_bytes(ver.try_into().ok()?);
    Some((unesc(&head[..head.len() - 2]), version))
}

fn enc_val(v: &Option<Vec<u8>>) -> Vec<u8> {
    match v {
        None => vec![0],
        Some(b) => {
            let mut o = Vec::with_capacity(b.len() + 1);
            o.push(1);
            o.extend_from_slice(b);
            o
        }
    }
}

fn dec_val(raw: &[u8]) -> Option<Vec<u8>> {
    match raw.first() {
        Some(1) => Some(raw[1..].to_vec()),
        _ => None,
    }
}

/// Smallest key strictly greater than every key with the given prefix.
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut e = prefix.to_vec();
    while let Some(last) = e.pop() {
        if last < 0xFF {
            e.push(last + 1);
            return Some(e);
        }
    }
    None
}

pub struct Mvcc {
    store: RwLock<Box<dyn Storage>>,
}

impl Mvcc {
    pub fn new(store: Box<dyn Storage>) -> Arc<Self> {
        Arc::new(Self {
            store: RwLock::new(store),
        })
    }

    pub fn engine_name(&self) -> &'static str {
        self.store.read().unwrap().name()
    }

    /// Highest version fully applied to this store (0 if none).
    pub fn applied(&self) -> Result<Version> {
        let s = self.store.read().unwrap();
        Ok(match s.get(META_APPLIED)? {
            Some(b) if b.len() == 8 => u64::from_be_bytes(b.try_into().unwrap()),
            _ => 0,
        })
    }

    /// Newest value of `key` visible at snapshot `at`, plus the version it was written at.
    fn read_versioned(
        &self,
        key: &[u8],
        at: Version,
    ) -> Result<Option<(Version, Option<Vec<u8>>)>> {
        let start = vkey(key, at);
        let mut end = esc(key);
        *end.last_mut().unwrap() = 1; // 00 01: past all versions of `key`
        let s = self.store.read().unwrap();
        let r = s.scan(&start, Some(&end), 1)?;
        Ok(r.into_iter().next().map(|(k, v)| {
            let (_, ver) = split_vkey(&k).expect("corrupt versioned key");
            (ver, dec_val(&v))
        }))
    }

    pub fn get_at(&self, key: &[u8], at: Version) -> Result<Option<Vec<u8>>> {
        Ok(self.read_versioned(key, at)?.and_then(|(_, v)| v))
    }

    /// Live key/value pairs in `[start, end)` as of snapshot `at`.
    pub fn scan_at(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        at: Version,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let vs = esc(start);
        let ve = end.map(esc);
        let raw = {
            let s = self.store.read().unwrap();
            s.scan(&vs, ve.as_deref(), usize::MAX)?
        };
        let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut last_user: Option<Vec<u8>> = None;
        for (k, v) in raw {
            let Some((user, ver)) = split_vkey(&k) else {
                continue;
            };
            if ver > at {
                continue;
            }
            if last_user.as_ref() == Some(&user) {
                continue; // an older version of a key already resolved
            }
            last_user = Some(user.clone());
            if let Some(val) = dec_val(&v) {
                out.push((user, val));
            }
        }
        Ok(out)
    }

    /// Apply a commit at `version` (assigned by the caller, strictly
    /// increasing). Returns `Err(Conflict)` if another transaction committed a
    /// write to any key in `writes` after `start`. Idempotent: re-applying an
    /// already-applied version is a no-op returning `Ok`.
    pub fn apply_commit(&self, version: Version, start: Version, writes: &WriteSet) -> Result<()> {
        if version <= self.applied()? {
            return Ok(());
        }
        for (key, _) in writes {
            // Own partial writes from a crashed earlier attempt carry `version`
            // itself; look strictly below it.
            if let Some((v, _)) = self.read_versioned(key, version - 1)? {
                if v > start {
                    return Err(Error::Conflict(format!(
                        "key written by a transaction committed at version {v} (snapshot {start})"
                    )));
                }
            }
        }
        let mut ops: Vec<BatchOp> = writes
            .iter()
            .map(|(k, v)| (vkey(k, version), Some(enc_val(v))))
            .collect();
        ops.push((META_APPLIED.to_vec(), Some(version.to_be_bytes().to_vec())));
        self.store.write().unwrap().write_batch(ops)
    }

    /// Advance the applied marker without writing data (no-op log entries and
    /// entries that aborted).
    pub fn mark_applied(&self, version: Version) -> Result<()> {
        if version <= self.applied()? {
            return Ok(());
        }
        self.store.write().unwrap().write_batch(vec![(
            META_APPLIED.to_vec(),
            Some(version.to_be_bytes().to_vec()),
        )])
    }

    pub fn sync(&self) -> Result<()> {
        self.store.write().unwrap().sync()
    }
}

/// A snapshot transaction: reads at `start`, buffers writes.
pub struct Txn {
    mvcc: Arc<Mvcc>,
    pub start: Version,
    writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl Txn {
    pub fn new(mvcc: Arc<Mvcc>, start: Version) -> Self {
        Self {
            mvcc,
            start,
            writes: BTreeMap::new(),
        }
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(w) = self.writes.get(key) {
            return Ok(w.clone());
        }
        self.mvcc.get_at(key, self.start)
    }

    /// Scan `[start, end)`, overlaying this transaction's own writes.
    pub fn scan(&self, start: &[u8], end: Option<&[u8]>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let base = self.mvcc.scan_at(start, end, self.start)?;
        if self.writes.is_empty() {
            return Ok(base);
        }
        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = base.into_iter().collect();
        for (k, v) in &self.writes {
            if k.as_slice() < start || end.is_some_and(|e| k.as_slice() >= e) {
                continue;
            }
            match v {
                Some(v) => {
                    merged.insert(k.clone(), v.clone());
                }
                None => {
                    merged.remove(k);
                }
            }
        }
        Ok(merged.into_iter().collect())
    }

    pub fn set(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.writes.insert(key, Some(value));
    }

    pub fn delete(&mut self, key: Vec<u8>) {
        self.writes.insert(key, None);
    }

    /// Statement atomicity: save/restore the write buffer around a statement.
    pub fn checkpoint(&self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        self.writes.clone()
    }

    pub fn restore(&mut self, saved: BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
        self.writes = saved;
    }

    pub fn is_read_only(&self) -> bool {
        self.writes.is_empty()
    }

    pub fn into_writes(self) -> WriteSet {
        self.writes.into_iter().collect()
    }
}

/// What the SQL session needs from the layer that decides snapshot points and
/// commit order: a single node (`LocalDb`) or a Raft group.
pub trait TxnManager: Send + Sync {
    fn mvcc(&self) -> &Arc<Mvcc>;
    /// Pick a snapshot version. In a cluster this is linearizable: it reflects
    /// every write acknowledged before the call.
    fn begin_version(&self) -> Result<Version>;
    /// Commit a write set read at `start`. `Err(Conflict)` on write-write conflict.
    fn commit(&self, start: Version, writes: WriteSet) -> Result<Version>;
}

/// Single-node transaction manager (no replication).
pub struct LocalDb {
    mvcc: Arc<Mvcc>,
    commit_lock: std::sync::Mutex<()>,
}

impl LocalDb {
    pub fn new(store: Box<dyn Storage>) -> Arc<Self> {
        Arc::new(Self {
            mvcc: Mvcc::new(store),
            commit_lock: std::sync::Mutex::new(()),
        })
    }
}

impl TxnManager for LocalDb {
    fn mvcc(&self) -> &Arc<Mvcc> {
        &self.mvcc
    }
    fn begin_version(&self) -> Result<Version> {
        self.mvcc.applied()
    }
    fn commit(&self, start: Version, writes: WriteSet) -> Result<Version> {
        let _g = self.commit_lock.lock().unwrap();
        let version = self.mvcc.applied()? + 1;
        self.mvcc.apply_commit(version, start, &writes)?;
        Ok(version)
    }
}
