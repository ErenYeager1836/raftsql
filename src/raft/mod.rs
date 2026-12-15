//! Raft (Ongaro & Ousterhout, "In Search of an Understandable Consensus
//! Algorithm") over real TCP, as a reimplementation informed by the author's
//! earlier in-process Go project `miniraft`.
//!
//! Implemented: leader election with randomized timeouts, log replication with
//! conflict backtracking (follower hints), the current-term commit rule,
//! durable term/vote/log with fsync, restart recovery, check-quorum
//! step-down, and linearizable reads via ReadIndex.
//!
//! NOT implemented: log compaction/snapshots, dynamic membership changes,
//! pre-vote, leadership transfer, batching/pipelining of proposals.

pub mod log;
pub mod rpc;

use crate::error::{Error, Result};
use crate::mvcc::{Mvcc, TxnManager, Version, WriteSet};
use log::{Command, Entry, RaftStore};
use rand::Rng;
use rpc::{Rpc, RpcResp};
use std::collections::{HashMap, HashSet};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct PeerConfig {
    pub id: u64,
    /// Address THIS node dials to reach the peer's Raft port (may be a fault-injecting proxy).
    pub raft_addr: String,
    /// The peer's client-facing SQL address, used for leader redirects.
    pub client_addr: String,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub id: u64,
    pub raft_listen: String,
    pub client_addr: String,
    pub peers: Vec<PeerConfig>,
    pub data_dir: std::path::PathBuf,
    pub election_timeout_ms: (u64, u64),
    pub heartbeat_ms: u64,
    pub fsync: bool,
    /// DELIBERATELY BROKEN mode used to validate the verification pipeline:
    /// serve reads from local applied state with no leadership check.
    pub stale_follower_reads: bool,
    /// DELIBERATELY BROKEN mode #2: a leader serves reads without the ReadIndex
    /// quorum confirmation, so a deposed/partitioned leader can return stale data.
    pub unsafe_skip_read_quorum: bool,
    pub request_timeout_ms: u64,
}

impl Config {
    pub fn new(id: u64, dir: std::path::PathBuf) -> Self {
        Config {
            id,
            raft_listen: String::new(),
            client_addr: String::new(),
            peers: vec![],
            data_dir: dir,
            election_timeout_ms: (300, 600),
            heartbeat_ms: 60,
            fsync: true,
            stale_follower_reads: false,
            unsafe_skip_read_quorum: false,
            request_timeout_ms: 3000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Follower,
    Candidate,
    Leader,
}

#[derive(Debug, Clone)]
pub struct Status {
    pub id: u64,
    pub role: Role,
    pub term: u64,
    pub leader: Option<u64>,
    pub leader_client_addr: Option<String>,
    pub commit_index: u64,
    pub last_applied: u64,
    pub last_log_index: u64,
}

struct Core {
    id: u64,
    peers: Vec<u64>,
    role: Role,
    leader_id: Option<u64>,
    store: RaftStore,
    commit_index: u64,
    last_applied: u64,
    election_deadline: Instant,
    votes: HashSet<u64>,
    next_index: HashMap<u64, u64>,
    match_index: HashMap<u64, u64>,
    ack_time: HashMap<u64, Instant>,
    last_sent: HashMap<u64, Instant>,
    kick: HashSet<u64>,
    vote_pending: HashSet<u64>,
    /// Index of this leader's no-op; reads need it committed.
    term_start_index: u64,
    waiting: HashSet<u64>,
    results: HashMap<u64, (u64, Result<()>)>,
    mvcc: Arc<Mvcc>,
    shutdown: bool,
}

struct Inner {
    core: Mutex<Core>,
    cv: Condvar,
    cfg: Config,
}

#[derive(Clone)]
pub struct RaftNode {
    inner: Arc<Inner>,
}

const MAX_BATCH: usize = 64;

impl Core {
    fn quorum(&self) -> usize {
        let cluster_size = self.peers.len() + 1;
        cluster_size / 2 + 1
    }

    fn term(&self) -> u64 {
        self.store.term
    }

    fn reset_election_timer(&mut self, cfg: &Config) {
        let ms =
            rand::thread_rng().gen_range(cfg.election_timeout_ms.0..=cfg.election_timeout_ms.1);
        self.election_deadline = Instant::now() + Duration::from_millis(ms);
    }

    fn become_follower(&mut self, term: u64, cfg: &Config) -> Result<()> {
        if term > self.store.term {
            self.store.set_hard(term, None)?;
        }
        if self.role != Role::Follower {
            self.role = Role::Follower;
        }
        self.votes.clear();
        self.vote_pending.clear();
        self.reset_election_timer(cfg);
        Ok(())
    }

    fn become_candidate(&mut self, cfg: &Config) -> Result<()> {
        let new_term = self.store.term + 1;
        self.store.set_hard(new_term, Some(self.id))?;
        self.role = Role::Candidate;
        self.leader_id = None;
        self.votes = HashSet::from([self.id]);
        self.vote_pending = self.peers.iter().copied().collect();
        self.reset_election_timer(cfg);
        if self.votes.len() >= self.quorum() {
            self.become_leader()?;
        }
        Ok(())
    }

    fn become_leader(&mut self) -> Result<()> {
        self.role = Role::Leader;
        self.leader_id = Some(self.id);
        self.vote_pending.clear();
        let last = self.store.last_index();
        let now = Instant::now();
        for &p in &self.peers {
            self.next_index.insert(p, last + 1);
            self.match_index.insert(p, 0);
            self.ack_time.insert(p, now); // grace period for check-quorum
            self.kick.insert(p);
        }
        let idx = last + 1;
        let term = self.store.term;
        self.store.append(Entry {
            index: idx,
            term,
            cmd: Command::Noop,
        })?;
        self.term_start_index = idx;
        self.maybe_advance_commit()?;
        Ok(())
    }

    /// Leader: find the highest index replicated on a majority *and from the
    /// current term* (Raft section 5.4.2), then apply.
    fn maybe_advance_commit(&mut self) -> Result<()> {
        if self.role != Role::Leader {
            return Ok(());
        }
        let mut matches: Vec<u64> = self
            .peers
            .iter()
            .map(|p| self.match_index.get(p).copied().unwrap_or(0))
            .collect();
        matches.push(self.store.last_index());
        matches.sort_unstable_by(|a, b| b.cmp(a));
        let candidate = matches[self.quorum() - 1];
        if candidate > self.commit_index && self.store.term_at(candidate) == Some(self.store.term) {
            self.commit_index = candidate;
        }
        self.apply_committed()
    }

    fn apply_committed(&mut self) -> Result<()> {
        while self.last_applied < self.commit_index {
            let idx = self.last_applied + 1;
            let entry = self
                .store
                .get(idx)
                .expect("committed entry present")
                .clone();
            let outcome: Result<()> = match &entry.cmd {
                Command::Noop => self.mvcc.mark_applied(idx),
                Command::Commit { start, writes } => {
                    match self.mvcc.apply_commit(idx, *start, writes) {
                        Ok(()) => Ok(()),
                        Err(Error::Conflict(m)) => {
                            self.mvcc.mark_applied(idx)?;
                            Err(Error::Conflict(m))
                        }
                        Err(e) => return Err(e),
                    }
                }
            };
            self.last_applied = idx;
            if self.waiting.remove(&idx) {
                self.results.insert(idx, (entry.term, outcome));
            }
        }
        Ok(())
    }

    fn leader_hint_addr(&self, cfg: &Config) -> Option<String> {
        let l = self.leader_id?;
        if l == self.id {
            return Some(cfg.client_addr.clone());
        }
        cfg.peers
            .iter()
            .find(|p| p.id == l)
            .map(|p| p.client_addr.clone())
    }

    fn not_leader(&self, cfg: &Config) -> Error {
        Error::NotLeader(self.leader_hint_addr(cfg))
    }
}

impl RaftNode {
    /// Open durable state, start background threads and begin participating.
    pub fn start(cfg: Config, mvcc: Arc<Mvcc>) -> Result<RaftNode> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        let store = RaftStore::open(&cfg.data_dir.join("raft.log"), cfg.fsync)?;
        let applied = mvcc.applied()?;
        let mut core = Core {
            id: cfg.id,
            peers: cfg.peers.iter().map(|p| p.id).collect(),
            role: Role::Follower,
            leader_id: None,
            store,
            commit_index: applied,
            last_applied: applied,
            election_deadline: Instant::now(),
            votes: HashSet::new(),
            next_index: HashMap::new(),
            match_index: HashMap::new(),
            ack_time: HashMap::new(),
            last_sent: HashMap::new(),
            kick: HashSet::new(),
            vote_pending: HashSet::new(),
            term_start_index: u64::MAX,
            waiting: HashSet::new(),
            results: HashMap::new(),
            mvcc,
            shutdown: false,
        };
        if applied > core.store.last_index() {
            return Err(Error::Internal(format!(
                "state machine is at {applied} but the Raft log ends at {}; refusing to start",
                core.store.last_index()
            )));
        }
        core.reset_election_timer(&cfg);
        let node = RaftNode {
            inner: Arc::new(Inner {
                core: Mutex::new(core),
                cv: Condvar::new(),
                cfg,
            }),
        };
        let listener = TcpListener::bind(&node.inner.cfg.raft_listen)?;
        node.spawn_listener(listener);
        node.spawn_ticker();
        for p in node.inner.cfg.peers.clone() {
            node.spawn_replicator(p);
        }
        // a single-node cluster elects itself on the first tick
        Ok(node)
    }

    fn lock(&self) -> MutexGuard<'_, Core> {
        self.inner.core.lock().unwrap()
    }

    pub fn config(&self) -> &Config {
        &self.inner.cfg
    }

    pub fn status(&self) -> Status {
        let g = self.lock();
        Status {
            id: g.id,
            role: g.role,
            term: g.term(),
            leader: g.leader_id,
            leader_client_addr: g.leader_hint_addr(&self.inner.cfg),
            commit_index: g.commit_index,
            last_applied: g.last_applied,
            last_log_index: g.store.last_index(),
        }
    }

    // ---- background threads -------------------------------------------

    fn spawn_listener(&self, listener: TcpListener) {
        let node = self.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { continue };
                let node = node.clone();
                thread::spawn(move || node.serve_peer(stream));
            }
        });
    }

    fn serve_peer(&self, mut stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        loop {
            let Ok(req) = rpc::read_frame::<Rpc, _>(&mut stream) else {
                return;
            };
            let resp = match self.handle_rpc(req) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("raft[{}]: fatal error handling rpc: {e}", self.inner.cfg.id);
                    std::process::exit(70);
                }
            };
            if rpc::write_frame(&mut stream, &resp).is_err() {
                return;
            }
        }
    }

    fn spawn_ticker(&self) {
        let node = self.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(10));
            let mut g = node.lock();
            if g.shutdown {
                return;
            }
            let cfg = &node.inner.cfg;
            let now = Instant::now();
            match g.role {
                Role::Leader => {
                    // check-quorum: a leader that cannot hear from a majority steps down
                    let limit = Duration::from_millis(cfg.election_timeout_ms.1 * 2);
                    let fresh = g
                        .peers
                        .iter()
                        .filter(|p| {
                            g.ack_time
                                .get(p)
                                .is_some_and(|t| now.duration_since(*t) < limit)
                        })
                        .count()
                        + 1;
                    if fresh < g.quorum() {
                        let t = g.term();
                        if let Err(e) = g.become_follower(t, cfg) {
                            eprintln!("raft: {e}");
                            std::process::exit(70);
                        }
                        g.leader_id = None;
                        node.inner.cv.notify_all();
                    }
                }
                _ => {
                    if now >= g.election_deadline {
                        if let Err(e) = g.become_candidate(cfg) {
                            eprintln!("raft: {e}");
                            std::process::exit(70);
                        }
                        node.inner.cv.notify_all();
                    }
                }
            }
        });
    }

    fn spawn_replicator(&self, peer: PeerConfig) {
        let node = self.clone();
        thread::spawn(move || node.replicate_loop(peer));
    }

    fn replicate_loop(&self, peer: PeerConfig) {
        let cfg = &self.inner.cfg;
        let hb = Duration::from_millis(cfg.heartbeat_ms);
        let mut conn: Option<TcpStream> = None;
        loop {
            // ---- decide what to send (under the lock) ----
            let (req, term, sent_at) = {
                let mut g = self.lock();
                loop {
                    if g.shutdown {
                        return;
                    }
                    let now = Instant::now();
                    match g.role {
                        Role::Leader => {
                            let last = g.last_sent.get(&peer.id).copied();
                            let due = last.is_none_or(|t| now.duration_since(t) >= hb);
                            let next = g.next_index.get(&peer.id).copied().unwrap_or(1);
                            let has_more = next <= g.store.last_index();
                            if due || g.kick.contains(&peer.id) || has_more {
                                g.kick.remove(&peer.id);
                                g.last_sent.insert(peer.id, now);
                                let prev = next - 1;
                                let req = Rpc::AppendEntries {
                                    term: g.term(),
                                    leader: g.id,
                                    prev_index: prev,
                                    prev_term: g.store.term_at(prev).unwrap_or(0),
                                    entries: g.store.slice(next, MAX_BATCH),
                                    leader_commit: g.commit_index,
                                };
                                break (req, g.term(), now);
                            }
                        }
                        Role::Candidate => {
                            if g.vote_pending.contains(&peer.id) {
                                let req = Rpc::RequestVote {
                                    term: g.term(),
                                    candidate: g.id,
                                    last_log_index: g.store.last_index(),
                                    last_log_term: g.store.last_term(),
                                };
                                break (req, g.term(), now);
                            }
                        }
                        Role::Follower => {}
                    }
                    g = self
                        .inner
                        .cv
                        .wait_timeout(g, Duration::from_millis(5))
                        .unwrap()
                        .0;
                }
            };

            // ---- network I/O without the lock ----
            let resp = (|| -> std::io::Result<RpcResp> {
                if conn.is_none() {
                    let addr: std::net::SocketAddr = peer.raft_addr.parse().map_err(|e| {
                        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{e}"))
                    })?;
                    let s = TcpStream::connect_timeout(&addr, Duration::from_millis(200))?;
                    s.set_nodelay(true)?;
                    s.set_read_timeout(Some(Duration::from_millis(500)))?;
                    s.set_write_timeout(Some(Duration::from_millis(500)))?;
                    conn = Some(s);
                }
                let s = conn.as_mut().unwrap();
                rpc::write_frame(s, &req)?;
                rpc::read_frame::<RpcResp, _>(s)
            })();
            let resp = match resp {
                Ok(r) => r,
                Err(_) => {
                    conn = None;
                    thread::sleep(Duration::from_millis(40));
                    continue;
                }
            };

            // ---- process the response ----
            let mut g = self.lock();
            if let Err(e) = self.on_response(&mut g, &peer, term, sent_at, &req, resp) {
                eprintln!("raft[{}]: fatal: {e}", cfg.id);
                std::process::exit(70);
            }
            self.inner.cv.notify_all();
        }
    }

    fn on_response(
        &self,
        g: &mut Core,
        peer: &PeerConfig,
        sent_term: u64,
        sent_at: Instant,
        req: &Rpc,
        resp: RpcResp,
    ) -> Result<()> {
        let cfg = &self.inner.cfg;
        let resp_term = match &resp {
            RpcResp::Vote { term, .. } | RpcResp::Append { term, .. } => *term,
        };
        if resp_term > g.term() {
            g.become_follower(resp_term, cfg)?;
            g.leader_id = None;
            return Ok(());
        }
        if g.term() != sent_term {
            return Ok(()); // stale response from an earlier term
        }
        match (req, resp) {
            (Rpc::RequestVote { .. }, RpcResp::Vote { granted, .. }) => {
                if g.role == Role::Candidate {
                    g.vote_pending.remove(&peer.id);
                    if granted {
                        g.votes.insert(peer.id);
                        if g.votes.len() >= g.quorum() {
                            g.become_leader()?;
                        }
                    }
                }
            }
            (
                Rpc::AppendEntries {
                    prev_index,
                    entries,
                    ..
                },
                RpcResp::Append {
                    success,
                    match_index,
                    hint,
                    ..
                },
            ) => {
                if g.role != Role::Leader {
                    return Ok(());
                }
                // Any same-term reply proves the peer accepted us as leader as of `sent_at`.
                g.ack_time.insert(peer.id, sent_at);
                if success {
                    let _ = match_index;
                    let new_match = *prev_index + entries.len() as u64;
                    let cur = g.match_index.get(&peer.id).copied().unwrap_or(0);
                    if new_match > cur {
                        g.match_index.insert(peer.id, new_match);
                    }
                    let m = g.match_index[&peer.id];
                    g.next_index.insert(peer.id, m + 1);
                    g.maybe_advance_commit()?;
                } else {
                    let next = g.next_index.get(&peer.id).copied().unwrap_or(1);
                    let new_next = hint.min(next.saturating_sub(1)).max(1);
                    g.next_index.insert(peer.id, new_next);
                    g.kick.insert(peer.id);
                }
            }
            _ => {}
        }
        Ok(())
    }

    // ---- RPC handlers (follower side) ------------------------------------

    fn handle_rpc(&self, rpc: Rpc) -> Result<RpcResp> {
        let cfg = &self.inner.cfg;
        let mut g = self.lock();
        let resp = match rpc {
            Rpc::RequestVote {
                term,
                candidate,
                last_log_index,
                last_log_term,
            } => {
                if term < g.term() {
                    RpcResp::Vote {
                        term: g.term(),
                        granted: false,
                    }
                } else {
                    if term > g.term() {
                        g.become_follower(term, cfg)?;
                        g.leader_id = None;
                    }
                    let up_to_date = last_log_term > g.store.last_term()
                        || (last_log_term == g.store.last_term()
                            && last_log_index >= g.store.last_index());
                    let can_vote =
                        g.store.voted_for.is_none() || g.store.voted_for == Some(candidate);
                    if can_vote && up_to_date {
                        let t = g.term();
                        g.store.set_hard(t, Some(candidate))?; // durable before replying
                        g.reset_election_timer(cfg);
                        RpcResp::Vote {
                            term: t,
                            granted: true,
                        }
                    } else {
                        RpcResp::Vote {
                            term: g.term(),
                            granted: false,
                        }
                    }
                }
            }
            Rpc::AppendEntries {
                term,
                leader,
                prev_index,
                prev_term,
                entries,
                leader_commit,
            } => {
                if term < g.term() {
                    RpcResp::Append {
                        term: g.term(),
                        success: false,
                        match_index: 0,
                        hint: 1,
                    }
                } else {
                    if term > g.term() || g.role != Role::Follower {
                        g.become_follower(term, cfg)?;
                    }
                    g.leader_id = Some(leader);
                    g.reset_election_timer(cfg);
                    let last = g.store.last_index();
                    if prev_index > last {
                        RpcResp::Append {
                            term: g.term(),
                            success: false,
                            match_index: 0,
                            hint: last + 1,
                        }
                    } else if g.store.term_at(prev_index) != Some(prev_term) {
                        // back up to the first index of the conflicting term
                        let bad = g.store.term_at(prev_index).unwrap_or(0);
                        let mut i = prev_index;
                        while i > 1 && g.store.term_at(i - 1) == Some(bad) {
                            i -= 1;
                        }
                        RpcResp::Append {
                            term: g.term(),
                            success: false,
                            match_index: 0,
                            hint: i,
                        }
                    } else {
                        // first entry that is missing or conflicts with our log
                        let mut truncate_from = None;
                        let mut new = Vec::new();
                        for (k, e) in entries.iter().enumerate() {
                            match g.store.term_at(e.index) {
                                Some(t) if t == e.term => continue,
                                Some(_) => truncate_from = Some(e.index),
                                None => {}
                            }
                            new.extend_from_slice(&entries[k..]);
                            break;
                        }
                        g.store.splice(truncate_from, new)?;
                        let last_new = prev_index + entries.len() as u64;
                        if leader_commit > g.commit_index {
                            g.commit_index = leader_commit.min(last_new);
                        }
                        g.apply_committed()?;
                        RpcResp::Append {
                            term: g.term(),
                            success: true,
                            match_index: last_new,
                            hint: 0,
                        }
                    }
                }
            }
        };
        self.inner.cv.notify_all();
        Ok(resp)
    }

    // ---- client-facing operations ----------------------------------------

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.inner.cfg.request_timeout_ms)
    }

    /// Append a command as leader. Returns (index, term). `Err(NotLeader)` means
    /// nothing was appended (definitely not applied).
    pub fn propose(&self, cmd: Command) -> Result<(u64, u64)> {
        let cfg = &self.inner.cfg;
        let mut g = self.lock();
        if g.role != Role::Leader {
            return Err(g.not_leader(cfg));
        }
        let term = g.term();
        let index = g.store.last_index() + 1;
        g.store.append(Entry { index, term, cmd })?;
        g.waiting.insert(index);
        for p in g.peers.clone() {
            g.kick.insert(p);
        }
        g.maybe_advance_commit()?;
        self.inner.cv.notify_all();
        Ok((index, term))
    }

    /// Wait for a proposed entry to be applied and return its outcome.
    pub fn wait_applied(&self, index: u64, term: u64) -> Result<()> {
        let deadline = Instant::now() + self.timeout();
        let mut g = self.lock();
        loop {
            if let Some((entry_term, outcome)) = g.results.remove(&index) {
                if entry_term != term {
                    // our entry was overwritten by another leader's: definitely not applied
                    return Err(Error::NotLeader(g.leader_hint_addr(&self.inner.cfg)));
                }
                return outcome;
            }
            let now = Instant::now();
            if now >= deadline || g.shutdown {
                g.waiting.remove(&index);
                return Err(Error::Indeterminate("timed out waiting for commit".into()));
            }
            if g.term() != term || g.role != Role::Leader {
                // Leadership moved on: the next leader may or may not commit this entry.
                g.waiting.remove(&index);
                return Err(Error::Indeterminate(
                    "leadership changed before the entry was committed".into(),
                ));
            }
            g = self
                .inner
                .cv
                .wait_timeout(g, (deadline - now).min(Duration::from_millis(20)))
                .unwrap()
                .0;
        }
    }

    /// Linearizable read point (ReadIndex): returns an applied version that
    /// reflects every write acknowledged before this call started.
    pub fn read_index(&self) -> Result<Version> {
        let cfg = &self.inner.cfg;
        let deadline = Instant::now() + self.timeout();
        let mut g = self.lock();
        if cfg.stale_follower_reads {
            // BROKEN VARIANT (for validating the checker): no leadership check, no quorum.
            return Ok(g.last_applied);
        }
        if g.role != Role::Leader {
            return Err(g.not_leader(cfg));
        }
        let term = g.term();
        macro_rules! check {
            () => {
                if g.role != Role::Leader || g.term() != term {
                    return Err(g.not_leader(cfg));
                }
                if Instant::now() >= deadline {
                    return Err(Error::Indeterminate("read timed out".into()));
                }
            };
        }
        // 1. the leader must have committed an entry of its own term
        while g.commit_index < g.term_start_index {
            check!();
            g = self
                .inner
                .cv
                .wait_timeout(g, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        let read_idx = g.commit_index;
        // 2. confirm leadership with a heartbeat round that starts after now
        let t0 = Instant::now();
        for p in g.peers.clone() {
            g.kick.insert(p);
        }
        self.inner.cv.notify_all();
        loop {
            check!();
            if cfg.unsafe_skip_read_quorum {
                break; // BROKEN: trust local belief of leadership
            }
            let acks = 1 + g
                .peers
                .iter()
                .filter(|p| g.ack_time.get(p).is_some_and(|t| *t >= t0))
                .count();
            if acks >= g.quorum() {
                break;
            }
            g = self
                .inner
                .cv
                .wait_timeout(g, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        // 3. wait for the state machine to catch up to the read index
        while g.last_applied < read_idx {
            check!();
            g = self
                .inner
                .cv
                .wait_timeout(g, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        Ok(g.last_applied)
    }
}

/// [`TxnManager`] backed by a Raft group: snapshot points come from ReadIndex,
/// commits go through the replicated log.
pub struct RaftTxnManager {
    pub node: RaftNode,
    mvcc: Arc<Mvcc>,
}

impl RaftTxnManager {
    pub fn new(node: RaftNode, mvcc: Arc<Mvcc>) -> Arc<Self> {
        Arc::new(RaftTxnManager { node, mvcc })
    }
}

impl TxnManager for RaftTxnManager {
    fn mvcc(&self) -> &Arc<Mvcc> {
        &self.mvcc
    }
    fn begin_version(&self) -> Result<Version> {
        self.node.read_index()
    }
    fn commit(&self, start: Version, writes: WriteSet) -> Result<Version> {
        let (index, term) = self.node.propose(Command::Commit { start, writes })?;
        self.node.wait_applied(index, term)?;
        Ok(index)
    }
}
