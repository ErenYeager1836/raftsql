//! Client protocol: newline-delimited JSON over TCP. One TCP connection is
//! one SQL session (so `BEGIN ... COMMIT` state lives with the connection).

use crate::error::{Error, Result};
use crate::mvcc::TxnManager;
use crate::raft::{RaftNode, Role};
use crate::sql::{QueryResult, Session};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// One or more `;`-separated statements.
    Sql(String),
    Status,
    /// CRC of every live key/value visible at the given version (replica-convergence check).
    Digest(u64),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusInfo {
    pub id: u64,
    pub role: String,
    pub term: u64,
    pub leader: Option<u64>,
    pub leader_client_addr: Option<String>,
    pub commit_index: u64,
    pub last_applied: u64,
    pub last_log_index: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Results(Vec<QueryResult>),
    Error(Error),
    Status(StatusInfo),
    Digest { applied: u64, crc: u32, keys: u64 },
}

pub fn serve_clients(listener: TcpListener, mgr: Arc<dyn TxnManager>, node: Option<RaftNode>) {
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let mgr = mgr.clone();
        let node = node.clone();
        thread::spawn(move || handle_conn(stream, mgr, node));
    }
}

fn status_info(node: &RaftNode) -> StatusInfo {
    let s = node.status();
    StatusInfo {
        id: s.id,
        role: match s.role {
            Role::Leader => "leader",
            Role::Follower => "follower",
            Role::Candidate => "candidate",
        }
        .into(),
        term: s.term,
        leader: s.leader,
        leader_client_addr: s.leader_client_addr,
        commit_index: s.commit_index,
        last_applied: s.last_applied,
        last_log_index: s.last_log_index,
    }
}

fn session_mvcc(mgr: &Arc<dyn TxnManager>) -> Arc<crate::mvcc::Mvcc> {
    mgr.mvcc().clone()
}

fn handle_conn(stream: TcpStream, mgr: Arc<dyn TxnManager>, node: Option<RaftNode>) {
    let _ = stream.set_nodelay(true);
    let mut session = Session::new(mgr.clone());
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Err(e) => Response::Error(Error::Parse(format!("bad request: {e}"))),
            Ok(Request::Status) => match &node {
                Some(n) => Response::Status(status_info(n)),
                None => Response::Error(Error::Unsupported("status needs a cluster node".into())),
            },
            Ok(Request::Digest(v)) => {
                let m = session_mvcc(&mgr);
                match m.applied() {
                    Ok(a) if a >= v => match m.scan_at(b"", None, v) {
                        Ok(kvs) => {
                            let mut h = crc32fast::Hasher::new();
                            for (k, val) in &kvs {
                                h.update(&(k.len() as u32).to_le_bytes());
                                h.update(k);
                                h.update(&(val.len() as u32).to_le_bytes());
                                h.update(val);
                            }
                            Response::Digest {
                                applied: a,
                                crc: h.finalize(),
                                keys: kvs.len() as u64,
                            }
                        }
                        Err(e) => Response::Error(e),
                    },
                    Ok(a) => {
                        Response::Error(Error::Semantic(format!("applied {a} < requested {v}")))
                    }
                    Err(e) => Response::Error(e),
                }
            }
            Ok(Request::Sql(sql)) => match session.execute(&sql) {
                Ok(r) => Response::Results(r),
                Err(e) => Response::Error(e),
            },
        };
        let mut out = serde_json::to_string(&resp).unwrap_or_else(|e| {
            serde_json::to_string(&Response::Error(Error::Internal(format!("encode: {e}"))))
                .unwrap()
        });
        out.push('\n');
        if writer.write_all(out.as_bytes()).is_err() {
            return;
        }
    }
}

/// One TCP connection to one server. No retries: callers see exactly what happened.
pub struct Conn {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Conn {
    pub fn connect(addr: &str, timeout: Duration) -> std::io::Result<Conn> {
        let sa = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad address"))?;
        let s = TcpStream::connect_timeout(&sa, timeout)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        Ok(Conn {
            reader: BufReader::new(s.try_clone()?),
            writer: s,
        })
    }

    pub fn set_timeout(&self, t: Duration) {
        let _ = self.writer.set_read_timeout(Some(t));
    }

    pub fn request(&mut self, req: &Request) -> std::io::Result<Response> {
        let mut s = serde_json::to_string(req)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        s.push('\n');
        self.writer.write_all(s.as_bytes())?;
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed",
            ));
        }
        serde_json::from_str(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    pub fn sql(&mut self, sql: &str) -> std::io::Result<Response> {
        self.request(&Request::Sql(sql.to_string()))
    }
}

/// Convenience client that follows leader redirects. Statements outside a
/// transaction are retried on `NotLeader` (a definite, nothing-happened
/// failure); I/O errors and `Indeterminate` are surfaced, never retried.
pub struct Client {
    addrs: Vec<String>,
    cur: Option<(String, Conn)>,
    in_txn: bool,
    timeout: Duration,
}

impl Client {
    pub fn new(addrs: Vec<String>) -> Client {
        Client {
            addrs,
            cur: None,
            in_txn: false,
            timeout: Duration::from_secs(10),
        }
    }

    pub fn current_addr(&self) -> Option<&str> {
        self.cur.as_ref().map(|(a, _)| a.as_str())
    }

    fn ensure(&mut self, prefer: Option<String>, attempt: usize) -> Result<()> {
        if self.cur.is_some() && prefer.is_none() {
            return Ok(());
        }
        let mut cands: Vec<String> = prefer.into_iter().collect();
        cands.extend(
            self.addrs
                .iter()
                .cycle()
                .skip(attempt)
                .take(self.addrs.len())
                .cloned(),
        );
        for a in cands {
            if let Ok(c) = Conn::connect(&a, Duration::from_millis(500)) {
                c.set_timeout(self.timeout);
                self.cur = Some((a, c));
                return Ok(());
            }
        }
        Err(Error::Io("no server reachable".into()))
    }

    pub fn execute(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let mut prefer = None;
        for attempt in 0..12 {
            self.ensure(prefer.take(), attempt)?;
            let (_, conn) = self.cur.as_mut().unwrap();
            match conn.sql(sql) {
                Err(e) => {
                    self.cur = None;
                    self.in_txn = false;
                    return Err(Error::Io(e.to_string()));
                }
                Ok(Response::Results(r)) => {
                    let up = sql.trim().to_ascii_uppercase();
                    if up.starts_with("BEGIN") {
                        self.in_txn = true;
                    } else if up.starts_with("COMMIT") || up.starts_with("ROLLBACK") {
                        self.in_txn = false;
                    }
                    return Ok(r);
                }
                Ok(Response::Error(Error::NotLeader(hint))) if !self.in_txn => {
                    self.cur = None;
                    if hint.is_none() {
                        thread::sleep(Duration::from_millis(150));
                    }
                    prefer = hint;
                }
                Ok(Response::Error(e)) => {
                    let up = sql.trim().to_ascii_uppercase();
                    if matches!(e, Error::Conflict(_)) && up.starts_with("COMMIT") {
                        self.in_txn = false;
                    }
                    return Err(e);
                }
                Ok(_) => return Err(Error::Internal("unexpected response".into())),
            }
        }
        Err(Error::Io("could not find a leader".into()))
    }
}
