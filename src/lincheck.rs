//! Linearizability checker for a set of independent read/write/CAS registers.
//!
//! Wing & Gong's search with Lowe's memoisation ("Testing for linearizability",
//! 2017) — the same family of algorithm as Porcupine/Knossos-WGL:
//! operations are laid out as a time-ordered list of call/return events;
//! repeatedly try to linearize the earliest-called pending operation, lifting
//! it out of the list, and backtrack when a return event is reached before its
//! operation was linearized. Visited `(set of linearized ops, register value)`
//! pairs are cached so equivalent search states are never explored twice.
//!
//! Linearizability is local (compositional), so each key is checked on its
//! own against a register model with initial value `init`.
//!
//! Operations with no recorded return (`ret = None`: timeouts, connection
//! drops - the outcome is *unknown*) are treated as returning at +infinity and
//! with a permissive result: they may take effect at any point after their
//! call, or never. Operations that definitely failed must be filtered out by
//! the caller (they had no effect). Unknown reads carry no information and
//! are dropped.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Input {
    Read,
    Write(i64),
    Cas { old: i64, new: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Output {
    Read(i64),
    Write,
    Cas(bool),
    /// Outcome unknown (only valid with `ret = None`).
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Op {
    pub client: usize,
    pub key: i64,
    pub call: u64,
    pub ret: Option<u64>,
    pub input: Input,
    pub output: Output,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Linearizable,
    /// No linearization exists for `key`. `detail` describes where the search got stuck.
    Violation {
        key: i64,
        detail: String,
    },
    /// Search budget exhausted for `key` (neither proven nor refuted).
    Unknown {
        key: i64,
    },
}

fn step(state: i64, op: &Op) -> Option<i64> {
    match (&op.input, &op.output) {
        (Input::Read, Output::Read(v)) => (state == *v).then_some(state),
        (Input::Read, _) => Some(state),
        (Input::Write(v), _) => Some(*v),
        (Input::Cas { old, new }, Output::Cas(true)) => (state == *old).then_some(*new),
        (Input::Cas { old, .. }, Output::Cas(false)) => (state != *old).then_some(state),
        // unknown outcome: it either took effect (if its precondition held) or did not
        (Input::Cas { old, new }, Output::Unknown) => {
            Some(if state == *old { *new } else { state })
        }
        (Input::Cas { .. }, _) => None,
    }
}

struct Node {
    op: usize,
    is_call: bool,
    matching: usize, // for a call node: the index of its return node
    next: usize,
    prev: usize,
}

/// Check a whole history. `max_steps` bounds the search per key.
pub fn check(history: &[Op], init: i64, max_steps: u64) -> Verdict {
    let mut by_key: BTreeMap<i64, Vec<&Op>> = BTreeMap::new();
    for op in history {
        if op.ret.is_none() && op.input == Input::Read {
            continue; // an unknown read tells us nothing
        }
        by_key.entry(op.key).or_default().push(op);
    }
    let mut unknown = None;
    for (key, ops) in by_key {
        match check_key(&ops, init, max_steps) {
            Ok(true) => {}
            Ok(false) => unreachable!(),
            Err(Some(detail)) => return Verdict::Violation { key, detail },
            Err(None) => unknown = unknown.or(Some(key)),
        }
    }
    match unknown {
        Some(key) => Verdict::Unknown { key },
        None => Verdict::Linearizable,
    }
}

/// `Ok(true)` linearizable; `Err(Some(detail))` violation; `Err(None)` budget exhausted.
fn check_key(ops: &[&Op], init: i64, max_steps: u64) -> Result<bool, Option<String>> {
    let n = ops.len();
    // events: (time, is_return, op). Calls sort before returns at equal times (permissive).
    let mut events: Vec<(u64, bool, usize)> = Vec::with_capacity(2 * n);
    for (i, op) in ops.iter().enumerate() {
        events.push((op.call, false, i));
        events.push((op.ret.unwrap_or(u64::MAX), true, i));
    }
    events.sort_by_key(|e| (e.0, e.1, e.2));
    // linked list with sentinel head at index 0
    let mut nodes: Vec<Node> = vec![Node {
        op: usize::MAX,
        is_call: false,
        matching: 0,
        next: 1,
        prev: 0,
    }];
    let mut ret_node = vec![0usize; n];
    for (pos, &(_, is_ret, op)) in events.iter().enumerate() {
        let idx = pos + 1;
        nodes.push(Node {
            op,
            is_call: !is_ret,
            matching: 0,
            next: idx + 1,
            prev: idx - 1,
        });
        if is_ret {
            ret_node[op] = idx;
        }
    }
    const NIL: usize = usize::MAX;
    let last = nodes.len() - 1;
    nodes[last].next = NIL;
    for i in 1..nodes.len() {
        if nodes[i].is_call {
            nodes[i].matching = ret_node[nodes[i].op];
        }
    }

    fn lift(nodes: &mut [Node], call: usize) {
        let ret = nodes[call].matching;
        let (p, nx) = (nodes[call].prev, nodes[call].next);
        nodes[p].next = nx;
        if nx != usize::MAX {
            nodes[nx].prev = p;
        }
        let (p, nx) = (nodes[ret].prev, nodes[ret].next);
        nodes[p].next = nx;
        if nx != usize::MAX {
            nodes[nx].prev = p;
        }
    }
    fn unlift(nodes: &mut [Node], call: usize) {
        let ret = nodes[call].matching;
        let (p, nx) = (nodes[ret].prev, nodes[ret].next);
        nodes[p].next = ret;
        if nx != usize::MAX {
            nodes[nx].prev = ret;
        }
        let (p, nx) = (nodes[call].prev, nodes[call].next);
        nodes[p].next = call;
        if nx != usize::MAX {
            nodes[nx].prev = call;
        }
    }

    let words = n.div_ceil(64);
    let mut lin = vec![0u64; words];
    let mut cache: HashSet<(Vec<u64>, i64)> = HashSet::new();
    let mut stack: Vec<(usize, i64)> = Vec::new();
    let mut state = init;
    let mut entry = nodes[0].next;
    let mut steps = 0u64;
    let mut deepest = 0usize;
    let mut stuck_at: Option<(usize, i64, Vec<usize>)> = None;
    while nodes[0].next != NIL {
        steps += 1;
        if steps > max_steps {
            return Err(None);
        }
        if nodes[entry].is_call {
            let op = nodes[entry].op;
            if let Some(ns) = step(state, ops[op]) {
                let mut nl = lin.clone();
                nl[op / 64] |= 1 << (op % 64);
                if cache.insert((nl.clone(), ns)) {
                    stack.push((entry, state));
                    state = ns;
                    lin = nl;
                    lift(&mut nodes, entry);
                    entry = nodes[0].next;
                    continue;
                }
            }
            entry = nodes[entry].next;
        } else {
            // a return event is next: its op could not be linearized in time
            if stack.len() >= deepest {
                deepest = stack.len();
                // record the frontier: ops whose calls are still in the list before this return
                let mut frontier = Vec::new();
                let mut e = nodes[0].next;
                while e != entry && e != NIL {
                    if nodes[e].is_call {
                        frontier.push(nodes[e].op);
                    }
                    e = nodes[e].next;
                }
                stuck_at = Some((stack.len(), state, frontier));
            }
            let Some((call, prev_state)) = stack.pop() else {
                let (depth, st, frontier) = stuck_at.unwrap_or((0, init, vec![]));
                let desc: Vec<String> = frontier.iter().map(|&i| describe(ops[i])).collect();
                return Err(Some(format!(
                    "no linearization: after placing {depth} of {n} operations (register = {st}) none of these pending operations can be next: [{}]",
                    desc.join("; ")
                )));
            };
            state = prev_state;
            let op = nodes[call].op;
            lin[op / 64] &= !(1 << (op % 64));
            unlift(&mut nodes, call);
            entry = nodes[call].next;
        }
    }
    Ok(true)
}

fn describe(op: &Op) -> String {
    let t = match op.ret {
        Some(r) => format!("[{}..{}]", op.call, r),
        None => format!("[{}..?]", op.call),
    };
    format!(
        "client {} {:?} -> {:?} {}",
        op.client, op.input, op.output, t
    )
}
