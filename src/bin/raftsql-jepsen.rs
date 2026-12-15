//! Fault-injection campaign runner.
//!
//!   raftsql-jepsen register|bank [--nodes 3] [--seed 1] [--duration 20] [--clients 6] [--keys 4]
//!                    [--base-port 24000] [--dir ./jepsen-out/run] [--server-bin target/debug/raftsql-server]
//!                    [--no-nemesis] [--stale-follower-reads] [--budget 50000000]
//!   raftsql-jepsen check HISTORY.jsonl      re-check a recorded register history

use raftsql::jepsen::{run, Options, Workload};
use raftsql::lincheck::{check, Op, Verdict};
use std::path::PathBuf;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        eprintln!("usage: raftsql-jepsen register|bank|check ...");
        std::process::exit(2)
    };
    if cmd == "check" {
        let text =
            std::fs::read_to_string(args.get(1).expect("history file")).expect("read history");
        let ops: Vec<Op> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("parse op"))
            .collect();
        let v = check(&ops, 0, 200_000_000);
        println!("{} ops: {v:?}", ops.len());
        std::process::exit(if v == Verdict::Linearizable { 0 } else { 1 });
    }
    let workload = match cmd.as_str() {
        "register" => Workload::Register,
        "bank" => Workload::Bank,
        _ => {
            eprintln!("unknown workload {cmd}");
            std::process::exit(2)
        }
    };
    let mut o = Options {
        workload,
        nodes: 3,
        seed: 1,
        duration: Duration::from_secs(20),
        clients: 6,
        keys: 4,
        base_port: 24000,
        dir: PathBuf::from("./jepsen-out/run"),
        server_bin: PathBuf::from("target/debug/raftsql-server"),
        stale_follower_reads: false,
        nemesis: true,
        check_budget: 50_000_000,
    };
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].clone();
        let mut val = || {
            i += 1;
            args.get(i).cloned().expect("missing value")
        };
        match flag.as_str() {
            "--nodes" => o.nodes = val().parse().unwrap(),
            "--seed" => o.seed = val().parse().unwrap(),
            "--duration" => o.duration = Duration::from_secs(val().parse().unwrap()),
            "--clients" => o.clients = val().parse().unwrap(),
            "--keys" => o.keys = val().parse().unwrap(),
            "--base-port" => o.base_port = val().parse().unwrap(),
            "--dir" => o.dir = PathBuf::from(val()),
            "--server-bin" => o.server_bin = PathBuf::from(val()),
            "--budget" => o.check_budget = val().parse().unwrap(),
            "--no-nemesis" => o.nemesis = false,
            "--stale-follower-reads" => o.stale_follower_reads = true,
            other => {
                eprintln!("unknown flag {other}");
                std::process::exit(2)
            }
        }
        i += 1;
    }
    let report = run(o).expect("run");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    let bad = report.verdict == "VIOLATION" || report.verdict == "INVARIANT VIOLATED";
    std::process::exit(if bad { 1 } else { 0 });
}
