//! Wire format for Raft peer RPCs: u32 length prefix + bincode.

use super::log::Entry;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{Error, ErrorKind, Read, Result, Write};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Rpc {
    RequestVote {
        term: u64,
        candidate: u64,
        last_log_index: u64,
        last_log_term: u64,
    },
    AppendEntries {
        term: u64,
        leader: u64,
        prev_index: u64,
        prev_term: u64,
        entries: Vec<Entry>,
        leader_commit: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RpcResp {
    Vote {
        term: u64,
        granted: bool,
    },
    /// `hint` is the follower's suggestion for the leader's next `next_index` on failure.
    Append {
        term: u64,
        success: bool,
        match_index: u64,
        hint: u64,
    },
}

const MAX_FRAME: usize = 64 << 20;

pub fn write_frame<T: Serialize, W: Write>(w: &mut W, msg: &T) -> Result<()> {
    let payload =
        bincode::serialize(msg).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let mut buf = Vec::with_capacity(payload.len() + 4);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&payload);
    w.write_all(&buf)?;
    w.flush()
}

pub fn read_frame<T: DeserializeOwned, R: Read>(r: &mut R) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(Error::new(ErrorKind::InvalidData, "frame too large"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    bincode::deserialize(&buf).map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))
}
