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

## Status (latest)
- Everything functional is pushed. A full campaign rerun (scripts/all_campaigns.sh, ~90 min) is in progress after a HARNESS bug fix:
  a client-side read timeout left the TCP connection in use, so a late reply was attributed to the next request (false
  linearizability violations in the roaming campaign: a read of key 0 returned a value written to key 1). Fixed in src/jepsen.rs
  (drop the connection on any I/O error). Old result dirs were discarded.
- README is assembled from pieces in the scratchpad (build.py reads results/ so every number comes from the JSON reports).

## Next
1. When all_campaigns finishes: python3 scripts/results_summary.py; build README (part1 prior art, part2 architecture/grammar, part3 results, part4 limits).
2. cargo fmt/clippy/test; grep for @@/TODO/TBD in README; grep for claude/anthropic/co-authored/generated with/ai-assist in commits+files.
3. Push; check CI; final report.
