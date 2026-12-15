//! The checker must be shown to FAIL: hand-written non-linearizable histories
//! are rejected, linearizable ones accepted, and on thousands of random small
//! histories it agrees with an independent brute-force permutation search.

use raftsql::lincheck::{check, Input, Op, Output, Verdict};
use rand::{Rng, SeedableRng};

fn op(client: usize, call: u64, ret: Option<u64>, input: Input, output: Output) -> Op {
    Op {
        client,
        key: 0,
        call,
        ret,
        input,
        output,
    }
}
fn r(c: usize, call: u64, ret: u64, v: i64) -> Op {
    op(c, call, Some(ret), Input::Read, Output::Read(v))
}
fn w(c: usize, call: u64, ret: u64, v: i64) -> Op {
    op(c, call, Some(ret), Input::Write(v), Output::Write)
}
fn cas(c: usize, call: u64, ret: u64, old: i64, new: i64, ok: bool) -> Op {
    op(c, call, Some(ret), Input::Cas { old, new }, Output::Cas(ok))
}
fn ok(h: &[Op]) -> bool {
    matches!(check(h, 0, 10_000_000), Verdict::Linearizable)
}

#[test]
fn rejects_stale_read_after_completed_write() {
    // w(1) finished at t=10; a read starting at t=20 still sees the initial 0
    assert!(!ok(&[w(0, 0, 10, 1), r(1, 20, 30, 0)]));
}

#[test]
fn rejects_non_monotonic_reads() {
    // both reads are after the write completed on a single register that is only ever written once
    assert!(!ok(&[w(0, 0, 5, 1), r(1, 10, 20, 1), r(1, 30, 40, 0)]));
}

#[test]
fn rejects_read_of_a_value_never_written() {
    assert!(!ok(&[w(0, 0, 10, 1), r(1, 20, 30, 7)]));
}

#[test]
fn rejects_write_reordering_against_real_time() {
    // w(1) then w(2) strictly ordered in real time; a later read must see 2
    assert!(!ok(&[w(0, 0, 10, 1), w(1, 20, 30, 2), r(2, 40, 50, 1)]));
}

#[test]
fn rejects_two_successful_cas_from_the_same_value() {
    // classic lost update: both CAS(0 -> x) report success
    assert!(!ok(&[
        cas(0, 0, 100, 0, 1, true),
        cas(1, 0, 100, 0, 2, true)
    ]));
}

#[test]
fn rejects_failed_cas_whose_precondition_held() {
    assert!(!ok(&[cas(0, 0, 10, 0, 1, false)]));
}

#[test]
fn rejects_new_old_inversion_across_clients() {
    // read sees 2 (so w(2) is linearized before it), then a later non-overlapping read sees 1
    // while w(1) completed long before w(2) started
    assert!(!ok(&[
        w(0, 0, 10, 1),
        w(0, 20, 30, 2),
        r(1, 40, 50, 2),
        r(2, 60, 70, 1)
    ]));
}

#[test]
fn accepts_valid_concurrent_histories() {
    assert!(ok(&[]));
    assert!(ok(&[r(0, 0, 10, 0)]));
    // read concurrent with a write may see either value
    assert!(ok(&[w(0, 0, 100, 1), r(1, 10, 20, 0)]));
    assert!(ok(&[w(0, 0, 100, 1), r(1, 10, 20, 1)]));
    // sequential CAS chain
    assert!(ok(&[
        cas(0, 0, 10, 0, 1, true),
        cas(0, 20, 30, 1, 2, true),
        cas(1, 40, 50, 1, 3, false),
        r(1, 60, 70, 2)
    ]));
    // two concurrent CAS(0->x): exactly one wins
    assert!(ok(&[
        cas(0, 0, 100, 0, 1, true),
        cas(1, 0, 100, 0, 2, false),
        r(2, 200, 210, 1)
    ]));
}

#[test]
fn unknown_outcome_ops_may_or_may_not_have_happened() {
    // timed-out write(5): later reads may observe it ...
    assert!(ok(&[
        op(0, 0, None, Input::Write(5), Output::Unknown),
        r(1, 10, 20, 5)
    ]));
    // ... or never observe it ...
    assert!(ok(&[
        op(0, 0, None, Input::Write(5), Output::Unknown),
        r(1, 10, 20, 0),
        r(1, 30, 40, 0)
    ]));
    // ... but it cannot flicker: seen, then unseen, with no other write in between
    assert!(!ok(&[
        op(0, 0, None, Input::Write(5), Output::Unknown),
        r(1, 10, 20, 5),
        r(1, 30, 40, 0)
    ]));
    // and an unknown write cannot produce a value out of thin air
    assert!(!ok(&[
        op(0, 0, None, Input::Write(5), Output::Unknown),
        r(1, 10, 20, 9)
    ]));
}

#[test]
fn keys_are_independent() {
    let mut a = w(0, 0, 10, 1);
    a.key = 1;
    let mut b = r(1, 20, 30, 0);
    b.key = 2; // different key: initial value is fine
    assert!(ok(&[a, b]));
}

#[test]
fn violation_reports_a_detail() {
    match check(&[w(0, 0, 10, 1), r(1, 20, 30, 0)], 0, 1_000_000) {
        Verdict::Violation { key, detail } => {
            assert_eq!(key, 0);
            assert!(detail.contains("no linearization"), "{detail}");
        }
        v => panic!("expected violation, got {v:?}"),
    }
}

// ---- independent brute-force oracle ----------------------------------------

fn apply(state: i64, o: &Op) -> Option<i64> {
    match (&o.input, &o.output) {
        (Input::Read, Output::Read(v)) => (state == *v).then_some(state),
        (Input::Write(v), _) => Some(*v),
        (Input::Cas { old, new }, Output::Cas(true)) => (state == *old).then_some(*new),
        (Input::Cas { old, .. }, Output::Cas(false)) => (state != *old).then_some(state),
        _ => None,
    }
}

/// Try every permutation consistent with real-time order (all ops complete).
fn brute(ops: &[Op]) -> bool {
    fn go(ops: &[Op], used: &mut Vec<bool>, state: i64, placed: usize) -> bool {
        if placed == ops.len() {
            return true;
        }
        for i in 0..ops.len() {
            if used[i] {
                continue;
            }
            // op i may go next only if no unplaced op finished before i started
            let blocked =
                (0..ops.len()).any(|j| j != i && !used[j] && ops[j].ret.unwrap() < ops[i].call);
            if blocked {
                continue;
            }
            if let Some(ns) = apply(state, &ops[i]) {
                used[i] = true;
                if go(ops, used, ns, placed + 1) {
                    used[i] = false;
                    return true;
                }
                used[i] = false;
            }
        }
        false
    }
    go(ops, &mut vec![false; ops.len()], 0, 0)
}

fn random_history(rng: &mut rand::rngs::StdRng, n: usize, corrupt: bool, span: u64) -> Vec<Op> {
    // simulate an atomic register: each op takes effect at a random point in its interval
    let mut ops: Vec<(u64, u64, u64, usize, Input)> = Vec::new(); // (point, call, ret, client, input)
    for i in 0..n {
        let call = rng.gen_range(0..span);
        let ret = call + rng.gen_range(1..25u64);
        let point = rng.gen_range(call..=ret);
        let input = match rng.gen_range(0..3) {
            0 => Input::Read,
            1 => Input::Write(rng.gen_range(1..4)),
            _ => Input::Cas {
                old: rng.gen_range(0..4),
                new: rng.gen_range(1..4),
            },
        };
        ops.push((point * 100 + i as u64, call, ret, i % 3, input));
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| ops[i].0);
    let mut state = 0i64;
    let mut outs = vec![Output::Write; n];
    for &i in &order {
        match &ops[i].4 {
            Input::Read => outs[i] = Output::Read(state),
            Input::Write(v) => state = *v,
            Input::Cas { old, new } => {
                if state == *old {
                    state = *new;
                    outs[i] = Output::Cas(true)
                } else {
                    outs[i] = Output::Cas(false)
                }
            }
        }
    }
    let mut h: Vec<Op> = (0..n)
        .map(|i| Op {
            client: ops[i].3,
            key: 0,
            call: ops[i].1,
            ret: Some(ops[i].2),
            input: ops[i].4.clone(),
            output: outs[i].clone(),
        })
        .collect();
    if corrupt {
        let i = rng.gen_range(0..n);
        h[i].output = match &h[i].input {
            Input::Read => Output::Read(rng.gen_range(0..4)),
            Input::Write(_) => Output::Write,
            Input::Cas { .. } => Output::Cas(rng.gen_bool(0.5)),
        };
    }
    h
}

#[test]
fn agrees_with_brute_force_on_random_histories() {
    let mut rng = rand::rngs::StdRng::seed_from_u64(7);
    let (mut lin, mut nonlin) = (0, 0);
    for _ in 0..4000 {
        let n = rng.gen_range(1..=7);
        let corrupt = rng.gen_bool(0.6);
        let h = random_history(&mut rng, n, corrupt, 40);
        let expect = brute(&h);
        assert_eq!(
            ok(&h),
            expect,
            "checker disagrees with brute force on {h:#?}"
        );
        if expect {
            lin += 1
        } else {
            nonlin += 1
        }
    }
    assert!(
        lin > 500 && nonlin > 500,
        "oracle comparison must cover both verdicts: {lin} linearizable / {nonlin} not"
    );
    eprintln!(
        "checker vs brute force: {lin} linearizable, {nonlin} non-linearizable histories agreed"
    );
}

#[test]
fn uncorrupted_simulated_histories_are_always_accepted_at_scale() {
    let mut rng = rand::rngs::StdRng::seed_from_u64(99);
    for _ in 0..300 {
        let h = random_history(&mut rng, 60, false, 400);
        assert!(ok(&h));
    }
}
