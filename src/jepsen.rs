//! Jepsen-style fault-injection test harness (local processes).
//!
//! * starts an N-node cluster of real `raftsql-server` processes whose Raft
//!   links go through [`Proxy`] instances,
//! * runs concurrent clients (register read/write/CAS, or bank transfers),
//! * injects faults: `kill -9` + restart, SIGSTOP/SIGCONT, network partitions
//!   and delays via the proxies,
//! * records every operation's invocation/completion time and outcome, and
//! * checks the history with [`crate::lincheck`] (registers) or checks the
//!   total-balance invariant (bank).
//!
//! Outcome classification (this is what keeps the checker honest):
//!  * response OK                         -> completed op
//!  * `NotLeader`, `Conflict`, connect failed before sending -> definite failure, op had no effect
//!  * `Indeterminate`, timeout, connection dropped after sending -> unknown outcome (`ret = None`)

use crate::error::Error;
use crate::lincheck::{self, Input, Op, Output, Verdict};
use crate::proxy::{Mode, Proxy};
use crate::server::{Conn, Request, Response};
use crate::sql::QueryResult;
use crate::value::Value;
use rand::{rngs::StdRng, Rng, SeedableRng};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Register,
    Bank,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub workload: Workload,
    pub nodes: usize,
    pub seed: u64,
    pub duration: Duration,
    pub clients: usize,
    pub keys: usize,
    pub base_port: u16,
    pub dir: PathBuf,
    pub server_bin: PathBuf,
    pub stale_follower_reads: bool,
    pub unsafe_skip_read_quorum: bool,
    pub nemesis: bool,
    pub check_budget: u64,
    /// Override the servers' election timeout range (ms); shorter means more elections.
    pub election_ms: Option<(u64, u64)>,
    /// The last `reader_clients` register clients only ever read (they keep reading from
    /// whichever node they are attached to, even an isolated one).
    pub reader_clients: usize,
    /// Only ever isolate the current leader (repeatedly) instead of the mixed fault schedule.
    pub leader_isolation_only: bool,
    /// Probability, per operation, that a client drops its connection and attaches to a random node.
    /// 0 means clients stay on whichever node they found (typically all on the leader).
    pub reattach_prob: f64,
    /// Client-side per-request timeout in ms (an expired write becomes an unknown-outcome op).
    pub op_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Report {
    pub workload: String,
    pub seed: u64,
    pub nodes: usize,
    pub clients: usize,
    pub stale_follower_reads: bool,
    pub unsafe_skip_read_quorum: bool,
    pub duration_s: f64,
    pub ops_ok: u64,
    pub ops_failed_definite: u64,
    pub ops_unknown: u64,
    pub history_ops_checked: u64,
    pub faults: BTreeMap<String, u64>,
    /// Timeline of injected faults (seconds since the run started).
    pub fault_log: Vec<String>,
    /// "linearizable" | "VIOLATION" | "unknown" | "n/a"
    pub verdict: String,
    pub violation_detail: Option<String>,
    pub check_seconds: f64,
    // bank
    pub transfers_committed: u64,
    pub transfers_conflicted: u64,
    pub audits: u64,
    pub invariant_violations: Vec<String>,
    pub final_total: Option<i64>,
    pub replicas_converged: Option<bool>,
}

struct Node {
    child: Option<Child>,
    paused: bool,
}

pub struct Cluster {
    opts: Options,
    nodes: Mutex<Vec<Node>>,
    proxies: Vec<Vec<Option<Proxy>>>, // [from][to], 1-based ids (index 0 unused)
}

impl Cluster {
    pub fn client_addr(&self, i: usize) -> String {
        format!("127.0.0.1:{}", self.opts.base_port as usize + i)
    }
    fn raft_addr(&self, i: usize) -> String {
        format!("127.0.0.1:{}", self.opts.base_port as usize + 100 + i)
    }
    fn proxy_addr(&self, from: usize, to: usize) -> String {
        format!(
            "127.0.0.1:{}",
            self.opts.base_port as usize + 200 + from * 10 + to
        )
    }

    #[allow(clippy::needless_range_loop)]
    pub fn start(opts: Options) -> std::io::Result<Cluster> {
        let n = opts.nodes;
        std::fs::create_dir_all(&opts.dir)?;
        let mut proxies = vec![vec![None; n + 1]; n + 1];
        let tmp = Cluster {
            opts: opts.clone(),
            nodes: Mutex::new(vec![]),
            proxies: vec![],
        };
        for from in 1..=n {
            for to in 1..=n {
                if from != to {
                    proxies[from][to] =
                        Some(Proxy::start(&tmp.proxy_addr(from, to), &tmp.raft_addr(to))?);
                }
            }
        }
        let c = Cluster {
            opts,
            nodes: Mutex::new(
                (0..=n)
                    .map(|_| Node {
                        child: None,
                        paused: false,
                    })
                    .collect(),
            ),
            proxies,
        };
        for i in 1..=n {
            c.spawn_node(i)?;
        }
        Ok(c)
    }

    fn spawn_node(&self, i: usize) -> std::io::Result<()> {
        let o = &self.opts;
        let mut cmd = Command::new(&o.server_bin);
        cmd.arg("--id").arg(i.to_string());
        cmd.arg("--data-dir").arg(o.dir.join(format!("n{i}")));
        cmd.arg("--raft-listen").arg(self.raft_addr(i));
        cmd.arg("--client-listen").arg(self.client_addr(i));
        for j in 1..=o.nodes {
            if j != i {
                cmd.arg("--peer").arg(format!(
                    "{j}={}@{}",
                    self.proxy_addr(i, j),
                    self.client_addr(j)
                ));
            }
        }
        if o.stale_follower_reads {
            cmd.arg("--stale-follower-reads");
        }
        if o.unsafe_skip_read_quorum {
            cmd.arg("--unsafe-skip-read-quorum");
        }
        if let Some((a, b)) = o.election_ms {
            cmd.arg("--election-ms").arg(format!("{a},{b}"));
            cmd.arg("--heartbeat-ms").arg((a / 5).max(10).to_string());
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(o.dir.join(format!("n{i}.log")))?;
        cmd.stdout(Stdio::null()).stderr(Stdio::from(log));
        let child = cmd.spawn()?;
        let mut nodes = self.nodes.lock().unwrap();
        nodes[i] = Node {
            child: Some(child),
            paused: false,
        };
        Ok(())
    }

    pub fn kill9(&self, i: usize) {
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(mut c) = nodes[i].child.take() {
            let _ = c.kill(); // SIGKILL
            let _ = c.wait();
        }
        nodes[i].paused = false;
    }

    pub fn restart(&self, i: usize) {
        if self.is_up(i) {
            return;
        }
        // the old process may still hold the ports for a moment
        for _ in 0..50 {
            if self.spawn_node(i).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn signal(&self, i: usize, sig: &str) {
        let nodes = self.nodes.lock().unwrap();
        if let Some(c) = &nodes[i].child {
            let _ = Command::new("kill")
                .arg(format!("-{sig}"))
                .arg(c.id().to_string())
                .status();
        }
    }

    pub fn pause(&self, i: usize) {
        self.signal(i, "STOP");
        self.nodes.lock().unwrap()[i].paused = true;
    }

    pub fn resume(&self, i: usize) {
        self.signal(i, "CONT");
        self.nodes.lock().unwrap()[i].paused = false;
    }

    pub fn is_up(&self, i: usize) -> bool {
        self.nodes.lock().unwrap()[i].child.is_some()
    }

    fn is_paused(&self, i: usize) -> bool {
        self.nodes.lock().unwrap()[i].paused
    }

    pub fn set_link(&self, from: usize, to: usize, mode: Mode) {
        if let Some(p) = &self.proxies[from][to] {
            p.set_mode(mode);
        }
    }

    pub fn heal_network(&self) {
        for from in 1..=self.opts.nodes {
            for to in 1..=self.opts.nodes {
                self.set_link(from, to, Mode::Pass);
            }
        }
    }

    /// Cut every link between `a` and `b` in both directions.
    pub fn partition(&self, a: &[usize], b: &[usize], mode: Mode) {
        for &x in a {
            for &y in b {
                self.set_link(x, y, mode);
                self.set_link(y, x, mode);
            }
        }
    }

    pub fn status(&self, i: usize) -> Option<crate::server::StatusInfo> {
        let mut c = Conn::connect(&self.client_addr(i), Duration::from_millis(300)).ok()?;
        c.set_timeout(Duration::from_millis(500));
        match c.request(&Request::Status).ok()? {
            Response::Status(s) => Some(s),
            _ => None,
        }
    }

    pub fn find_leader(&self) -> Option<usize> {
        (1..=self.opts.nodes).find(|&i| self.status(i).is_some_and(|s| s.role == "leader"))
    }

    pub fn shutdown(&self) {
        if self.nodes.lock().unwrap().is_empty() {
            return; // placeholder used only to compute addresses
        }
        for i in 1..=self.opts.nodes {
            if self.is_paused(i) {
                self.resume(i);
            }
            self.kill9(i);
        }
        for row in &self.proxies {
            for p in row.iter().flatten() {
                p.shutdown();
            }
        }
    }

    fn client_addrs(&self) -> Vec<String> {
        (1..=self.opts.nodes).map(|i| self.client_addr(i)).collect()
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---- recording -----------------------------------------------------------

struct Recorder {
    epoch: Instant,
    ops: Mutex<Vec<Op>>,
    ok: AtomicU64,
    failed: AtomicU64,
    unknown: AtomicU64,
}

impl Recorder {
    fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }
}

enum Outcome {
    Done(Output),
    Failed,
    Unknown,
}

fn classify_error(e: &Error) -> Outcome {
    match e {
        Error::Indeterminate(_) | Error::Io(_) | Error::Internal(_) => Outcome::Unknown,
        _ => Outcome::Failed, // NotLeader, Conflict, Semantic...: the statement did not take effect
    }
}

/// Execute one register op over `conn`. Returns the outcome.
/// The bool is true when the connection hit an I/O error or timeout: its framing can no longer be
/// trusted (a late reply would be read as the answer to the *next* request), so the caller must drop it.
fn register_op(conn: &mut Conn, key: i64, input: &Input) -> (Outcome, bool) {
    let sql = match input {
        Input::Read => format!("SELECT v FROM kv WHERE k = {key}"),
        Input::Write(v) => format!("UPDATE kv SET v = {v} WHERE k = {key}"),
        Input::Cas { old, new } => format!("UPDATE kv SET v = {new} WHERE k = {key} AND v = {old}"),
    };
    let reply = conn.sql(&sql);
    let io_error = reply.is_err();
    let outcome = match reply {
        Err(_) => match input {
            Input::Read => Outcome::Failed, // reads have no effect either way
            _ => Outcome::Unknown,
        },
        Ok(Response::Error(e)) => match input {
            Input::Read => Outcome::Failed,
            _ => classify_error(&e),
        },
        Ok(Response::Results(r)) => match (input, r.first()) {
            (Input::Read, Some(QueryResult::Rows { rows, .. })) => {
                match rows.first().and_then(|r| r.first()) {
                    Some(Value::Int(v)) => Outcome::Done(Output::Read(*v)),
                    _ => Outcome::Failed,
                }
            }
            (Input::Write(_), Some(QueryResult::Affected(1))) => Outcome::Done(Output::Write),
            (Input::Cas { .. }, Some(QueryResult::Affected(n))) => {
                Outcome::Done(Output::Cas(*n == 1))
            }
            _ => Outcome::Unknown,
        },
        Ok(_) => Outcome::Unknown,
    };
    (outcome, io_error)
}

fn connect_random(cluster: &Cluster, rng: &mut StdRng) -> Option<Conn> {
    let i = rng.gen_range(1..=cluster.opts.nodes);
    let c = Conn::connect(&cluster.client_addr(i), Duration::from_millis(300)).ok()?;
    c.set_timeout(Duration::from_millis(cluster.opts.op_timeout_ms));
    Some(c)
}

fn run_sql_retry(cluster: &Cluster, sql: &str, tries: usize) -> Option<Vec<QueryResult>> {
    let mut client = crate::server::Client::new(cluster.client_addrs());
    for _ in 0..tries {
        match client.execute(sql) {
            Ok(r) => return Some(r),
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
    None
}

fn wait_for_leader(cluster: &Cluster, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if cluster.find_leader().is_some() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

// ---- nemesis ---------------------------------------------------------------

fn nemesis(
    cluster: Arc<Cluster>,
    stop: Arc<AtomicBool>,
    seed: u64,
    counts: Arc<Mutex<BTreeMap<String, u64>>>,
    log: Arc<Mutex<Vec<String>>>,
    t0: Instant,
) {
    let mut rng = StdRng::seed_from_u64(seed ^ 0x9e37_79b9);
    let n = cluster.opts.nodes;
    let bump = |k: &str| {
        *counts.lock().unwrap().entry(k.to_string()).or_default() += 1;
        log.lock()
            .unwrap()
            .push(format!("t={:.2}s {k}", t0.elapsed().as_secs_f64()));
    };
    let sleep_ms = |ms: u64, stop: &AtomicBool| {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }
    };
    sleep_ms(1000, &stop);
    while !stop.load(Ordering::Relaxed) {
        if cluster.opts.leader_isolation_only {
            if let Some(l) = cluster.find_leader() {
                bump("partition-isolate-leader");
                let rest: Vec<usize> = (1..=n).filter(|&x| x != l).collect();
                cluster.partition(&[l], &rest, Mode::Blackhole);
                sleep_ms(2200, &stop);
                cluster.heal_network();
            }
            sleep_ms(1500, &stop);
            continue;
        }
        let victim = {
            // half of the time target the current leader
            let leader = cluster.find_leader();
            match leader {
                Some(l) if rng.gen_bool(0.5) => l,
                _ => rng.gen_range(1..=n),
            }
        };
        match rng.gen_range(0..6) {
            0 => {
                bump("kill-9");
                cluster.kill9(victim);
                sleep_ms(rng.gen_range(400..2000), &stop);
                cluster.restart(victim);
            }
            1 => {
                bump("sigstop");
                cluster.pause(victim);
                sleep_ms(rng.gen_range(800..3000), &stop);
                cluster.resume(victim);
            }
            2 => {
                bump("partition-isolate-node");
                let rest: Vec<usize> = (1..=n).filter(|&x| x != victim).collect();
                let mode = if rng.gen_bool(0.5) {
                    Mode::Reset
                } else {
                    Mode::Blackhole
                };
                cluster.partition(&[victim], &rest, mode);
                sleep_ms(rng.gen_range(1000..3000), &stop);
                cluster.heal_network();
            }
            3 => {
                bump("partition-halves");
                let mut ids: Vec<usize> = (1..=n).collect();
                let k = rng.gen_range(1..=n / 2);
                let mut minority = Vec::new();
                for _ in 0..k {
                    minority.push(ids.remove(rng.gen_range(0..ids.len())));
                }
                let mode = if rng.gen_bool(0.5) {
                    Mode::Reset
                } else {
                    Mode::Blackhole
                };
                cluster.partition(&minority, &ids, mode);
                sleep_ms(rng.gen_range(1000..3000), &stop);
                cluster.heal_network();
            }
            4 => {
                bump("network-delay");
                let ms = rng.gen_range(20..150);
                for a in 1..=n {
                    for b in 1..=n {
                        cluster.set_link(a, b, Mode::Delay(ms));
                    }
                }
                sleep_ms(2000, &stop);
                cluster.heal_network();
            }
            _ => {
                bump("one-way-partition");
                let other = (victim % n) + 1;
                cluster.set_link(victim, other, Mode::Blackhole);
                sleep_ms(rng.gen_range(800..2500), &stop);
                cluster.heal_network();
            }
        }
        sleep_ms(rng.gen_range(300..1200), &stop);
    }
    // heal everything
    cluster.heal_network();
    for i in 1..=n {
        if cluster.is_paused(i) {
            cluster.resume(i);
        }
        cluster.restart(i);
    }
}

// ---- register workload -------------------------------------------------------

fn run_register(cluster: &Arc<Cluster>, rec: &Arc<Recorder>, stop: &Arc<AtomicBool>, seed: u64) {
    let o = &cluster.opts;
    let counter = Arc::new(AtomicI64::new(1000));
    let mut handles = Vec::new();
    for w in 0..o.clients {
        let (cluster, rec, stop, counter) =
            (cluster.clone(), rec.clone(), stop.clone(), counter.clone());
        handles.push(thread::spawn(move || {
            let mut rng = StdRng::seed_from_u64(seed.wrapping_add(w as u64 * 7919));
            let keys = cluster.opts.keys as i64;
            let mut last_seen: BTreeMap<i64, i64> = BTreeMap::new();
            let mut conn: Option<Conn> = None;
            while !stop.load(Ordering::Relaxed) {
                if conn.is_none() {
                    conn = connect_random(&cluster, &mut rng);
                    if conn.is_none() {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }
                let key = rng.gen_range(0..keys);
                let read_only = w
                    >= cluster
                        .opts
                        .clients
                        .saturating_sub(cluster.opts.reader_clients);
                let input = match if read_only { 0 } else { rng.gen_range(0..10) } {
                    0..=3 => Input::Read,
                    4..=6 => Input::Write(counter.fetch_add(1, Ordering::SeqCst)),
                    _ => {
                        let old = if rng.gen_bool(0.7) {
                            last_seen.get(&key).copied().unwrap_or(0)
                        } else {
                            rng.gen_range(0..counter.load(Ordering::SeqCst))
                        };
                        Input::Cas {
                            old,
                            new: counter.fetch_add(1, Ordering::SeqCst),
                        }
                    }
                };
                let call = rec.now();
                let (out, io_error) = register_op(conn.as_mut().unwrap(), key, &input);
                let ret = rec.now();
                if io_error {
                    conn = None; // never reuse a connection after a timeout/EOF: replies could be misattributed
                }
                match out {
                    Outcome::Done(output) => {
                        match (&input, &output) {
                            (Input::Read, Output::Read(v)) => {
                                last_seen.insert(key, *v);
                            }
                            (Input::Write(v), _) => {
                                last_seen.insert(key, *v);
                            }
                            (Input::Cas { new, .. }, Output::Cas(true)) => {
                                last_seen.insert(key, *new);
                            }
                            _ => {}
                        }
                        rec.ok.fetch_add(1, Ordering::Relaxed);
                        rec.ops.lock().unwrap().push(Op {
                            client: w,
                            key,
                            call,
                            ret: Some(ret),
                            input,
                            output,
                        });
                    }
                    Outcome::Failed => {
                        rec.failed.fetch_add(1, Ordering::Relaxed);
                        // a definite failure may be a redirect: try another node
                        if rng.gen_bool(0.5) {
                            conn = None;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    Outcome::Unknown => {
                        rec.unknown.fetch_add(1, Ordering::Relaxed);
                        rec.ops.lock().unwrap().push(Op {
                            client: w,
                            key,
                            call,
                            ret: None,
                            input,
                            output: Output::Unknown,
                        });
                        conn = None;
                    }
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

// ---- bank workload -------------------------------------------------------------

const ACCOUNTS: i64 = 5;
const START_BALANCE: i64 = 100;

fn rows_of(r: Response) -> Result<Vec<Vec<Value>>, Option<Error>> {
    match r {
        Response::Results(mut v) => match v.pop() {
            Some(QueryResult::Rows { rows, .. }) => Ok(rows),
            _ => Err(None),
        },
        Response::Error(e) => Err(Some(e)),
        _ => Err(None),
    }
}

fn run_bank(
    cluster: &Arc<Cluster>,
    stop: &Arc<AtomicBool>,
    seed: u64,
    report: &Arc<Mutex<Report>>,
) {
    let o = &cluster.opts;
    let mut handles = Vec::new();
    let t0 = Instant::now();
    for w in 0..o.clients {
        let (cluster, stop, report) = (cluster.clone(), stop.clone(), report.clone());
        handles.push(thread::spawn(move || {
            let mut rng = StdRng::seed_from_u64(seed.wrapping_add(w as u64 * 104729));
            let auditor = w < 2;
            let mut conn: Option<Conn> = None;
            while !stop.load(Ordering::Relaxed) {
                if conn.is_none() {
                    conn = connect_random(&cluster, &mut rng);
                    if conn.is_none() {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }
                let c = conn.as_mut().unwrap();
                if auditor {
                    // two independent audits: an autocommit SUM, and a multi-statement transaction reading every row
                    let sum = c.sql("SELECT SUM(bal) FROM acct");
                    match sum.map(rows_of) {
                        Ok(Ok(rows)) => {
                            let mut r = report.lock().unwrap();
                            r.audits += 1;
                            if rows[0][0] != Value::Int(ACCOUNTS * START_BALANCE) {
                                let msg = format!(
                                    "t={:.2}s autocommit SUM(bal) = {:?}",
                                    t0.elapsed().as_secs_f64(),
                                    rows[0][0]
                                );
                                r.invariant_violations.push(msg);
                            }
                        }
                        Ok(Err(_)) => {
                            conn = None;
                            thread::sleep(Duration::from_millis(30));
                            continue;
                        }
                        Err(_) => {
                            conn = None;
                            continue;
                        }
                    }
                    let c = conn.as_mut().unwrap();
                    let mut all = Vec::new();
                    let mut ok = matches!(c.sql("BEGIN"), Ok(Response::Results(_)));
                    if ok {
                        match c.sql("SELECT bal FROM acct").map(rows_of) {
                            Ok(Ok(rows)) => all = rows,
                            _ => ok = false,
                        }
                        if c.sql("COMMIT").is_err() {
                            ok = false;
                        }
                    }
                    if ok {
                        let total: i64 = all
                            .iter()
                            .map(|r| {
                                if let Value::Int(i) = r[0] {
                                    i
                                } else {
                                    i64::MIN / 4
                                }
                            })
                            .sum();
                        let mut r = report.lock().unwrap();
                        r.audits += 1;
                        if total != ACCOUNTS * START_BALANCE || all.len() as i64 != ACCOUNTS {
                            let msg = format!(
                                "t={:.2}s transactional scan total = {total} over {} rows",
                                t0.elapsed().as_secs_f64(),
                                all.len()
                            );
                            r.invariant_violations.push(msg);
                        }
                    } else {
                        conn = None;
                    }
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let a = rng.gen_range(1..=ACCOUNTS);
                let mut b = rng.gen_range(1..=ACCOUNTS);
                if a == b {
                    b = a % ACCOUNTS + 1;
                }
                let amt = rng.gen_range(1..=30);
                let res = (|| -> Result<bool, Option<Error>> {
                    let ok = |r: std::io::Result<Response>| -> Result<Response, Option<Error>> {
                        r.map_err(|_| None)
                    };
                    match ok(c.sql("BEGIN"))? {
                        Response::Results(_) => {}
                        Response::Error(e) => return Err(Some(e)),
                        _ => return Err(None),
                    }
                    let rows =
                        rows_of(ok(c.sql(&format!("SELECT bal FROM acct WHERE id = {a}")))?)?;
                    let bal_a = match rows.first().and_then(|r| r.first()) {
                        Some(Value::Int(i)) => *i,
                        _ => return Err(None),
                    };
                    if bal_a < amt {
                        ok(c.sql("ROLLBACK"))?;
                        return Ok(false);
                    }
                    ok(c.sql(&format!("UPDATE acct SET bal = bal - {amt} WHERE id = {a}")))?;
                    ok(c.sql(&format!("UPDATE acct SET bal = bal + {amt} WHERE id = {b}")))?;
                    match ok(c.sql("COMMIT"))? {
                        Response::Results(_) => Ok(true),
                        Response::Error(e) => Err(Some(e)),
                        _ => Err(None),
                    }
                })();
                let mut r = report.lock().unwrap();
                match res {
                    Ok(true) => r.transfers_committed += 1,
                    Ok(false) => {}
                    Err(Some(Error::Conflict(_))) => r.transfers_conflicted += 1,
                    Err(_) => {
                        drop(r);
                        conn = None;
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

// ---- driver --------------------------------------------------------------------

pub fn run(opts: Options) -> std::io::Result<Report> {
    let _ = std::fs::remove_dir_all(&opts.dir);
    let cluster = Arc::new(Cluster::start(opts.clone())?);
    let mut report = Report {
        workload: format!("{:?}", opts.workload).to_lowercase(),
        seed: opts.seed,
        nodes: opts.nodes,
        clients: opts.clients,
        stale_follower_reads: opts.stale_follower_reads,
        unsafe_skip_read_quorum: opts.unsafe_skip_read_quorum,
        verdict: "n/a".into(),
        ..Default::default()
    };
    if !wait_for_leader(&cluster, 15) {
        report.verdict = "no leader elected".into();
        return Ok(report);
    }
    // schema + initial data (retried: the cluster may still be electing)
    match opts.workload {
        Workload::Register => {
            run_sql_retry(
                &cluster,
                "CREATE TABLE IF NOT EXISTS kv (k INTEGER PRIMARY KEY, v INTEGER)",
                50,
            );
            for k in 0..opts.keys {
                run_sql_retry(&cluster, &format!("INSERT INTO kv VALUES ({k}, 0)"), 20);
            }
        }
        Workload::Bank => {
            run_sql_retry(
                &cluster,
                "CREATE TABLE IF NOT EXISTS acct (id INTEGER PRIMARY KEY, bal INTEGER)",
                50,
            );
            for k in 1..=ACCOUNTS {
                run_sql_retry(
                    &cluster,
                    &format!("INSERT INTO acct VALUES ({k}, {START_BALANCE})"),
                    20,
                );
            }
        }
    }
    let rec = Arc::new(Recorder {
        epoch: Instant::now(),
        ops: Mutex::new(vec![]),
        ok: AtomicU64::new(0),
        failed: AtomicU64::new(0),
        unknown: AtomicU64::new(0),
    });
    let stop = Arc::new(AtomicBool::new(false));
    let counts = Arc::new(Mutex::new(BTreeMap::new()));
    let fault_log = Arc::new(Mutex::new(Vec::new()));
    let started = Instant::now();
    let nem = if opts.nemesis {
        let (c, s, k, fl) = (
            cluster.clone(),
            stop.clone(),
            counts.clone(),
            fault_log.clone(),
        );
        let seed = opts.seed;
        Some(thread::spawn(move || nemesis(c, s, seed, k, fl, started)))
    } else {
        None
    };
    let timer = {
        let stop = stop.clone();
        let d = opts.duration;
        thread::spawn(move || {
            thread::sleep(d);
            stop.store(true, Ordering::Relaxed);
        })
    };
    let shared = Arc::new(Mutex::new(std::mem::take(&mut report)));
    match opts.workload {
        Workload::Register => run_register(&cluster, &rec, &stop, opts.seed),
        Workload::Bank => run_bank(&cluster, &stop, opts.seed, &shared),
    }
    let _ = timer.join();
    if let Some(n) = nem {
        let _ = n.join();
    }
    let mut report = std::mem::take(&mut *shared.lock().unwrap());
    report.duration_s = started.elapsed().as_secs_f64();
    report.faults = counts.lock().unwrap().clone();
    report.fault_log = fault_log.lock().unwrap().clone();
    cluster.heal_network();
    let stable = wait_for_leader(&cluster, 20);

    match opts.workload {
        Workload::Register => {
            // final reads after healing, recorded as ordinary operations
            if stable {
                for k in 0..opts.keys as i64 {
                    for _ in 0..30 {
                        let mut rng = StdRng::seed_from_u64(k as u64);
                        let Some(mut c) = connect_random(&cluster, &mut rng) else {
                            continue;
                        };
                        let call = rec.now();
                        if let (Outcome::Done(output), _) = register_op(&mut c, k, &Input::Read) {
                            let ret = rec.now();
                            rec.ops.lock().unwrap().push(Op {
                                client: 9999,
                                key: k,
                                call,
                                ret: Some(ret),
                                input: Input::Read,
                                output,
                            });
                            break;
                        }
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            report.ops_ok = rec.ok.load(Ordering::Relaxed);
            report.ops_failed_definite = rec.failed.load(Ordering::Relaxed);
            report.ops_unknown = rec.unknown.load(Ordering::Relaxed);
            let history = rec.ops.lock().unwrap().clone();
            report.history_ops_checked = history.len() as u64;
            let _ = std::fs::write(
                opts.dir.join("history.jsonl"),
                history
                    .iter()
                    .map(|o| serde_json::to_string(o).unwrap())
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            let t = Instant::now();
            // A history with (almost) no completed operations proves nothing; refuse to call it clean.
            let completed = history.iter().filter(|o| o.ret.is_some()).count();
            if completed < 50 {
                report.verdict =
                    format!("NO PROGRESS ({completed} completed ops; result is vacuous)");
                report.check_seconds = 0.0;
                cluster.shutdown();
                return Ok(report);
            }
            match lincheck::check(&history, 0, opts.check_budget) {
                Verdict::Linearizable => report.verdict = "linearizable".into(),
                Verdict::Violation { key, detail } => {
                    report.verdict = "VIOLATION".into();
                    report.violation_detail = Some(format!("key {key}: {detail}"));
                }
                Verdict::Unknown { key } => {
                    report.verdict = format!("unknown (search budget exhausted on key {key})")
                }
            }
            report.check_seconds = t.elapsed().as_secs_f64();
        }
        Workload::Bank => {
            if stable {
                if let Some(r) = run_sql_retry(&cluster, "SELECT SUM(bal) FROM acct", 30) {
                    if let Some(QueryResult::Rows { rows, .. }) = r.first() {
                        if let Value::Int(t) = rows[0][0] {
                            report.final_total = Some(t);
                        }
                    }
                }
                // all replicas must converge to the same state at the same version
                let end = Instant::now() + Duration::from_secs(20);
                let mut converged = false;
                while Instant::now() < end && !converged {
                    thread::sleep(Duration::from_millis(300));
                    let st: Vec<_> = (1..=opts.nodes).filter_map(|i| cluster.status(i)).collect();
                    if st.len() != opts.nodes {
                        continue;
                    }
                    let v = st.iter().map(|s| s.last_applied).min().unwrap();
                    let digests: Vec<_> = (1..=opts.nodes)
                        .filter_map(|i| {
                            let mut c =
                                Conn::connect(&cluster.client_addr(i), Duration::from_millis(300))
                                    .ok()?;
                            match c.request(&Request::Digest(v)).ok()? {
                                Response::Digest { crc, keys, .. } => Some((crc, keys)),
                                _ => None,
                            }
                        })
                        .collect();
                    converged =
                        digests.len() == opts.nodes && digests.windows(2).all(|w| w[0] == w[1]);
                }
                report.replicas_converged = Some(converged);
            }
            let ok = report.transfers_committed > 0
                && report.invariant_violations.is_empty()
                && report.final_total == Some(ACCOUNTS * START_BALANCE)
                && report.replicas_converged == Some(true);
            report.verdict = if ok {
                "invariant held".into()
            } else {
                "INVARIANT VIOLATED".into()
            };
        }
    }
    cluster.shutdown();
    Ok(report)
}
