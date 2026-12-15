//! Deterministic cluster behaviour: redirects, failover, full-cluster restart recovery.

use raftsql::error::Error;
use raftsql::jepsen::{Cluster, Options, Workload};
use raftsql::server::{Client, Conn, Request, Response};
use raftsql::sql::QueryResult;
use raftsql::value::Value;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

fn start(base_port: u16, name: &str) -> Cluster {
    let dir = std::env::temp_dir().join(format!("raftsql-cluster-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Cluster::start(Options {
        workload: Workload::Register,
        nodes: 3,
        seed: 1,
        duration: Duration::from_secs(1),
        clients: 1,
        keys: 1,
        base_port,
        dir,
        server_bin: PathBuf::from(env!("CARGO_BIN_EXE_raftsql-server")),
        stale_follower_reads: false,
        unsafe_skip_read_quorum: false,
        nemesis: false,
        check_budget: 1,
        election_ms: None,
        reader_clients: 0,
        leader_isolation_only: false,
        reattach_prob: 0.0,
        op_timeout_ms: 5000,
    })
    .unwrap()
}

fn wait_leader(c: &Cluster) -> usize {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        if let Some(l) = c.find_leader() {
            return l;
        }
        sleep(Duration::from_millis(100));
    }
    panic!("no leader elected");
}

fn addrs(c: &Cluster) -> Vec<String> {
    (1..=3).map(|i| c.client_addr(i)).collect()
}

fn sum(cl: &mut Client) -> i64 {
    match cl.execute("SELECT SUM(v) FROM t").unwrap().remove(0) {
        QueryResult::Rows { rows, .. } => match rows[0][0] {
            Value::Int(i) => i,
            _ => panic!(),
        },
        _ => panic!(),
    }
}

#[test]
fn follower_rejects_with_leader_address_and_client_follows_it() {
    let c = start(29000, "redirect");
    let leader = wait_leader(&c);
    let follower = (1..=3).find(|&i| i != leader).unwrap();
    let mut conn = Conn::connect(&c.client_addr(follower), Duration::from_secs(2)).unwrap();
    match conn.request(&Request::Sql("SELECT 1".into())).unwrap() {
        Response::Error(Error::NotLeader(Some(addr))) => assert_eq!(addr, c.client_addr(leader)),
        other => panic!("expected redirect, got {other:?}"),
    }
    // the redirecting client lands on the leader from any starting point
    let mut cl = Client::new(vec![c.client_addr(follower)]);
    cl.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    assert_eq!(cl.current_addr(), Some(c.client_addr(leader).as_str()));
}

#[test]
fn failover_and_full_cluster_restart_keep_committed_data() {
    let c = start(29300, "recovery");
    let leader = wait_leader(&c);
    let mut cl = Client::new(addrs(&c));
    cl.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    for i in 1..=20 {
        cl.execute(&format!("INSERT INTO t VALUES ({i}, {i})"))
            .unwrap();
    }
    // kill -9 the leader: a new one is elected and writes continue
    c.kill9(leader);
    let new_leader = {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(l) = c.find_leader() {
                if l != leader {
                    break l;
                }
            }
            assert!(Instant::now() < end, "no failover");
            sleep(Duration::from_millis(100));
        }
    };
    assert_ne!(new_leader, leader);
    let mut cl = Client::new(addrs(&c));
    for i in 21..=30 {
        cl.execute(&format!("INSERT INTO t VALUES ({i}, {i})"))
            .unwrap();
    }
    // old leader comes back and catches up from the new leader's log
    c.restart(leader);
    let expect_applied = c.status(new_leader).unwrap().last_applied;
    let end = Instant::now() + Duration::from_secs(15);
    while c
        .status(leader)
        .is_none_or(|s| s.last_applied < expect_applied)
    {
        assert!(Instant::now() < end, "restarted node did not catch up");
        sleep(Duration::from_millis(100));
    }
    // now kill EVERY node and restart them all: state comes back from the durable log + storage
    for i in 1..=3 {
        c.kill9(i);
    }
    for i in 1..=3 {
        c.restart(i);
    }
    wait_leader(&c);
    let mut cl = Client::new(addrs(&c));
    assert_eq!(sum(&mut cl), (1..=30).sum::<i64>());
    cl.execute("INSERT INTO t VALUES (31, 31)").unwrap();
    assert_eq!(sum(&mut cl), (1..=31).sum::<i64>());
}

#[test]
fn partitioned_minority_leader_cannot_serve_reads_or_commit_writes() {
    use raftsql::proxy::Mode;
    let c = start(29600, "minority");
    let leader = wait_leader(&c);
    let mut cl = Client::new(addrs(&c));
    cl.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    cl.execute("INSERT INTO t VALUES (1, 1)").unwrap();
    // cut the leader off from both followers
    let others: Vec<usize> = (1..=3).filter(|&i| i != leader).collect();
    c.partition(&[leader], &others, Mode::Blackhole);
    // the isolated old leader must not answer a linearizable read
    let mut conn = Conn::connect(&c.client_addr(leader), Duration::from_secs(2)).unwrap();
    conn.set_timeout(Duration::from_secs(8));
    match conn.request(&Request::Sql("SELECT SUM(v) FROM t".into())) {
        Ok(Response::Results(r)) => panic!("isolated leader served a read: {r:?}"),
        Ok(Response::Error(_)) | Err(_) => {}
        Ok(_) => {}
    }
    // meanwhile the majority side elects a leader and makes progress
    let end = Instant::now() + Duration::from_secs(15);
    while c.status(others[0]).is_none_or(|s| s.role != "leader")
        && c.status(others[1]).is_none_or(|s| s.role != "leader")
    {
        assert!(Instant::now() < end, "majority failed to elect");
        sleep(Duration::from_millis(100));
    }
    let mut maj = Client::new(others.iter().map(|&i| c.client_addr(i)).collect());
    maj.execute("INSERT INTO t VALUES (2, 2)").unwrap();
    c.heal_network();
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        let mut cl = Client::new(addrs(&c));
        if let Ok(r) = cl.execute("SELECT SUM(v) FROM t") {
            if let Some(QueryResult::Rows { rows, .. }) = r.first() {
                assert_eq!(
                    rows[0][0],
                    Value::Int(3),
                    "both committed rows survive the partition"
                );
                break;
            }
        }
        assert!(Instant::now() < end);
        sleep(Duration::from_millis(200));
    }
}

/// With the ReadIndex quorum confirmation switched off (deliberately broken
/// variant), a deposed leader happily serves a stale read. This is the exact
/// failure the correct implementation prevents, shown at unit-test level.
#[test]
fn broken_variant_without_read_quorum_serves_stale_reads_from_deposed_leader() {
    use raftsql::proxy::Mode;
    let dir = std::env::temp_dir().join(format!("raftsql-cluster-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let c = Cluster::start(Options {
        workload: Workload::Register,
        nodes: 3,
        seed: 1,
        duration: Duration::from_secs(1),
        clients: 1,
        keys: 1,
        base_port: 29900,
        dir,
        server_bin: PathBuf::from(env!("CARGO_BIN_EXE_raftsql-server")),
        stale_follower_reads: false,
        unsafe_skip_read_quorum: true,
        nemesis: false,
        check_budget: 1,
        election_ms: None,
        reader_clients: 0,
        leader_isolation_only: false,
        reattach_prob: 0.0,
        op_timeout_ms: 5000,
    })
    .unwrap();
    let old = wait_leader(&c);
    let mut cl = Client::new(addrs(&c));
    cl.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    cl.execute("INSERT INTO t VALUES (1, 1)").unwrap();
    let others: Vec<usize> = (1..=3).filter(|&i| i != old).collect();
    c.partition(&[old], &others, Mode::Blackhole);
    // majority elects a new leader and commits v = 2
    let t_part = Instant::now();
    let end = Instant::now() + Duration::from_secs(10);
    while !others
        .iter()
        .any(|&i| c.status(i).is_some_and(|s| s.role == "leader"))
    {
        assert!(Instant::now() < end, "majority failed to elect");
        sleep(Duration::from_millis(20));
    }
    eprintln!(
        "new leader elected {:?} after the partition",
        t_part.elapsed()
    );
    let mut maj = Client::new(others.iter().map(|&i| c.client_addr(i)).collect());
    maj.execute("UPDATE t SET v = 2 WHERE id = 1").unwrap();
    // the deposed leader (still believing it leads, within the check-quorum grace) answers with the old value
    let mut conn = Conn::connect(&c.client_addr(old), Duration::from_secs(2)).unwrap();
    conn.set_timeout(Duration::from_secs(4));
    match conn.request(&Request::Sql("SELECT v FROM t WHERE id = 1".into())) {
        Ok(Response::Results(r)) => match &r[0] {
            QueryResult::Rows { rows, .. } => assert_eq!(
                rows[0][0],
                Value::Int(1),
                "expected the stale value from the deposed leader"
            ),
            other => panic!("{other:?}"),
        },
        other => panic!("deposed leader did not serve the read (timing): {other:?}"),
    }
}
