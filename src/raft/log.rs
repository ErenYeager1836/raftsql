//! Durable Raft state: current term, vote and the log, as one append-only
//! file of CRC-protected records that is replayed on start. Every mutating
//! call fsyncs (`sync_data`) before returning unless fsync was disabled.
//!
//! A torn or corrupt tail record (crash mid-write) is detected by its CRC and
//! truncated away on open; everything before it is intact because records are
//! only ever appended.

use crate::error::{Error, Result};
use crate::mvcc::WriteSet;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Command {
    /// Appended by a new leader to commit entries from earlier terms.
    Noop,
    /// A transaction's write set, read at snapshot `start`.
    Commit { start: u64, writes: WriteSet },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub index: u64,
    pub term: u64,
    pub cmd: Command,
}

#[derive(Serialize, Deserialize)]
enum Record {
    Hard {
        term: u64,
        voted_for: Option<u64>,
    },
    Append(Vec<Entry>),
    /// Remove every entry with index >= the value.
    Truncate(u64),
}

pub struct RaftStore {
    file: File,
    fsync: bool,
    pub term: u64,
    pub voted_for: Option<u64>,
    entries: Vec<Entry>, // entries[i].index == i + 1
}

fn io(e: std::io::Error) -> Error {
    Error::Io(e.to_string())
}

impl RaftStore {
    pub fn open(path: &Path, fsync: bool) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)
            .map_err(io)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).map_err(io)?;
        let (mut term, mut voted_for, mut entries) = (0u64, None, Vec::<Entry>::new());
        let mut pos = 0usize;
        while pos + 8 <= buf.len() {
            let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap());
            if pos + 8 + len > buf.len() || crc32fast::hash(&buf[pos + 8..pos + 8 + len]) != crc {
                break;
            }
            let Ok(rec) = bincode::deserialize::<Record>(&buf[pos + 8..pos + 8 + len]) else {
                break;
            };
            match rec {
                Record::Hard {
                    term: t,
                    voted_for: v,
                } => {
                    term = t;
                    voted_for = v;
                }
                Record::Append(es) => {
                    for e in es {
                        entries.truncate(e.index as usize - 1);
                        entries.push(e);
                    }
                }
                Record::Truncate(from) => entries.truncate(from as usize - 1),
            }
            pos += 8 + len;
        }
        if pos < buf.len() {
            // drop the torn tail so later appends stay parseable
            file.set_len(pos as u64).map_err(io)?;
        }
        Ok(RaftStore {
            file,
            fsync,
            term,
            voted_for,
            entries,
        })
    }

    fn write(&mut self, recs: &[Record]) -> Result<()> {
        let mut out = Vec::new();
        for r in recs {
            let payload = bincode::serialize(r).map_err(|e| Error::Internal(e.to_string()))?;
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
            out.extend_from_slice(&payload);
        }
        self.file.write_all(&out).map_err(io)?;
        if self.fsync {
            self.file.sync_data().map_err(io)?;
        }
        Ok(())
    }

    pub fn last_index(&self) -> u64 {
        self.entries.len() as u64
    }

    pub fn term_at(&self, index: u64) -> Option<u64> {
        if index == 0 {
            Some(0)
        } else {
            self.entries.get(index as usize - 1).map(|e| e.term)
        }
    }

    pub fn last_term(&self) -> u64 {
        self.term_at(self.last_index()).unwrap_or(0)
    }

    pub fn get(&self, index: u64) -> Option<&Entry> {
        if index == 0 {
            None
        } else {
            self.entries.get(index as usize - 1)
        }
    }

    /// Entries in `[from, from + max)`.
    pub fn slice(&self, from: u64, max: usize) -> Vec<Entry> {
        let start = (from as usize).saturating_sub(1);
        self.entries.iter().skip(start).take(max).cloned().collect()
    }

    pub fn set_hard(&mut self, term: u64, voted_for: Option<u64>) -> Result<()> {
        self.write(&[Record::Hard { term, voted_for }])?;
        self.term = term;
        self.voted_for = voted_for;
        Ok(())
    }

    /// Truncate (if `truncate_from` is set) then append, with a single fsync.
    pub fn splice(&mut self, truncate_from: Option<u64>, new: Vec<Entry>) -> Result<()> {
        let mut recs = Vec::new();
        if let Some(f) = truncate_from {
            recs.push(Record::Truncate(f));
        }
        if !new.is_empty() {
            recs.push(Record::Append(new.clone()));
        }
        if recs.is_empty() {
            return Ok(());
        }
        self.write(&recs)?;
        if let Some(f) = truncate_from {
            self.entries.truncate(f as usize - 1);
        }
        self.entries.extend(new);
        Ok(())
    }

    pub fn append(&mut self, e: Entry) -> Result<()> {
        self.splice(None, vec![e])
    }
}
