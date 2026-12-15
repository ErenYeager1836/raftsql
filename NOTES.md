# NOTES (progress log for resumed sessions)

## Done (pushed)
- minilsm (separate repo, commits b63638f, 3ef17b0): added `scan`, `scan_limit`, `sync`; pinned by git rev in Cargo.toml.
- SQL front end (lexer, parser w/ SQLite precedence, catalog, planner, Volcano executor, sessions).
- MVCC snapshot isolation over `Storage` trait (minilsm + memory); write-skew demo test.
- `raftsql-sql` JSON runner + `difftest/diff.py` (SQLite differential; 30,070-statement run: 0 mismatches;
  harness sensitivity check: 8/8 injected bugs caught).
- Raft over TCP (src/raft): election, replication, backtracking, current-term commit rule, durable log (fsync),
  restart recovery, check-quorum, ReadIndex. Server (JSON lines), `raftsql-server`, `raftsql-shell`, scripts/cluster.sh.
  Manual smoke test: 3 nodes, kill -9 leader, re-election, restart, data intact.

## Next (in order)
1. src/lincheck.rs (Wing-Gong-Lowe) + self-validation tests (known-bad histories rejected)
2. src/proxy.rs fault-injecting TCP proxy
3. raftsql-jepsen runner: nemesis (kill -9, SIGSTOP/CONT, partitions), register/CAS workload, bank workload
4. broken-variant run (--stale-follower-reads) must be caught
5. CI smoke test tests/jepsen_smoke.rs; campaign runs; README with real numbers (no @@/TODO/TBD)

## Layout
src/sql/* SQL; src/mvcc.rs; src/storage.rs; src/raft/*; src/server.rs; src/bin/*; difftest/diff.py
