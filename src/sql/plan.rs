//! Planner: turns a parsed SELECT into a tree of [`Plan`] nodes.
//!
//! Optimisations (and the full list — there is no cost-based optimiser):
//!  * `WHERE pk = <literal>` on a single table becomes a point lookup.
//!  * `INNER JOIN ... ON a.x = b.y [AND ...]` on same-typed INTEGER/TEXT/BOOLEAN
//!    columns becomes a hash join; anything else is a nested-loop join.

use super::ast::*;
use super::catalog::Table;
use super::expr::{bind, Scope, ScopeCol};
use crate::error::{Error, Result};
use crate::value::{DataType, Value};

#[derive(Debug, Clone, Copy)]
pub struct PlanOpts {
    pub hash_join: bool,
}

impl Default for PlanOpts {
    fn default() -> Self {
        PlanOpts { hash_join: true }
    }
}

#[derive(Debug, Clone)]
pub enum Plan {
    /// One empty row (SELECT without FROM).
    Empty,
    Scan {
        table: Table,
        pk_eq: Option<Value>,
    },
    Filter {
        input: Box<Plan>,
        pred: Expr,
    },
    NestedLoopJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        pred: Expr,
    },
    HashJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        left_key: usize,
        right_key: usize,
        residual: Option<Expr>,
    },
    Aggregate {
        input: Box<Plan>,
        group_by: Vec<Expr>,
        aggs: Vec<(AggFn, Option<Expr>)>,
    },
    Project {
        input: Box<Plan>,
        exprs: Vec<Expr>,
    },
    Sort {
        input: Box<Plan>,
        keys: Vec<(usize, bool)>,
    },
    Distinct {
        input: Box<Plan>,
    },
    Limit {
        input: Box<Plan>,
        limit: Option<usize>,
        offset: usize,
    },
    Truncate {
        input: Box<Plan>,
        n: usize,
    },
}

impl Plan {
    /// Indented one-line-per-node description (used by tests and the shell's `.plan`).
    pub fn explain(&self) -> String {
        fn go(p: &Plan, d: usize, out: &mut String) {
            let pad = "  ".repeat(d);
            let (line, kids): (String, Vec<&Plan>) = match p {
                Plan::Empty => ("Empty".into(), vec![]),
                Plan::Scan { table, pk_eq } => (
                    match pk_eq {
                        Some(v) => format!("PkLookup {} = {v}", table.name),
                        None => format!("Scan {}", table.name),
                    },
                    vec![],
                ),
                Plan::Filter { input, .. } => ("Filter".into(), vec![input]),
                Plan::NestedLoopJoin { left, right, .. } => {
                    ("NestedLoopJoin".into(), vec![left, right])
                }
                Plan::HashJoin { left, right, .. } => ("HashJoin".into(), vec![left, right]),
                Plan::Aggregate {
                    input,
                    group_by,
                    aggs,
                } => (
                    format!("Aggregate groups={} aggs={}", group_by.len(), aggs.len()),
                    vec![input],
                ),
                Plan::Project { input, exprs } => {
                    (format!("Project cols={}", exprs.len()), vec![input])
                }
                Plan::Sort { input, .. } => ("Sort".into(), vec![input]),
                Plan::Distinct { input } => ("Distinct".into(), vec![input]),
                Plan::Limit {
                    input,
                    limit,
                    offset,
                } => (format!("Limit {limit:?} offset {offset}"), vec![input]),
                Plan::Truncate { input, n } => (format!("Truncate {n}"), vec![input]),
            };
            out.push_str(&format!("{pad}{line}\n"));
            for k in kids {
                go(k, d + 1, out);
            }
        }
        let mut s = String::new();
        go(self, 0, &mut s);
        s
    }
}

pub struct Planned {
    pub plan: Plan,
    pub columns: Vec<String>,
}

fn table_scope(t: &Table, alias: &str) -> Scope {
    Scope {
        cols: t
            .columns
            .iter()
            .map(|c| ScopeCol {
                table: alias.to_string(),
                name: c.name.clone(),
                ty: c.ty,
            })
            .collect(),
    }
}

fn conjuncts(e: Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::And(a, b) => {
            conjuncts(*a, out);
            conjuncts(*b, out);
        }
        e => out.push(e),
    }
}

fn and_all(mut v: Vec<Expr>) -> Option<Expr> {
    let first = if v.is_empty() {
        return None;
    } else {
        v.remove(0)
    };
    Some(
        v.into_iter()
            .fold(first, |a, b| Expr::And(Box::new(a), Box::new(b))),
    )
}

fn const_int(e: &Expr, what: &str) -> Result<i64> {
    match crate::sql::expr::eval(&bind(e.clone(), &Scope::default())?, &[])? {
        Value::Int(i) => Ok(i),
        v => Err(Error::Semantic(format!(
            "{what} must be an integer, found {}",
            v.type_name()
        ))),
    }
}

/// Rewrite a bound expression for evaluation above an Aggregate node whose
/// output is `[group exprs..., aggregate results...]`.
fn rewrite_agg(e: Expr, groups: &[Expr], aggs: &mut Vec<(AggFn, Option<Expr>)>) -> Result<Expr> {
    if let Some(i) = groups.iter().position(|g| *g == e) {
        return Ok(Expr::Slot(i));
    }
    match e {
        Expr::Agg(f, arg) => {
            if let Some(a) = &arg {
                if a.contains_agg() {
                    return Err(Error::Semantic("aggregate calls cannot be nested".into()));
                }
            }
            let key = (f, arg.map(|a| *a));
            let idx = match aggs.iter().position(|x| *x == key) {
                Some(i) => i,
                None => {
                    aggs.push(key);
                    aggs.len() - 1
                }
            };
            Ok(Expr::Slot(groups.len() + idx))
        }
        Expr::Slot(_) => Err(Error::Semantic(
            "a column in the SELECT list, HAVING or ORDER BY must appear in GROUP BY or inside an aggregate".into(),
        )),
        other => other.map_children(&mut |c| rewrite_agg(c, groups, aggs)),
    }
}

fn expr_name(e: &Expr) -> String {
    match e {
        Expr::Col(_, n) => n.clone(),
        Expr::Agg(f, _) => format!("{f:?}").to_lowercase(),
        Expr::Func(n, _) => n.clone(),
        _ => "?column?".into(),
    }
}

pub fn plan_select(
    sel: &Select,
    lookup: &dyn Fn(&str) -> Result<Table>,
    opts: PlanOpts,
) -> Result<Planned> {
    // ---- FROM -----------------------------------------------------------
    let (mut plan, scope) = match &sel.from {
        None => (Plan::Empty, Scope::default()),
        Some(from) => {
            let t = lookup(&from.base.name)?;
            let alias = from.base.alias.clone().unwrap_or_else(|| t.name.clone());
            let mut scope = table_scope(&t, &alias);
            let mut plan = Plan::Scan {
                table: t,
                pk_eq: None,
            };
            for (tref, on) in &from.joins {
                let rt = lookup(&tref.name)?;
                let ralias = tref.alias.clone().unwrap_or_else(|| rt.name.clone());
                if scope.cols.iter().any(|c| c.table == ralias) {
                    return Err(Error::Semantic(format!(
                        "ambiguous table name '{ralias}'; use an alias"
                    )));
                }
                let nleft = scope.cols.len();
                let rscope = table_scope(&rt, &ralias);
                let mut joined = scope.clone();
                joined.cols.extend(rscope.cols.iter().cloned());
                let on_b = bind(on.clone(), &joined)?;
                if on_b.contains_agg() {
                    return Err(Error::Semantic("aggregates are not allowed in ON".into()));
                }
                let right = Plan::Scan {
                    table: rt,
                    pk_eq: None,
                };
                let mut parts = Vec::new();
                conjuncts(on_b.clone(), &mut parts);
                let mut chosen = None;
                if opts.hash_join {
                    for (pi, p) in parts.iter().enumerate() {
                        if let Expr::Cmp(CmpOp::Eq, a, b) = p {
                            if let (Expr::Slot(i), Expr::Slot(j)) = (&**a, &**b) {
                                let (l, r) = if *i < nleft && *j >= nleft {
                                    (*i, *j)
                                } else if *j < nleft && *i >= nleft {
                                    (*j, *i)
                                } else {
                                    continue;
                                };
                                let (lt, rt_) = (joined.cols[l].ty, joined.cols[r].ty);
                                if lt == rt_
                                    && matches!(
                                        lt,
                                        DataType::Integer | DataType::Text | DataType::Boolean
                                    )
                                {
                                    chosen = Some((pi, l, r - nleft));
                                    break;
                                }
                            }
                        }
                    }
                }
                plan = match chosen {
                    Some((pi, l, r)) => {
                        parts.remove(pi);
                        // residual slots refer to the concatenated row, which is what HashJoin emits
                        Plan::HashJoin {
                            left: Box::new(plan),
                            right: Box::new(right),
                            left_key: l,
                            right_key: r,
                            residual: and_all(parts),
                        }
                    }
                    None => Plan::NestedLoopJoin {
                        left: Box::new(plan),
                        right: Box::new(right),
                        pred: on_b,
                    },
                };
                scope = joined;
            }
            (plan, scope)
        }
    };

    // ---- WHERE ----------------------------------------------------------
    if let Some(f) = &sel.filter {
        let pred = bind(f.clone(), &scope)?;
        if pred.contains_agg() {
            return Err(Error::Semantic(
                "aggregate functions are not allowed in WHERE".into(),
            ));
        }
        if let (Plan::Scan { table, pk_eq }, false) = (
            &mut plan,
            sel.from.as_ref().is_some_and(|f| !f.joins.is_empty()),
        ) {
            let mut parts = Vec::new();
            conjuncts(pred.clone(), &mut parts);
            let pk_ty = table.columns[table.pk].ty;
            for p in &parts {
                if let Expr::Cmp(CmpOp::Eq, a, b) = p {
                    let cand = match (&**a, &**b) {
                        (Expr::Slot(i), Expr::Lit(v)) | (Expr::Lit(v), Expr::Slot(i))
                            if *i == table.pk =>
                        {
                            Some(v.clone())
                        }
                        _ => None,
                    };
                    if let Some(v) = cand {
                        let ok = matches!(
                            (&v, pk_ty),
                            (Value::Int(_), DataType::Integer) | (Value::Text(_), DataType::Text)
                        );
                        if ok {
                            *pk_eq = Some(v);
                            break;
                        }
                    }
                }
            }
        }
        plan = Plan::Filter {
            input: Box::new(plan),
            pred,
        };
    }

    // ---- select list ----------------------------------------------------
    let mut items: Vec<(Expr, String)> = Vec::new(); // unbound exprs
    for it in &sel.items {
        match it {
            SelectItem::Star => {
                if scope.cols.is_empty() {
                    return Err(Error::Semantic("SELECT * requires a FROM clause".into()));
                }
                for c in &scope.cols {
                    items.push((
                        Expr::Col(Some(c.table.clone()), c.name.clone()),
                        c.name.clone(),
                    ));
                }
            }
            SelectItem::QualifiedStar(q) => {
                let mut any = false;
                for c in scope.cols.iter().filter(|c| &c.table == q) {
                    any = true;
                    items.push((
                        Expr::Col(Some(c.table.clone()), c.name.clone()),
                        c.name.clone(),
                    ));
                }
                if !any {
                    return Err(Error::Semantic(format!("no such table: {q}")));
                }
            }
            SelectItem::Expr(e, alias) => {
                items.push((e.clone(), alias.clone().unwrap_or_else(|| expr_name(e))))
            }
        }
    }
    let nout = items.len();
    let names: Vec<String> = items.iter().map(|(_, n)| n.clone()).collect();
    let aliases: Vec<Option<String>> = sel
        .items
        .iter()
        .filter_map(|it| match it {
            SelectItem::Expr(_, a) => Some(a.clone()),
            _ => None,
        })
        .collect();
    let alias_pos = |name: &str| -> Option<usize> {
        // aliases only exist for plain expression items; position in `items` equals position
        // in the original list only when no star expansion precedes, so match by name over `items`.
        if aliases.iter().any(|a| a.as_deref() == Some(name)) {
            items.iter().position(|(_, n)| n == name)
        } else {
            None
        }
    };

    // GROUP BY (ordinals and aliases resolve to select expressions, as in SQLite)
    let mut group_exprs: Vec<Expr> = Vec::new();
    for g in &sel.group_by {
        let resolved = match g {
            Expr::Lit(Value::Int(n)) => {
                let n = *n;
                if n < 1 || n as usize > nout {
                    return Err(Error::Semantic(format!(
                        "GROUP BY term {n} is out of range"
                    )));
                }
                items[n as usize - 1].0.clone()
            }
            Expr::Col(None, name)
                if scope.resolve(None, name).is_err() && alias_pos(name).is_some() =>
            {
                items[alias_pos(name).unwrap()].0.clone()
            }
            e => e.clone(),
        };
        let b = bind(resolved, &scope)?;
        if b.contains_agg() {
            return Err(Error::Semantic(
                "aggregate functions are not allowed in GROUP BY".into(),
            ));
        }
        group_exprs.push(b);
    }

    let mut bound_items = Vec::new();
    for (e, _) in &items {
        bound_items.push(bind(e.clone(), &scope)?);
    }
    let having = sel
        .having
        .as_ref()
        .map(|h| bind(h.clone(), &scope))
        .transpose()?;

    // ORDER BY terms -> output column index or hidden extra expression
    let mut sort_keys: Vec<(usize, bool)> = Vec::new();
    let mut hidden: Vec<Expr> = Vec::new();
    for (e, desc) in &sel.order_by {
        let idx = match e {
            Expr::Lit(Value::Int(n)) => {
                if *n < 1 || *n as usize > nout {
                    return Err(Error::Semantic(format!(
                        "ORDER BY term {n} is out of range"
                    )));
                }
                *n as usize - 1
            }
            Expr::Col(None, name) if alias_pos(name).is_some() => alias_pos(name).unwrap(),
            e => {
                let b = bind(e.clone(), &scope)?;
                // reuse an identical select item if there is one
                match bound_items.iter().position(|x| *x == b) {
                    Some(i) => i,
                    None => {
                        hidden.push(b);
                        nout + hidden.len() - 1
                    }
                }
            }
        };
        sort_keys.push((idx, *desc));
    }
    if sel.distinct && !hidden.is_empty() {
        return Err(Error::Semantic(
            "for SELECT DISTINCT, ORDER BY expressions must appear in the select list".into(),
        ));
    }

    let aggregated = !group_exprs.is_empty()
        || bound_items.iter().any(|e| e.contains_agg())
        || having.as_ref().is_some_and(|h| h.contains_agg())
        || hidden.iter().any(|e| e.contains_agg());
    if having.is_some() && !aggregated {
        return Err(Error::Semantic(
            "HAVING requires GROUP BY or an aggregate".into(),
        ));
    }

    let mut proj: Vec<Expr> = bound_items;
    proj.extend(hidden);
    if aggregated {
        let mut aggs = Vec::new();
        let mut new_proj = Vec::new();
        for e in proj {
            new_proj.push(rewrite_agg(e, &group_exprs, &mut aggs)?);
        }
        let having = having
            .map(|h| rewrite_agg(h, &group_exprs, &mut aggs))
            .transpose()?;
        plan = Plan::Aggregate {
            input: Box::new(plan),
            group_by: group_exprs,
            aggs,
        };
        if let Some(h) = having {
            plan = Plan::Filter {
                input: Box::new(plan),
                pred: h,
            };
        }
        proj = new_proj;
    }
    let total = proj.len();
    plan = Plan::Project {
        input: Box::new(plan),
        exprs: proj,
    };
    if !sort_keys.is_empty() {
        plan = Plan::Sort {
            input: Box::new(plan),
            keys: sort_keys,
        };
    }
    if total > nout {
        plan = Plan::Truncate {
            input: Box::new(plan),
            n: nout,
        };
    }
    if sel.distinct {
        plan = Plan::Distinct {
            input: Box::new(plan),
        };
    }
    if sel.limit.is_some() || sel.offset.is_some() {
        let limit = match &sel.limit {
            Some(e) => {
                let n = const_int(e, "LIMIT")?;
                if n < 0 {
                    None
                } else {
                    Some(n as usize)
                }
            }
            None => None,
        };
        let offset = match &sel.offset {
            Some(e) => const_int(e, "OFFSET")?.max(0) as usize,
            None => 0,
        };
        plan = Plan::Limit {
            input: Box::new(plan),
            limit,
            offset,
        };
    }
    Ok(Planned {
        plan,
        columns: names,
    })
}
