//! Single-node, embedded SQL runner. Reads one SQL statement per line from
//! stdin and prints one JSON object per statement. This is what the SQLite
//! differential tester drives (`difftest/diff.py`).

use raftsql::mvcc::LocalDb;
use raftsql::sql::{QueryResult, Session};
use raftsql::storage::{LsmStorage, MemStorage, Storage};
use raftsql::value::Value;
use std::io::{BufRead, Write};

fn to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(i) => serde_json::json!(i),
        Value::Real(r) => serde_json::json!(r),
        Value::Text(s) => serde_json::json!(s),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut engine = "mem".to_string();
    let mut dir = None;
    let mut hash_join = true;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--engine" => {
                engine = args[i + 1].clone();
                i += 1;
            }
            "--dir" => {
                dir = Some(args[i + 1].clone());
                i += 1;
            }
            "--nested-loop" => hash_join = false,
            "-h" | "--help" => {
                eprintln!("usage: raftsql-sql [--engine mem|lsm] [--dir PATH] [--nested-loop]  (one statement per line on stdin, JSON per line on stdout)");
                return;
            }
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let store: Box<dyn Storage> = match engine.as_str() {
        "lsm" => {
            let d = dir.unwrap_or_else(|| {
                let p = std::env::temp_dir().join(format!("raftsql-sql-{}", std::process::id()));
                p.to_string_lossy().into_owned()
            });
            Box::new(LsmStorage::open(&d).expect("open minilsm"))
        }
        _ => Box::new(MemStorage::new()),
    };
    let db = LocalDb::new(store);
    let mut sess = Session::new(db);
    sess.opts.hash_join = hash_join;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.expect("read stdin");
        if line.trim().is_empty() {
            continue;
        }
        let j = match sess.execute_one(&line) {
            Ok(QueryResult::Rows { columns, rows }) => serde_json::json!({
                "ok": true, "kind": "rows", "columns": columns,
                "rows": rows.iter().map(|r| r.iter().map(to_json).collect::<Vec<_>>()).collect::<Vec<_>>()
            }),
            Ok(QueryResult::Affected(n)) => {
                serde_json::json!({"ok": true, "kind": "affected", "n": n})
            }
            Ok(QueryResult::Ack(s)) => serde_json::json!({"ok": true, "kind": "ack", "msg": s}),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}),
        };
        writeln!(out, "{j}").unwrap();
        out.flush().unwrap();
    }
}
