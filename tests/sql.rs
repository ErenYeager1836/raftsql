use proptest::prelude::*;
use raftsql::error::Error;
use raftsql::mvcc::LocalDb;
use raftsql::sql::plan::{plan_select, PlanOpts};
use raftsql::sql::{parser, QueryResult, Session};
use raftsql::storage::MemStorage;
use raftsql::value::Value;

fn sess() -> Session {
    Session::new(LocalDb::new(Box::new(MemStorage::new())))
}

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Value>> {
    match s.execute_one(sql).unwrap() {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("not rows: {other:?}"),
    }
}

fn i(n: i64) -> Value {
    Value::Int(n)
}

#[test]
fn three_valued_logic() {
    let mut s = sess();
    let r = rows(&mut s, "SELECT NULL AND false, NULL AND true, NULL OR true, NULL OR false, NOT NULL, NULL = NULL, 1 = NULL, NULL IS NULL");
    assert_eq!(
        r[0],
        vec![
            Value::Bool(false),
            Value::Null,
            Value::Bool(true),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Bool(true)
        ]
    );
    // IN / NOT IN with NULLs
    let r = rows(
        &mut s,
        "SELECT 1 IN (1, NULL), 2 IN (1, NULL), 2 NOT IN (1, NULL), 2 NOT IN (1, 3), NULL IN (1)",
    );
    assert_eq!(
        r[0],
        vec![
            Value::Bool(true),
            Value::Null,
            Value::Null,
            Value::Bool(true),
            Value::Null
        ]
    );
    // WHERE keeps only TRUE
    s.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    s.execute("INSERT INTO t VALUES (1, 10), (2, NULL), (3, 30)")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE v > 5 ORDER BY id"),
        vec![vec![i(1)], vec![i(3)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE NOT (v > 5)"),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM t WHERE v IS NULL"),
        vec![vec![i(2)]]
    );
}

#[test]
fn aggregates_and_null() {
    let mut s = sess();
    s.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, g TEXT, v INTEGER)")
        .unwrap();
    // aggregate over empty input
    assert_eq!(
        rows(
            &mut s,
            "SELECT COUNT(*), COUNT(v), SUM(v), MIN(v), AVG(v) FROM t"
        )[0],
        vec![i(0), i(0), Value::Null, Value::Null, Value::Null]
    );
    s.execute("INSERT INTO t VALUES (1,'a',1),(2,'a',NULL),(3,'b',5),(4,NULL,7)")
        .unwrap();
    let r = rows(
        &mut s,
        "SELECT g, COUNT(*), COUNT(v), SUM(v) FROM t GROUP BY g ORDER BY g",
    );
    assert_eq!(
        r,
        vec![
            vec![Value::Null, i(1), i(1), i(7)],
            vec![Value::Text("a".into()), i(2), i(1), i(1)],
            vec![Value::Text("b".into()), i(1), i(1), i(5)],
        ]
    );
    let r = rows(
        &mut s,
        "SELECT g FROM t GROUP BY g HAVING SUM(v) > 4 ORDER BY 1",
    );
    assert_eq!(r, vec![vec![Value::Null], vec![Value::Text("b".into())]]);
    // non-grouped column is an error rather than an arbitrary pick
    assert!(matches!(
        s.execute_one("SELECT id, COUNT(*) FROM t"),
        Err(Error::Semantic(_))
    ));
}

#[test]
fn division_follows_sqlite() {
    let mut s = sess();
    let r = rows(
        &mut s,
        "SELECT 7 / 2, -7 / 2, 7 % 3, -7 % 3, 7.0 / 2, 1 / 0, 1 % 0",
    );
    assert_eq!(
        r[0],
        vec![
            i(3),
            i(-3),
            i(1),
            i(-1),
            Value::Real(3.5),
            Value::Null,
            Value::Null
        ]
    );
    assert!(
        s.execute_one("SELECT 9223372036854775807 + 1").is_err(),
        "overflow is an error, documented difference"
    );
}

#[test]
fn joins_hash_and_nested_loop_agree() {
    let mut s = sess();
    s.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, k INTEGER, n TEXT)")
        .unwrap();
    s.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, k INTEGER, m TEXT)")
        .unwrap();
    s.execute("INSERT INTO a VALUES (1,1,'x'),(2,2,'y'),(3,NULL,'z'),(4,2,'w')")
        .unwrap();
    s.execute("INSERT INTO b VALUES (1,2,'p'),(2,2,'q'),(3,NULL,'r'),(4,9,'s')")
        .unwrap();
    let q = "SELECT a.id, b.id FROM a JOIN b ON a.k = b.k AND a.id < 5 ORDER BY 1, 2";
    let hash = rows(&mut s, q);
    s.opts.hash_join = false;
    let nl = rows(&mut s, q);
    assert_eq!(hash, nl);
    assert_eq!(
        hash,
        vec![
            vec![i(2), i(1)],
            vec![i(2), i(2)],
            vec![i(4), i(1)],
            vec![i(4), i(2)]
        ]
    );
    // NULL keys never join
    assert!(hash.iter().all(|r| r[0] != i(3)));
}

#[test]
fn planner_picks_expected_strategies() {
    let cat = |n: &str| -> raftsql::error::Result<raftsql::sql::catalog::Table> {
        use raftsql::sql::ast::ColumnDef;
        use raftsql::value::DataType::*;
        let col = |name: &str, ty, pk| ColumnDef {
            name: name.into(),
            ty,
            primary_key: pk,
            not_null: pk,
        };
        raftsql::sql::catalog::build_table(
            n,
            vec![
                col("id", Integer, true),
                col("k", Integer, false),
                col("r", Real, false),
            ],
        )
    };
    let plan = |sql: &str| {
        let raftsql::sql::ast::Stmt::Select(sel) = parser::parse_one(sql).unwrap() else {
            panic!()
        };
        plan_select(&sel, &cat, PlanOpts::default())
            .unwrap()
            .plan
            .explain()
    };
    assert!(plan("SELECT * FROM a WHERE id = 5").contains("PkLookup a = 5"));
    assert!(plan("SELECT * FROM a WHERE k = 5").contains("Scan a"));
    assert!(plan("SELECT * FROM a JOIN b ON a.k = b.k").contains("HashJoin"));
    assert!(plan("SELECT * FROM a JOIN b ON a.k < b.k").contains("NestedLoopJoin"));
    assert!(
        plan("SELECT * FROM a JOIN b ON a.r = b.r").contains("NestedLoopJoin"),
        "REAL keys are not hashed"
    );
}

#[test]
fn order_limit_offset_distinct() {
    let mut s = sess();
    s.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    s.execute("INSERT INTO t VALUES (1,3),(2,NULL),(3,1),(4,3),(5,2)")
        .unwrap();
    assert_eq!(
        rows(&mut s, "SELECT id FROM t ORDER BY v, id"),
        vec![vec![i(2)], vec![i(3)], vec![i(5)], vec![i(1)], vec![i(4)]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT id FROM t ORDER BY v DESC, id LIMIT 2 OFFSET 1"
        ),
        vec![vec![i(4)], vec![i(5)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT DISTINCT v FROM t ORDER BY v"),
        vec![vec![Value::Null], vec![i(1)], vec![i(2)], vec![i(3)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT id FROM t ORDER BY id LIMIT -1 OFFSET 3").len(),
        2
    );
}

#[test]
fn dml_and_constraints() {
    let mut s = sess();
    s.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL, x REAL)")
        .unwrap();
    assert!(matches!(
        s.execute_one("INSERT INTO t VALUES (1, NULL, 1)"),
        Err(Error::Constraint(_))
    ));
    s.execute("INSERT INTO t (id, name) VALUES (1, 'a')")
        .unwrap();
    assert!(matches!(
        s.execute_one("INSERT INTO t VALUES (1, 'b', 2)"),
        Err(Error::Constraint(_))
    ));
    assert!(matches!(
        s.execute_one("INSERT INTO t VALUES ('z', 'b', 2)"),
        Err(Error::Semantic(_))
    ));
    // multi-row insert is atomic: the failing second row undoes the first
    assert!(s
        .execute_one("INSERT INTO t VALUES (2,'ok',1),(1,'dup',1)")
        .is_err());
    assert_eq!(rows(&mut s, "SELECT COUNT(*) FROM t"), vec![vec![i(1)]]);
    // INTEGER literal coerces into REAL column
    s.execute("UPDATE t SET x = 3 WHERE id = 1").unwrap();
    assert_eq!(
        rows(&mut s, "SELECT x FROM t"),
        vec![vec![Value::Real(3.0)]]
    );
    assert_eq!(
        s.execute_one("DELETE FROM t WHERE id = 1").unwrap(),
        QueryResult::Affected(1)
    );
    s.execute("DROP TABLE t").unwrap();
    assert!(s.execute_one("SELECT * FROM t").is_err());
}

#[test]
fn unsupported_sql_is_rejected_clearly() {
    let mut s = sess();
    s.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    for sql in [
        "SELECT * FROM t LEFT JOIN t u ON 1=1",
        "SELECT * FROM t UNION SELECT * FROM t",
        "SELECT (SELECT 1)",
        "SELECT * FROM t WHERE id IN (SELECT id FROM t)",
        "ALTER TABLE t ADD COLUMN x INTEGER",
        "CREATE INDEX i ON t (id)",
        "SELECT CASE WHEN 1 THEN 2 END",
        "SELECT frobnicate(1)",
        "CREATE TABLE u (a INTEGER)",
        "CREATE TABLE u (a INTEGER, b INTEGER, PRIMARY KEY (a, b))",
        "INSERT INTO t SELECT * FROM t",
    ] {
        let e = s.execute_one(sql).unwrap_err();
        let msg = e.to_string();
        assert!(
            msg.contains("unsupported")
                || msg.contains("expected")
                || matches!(e, Error::Unsupported(_)),
            "{sql}: {msg}"
        );
    }
}

#[test]
fn parse_errors_have_line_col_and_caret() {
    let mut s = sess();
    let e = s
        .execute_one("SELECT 1\nFROM\n  WHERE")
        .unwrap_err()
        .to_string();
    assert!(e.contains("--> 3:3"), "{e}");
    assert!(e.contains('^'));
}

#[test]
fn transactions_commit_rollback_and_read_own_writes() {
    let db = LocalDb::new(Box::new(MemStorage::new()));
    let mut a = Session::new(db.clone());
    let mut b = Session::new(db);
    a.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    a.execute("BEGIN").unwrap();
    a.execute("INSERT INTO t VALUES (1, 1)").unwrap();
    assert_eq!(rows(&mut a, "SELECT COUNT(*) FROM t"), vec![vec![i(1)]]);
    assert_eq!(
        rows(&mut b, "SELECT COUNT(*) FROM t"),
        vec![vec![i(0)]],
        "uncommitted writes are invisible"
    );
    a.execute("ROLLBACK").unwrap();
    assert_eq!(rows(&mut b, "SELECT COUNT(*) FROM t"), vec![vec![i(0)]]);
    a.execute("BEGIN").unwrap();
    a.execute("INSERT INTO t VALUES (1, 1)").unwrap();
    a.execute("COMMIT").unwrap();
    assert_eq!(rows(&mut b, "SELECT COUNT(*) FROM t"), vec![vec![i(1)]]);
    assert!(a.execute_one("COMMIT").is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]
    #[test]
    fn parser_never_panics_on_arbitrary_input(s in "\\PC{0,80}") {
        let _ = parser::parse(&s);
    }

    #[test]
    fn parser_never_panics_on_sqlish_tokens(toks in proptest::collection::vec(
        prop::sample::select(vec!["SELECT","FROM","WHERE","(",")",",","*","1","'a'","x","t","=","AND","OR","NOT","NULL","JOIN","ON","GROUP","BY","ORDER","LIMIT","INSERT","INTO","VALUES","IN","BETWEEN","LIKE","IS","+","-","/","<",">=","<>","||","CREATE","TABLE","INTEGER","PRIMARY","KEY",";","\"","'"]), 0..30)) {
        let _ = parser::parse(&toks.join(" "));
    }
}
