# NOTES (progress log)

## State: complete (all planned pieces built, verified, documented)
- SQL front end, MVCC snapshot isolation, Storage trait (minilsm + memory), Raft over TCP with ReadIndex,
  server/shell/cluster script, linearizability checker with self-validation, fault-injecting proxy,
  Jepsen-style harness (register + bank), SQLite differential tester.
- All campaign results are committed under results/ (re-run from scratch after the harness connection-desync fix).
- README.md is generated from the committed results (numbers are copied from results/*.json via scripts/results_summary.py).

## If resuming
- `scripts/all_campaigns.sh` reruns every campaign (~90 min); `python3 scripts/results_summary.py` prints the aggregates.
- Ideas not done: Raft snapshots/compaction, membership changes, MVCC GC, multi-key transactional history checking (Elle-style).
