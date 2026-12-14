# NOTES (progress log for resumed sessions)

## Done
- [x] minilsm (separate repo) gained `scan`, `scan_limit`, `sync`; pinned by git rev in Cargo.toml.
- [x] SQL front end: lexer, parser (SQLite precedence), catalog, planner, Volcano executor, sessions.
- [x] MVCC (snapshot isolation) over `Storage` trait; `LocalDb` single-node manager.
- [x] `raftsql-sql` JSON runner (used by difftest).

## Next
1. unit tests for SQL + MVCC (incl. write skew demo)
2. difftest/diff.py (SQLite differential)
3. Raft over TCP, server, client, shell
4. lincheck + proxy + jepsen runner + bank test
5. README with real numbers

## Layout
src/sql/* SQL; src/mvcc.rs; src/storage.rs; src/bin/*
