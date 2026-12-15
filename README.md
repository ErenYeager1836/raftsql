# raftsql

[![CI](https://github.com/ErenYeager1836/raftsql/actions/workflows/ci.yml/badge.svg)](https://github.com/ErenYeager1836/raftsql/actions/workflows/ci.yml)

A small **distributed SQL database** in Rust. You talk to it in SQL; the data is replicated across several servers with Raft, so the cluster keeps answering, and keeps its data correct, when a server is killed or the network is cut.

It is a portfolio-scale project with one goal: be *demonstrably* correct on the things it claims, and say plainly where it is not. The interesting part is not the feature list (it is deliberately small) but the verification story: a differential test against SQLite, a Jepsen-style fault-injection harness with a linearizability checker that has itself been shown to fail, and an invariant test under snapshot isolation. See [Verification results](#verification-results).

> **Read [What this is not](#what-this-is-not) before using it for anything.** It is not production-ready.

## Results at a glance

* **SQL vs SQLite:** 100,281 random statements run on SQLite and three raftsql configurations, 531,773 result rows compared, **0 mismatches**; the harness detected all 8 deliberately injected engine bugs.
* **Linearizability under faults:** 36 fault-injected register histories (758,693 operations; `kill -9`, `SIGSTOP`, partitions, delays) on 3 and 5 real processes, **all linearizable**; the checker rejects every hand-written bad history, agrees with a brute-force oracle on 4,000 random ones, and the full pipeline flags both deliberately broken variants (11 of 11 broken runs flagged, 6 of 6 matching control runs clean).
* **Bank invariant under snapshot isolation:** 8 runs, 24,380 committed transfers, 13,584 audits, total balance always 500.
* **Bugs found:** none in the engine or Raft by these campaigns (see the caveats); several in my own test harness, listed honestly below.

## What it is, in one paragraph

A hand-written SQL lexer/parser/planner/Volcano executor on top of an MVCC layer (snapshot isolation) over an ordered key-value store. Transactions are executed optimistically on the node the client is connected to (the leader), and their write sets are committed through a Raft log that is replicated over real TCP to every node and applied to each node's storage engine. The storage engine is the author's own LSM-tree, [`minilsm`](https://github.com/ErenYeager1836/minilsm), behind a `Storage` trait (an in-memory engine is the other implementation).

## Prior art, and what is (not) different here

This project is **very close in shape to [toydb](https://github.com/erikgrinaker/toydb)** by Erik Grinaker, and toydb is the better project to read if you want to learn how a distributed SQL database fits together. Nothing in the architecture of raftsql is new, and I am not claiming novelty. A short, honest tour of the neighbourhood (items marked *verified* were checked against the project's own page during this work; the rest is from general knowledge and should be checked before you rely on it):

| System | What it is | Relation to raftsql |
|---|---|---|
| **toydb** (Grinaker) | Educational distributed SQL DB in Rust: Raft ("linearizable state machine replication"), MVCC with snapshot isolation, pluggable storage (BitCask and in-memory), iterator-based query engine with heuristic optimization and time travel, joins/aggregates/`EXPLAIN`. Tested mostly with golden scripts (Raft clusters, MVCC, SQL, end to end). Its README states performance, scalability and availability are non-goals. Apache-2.0. *Verified.* I found no mention of Jepsen-style or fault-injection testing on its page. | Same architecture almost exactly. toydb has more SQL (e.g. `EXPLAIN`, time travel) and a much more thoughtful design; I have not read all of it. **If you want to learn, or want a more complete teaching codebase, use toydb.** |
| **rqlite** | SQLite as the storage engine, replicated by Raft. *Verified:* it is described as a distributed relational database built on SQLite, with tunable read consistency/durability, dynamic clustering, backups. From general knowledge (check its docs): the replicated unit is SQL statements executed by SQLite on every node. | **If you need a real, small, replicated SQL database, use rqlite**; it gets SQLite's entire SQL dialect and a mature operational story. raftsql implements its own SQL subset. |
| **dqlite** (Canonical) | SQLite with Raft-replicated writes, embedded in a library (C). General knowledge, not re-verified. I searched for a Jepsen analysis of dqlite and could not confirm one exists. | Same family as rqlite; different integration model. |
| **CockroachDB** | Production distributed SQL: ranges replicated by Raft, serializable transactions. Jepsen analysed beta-20160829 (report dated 2017-02-16): it found serializability but not strict serializability, and stale reads when clock offset exceeded its threshold. *Jepsen index verified.* | Orders of magnitude beyond raftsql in scope. raftsql does not use clocks for correctness at all, but also does not shard. |
| **TiDB / TiKV** | MySQL-compatible SQL on a Percolator-style transactional layer over Raft-replicated TiKV regions. Jepsen analysed TiDB 2.1.7 (2019-06-12); its isolation documentation calls snapshot isolation "repeatable read". *Jepsen index verified.* | Same isolation level (snapshot isolation) as raftsql, same lesson: say which one it is. |
| **FoundationDB** | Strict-serializable ordered KV store with layered SQL; famous for deterministic simulation testing. General knowledge, not re-verified. | Different approach to verification (simulation inside one process); raftsql tests real processes and a real network instead. |
| **Jepsen** | The reference for fault-injection testing of distributed databases; analyses include etcd (0.4.1, 3.4.3), YugabyteDB (1.1.9, 1.3.1), TiDB, CockroachDB. *Index verified.* | raftsql's harness is **Jepsen-style, not Jepsen**: a small local re-creation of the method (concurrent clients, nemesis, history, linearizability check), not Kyle Kingsbury's tooling or checker (Knossos/Elle). |

### What is the same, what differs

Same as toydb: Raft + MVCC snapshot isolation + SQL on a KV store, in Rust, written to learn from. **I am not claiming anything toydb does not already demonstrate about the architecture.**

Honest differentiators, and only these:

1. **The verification story is taken seriously and is reproducible.** Randomized differential testing against SQLite; a Wing-Gong-Lowe linearizability checker that is validated against hand-written bad histories, against an independent brute-force oracle, and against a deliberately broken cluster (stale follower reads) that the whole pipeline must flag; a kill -9 / SIGSTOP / partition nemesis against real processes; a bank-transfer invariant test. Exact commands and seeds below.
2. **It reuses the author's own storage engine** (`minilsm`), extended for this project with an ordered range scan and WAL fsync. The README says which engine each verification run used.
3. **Written, measured honesty about limits** (the "What this is not" section).

It is also a *reimplementation*: the Raft here is written in Rust over TCP, following the Ongaro & Ousterhout paper and informed by the author's earlier Go project [`miniraft`](https://github.com/ErenYeager1836/miniraft). `miniraft`'s `Network` is in-process by design, so it could not be imported to drive RPCs between real processes; none of its code is used. The SQL lexer/diagnostic style (spans, `line:col`, caret) follows the author's [`emberlang`](https://github.com/ErenYeager1836/emberlang).

## Architecture

```text
   client ──JSON lines over TCP──►  any node
                                      │  follower: replies NotLeader(<leader addr>)
                                      ▼
 ┌──────────────────────────── leader node ─────────────────────────────┐
 │  SQL session (one per TCP connection; holds the open transaction)     │
 │    lexer → parser → planner → Volcano executor                        │
 │         │ reads at snapshot version V          │ writes buffered      │
 │         ▼                                      ▼                      │
 │   begin_version() = ReadIndex          commit(start=V, write set)     │
 │   (confirm leadership with a quorum,           │                      │
 │    wait until applied ≥ commit index)          ▼                      │
 │                                        Raft log append + fsync        │
 └───────────────────────────────────────────┬──────────────────────────┘
                                             │ AppendEntries over TCP
                       (each directed link goes through a fault-injecting proxy in tests)
                                             ▼
        every node, in log order:  apply Commit{start, writes} at version = log index
                          │  first-committer-wins write-write check
                          ▼
          MVCC  (key ++ !version → value | tombstone; applied-index marker)
                          │
                          ▼
          Storage trait ──► minilsm (LSM tree: WAL, memtable, SSTables, bloom filters)
                        └─► in-memory BTreeMap
```

Key design decisions:

* **Transactions are optimistic and run on the leader.** A transaction reads a fixed snapshot version and buffers its writes; nothing is replicated until `COMMIT`. The commit is one Raft entry carrying the write set and the snapshot version. Every replica applies it deterministically: it commits at version = *log index* unless some written key has a committed version in `(start, index)`, in which case it aborts (first committer wins). Because the version is the log index, re-applying an entry after a crash is idempotent.
* **Isolation is snapshot isolation, not serializable.** Only write-write conflicts are detected; reads are not validated. `tests/mvcc.rs::write_skew_occurs_under_snapshot_isolation` demonstrates write skew actually happening so the claim is checked rather than asserted.
* **Reads are linearizable via ReadIndex.** Every statement/transaction obtains its snapshot from the leader after (1) the leader has committed an entry from its own term, (2) a quorum heartbeat round that *started after the request arrived* has been acknowledged, and (3) the state machine has applied at least the commit index recorded at (1). A deposed or partitioned leader therefore cannot return a read. There is a deliberately broken mode (`--stale-follower-reads`) that skips all of this, used to prove the test pipeline can fail.
* **Sessions live on the node you are connected to.** An open `BEGIN ... COMMIT` that loses its leader is aborted at the client (you get an error and retry); transaction state is never replicated.
* **Autocommit statements retry on a *definite* abort** (write-write conflict, up to 20 times) but never on an indeterminate one (timeout / leadership lost after append); those are surfaced as `outcome unknown`.

### Raft

Implemented (`src/raft/`): leader election with randomized timeouts (300-600 ms), log replication with follower conflict hints, the "only commit entries from the current term by counting" rule (§5.4.2) with a leader no-op, persistent term/vote/log in a CRC-protected append-only file fsynced before any RPC reply or acknowledgement, torn-tail detection on recovery, restart recovery, check-quorum step-down, and ReadIndex reads.

**Not implemented:** log compaction/snapshots (the log grows forever and a node that restarts with the in-memory engine replays all of it), dynamic membership changes (membership is static, set on the command line), pre-vote, leadership transfer, pipelined replication.

## Supported SQL

Anything outside this list is rejected with an error that points at the offending token (`line:col` and a caret), not silently misparsed.

```text
statement   := create | drop | insert | update | delete | select | BEGIN [TRANSACTION] | COMMIT | ROLLBACK
create      := CREATE TABLE [IF NOT EXISTS] name '(' item {',' item} ')'
item        := column type [PRIMARY KEY] [NOT NULL] [NULL]  |  PRIMARY KEY '(' column ')'
type        := INTEGER | INT | BIGINT | TEXT | VARCHAR['(' n ')'] | BOOLEAN | BOOL | REAL | DOUBLE | FLOAT
drop        := DROP TABLE [IF EXISTS] name
insert      := INSERT INTO name ['(' column {',' column} ')'] VALUES row {',' row}      row := '(' expr {',' expr} ')'
update      := UPDATE name SET column '=' expr {',' column '=' expr} [WHERE expr]
delete      := DELETE FROM name [WHERE expr]
select      := SELECT [DISTINCT | ALL] item {',' item}
               [FROM table [[AS] alias] {[INNER] JOIN table [[AS] alias] ON expr}]
               [WHERE expr] [GROUP BY expr {',' expr}] [HAVING expr]
               [ORDER BY expr [ASC|DESC] {',' ...}] [LIMIT expr [OFFSET expr]]
item        := '*' | alias '.' '*' | expr [[AS] alias]
expr        := literal | [table '.'] column | '(' expr ')' | '-' expr | NOT expr
             | expr ('*'|'/'|'%'|'+'|'-'|'||'|'<'|'<='|'>'|'>='|'='|'!='|'<>'|AND|OR) expr
             | expr IS [NOT] NULL | expr [NOT] IN '(' expr {',' expr} ')'
             | expr [NOT] BETWEEN expr AND expr | expr [NOT] LIKE expr
             | ABS(e) | LENGTH(e) | UPPER(e) | LOWER(e) | COALESCE(e, e {, e})
             | COUNT('*') | COUNT(e) | SUM(e) | MIN(e) | MAX(e) | AVG(e)
literal     := integer | real | 'text' ('' escapes a quote) | TRUE | FALSE | NULL
```

Precedence follows SQLite (`||` > `* / %` > `+ -` > `< <= > >=` > `= != <> IS IN BETWEEN LIKE` > `NOT` > `AND` > `OR`). `ORDER BY` / `GROUP BY` accept an output ordinal (`ORDER BY 2`) or an alias. NULL semantics are three-valued: `NULL AND false` is false, `NULL OR true` is true, `x IN (1, NULL)` is NULL when `x` is not 1, `WHERE` keeps only rows where the condition is TRUE, `GROUP BY`/`DISTINCT` treat NULLs as equal, NULLs sort first ascending, aggregates ignore NULLs (`SUM` of nothing is NULL, `COUNT` of nothing is 0).

**Rejected with an "unsupported" error:** `LEFT/RIGHT/FULL/CROSS/NATURAL JOIN`, comma joins, subqueries, `UNION/INTERSECT/EXCEPT`, `CASE`, `CAST`, `EXISTS`, `INSERT ... SELECT`, `ALTER`, `CREATE INDEX`/`VIEW`, `DEFAULT`, `UNIQUE`, `FOREIGN KEY`, `CHECK`, composite primary keys, `DISTINCT` inside aggregates, `WITH`, `EXPLAIN`, `NULLS FIRST/LAST`, `LIMIT a, b`, window functions, and any function not listed above.

**Planner:** there is no cost-based optimizer and no secondary indexes. The only optimizations are: `WHERE pk = <literal>` becomes a point lookup; an `INNER JOIN ... ON a.x = b.y [AND ...]` between same-typed INTEGER/TEXT/BOOLEAN columns becomes a hash join (REAL keys and non-equi conditions use a nested-loop join); everything else is a full table scan. Every table must declare exactly one `PRIMARY KEY` column of type INTEGER or TEXT.

### Deliberate differences from SQLite

The differential test (below) avoids these, so every one of them is a place where raftsql and SQLite **disagree on purpose**:

1. **Static typing, no type affinity.** Storing a TEXT into an INTEGER column, or comparing values of different types (`1 = 'a'`), is an error. SQLite coerces/orders by type class. (An INTEGER literal is accepted into a REAL column.)
2. **`BOOLEAN` is a real type**; `WHERE` and `AND/OR/NOT` require booleans or NULL. SQLite treats booleans as the integers 0/1 and accepts any number in a condition.
3. **Integer overflow is an error**; SQLite silently switches to REAL for `+ - *` (and errors only in `SUM`).
4. **`||`, `LENGTH`, `UPPER`, `LOWER`, `LIKE` require TEXT**; SQLite converts numbers to text. `UPPER/LOWER` are ASCII-only, matching SQLite's default build.
5. **A non-grouped, non-aggregated column in an aggregate query is an error**; SQLite picks an arbitrary row.
6. **A primary key is required** and never auto-assigned (`INTEGER PRIMARY KEY` with NULL is a constraint error here, a rowid in SQLite).
7. **`SELECT DISTINCT ... ORDER BY <expr not in the select list>`** is rejected.
8. Tie order in `ORDER BY` and result order without `ORDER BY` are unspecified in both systems; the differential test compares unordered results as multisets and uses total orders whenever order matters.
9. Real-number `SUM/AVG` are plain f64 accumulation; recent SQLite uses compensated summation, so the differential test compares reals with a 1e-9 relative tolerance.
10. Identifiers are lower-cased; table names are restricted to `[A-Za-z0-9_]`.

Where SQLite behaviour is *matched on purpose*: integer division truncates toward zero, `x / 0` and `x % 0` are NULL, `%` on reals truncates operands to integers, negative `LIMIT` means unlimited, `LIKE` is ASCII case-insensitive, `1` and `1.0` are the same value for `DISTINCT`.

## Running it

```bash
cargo build                                   # builds the server, shell and test tools
scripts/cluster.sh start 3 ./data             # 3 local processes: SQL on :8001-8003, Raft on :7001-7003
target/debug/raftsql-shell --connect 127.0.0.1:8001,127.0.0.1:8002,127.0.0.1:8003
raftsql> CREATE TABLE kv (k INTEGER PRIMARY KEY, v INTEGER);
raftsql> INSERT INTO kv VALUES (1, 10), (2, 20);
raftsql> UPDATE kv SET v = v + 1 WHERE k = 1;
raftsql> SELECT * FROM kv;
raftsql> .status                              # role / term / commit / applied per node
scripts/cluster.sh stop ./data
```

Connecting to a follower works: the shell follows the `NotLeader(<addr>)` redirect (the raw protocol returns the leader's address and lets the client decide). `kill -9` any process and restart it with the same `--data-dir`; it rejoins and catches up. Server flags: `--storage lsm|mem`, `--no-fsync`, `--election-ms MIN,MAX`, `--heartbeat-ms N`, and the deliberately broken `--stale-follower-reads` (only for validating the test pipeline).

Wire protocol: newline-delimited JSON, one request per line (`{"Sql":"SELECT 1"}`, `"Status"`, `{"Digest":N}`), one response per line; one TCP connection is one SQL session.

## Verification results

Everything below comes from runs on one 8-core Linux machine, debug builds, **storage engine = `minilsm`** for every cluster run (`--storage lsm`, the default). The differential test ran each statement stream against SQLite and against three raftsql configurations: in-memory + hash joins, in-memory + nested-loop joins, and `minilsm` + hash joins. Raw per-run JSON reports (including the fault timeline of each run) are committed under `results/`; `python3 scripts/results_summary.py` recomputes every number in this section.

### A. SQL correctness vs SQLite (differential testing)

`difftest/diff.py` generates random, *type-correct* statements inside the supported subset (random schemas with INTEGER/TEXT/REAL/BOOLEAN columns, NULLs, small value domains so joins and groups collide; random `INSERT/UPDATE/DELETE`; selects with arbitrary nested expressions, `IN`/`BETWEEN`/`LIKE`, `DISTINCT`, `GROUP BY`/`HAVING` with aggregates, 1-3 way joins (equi and non-equi), `ORDER BY` by ordinal/alias with `LIMIT/OFFSET`, `SELECT *`, unparenthesised operator chains to test precedence), runs the identical stream everywhere and compares every result. Unordered results are compared as multisets, ordered ones row by row, reals with a 1e-9 relative tolerance, and result *types* strictly (an INTEGER vs REAL mix-up is a mismatch). About 5% of selects are token-level mutations used to compare *error agreement*.

Reproduce: `cargo build --bin raftsql-sql && python3 difftest/diff.py --seed 101 --queries 25000 --bin target/debug/raftsql-sql` (and seeds 102, 103, 104). SQLite 3.54.1 via Python 3.14's `sqlite3`.

| | count |
|---|---|
| statements executed (each on SQLite + 3 raftsql configs) | **100,281** (seeds 101-104) |
| of which SELECT / DML / DDL | 35,997 / 60,485 / 1,901 |
| fresh random databases | 769 |
| result rows compared | 531,773 |
| **result mismatches** | **0** |
| statements where both sides raised an error (duplicate PKs, NOT NULL, out-of-range `GROUP BY n`, ...) | 17,910 |
| mutated statements (error-agreement fuzz) | 1,898: both reject 1,676; SQLite accepts but raftsql rejects 24; raftsql accepts but SQLite rejects 0; both accept with different results 1 |

**What the bugs were.** The differential test found **no mismatch in the engine in the final campaign.** It did find bugs in my own *generator* during development (unqualified column names in joins, `MAX(text) + 1`, and comparing DDL acknowledgements as if they were row counts), which is why the counts above only start at the version of the generator that is committed. I do not have a "the differential test found N engine bugs and I fixed them" story, and I would rather say so than invent one. Zero mismatches is also not proof of correctness; it is what you see when the generated subset matches.

The 24 "SQLite accepts, raftsql rejects" mutations are all in the documented-difference classes: SQLite accepts numbers/text as conditions (`WHERE 1`, `WHERE 'x'`), `x NOT NULL` as postfix, `INNER INNER JOIN`, and bare keywords such as `true` as a table alias. The single "both accept, results differ" case is a mutation that deleted an `ORDER BY` tiebreaker, leaving ties whose order is unspecified in both systems, not an engine disagreement.

**Is the harness able to fail?** A clean run is only meaningful if the test can find bugs. I injected eight deliberate bugs into the engine one at a time (a 1,630-statement run, seed 3, per bug) and every one was detected: NULLs sorting last (47 mismatching statements), `OR(NULL,false)=false` (3), case-sensitive `LIKE` (1), hash join matching NULL keys (21), `LIMIT` off by one (55), `AVG` dividing by count+1 (29), exclusive `BETWEEN` (5), `NOT IN` ignoring NULL (12). The weakest detection (`LIKE`, 1 statement) shows where generator coverage is thinnest.

### B. Linearizability under faults (Jepsen-style)

**Setup.** `raftsql-jepsen` starts a 3- or 5-node cluster of real `raftsql-server` processes. Every directed Raft link goes through a TCP proxy (`src/proxy.rs`) that can reset connections, silently drop data, or delay it. Concurrent clients issue single-statement register operations against `kv(k INTEGER PRIMARY KEY, v INTEGER)`: `SELECT v ...` (read), `UPDATE ... SET v = X` (write), `UPDATE ... SET v = N WHERE k = K AND v = O` (compare-and-set; one row affected = success). Every operation's invocation time, completion time and result is recorded. The **nemesis** injects, sequentially at random with a seeded RNG: `kill -9` + restart (half of the time aimed at the current leader), `SIGSTOP`/`SIGCONT` pauses, isolating one node (connection resets or black-holed packets), splitting the cluster into majority/minority, one-way black-holing of a link, and network delay of 20-150 ms. After the run all faults are healed and final reads are appended to the history.

**Outcome classification** (what keeps the checker honest): a completed response is a normal operation; `NotLeader`, write-write `Conflict`, or a failed connect are *definite failures* (the operation had no effect and is dropped); a timeout, dropped connection after sending, or `Indeterminate` is an *unknown outcome* and is passed to the checker as an operation that may have taken effect at any time after its invocation, or never. Reads with unknown outcome are discarded. A run that completes fewer than 50 operations is reported as `NO PROGRESS`, never as clean.

**The checker** (`src/lincheck.rs`) is Wing-Gong-Lowe: depth-first search over linearization orders on a time-ordered list of call/return events, with memoisation of visited (set of linearized operations, register value) states; keys are checked independently (linearizability is local). It has a step budget and reports `unknown` rather than guess.

**The checker is shown to fail** (`tests/lincheck.rs`, run in CI):
* 7 hand-written non-linearizable histories are rejected: stale read after a completed write, non-monotonic reads, a read of a never-written value, real-time reordering of two writes, two successful CAS from the same value (lost update), a failed CAS whose precondition held, and new/old inversion across clients. Matching linearizable histories (concurrent write/read either way, CAS chains, unknown-outcome writes that may or may not have happened) are accepted, and an unknown write is shown not to be able to "flicker" or invent values.
* On 4,000 random small histories (3,137 linearizable, 863 not) the checker's verdict equals an independent brute-force permutation search every time, and 300 random 60-operation linearizable-by-construction histories are all accepted.
* **End to end against deliberately broken clusters.** Two broken variants exist behind flags that are never used outside these tests: `--stale-follower-reads` (any node answers reads from its local applied state with no leadership check) and `--unsafe-skip-read-quorum` (a leader answers reads without the ReadIndex heartbeat round, so a deposed or partitioned leader serves stale data). The whole pipeline (real processes, real faults, history, checker) reported `VIOLATION` in **5 of 5** stale-follower-read runs and **6 of 6** skip-read-quorum runs, while the identical workload and faults against the correct implementation produced **6 of 6** clean `linearizable` verdicts (the "CONTROL" row). `tests/cluster.rs` additionally reproduces the stale read from a deposed leader deterministically (the correct build refuses to answer; the broken build returns the old value).

  *A negative result worth recording:* my first attempt at catching the skip-read-quorum variant (clients that stay attached to the node they first found, writers that block on the isolated leader) found nothing in six 40 s runs, because every writer was stuck on the isolated leader so nothing was ever written elsewhere. The checker was fine; the *workload* had no power. Adding dedicated reader clients, roaming writers and a short client timeout (`--reader-clients`, `--reattach`, `--op-timeout-ms`) is what made the same bug detectable. The honest corollary: **a clean verdict is only as strong as the workload and nemesis that produced it.**

**Results on the correct implementation** (all verdicts are for the real, unmodified protocol):

| campaign (script) | runs | wall s | completed ops (bank: committed transfers) | unknown-outcome ops | faults | verdicts |
|---|---|---|---|---|---|---|
| register, 3 nodes, mixed nemesis (`campaign.sh`) | 10 | 601 | 157,811 | 277 | 233 | linearizable: 10 |
| register, 5 nodes, mixed nemesis (`campaign.sh`) | 4 | 240 | 66,177 | 91 | 94 | linearizable: 4 |
| register, 3/5 nodes, 100-200 ms election timeouts (`stress.sh`) | 7 | 316 | 110,280 | 272 | 124 | linearizable: 7 |
| register, roaming clients, 3 nodes (`roaming.sh`) | 6 | 360 | 157,428 | 435 | 138 | linearizable: 6 |
| register, roaming clients, 5 nodes (`roaming.sh`) | 3 | 180 | 78,138 | 220 | 70 | linearizable: 3 |
| register, leader-isolation only, CORRECT system (`leader_isolation.sh`) | 6 | 240 | 187,183 | 356 | 64 | linearizable: 6 |
| bank, 3 nodes (`campaign.sh`) | 4 | 180 | 12,332 | - | 72 | invariant held: 4 |
| bank, 5 nodes (`campaign.sh`) | 2 | 90 | 6,241 | - | 35 | invariant held: 2 |
| bank, 5 nodes, short election timeouts (`stress.sh`) | 2 | 90 | 5,807 | - | 36 | invariant held: 2 |
| **BROKEN** stale follower reads, no faults (`campaign.sh`) | 3 | 45 | 31,539 | 1 | 0 | VIOLATION: 3 |
| **BROKEN** stale follower reads, mixed nemesis (`campaign.sh`) | 2 | 60 | 25,538 | 63 | 23 | VIOLATION: 2 |
| **BROKEN** leader skips ReadIndex quorum, leader isolation (`leader_isolation.sh`) | 6 | 241 | 566,740 | 719 | 65 | VIOLATION: 6 |

Totals for the correct system: **36 register histories** (758,693 operations checked) all `linearizable`, **8 bank runs** all `invariant held`, 866 faults injected (kill-9 110, network-delay 142, one-way-partition 149, partition-halves 140, partition-isolate-leader 64, partition-isolate-node 131, sigstop 130), 1,651 unknown-outcome operations passed to the checker. **Linearizability violations found: 0. Raft/ReadIndex bugs found by these campaigns: 0.** The bugs I did hit were in my own test harness, and each is worth recording because a verification harness that lies is worse than none:
* **False violations from a desynchronised client connection.** In the first roaming-client campaign, 4 of 8 runs of the *correct* system reported `VIOLATION`. I did not take that as a database bug until I looked at the history: a read of key 0 had returned a value that had only ever been written to key 1. Cause: when a *read* hit the client-side timeout I kept the TCP connection, so the late reply was read as the answer to the next request. Fix: drop the connection after any I/O error or timeout (`register_op` now reports it). All campaigns were then re-run from scratch; the numbers in this section are from the re-run, and the previously failing configuration now gives 9 of 9 `linearizable`.
* **Vacuous passes.** When a runner was killed mid-run its server processes were orphaned and kept the ports, so later runs started no working cluster, completed zero operations, and the checker said `linearizable` about an empty history. That is what the `NO PROGRESS` guard is for.
* A real gap in the storage engine rather than in my tests: `minilsm` had no range scan, so I added one (see below). This is evidence, not a proof: the nemesis is random, the checker only sees single-key operations, and nothing here exercises power loss.

Reproduce one run: `cargo build && target/debug/raftsql-jepsen register --nodes 3 --seed 1 --duration 60 --clients 8 --keys 4 --base-port 27000` (the exact flags of every campaign are in `scripts/*.sh`; a recorded history can be re-checked with `raftsql-jepsen check HISTORY.jsonl`). A short seeded version runs in CI (`tests/jepsen_smoke.rs`: 14 s register run with faults, 8 s broken-variant run that must be caught, 12 s bank run).

### C. Invariant under snapshot isolation (bank transfers)

Five accounts of 100; concurrent transfers (`BEGIN; SELECT` both balances `; UPDATE` both `; COMMIT`) between random pairs, while two auditor clients continuously check that `SELECT SUM(bal)` and a transactional scan of every row both equal 500, under the same nemesis. Across the 8 bank runs: **24,380 transfers committed, 44,312 aborted by snapshot-isolation write-write conflicts, 13,584 audits, 0 invariant violations**; after healing, the total was 500 and every replica's state digest at a common version was identical in every run.

### minilsm

The storage engine is the author's [`minilsm`](https://github.com/ErenYeager1836/minilsm). It had no ordered range scan, so I added `scan`, `scan_limit` (bounded scans that stop early per SSTable, with a frontier rule so merging stays correct) and `sync` (WAL fsync) to that repo in separate, described commits (the version is pinned by git revision in `Cargo.toml`). Its scans materialize results, there is no MVCC garbage collection in raftsql on top of it, and SSTable writes are not fsynced.

## What this is not

* **Not production-ready.** It has had a few hours of randomized testing, not years of use. Do not put data you care about in it. Use rqlite, CockroachDB, TiDB or Postgres for real work.
* **Snapshot isolation, not serializable.** Write skew is possible (and has a test that makes it happen). Reads are not validated at commit; only write-write conflicts abort. The linearizability checker covers *single-key register operations* (read/write/CAS issued as single SQL statements); it does **not** check multi-statement SQL transactions for snapshot isolation, so SI itself is covered only by unit tests and the bank-total invariant, not by a Jepsen-grade (Elle-style) isolation checker.
* **Static membership.** The set of nodes is fixed on the command line. No adding/removing servers, no learners.
* **No Raft snapshots or log compaction.** The log and the MVCC version history grow without bound (there is no MVCC garbage collection either). `minilsm` compaction is a simple "merge everything" pass.
* **Durability depends on fsync behaviour you do not control.** The Raft log (term, vote, entries) is `fdatasync`ed before it is acknowledged. The state machine in `minilsm` is *not* fsynced on the hot path (its WAL is flushed to the OS, and its SSTable writes are not fsynced), so **a power loss or OS crash is untested and may lose or corrupt state-machine data** that the log would have to replay. All fault injection here is process-level (`kill -9`, `SIGSTOP`) plus simulated network faults; the OS page cache survives those. Disk-full, silent corruption, and power loss are not exercised.
* **No clocks in the algorithm, but real clocks in the tests.** Election timeouts and heartbeat intervals use the local monotonic clock; the checker uses the harness's monotonic clock for real-time order. Clock skew between machines is not tested (everything is one host).
* **One host, localhost TCP.** The fault-injecting proxy models connection resets, silent drops and delays on Raft links only. Client links are not faulted, there is no packet reordering/duplication at the TCP level, and no asymmetric latency profile beyond what the proxy adds.
* **A thin SQL subset, no query optimizer** beyond PK point lookup and hash join (see above), no indexes, no foreign keys, no schema changes after creation (other than drop/create), table scans read whole key ranges into memory.
* **Performance is not a goal.** Every statement does a ReadIndex round trip and every commit does an fsync; expect on the order of a thousand single-statement operations per second from 6 clients on an idle 3-node localhost cluster (the first smoke run completed 7,512 operations in 8 s) and roughly 250-300 per second averaged under the fault schedule. These are observations from a debug build, not a benchmark.
* **Jepsen-style, not Jepsen.** The method is Jepsen's; the code is a small local re-creation. A clean run is evidence, not a proof; the checker has a search budget and can report "unknown".

## Repository layout

```text
src/sql/        lexer.rs parser.rs ast.rs catalog.rs expr.rs plan.rs exec.rs session.rs   SQL front end + Volcano executor
src/mvcc.rs     versioned keys, snapshot transactions, first-committer-wins commit, TxnManager trait
src/storage.rs  Storage trait; minilsm and in-memory implementations
src/raft/       log.rs (durable term/vote/log)  rpc.rs (wire format)  mod.rs (election, replication, ReadIndex)
src/server.rs   JSON-lines client protocol, redirecting client
src/lincheck.rs Wing-Gong-Lowe linearizability checker
src/proxy.rs    fault-injecting TCP proxy      src/jepsen.rs  cluster/nemesis/workloads/history
src/bin/        raftsql-server  raftsql-shell  raftsql-sql (single-node JSON runner)  raftsql-jepsen
difftest/       diff.py (SQLite differential tester)
scripts/        cluster.sh and the campaign scripts; results/ holds every recorded run
tests/          sql.rs mvcc.rs lincheck.rs cluster.rs jepsen_smoke.rs
```

## Testing

`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` run in CI, followed by a small seeded run of the SQLite differential test. `cargo test` includes the SQL semantics tests (three-valued logic, joins, aggregates, error reporting with line/column carets), the MVCC tests (snapshot reads, write-write conflict, **write skew demonstrably occurs**, minilsm vs in-memory agreement, reopen), proptests that the parser never panics on arbitrary input, the checker self-validation, deterministic cluster tests (redirect, failover, full-cluster `kill -9` restart, partitioned minority leader refusing reads) and the short fault-injection runs. `forbid(unsafe_code)` is set for the library.

Some tests start real processes on fixed localhost ports (29000-29999 for `tests/cluster.rs`, 26000-26999 for `tests/jepsen_smoke.rs`); they are timing-based and could flake on a very loaded machine.

## License

MIT. See [LICENSE](LICENSE).
