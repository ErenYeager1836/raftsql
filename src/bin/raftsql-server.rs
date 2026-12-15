//! A raftsql node: SQL client port + Raft peer port.
//!
//! raftsql-server --id 1 --data-dir DIR --raft-listen 127.0.0.1:7001 \
//!     --client-listen 127.0.0.1:8001 \
//!     --peer 2=127.0.0.1:7002@127.0.0.1:8002 --peer 3=127.0.0.1:7003@127.0.0.1:8003

use raftsql::mvcc::Mvcc;
use raftsql::raft::{Config, PeerConfig, RaftNode, RaftTxnManager};
use raftsql::server::serve_clients;
use raftsql::storage::{LsmStorage, MemStorage, Storage};
use std::net::TcpListener;
use std::path::PathBuf;

fn usage() -> ! {
    eprintln!(
        "usage: raftsql-server --id N --data-dir DIR --raft-listen ADDR --client-listen ADDR \\
         [--peer ID=RAFT_DIAL_ADDR@CLIENT_ADDR]... [--storage lsm|mem] [--no-fsync] \\
         [--stale-follower-reads | --unsafe-skip-read-quorum (DELIBERATELY BROKEN)] [--election-ms MIN,MAX] [--heartbeat-ms N]"
    );
    std::process::exit(2)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut id = 0u64;
    let mut dir = PathBuf::new();
    let mut raft_listen = String::new();
    let mut client_listen = String::new();
    let mut peers = Vec::new();
    let mut storage = "lsm".to_string();
    let mut fsync = true;
    let mut stale = false;
    let mut skip_quorum = false;
    let mut election = (300u64, 600u64);
    let mut heartbeat = 60u64;
    let mut i = 0;
    let next = |i: &mut usize| -> String {
        *i += 1;
        args.get(*i).cloned().unwrap_or_else(|| usage())
    };
    while i < args.len() {
        match args[i].as_str() {
            "--id" => id = next(&mut i).parse().unwrap_or_else(|_| usage()),
            "--data-dir" => dir = PathBuf::from(next(&mut i)),
            "--raft-listen" => raft_listen = next(&mut i),
            "--client-listen" => client_listen = next(&mut i),
            "--peer" => {
                let spec = next(&mut i);
                let (pid, rest) = spec.split_once('=').unwrap_or_else(|| usage());
                let (raft_addr, client_addr) = rest.split_once('@').unwrap_or_else(|| usage());
                peers.push(PeerConfig {
                    id: pid.parse().unwrap_or_else(|_| usage()),
                    raft_addr: raft_addr.into(),
                    client_addr: client_addr.into(),
                });
            }
            "--storage" => storage = next(&mut i),
            "--no-fsync" => fsync = false,
            "--stale-follower-reads" => stale = true,
            "--unsafe-skip-read-quorum" => skip_quorum = true,
            "--election-ms" => {
                let s = next(&mut i);
                let (a, b) = s.split_once(',').unwrap_or_else(|| usage());
                election = (
                    a.parse().unwrap_or_else(|_| usage()),
                    b.parse().unwrap_or_else(|_| usage()),
                );
            }
            "--heartbeat-ms" => heartbeat = next(&mut i).parse().unwrap_or_else(|_| usage()),
            _ => usage(),
        }
        i += 1;
    }
    if id == 0 || raft_listen.is_empty() || client_listen.is_empty() || dir.as_os_str().is_empty() {
        usage();
    }
    let store: Box<dyn Storage> = match storage.as_str() {
        "lsm" => Box::new(LsmStorage::open(dir.join("kv")).expect("open minilsm")),
        "mem" => Box::new(MemStorage::new()),
        _ => usage(),
    };
    let mvcc = Mvcc::new(store);
    let mut cfg = Config::new(id, dir);
    cfg.raft_listen = raft_listen;
    cfg.client_addr = client_listen.clone();
    cfg.peers = peers;
    cfg.fsync = fsync;
    cfg.stale_follower_reads = stale;
    cfg.unsafe_skip_read_quorum = skip_quorum;
    cfg.election_timeout_ms = election;
    cfg.heartbeat_ms = heartbeat;
    let node = RaftNode::start(cfg, mvcc.clone()).unwrap_or_else(|e| {
        eprintln!("failed to start: {e}");
        std::process::exit(1)
    });
    let mgr = RaftTxnManager::new(node.clone(), mvcc);
    let listener = TcpListener::bind(&client_listen).unwrap_or_else(|e| {
        eprintln!("cannot bind {client_listen}: {e}");
        std::process::exit(1)
    });
    eprintln!("raftsql node {id} up: engine={storage} fsync={fsync} stale_follower_reads={stale}");
    serve_clients(listener, mgr, Some(node));
}
