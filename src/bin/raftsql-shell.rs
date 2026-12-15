//! Interactive/piped SQL shell. Statements end with `;`.
//! raftsql-shell --connect 127.0.0.1:8001,127.0.0.1:8002,127.0.0.1:8003

use raftsql::server::{Client, Conn, Request, Response};
use raftsql::sql::QueryResult;
use std::io::{BufRead, IsTerminal, Write};
use std::time::Duration;

fn print_result(r: &QueryResult) {
    match r {
        QueryResult::Ack(s) => println!("{s}"),
        QueryResult::Affected(n) => println!("{n} row(s) affected"),
        QueryResult::Rows { columns, rows } => {
            let cells: Vec<Vec<String>> = rows
                .iter()
                .map(|r| r.iter().map(|v| v.to_string()).collect())
                .collect();
            let mut w: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
            for r in &cells {
                for (i, c) in r.iter().enumerate() {
                    w[i] = w[i].max(c.chars().count());
                }
            }
            let line = |r: &[String]| {
                r.iter()
                    .enumerate()
                    .map(|(i, c)| format!("{c:<width$}", width = w[i]))
                    .collect::<Vec<_>>()
                    .join(" | ")
            };
            println!("{}", line(&columns.iter().cloned().collect::<Vec<_>>()));
            println!(
                "{}",
                w.iter()
                    .map(|n| "-".repeat(*n))
                    .collect::<Vec<_>>()
                    .join("-+-")
            );
            for r in &cells {
                println!("{}", line(r));
            }
            println!(
                "({} row{})",
                rows.len(),
                if rows.len() == 1 { "" } else { "s" }
            );
        }
    }
}

fn main() {
    let mut addrs = vec!["127.0.0.1:8001".to_string()];
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--connect" | "-c" => {
                i += 1;
                addrs = args
                    .get(i)
                    .map(|s| s.split(',').map(String::from).collect())
                    .unwrap_or_default();
            }
            _ => {
                eprintln!("usage: raftsql-shell --connect ADDR[,ADDR...]   (statements end with ';'; .status; .quit)");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let mut client = Client::new(addrs.clone());
    let tty = std::io::stdin().is_terminal();
    let mut buf = String::new();
    let stdin = std::io::stdin();
    loop {
        if tty {
            print!(
                "{}",
                if buf.is_empty() {
                    "raftsql> "
                } else {
                    "     ...> "
                }
            );
            std::io::stdout().flush().ok();
        }
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let t = line.trim();
        if buf.is_empty() && t == ".quit" {
            break;
        }
        if buf.is_empty() && t == ".status" {
            for a in &addrs {
                match Conn::connect(a, Duration::from_millis(500))
                    .and_then(|mut c| c.request(&Request::Status))
                {
                    Ok(Response::Status(s)) => println!(
                        "{a}: node {} {} term {} leader {:?} commit {} applied {}",
                        s.id, s.role, s.term, s.leader, s.commit_index, s.last_applied
                    ),
                    Ok(other) => println!("{a}: {other:?}"),
                    Err(e) => println!("{a}: unreachable ({e})"),
                }
            }
            continue;
        }
        buf.push_str(&line);
        if !buf.trim_end().ends_with(';') {
            continue;
        }
        match client.execute(&buf) {
            Ok(rs) => rs.iter().for_each(print_result),
            Err(e) => println!("{e}"),
        }
        buf.clear();
    }
}
