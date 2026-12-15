//! Small, seeded versions of the fault-injection campaign, run in CI.
//! The full-length campaigns are documented in the README.

use raftsql::jepsen::{run, Options, Workload};
use std::path::PathBuf;
use std::time::Duration;

fn opts(workload: Workload, seed: u64, secs: u64, base_port: u16, name: &str) -> Options {
    let dir = std::env::temp_dir().join(format!("raftsql-smoke-{name}-{}", std::process::id()));
    Options {
        workload,
        nodes: 3,
        seed,
        duration: Duration::from_secs(secs),
        clients: 6,
        keys: 4,
        base_port,
        dir,
        server_bin: PathBuf::from(env!("CARGO_BIN_EXE_raftsql-server")),
        stale_follower_reads: false,
        unsafe_skip_read_quorum: false,
        nemesis: true,
        check_budget: 50_000_000,
        election_ms: None,
        reader_clients: 0,
        leader_isolation_only: false,
        reattach_prob: 0.0,
        op_timeout_ms: 5000,
    }
}

#[test]
fn register_history_is_linearizable_under_faults() {
    let r = run(opts(Workload::Register, 11, 14, 26000, "reg")).unwrap();
    eprintln!("{}", serde_json::to_string_pretty(&r).unwrap());
    assert_eq!(r.verdict, "linearizable", "{:?}", r.violation_detail);
    assert!(r.ops_ok > 200, "workload made no progress");
    assert!(!r.faults.is_empty(), "no faults were injected");
}

#[test]
fn deliberately_broken_stale_reads_are_caught_end_to_end() {
    let mut o = opts(Workload::Register, 12, 8, 26400, "broken");
    o.stale_follower_reads = true;
    o.nemesis = false;
    let r = run(o).unwrap();
    eprintln!("{}", serde_json::to_string_pretty(&r).unwrap());
    assert_eq!(
        r.verdict, "VIOLATION",
        "the pipeline failed to catch stale follower reads"
    );
}

#[test]
fn bank_total_is_constant_under_faults() {
    let r = run(opts(Workload::Bank, 13, 12, 26800, "bank")).unwrap();
    eprintln!("{}", serde_json::to_string_pretty(&r).unwrap());
    assert_eq!(r.verdict, "invariant held", "{:?}", r.invariant_violations);
    assert!(r.transfers_committed > 20);
}
