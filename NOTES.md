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

## Also done
- src/lincheck.rs (WGL) + tests/lincheck.rs self-validation (7 known-bad histories rejected; agrees with brute force on 4000 random histories).
- src/proxy.rs, src/jepsen.rs (cluster, nemesis, register + bank workloads), bin raftsql-jepsen, tests/jepsen_smoke.rs (CI).
- Broken variant (--stale-follower-reads) caught by pipeline (VIOLATION).

## Next
1. Push, then long campaigns (register 3 and 5 nodes, bank; many seeds) -> record in docs/RESULTS.md-style numbers for README
2. Differential campaign at scale (several seeds) with exact commands
3. README (prior art, grammar, architecture, results, limits). No @@/TODO/TBD.
4. Final grep for AI-attribution strings.
