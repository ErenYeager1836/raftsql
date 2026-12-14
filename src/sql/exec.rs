//! Volcano-style executor: every plan node becomes a boxed iterator of rows.

use super::ast::*;
use super::catalog::*;
use super::expr::{bind, eval, Scope};
use super::plan::{plan_select, Plan, PlanOpts};
use crate::error::{Error, Result};
use crate::mvcc::{prefix_end, Txn};
use crate::value::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

pub type Row = Vec<Value>;
pub type RowIter<'a> = Box<dyn Iterator<Item = Result<Row>> + 'a>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum QueryResult {
    Rows {
        columns: Vec<String>,
        rows: Vec<Row>,
    },
    Affected(u64),
    Ack(String),
}

/// Row wrapper with the SQL total order, so rows can key a BTreeMap
/// (GROUP BY / DISTINCT treat NULLs as equal to each other).
struct OrdRow(Row);
impl PartialEq for OrdRow {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for OrdRow {}
impl PartialOrd for OrdRow {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for OrdRow {
    fn cmp(&self, o: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(&o.0) {
            let c = a.sort_cmp(b);
            if c != Ordering::Equal {
                return c;
            }
        }
        Ordering::Equal
    }
}

#[derive(PartialEq, Eq, Hash)]
enum HKey {
    Int(i64),
    Text(String),
    Bool(bool),
}

fn hkey(v: &Value) -> Option<HKey> {
    match v {
        Value::Int(i) => Some(HKey::Int(*i)),
        Value::Text(s) => Some(HKey::Text(s.clone())),
        Value::Bool(b) => Some(HKey::Bool(*b)),
        _ => None, // NULL never joins; REAL is excluded by the planner
    }
}

/// Read the rows of `table` (optionally a single PK) with their storage keys.
pub fn scan_table(txn: &Txn, table: &Table, pk_eq: Option<&Value>) -> Result<Vec<(Vec<u8>, Row)>> {
    if let Some(pk) = pk_eq {
        let key = table.row_key(pk)?;
        return Ok(match txn.get(&key)? {
            Some(raw) => vec![(key, decode_row(&raw)?)],
            None => vec![],
        });
    }
    let prefix = row_prefix(&table.name);
    let end = prefix_end(&prefix);
    txn.scan(&prefix, end.as_deref())?
        .into_iter()
        .map(|(k, v)| Ok((k, decode_row(&v)?)))
        .collect()
}

#[derive(Clone)]
struct AggState {
    f: AggFn,
    count: i64,
    int_sum: i64,
    real_sum: f64,
    saw_real: bool,
    best: Option<Value>,
}

impl AggState {
    fn new(f: AggFn) -> Self {
        AggState {
            f,
            count: 0,
            int_sum: 0,
            real_sum: 0.0,
            saw_real: false,
            best: None,
        }
    }

    fn add(&mut self, v: Option<Value>) -> Result<()> {
        let Some(v) = v else {
            self.count += 1; // COUNT(*)
            return Ok(());
        };
        if v.is_null() {
            return Ok(());
        }
        self.count += 1;
        match self.f {
            AggFn::Count => {}
            AggFn::Sum | AggFn::Avg => match v {
                Value::Int(i) => {
                    self.int_sum = self
                        .int_sum
                        .checked_add(i)
                        .ok_or_else(|| Error::Semantic("integer overflow".into()))?;
                    self.real_sum += i as f64;
                }
                Value::Real(r) => {
                    self.saw_real = true;
                    self.real_sum += r;
                }
                other => {
                    return Err(Error::Semantic(format!(
                        "cannot SUM/AVG a {} value",
                        other.type_name()
                    )))
                }
            },
            AggFn::Min | AggFn::Max => {
                let better = match &self.best {
                    None => true,
                    Some(b) => {
                        let o = v.sort_cmp(b);
                        if self.f == AggFn::Min {
                            o == Ordering::Less
                        } else {
                            o == Ordering::Greater
                        }
                    }
                };
                if better {
                    self.best = Some(v);
                }
            }
        }
        Ok(())
    }

    fn finish(&self) -> Value {
        match self.f {
            AggFn::Count => Value::Int(self.count),
            AggFn::Sum => {
                if self.count == 0 {
                    Value::Null
                } else if self.saw_real {
                    Value::Real(self.real_sum)
                } else {
                    Value::Int(self.int_sum)
                }
            }
            AggFn::Avg => {
                if self.count == 0 {
                    Value::Null
                } else {
                    Value::Real(self.real_sum / self.count as f64)
                }
            }
            AggFn::Min | AggFn::Max => self.best.clone().unwrap_or(Value::Null),
        }
    }
}

fn ok_row<T>(r: Result<T>) -> Option<Result<T>> {
    Some(r)
}

pub fn build<'a>(plan: &Plan, txn: &'a Txn) -> Result<RowIter<'a>> {
    Ok(match plan {
        Plan::Empty => Box::new(std::iter::once(Ok(Vec::new()))),
        Plan::Scan { table, pk_eq } => {
            let rows = scan_table(txn, table, pk_eq.as_ref())?;
            Box::new(rows.into_iter().map(|(_, r)| Ok(r)))
        }
        Plan::Filter { input, pred } => {
            let pred = pred.clone();
            Box::new(build(input, txn)?.filter_map(move |r| match r {
                Err(e) => ok_row(Err(e)),
                Ok(row) => match eval(&pred, &row).and_then(|v| v.truth()) {
                    Ok(Some(true)) => Some(Ok(row)),
                    Ok(_) => None,
                    Err(e) => Some(Err(e)),
                },
            }))
        }
        Plan::Project { input, exprs } => {
            let exprs = exprs.clone();
            Box::new(build(input, txn)?.map(move |r| {
                let row = r?;
                exprs.iter().map(|e| eval(e, &row)).collect()
            }))
        }
        Plan::NestedLoopJoin { left, right, pred } => {
            let right_rows = build(right, txn)?.collect::<Result<Vec<_>>>()?;
            let pred = pred.clone();
            Box::new(build(left, txn)?.flat_map(move |l| {
                let mut out: Vec<Result<Row>> = Vec::new();
                match l {
                    Err(e) => out.push(Err(e)),
                    Ok(l) => {
                        for r in &right_rows {
                            let mut row = l.clone();
                            row.extend(r.iter().cloned());
                            match eval(&pred, &row).and_then(|v| v.truth()) {
                                Ok(Some(true)) => out.push(Ok(row)),
                                Ok(_) => {}
                                Err(e) => {
                                    out.push(Err(e));
                                    break;
                                }
                            }
                        }
                    }
                }
                out
            }))
        }
        Plan::HashJoin {
            left,
            right,
            left_key,
            right_key,
            residual,
        } => {
            let mut table: HashMap<HKey, Vec<Row>> = HashMap::new();
            for r in build(right, txn)? {
                let r = r?;
                if let Some(k) = hkey(&r[*right_key]) {
                    table.entry(k).or_default().push(r);
                }
            }
            let (lk, residual) = (*left_key, residual.clone());
            Box::new(build(left, txn)?.flat_map(move |l| {
                let mut out: Vec<Result<Row>> = Vec::new();
                match l {
                    Err(e) => out.push(Err(e)),
                    Ok(l) => {
                        if let Some(matches) = hkey(&l[lk]).and_then(|k| table.get(&k)) {
                            for r in matches {
                                let mut row = l.clone();
                                row.extend(r.iter().cloned());
                                match &residual {
                                    None => out.push(Ok(row)),
                                    Some(p) => match eval(p, &row).and_then(|v| v.truth()) {
                                        Ok(Some(true)) => out.push(Ok(row)),
                                        Ok(_) => {}
                                        Err(e) => {
                                            out.push(Err(e));
                                            break;
                                        }
                                    },
                                }
                            }
                        }
                    }
                }
                out
            }))
        }
        Plan::Aggregate {
            input,
            group_by,
            aggs,
        } => {
            let mut groups: BTreeMap<OrdRow, Vec<AggState>> = BTreeMap::new();
            let fresh = || {
                aggs.iter()
                    .map(|(f, _)| AggState::new(*f))
                    .collect::<Vec<_>>()
            };
            for r in build(input, txn)? {
                let row = r?;
                let key: Row = group_by
                    .iter()
                    .map(|g| eval(g, &row))
                    .collect::<Result<_>>()?;
                let states = groups.entry(OrdRow(key)).or_insert_with(fresh);
                for (st, (_, arg)) in states.iter_mut().zip(aggs) {
                    let v = match arg {
                        Some(a) => Some(eval(a, &row)?),
                        None => None,
                    };
                    st.add(v)?;
                }
            }
            if groups.is_empty() && group_by.is_empty() {
                groups.insert(OrdRow(vec![]), fresh());
            }
            Box::new(groups.into_iter().map(|(k, states)| {
                let mut row = k.0;
                row.extend(states.iter().map(|s| s.finish()));
                Ok(row)
            }))
        }
        Plan::Sort { input, keys } => {
            let mut rows = build(input, txn)?.collect::<Result<Vec<_>>>()?;
            let keys = keys.clone();
            rows.sort_by(|a, b| {
                for (i, desc) in &keys {
                    let o = a[*i].sort_cmp(&b[*i]);
                    let o = if *desc { o.reverse() } else { o };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                Ordering::Equal
            });
            Box::new(rows.into_iter().map(Ok))
        }
        Plan::Distinct { input } => {
            let mut seen: HashSet<Vec<u8>> = HashSet::new();
            Box::new(build(input, txn)?.filter_map(move |r| match r {
                Err(e) => Some(Err(e)),
                Ok(row) => {
                    // numeric-normalised canonical form so 1 and 1.0 dedupe together
                    let canon: Vec<Value> = row
                        .iter()
                        .map(|v| match v {
                            Value::Int(i) => Value::Real(*i as f64),
                            Value::Bool(b) => Value::Real(*b as i64 as f64),
                            o => o.clone(),
                        })
                        .collect();
                    if seen.insert(encode_row(&canon)) {
                        Some(Ok(row))
                    } else {
                        None
                    }
                }
            }))
        }
        Plan::Limit {
            input,
            limit,
            offset,
        } => {
            let it = build(input, txn)?.skip(*offset);
            match limit {
                Some(n) => Box::new(it.take(*n)),
                None => Box::new(it),
            }
        }
        Plan::Truncate { input, n } => {
            let n = *n;
            Box::new(build(input, txn)?.map(move |r| {
                let mut row = r?;
                row.truncate(n);
                Ok(row)
            }))
        }
    })
}

fn eval_const(e: &Expr) -> Result<Value> {
    eval(&bind(e.clone(), &Scope::default())?, &[])
}

pub fn exec_stmt(stmt: &Stmt, txn: &mut Txn, opts: PlanOpts) -> Result<QueryResult> {
    match stmt {
        Stmt::Select(sel) => {
            let t: &Txn = txn;
            let planned = plan_select(sel, &|n| load_table(t, n), opts)?;
            let rows = build(&planned.plan, t)?.collect::<Result<Vec<_>>>()?;
            Ok(QueryResult::Rows {
                columns: planned.columns,
                rows,
            })
        }
        Stmt::CreateTable {
            name,
            columns,
            if_not_exists,
        } => {
            if table_exists(txn, name)? {
                return if *if_not_exists {
                    Ok(QueryResult::Ack("table exists".into()))
                } else {
                    Err(Error::Semantic(format!("table {name} already exists")))
                };
            }
            let table = build_table(name, columns.clone())?;
            txn.set(
                schema_key(name),
                bincode::serialize(&table).expect("serialize schema"),
            );
            Ok(QueryResult::Ack(format!("created table {name}")))
        }
        Stmt::DropTable { name, if_exists } => {
            if !table_exists(txn, name)? {
                return if *if_exists {
                    Ok(QueryResult::Ack("no such table".into()))
                } else {
                    Err(Error::Semantic(format!("no such table: {name}")))
                };
            }
            let prefix = row_prefix(name);
            let end = prefix_end(&prefix);
            let keys: Vec<Vec<u8>> = txn
                .scan(&prefix, end.as_deref())?
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            for k in keys {
                txn.delete(k);
            }
            txn.delete(schema_key(name));
            Ok(QueryResult::Ack(format!("dropped table {name}")))
        }
        Stmt::Insert {
            table,
            columns,
            rows,
        } => {
            let t = load_table(txn, table)?;
            let idxs: Vec<usize> = match columns {
                None => (0..t.columns.len()).collect(),
                Some(cols) => {
                    let mut v = Vec::new();
                    for c in cols {
                        let i = t.col_index(c).ok_or_else(|| {
                            Error::Semantic(format!("table {table} has no column {c}"))
                        })?;
                        if v.contains(&i) {
                            return Err(Error::Semantic(format!("column {c} specified twice")));
                        }
                        v.push(i);
                    }
                    v
                }
            };
            let mut n = 0;
            for exprs in rows {
                if exprs.len() != idxs.len() {
                    return Err(Error::Semantic(format!(
                        "expected {} values, got {}",
                        idxs.len(),
                        exprs.len()
                    )));
                }
                let mut row = vec![Value::Null; t.columns.len()];
                for (e, &i) in exprs.iter().zip(&idxs) {
                    row[i] = eval_const(e)?;
                }
                store_new_row(txn, &t, row)?;
                n += 1;
            }
            Ok(QueryResult::Affected(n))
        }
        Stmt::Update {
            table,
            sets,
            filter,
        } => {
            let t = load_table(txn, table)?;
            let scope = Scope {
                cols: t
                    .columns
                    .iter()
                    .map(|c| super::expr::ScopeCol {
                        table: t.name.clone(),
                        name: c.name.clone(),
                        ty: c.ty,
                    })
                    .collect(),
            };
            let pred = filter
                .as_ref()
                .map(|f| bind(f.clone(), &scope))
                .transpose()?;
            let mut assigns = Vec::new();
            for (c, e) in sets {
                let i = t
                    .col_index(c)
                    .ok_or_else(|| Error::Semantic(format!("table {table} has no column {c}")))?;
                let b = bind(e.clone(), &scope)?;
                if b.contains_agg() {
                    return Err(Error::Semantic(
                        "aggregates are not allowed in UPDATE".into(),
                    ));
                }
                assigns.push((i, b));
            }
            let pk_eq = match &pred {
                Some(Expr::Cmp(CmpOp::Eq, a, b)) => match (&**a, &**b) {
                    (Expr::Slot(i), Expr::Lit(v)) | (Expr::Lit(v), Expr::Slot(i)) if *i == t.pk => {
                        match (v, t.columns[t.pk].ty) {
                            (Value::Int(_), DataType::Integer)
                            | (Value::Text(_), DataType::Text) => Some(v.clone()),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                _ => None,
            };
            let matched = matching_rows(txn, &t, pred.as_ref(), pk_eq.as_ref())?;
            let mut n = 0;
            for (key, old) in matched {
                let mut new = old.clone();
                for (i, e) in &assigns {
                    new[*i] = eval(e, &old)?;
                }
                let new = check_row(&t, new)?;
                let new_key = t.row_key(&new[t.pk])?;
                if new_key != key {
                    if txn.get(&new_key)?.is_some() {
                        return Err(Error::Constraint(format!(
                            "UNIQUE constraint failed: {}.{}",
                            t.name, t.columns[t.pk].name
                        )));
                    }
                    txn.delete(key);
                }
                txn.set(new_key, encode_row(&new));
                n += 1;
            }
            Ok(QueryResult::Affected(n))
        }
        Stmt::Delete { table, filter } => {
            let t = load_table(txn, table)?;
            let scope = Scope {
                cols: t
                    .columns
                    .iter()
                    .map(|c| super::expr::ScopeCol {
                        table: t.name.clone(),
                        name: c.name.clone(),
                        ty: c.ty,
                    })
                    .collect(),
            };
            let pred = filter
                .as_ref()
                .map(|f| bind(f.clone(), &scope))
                .transpose()?;
            let matched = matching_rows(txn, &t, pred.as_ref(), None)?;
            let n = matched.len() as u64;
            for (k, _) in matched {
                txn.delete(k);
            }
            Ok(QueryResult::Affected(n))
        }
        Stmt::Begin | Stmt::Commit | Stmt::Rollback => Err(Error::Internal(
            "transaction control is handled by the session".into(),
        )),
    }
}

fn matching_rows(
    txn: &Txn,
    t: &Table,
    pred: Option<&Expr>,
    pk_eq: Option<&Value>,
) -> Result<Vec<(Vec<u8>, Row)>> {
    if let Some(p) = pred {
        if p.contains_agg() {
            return Err(Error::Semantic(
                "aggregate functions are not allowed in WHERE".into(),
            ));
        }
    }
    let mut out = Vec::new();
    for (k, row) in scan_table(txn, t, pk_eq)? {
        let keep = match pred {
            None => true,
            Some(p) => eval(p, &row)?.truth()? == Some(true),
        };
        if keep {
            out.push((k, row));
        }
    }
    Ok(out)
}

/// Type-check/coerce a full row and enforce NOT NULL.
fn check_row(t: &Table, row: Row) -> Result<Row> {
    let mut out = Vec::with_capacity(row.len());
    for (v, c) in row.into_iter().zip(&t.columns) {
        let v = v.coerce_to(c.ty)?;
        if v.is_null() && c.not_null {
            return Err(Error::Constraint(format!(
                "NOT NULL constraint failed: {}.{}",
                t.name, c.name
            )));
        }
        out.push(v);
    }
    Ok(out)
}

fn store_new_row(txn: &mut Txn, t: &Table, row: Row) -> Result<()> {
    let row = check_row(t, row)?;
    let key = t.row_key(&row[t.pk])?;
    if txn.get(&key)?.is_some() {
        return Err(Error::Constraint(format!(
            "UNIQUE constraint failed: {}.{}",
            t.name, t.columns[t.pk].name
        )));
    }
    txn.set(key, encode_row(&row));
    Ok(())
}
