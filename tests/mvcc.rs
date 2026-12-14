//! MVCC / snapshot-isolation behaviour, including a test that *demonstrates*
//! write skew: the isolation level is snapshot isolation, not serializable.

use raftsql::error::Error;
use raftsql::mvcc::LocalDb;
use raftsql::sql::{QueryResult, Session};
use raftsql::storage::{LsmStorage, MemStorage, Storage};
use raftsql::value::Value;

fn count(s: &mut Session, sql: &str) -> i64 {
    match s.execute_one(sql).unwrap() {
        QueryResult::Rows { rows, .. } => match rows[0][0] {
            Value::Int(n) => n,
            _ => panic!(),
        },
        _ => panic!(),
    }
}

fn setup(store: Box<dyn Storage>) -> (Session, Session) {
    let db = LocalDb::new(store);
    let mut a = Session::new(db.clone());
    let b = Session::new(db);
    a.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    (a, b)
}

#[test]
fn snapshot_reads_are_repeatable() {
    let (mut a, mut b) = setup(Box::new(MemStorage::new()));
    a.execute("INSERT INTO t VALUES (1, 100)").unwrap();
    a.execute("BEGIN").unwrap();
    assert_eq!(count(&mut a, "SELECT v FROM t WHERE id = 1"), 100);
    b.execute("UPDATE t SET v = 200 WHERE id = 1").unwrap();
    b.execute("INSERT INTO t VALUES (2, 5)").unwrap();
    // a still sees its snapshot: same value, no phantom row
    assert_eq!(count(&mut a, "SELECT v FROM t WHERE id = 1"), 100);
    assert_eq!(count(&mut a, "SELECT COUNT(*) FROM t"), 1);
    a.execute("COMMIT").unwrap();
    assert_eq!(count(&mut a, "SELECT v FROM t WHERE id = 1"), 200);
}

#[test]
fn write_write_conflict_first_committer_wins() {
    let (mut a, mut b) = setup(Box::new(MemStorage::new()));
    a.execute("INSERT INTO t VALUES (1, 0)").unwrap();
    a.execute("BEGIN").unwrap();
    b.execute("BEGIN").unwrap();
    a.execute("UPDATE t SET v = v + 1 WHERE id = 1").unwrap();
    b.execute("UPDATE t SET v = v + 10 WHERE id = 1").unwrap();
    a.execute("COMMIT").unwrap();
    assert!(matches!(b.execute_one("COMMIT"), Err(Error::Conflict(_))));
    assert_eq!(
        count(&mut a, "SELECT v FROM t WHERE id = 1"),
        1,
        "no lost update"
    );
}

#[test]
fn concurrent_inserts_of_same_key_conflict() {
    let (mut a, mut b) = setup(Box::new(MemStorage::new()));
    a.execute("BEGIN").unwrap();
    b.execute("BEGIN").unwrap();
    a.execute("INSERT INTO t VALUES (7, 1)").unwrap();
    b.execute("INSERT INTO t VALUES (7, 2)").unwrap();
    a.execute("COMMIT").unwrap();
    assert!(matches!(b.execute_one("COMMIT"), Err(Error::Conflict(_))));
}

/// Classic write skew (two on-call doctors). Each transaction reads both rows,
/// sees the invariant "at least one doctor on call" holding, and takes *itself*
/// off call. Their write sets are disjoint, so snapshot isolation commits both
/// and the invariant breaks. Under serializability one would have to abort.
#[test]
fn write_skew_occurs_under_snapshot_isolation() {
    for store in [Box::new(MemStorage::new()) as Box<dyn Storage>, {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.keep();
        Box::new(LsmStorage::open(p).unwrap())
    }] {
        let (mut a, mut b) = setup(store);
        a.execute("INSERT INTO t VALUES (1, 1), (2, 1)").unwrap(); // v = on call
        a.execute("BEGIN").unwrap();
        b.execute("BEGIN").unwrap();
        assert_eq!(count(&mut a, "SELECT SUM(v) FROM t"), 2);
        assert_eq!(count(&mut b, "SELECT SUM(v) FROM t"), 2);
        a.execute("UPDATE t SET v = 0 WHERE id = 1").unwrap();
        b.execute("UPDATE t SET v = 0 WHERE id = 2").unwrap();
        a.execute("COMMIT").unwrap();
        b.execute("COMMIT").unwrap(); // succeeds: disjoint write sets
        assert_eq!(
            count(&mut a, "SELECT SUM(v) FROM t"),
            0,
            "invariant violated: write skew happened"
        );
    }
}

#[test]
fn lsm_and_memory_engines_agree() {
    let dir = tempfile::tempdir().unwrap();
    let (mut l, _) = setup(Box::new(LsmStorage::open(dir.path()).unwrap()));
    let (mut m, _) = setup(Box::new(MemStorage::new()));
    for n in 0..300 {
        let sql = format!("INSERT INTO t VALUES ({n}, {})", n * 7 % 13);
        l.execute(&sql).unwrap();
        m.execute(&sql).unwrap();
        if n % 5 == 0 {
            let u = format!("UPDATE t SET v = v + 1 WHERE id < {}", n / 2);
            l.execute(&u).unwrap();
            m.execute(&u).unwrap();
        }
        if n % 17 == 0 {
            let d = format!("DELETE FROM t WHERE id = {}", n / 3);
            l.execute(&d).unwrap();
            m.execute(&d).unwrap();
        }
    }
    let q = "SELECT * FROM t ORDER BY id";
    assert_eq!(l.execute_one(q).unwrap(), m.execute_one(q).unwrap());
}

#[test]
fn lsm_state_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (mut a, _) = setup(Box::new(LsmStorage::open(dir.path()).unwrap()));
        a.execute("INSERT INTO t VALUES (1, 11), (2, 22)").unwrap();
    }
    let db = LocalDb::new(Box::new(LsmStorage::open(dir.path()).unwrap()));
    let mut s = Session::new(db);
    assert_eq!(count(&mut s, "SELECT SUM(v) FROM t"), 33);
}
