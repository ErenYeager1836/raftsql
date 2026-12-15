#!/usr/bin/env python3
"""Differential tester: raftsql's SQL engine vs SQLite.

Generates random, type-correct statements inside raftsql's supported subset,
runs the identical statement stream on SQLite (python sqlite3) and on three
raftsql configurations (in-memory + hash joins, in-memory + nested-loop joins,
minilsm + hash joins), and compares every result.

Usage: diff.py --seed N --queries N --bin target/debug/raftsql-sql

Documented, deliberate differences (see README) are avoided by the generator:
static typing (no cross-type comparisons), integer overflow is an error in
raftsql (magnitudes are kept small), `||` only on TEXT, no bare non-grouped
columns, deterministic ORDER BY whenever LIMIT is used.
"""
import argparse, json, math, random, sqlite3, subprocess, sys, tempfile, shutil, os

TEXTS = ["a", "b", "ab", "abc", "", "Hello", "hello", "x_y", "100%", "é", "日本", "B", "zz"]
REALS = [-2.5, -1.0, 0.0, 0.5, 1.5, 2.0, 3.25, 10.0, -0.75]
LIKE_PATS = ["a%", "%b", "_b%", "H%", "%l%", "%", "", "x_y", "%%", "a_c", "%é%"]


def q(s):
    return "'" + s.replace("'", "''") + "'"


class Col:
    def __init__(self, name, ty, notnull=False, pk=False):
        self.name, self.ty, self.notnull, self.pk = name, ty, notnull, pk


class Table:
    def __init__(self, name, cols):
        self.name, self.cols = name, cols


def lit(rng, ty, nullable=True):
    if nullable and rng.random() < 0.15:
        return "NULL"
    if ty == "int":
        return str(rng.randint(-10, 10))
    if ty == "real":
        return repr(rng.choice(REALS))
    if ty == "text":
        return q(rng.choice(TEXTS))
    return rng.choice(["true", "false"])


def type_sql(ty):
    return {"int": "INTEGER", "real": "REAL", "text": "TEXT", "bool": "BOOLEAN"}[ty]


def gen_table(rng, name):
    n = rng.randint(2, 4)
    cols = [Col("id", "text" if rng.random() < 0.2 else "int", True, True)]
    for i in range(n):
        ty = rng.choice(["int", "int", "real", "text", "text", "bool"])
        cols.append(Col(f"c{i}", ty, rng.random() < 0.25))
    return Table(name, cols)


def pk_lit(c, n):
    return q(f"k{n}") if c.ty == "text" else str(n)


def create_sql(t):
    parts = []
    for c in t.cols:
        s = f"{c.name} {type_sql(c.ty)}"
        if c.pk:
            s += " PRIMARY KEY"
        elif c.notnull:
            s += " NOT NULL"
        parts.append(s)
    return f"CREATE TABLE {t.name} ({', '.join(parts)})"


# ---- typed expression generation ---------------------------------------

def refs(cols, ty):
    return [c for c in cols if c[1] == ty]


def gen_expr(rng, ty, cols, d=0):
    """cols: list of (ref_sql, type)"""
    leaf = d >= 3 or rng.random() < 0.3
    cs = refs(cols, ty)
    if leaf:
        if cs and rng.random() < 0.65:
            return rng.choice(cs)[0]
        return lit(rng, ty)
    g = lambda t: gen_expr(rng, t, cols, d + 1)
    if ty == "int":
        k = rng.choice(["arith", "arith", "arith", "abs", "len", "coalesce", "neg", "case"])
        if k == "arith":
            return f"({g('int')} {rng.choice(['+', '-', '*', '/', '%'])} {g('int')})"
        if k == "abs":
            return f"ABS({g('int')})"
        if k == "len":
            return f"LENGTH({g('text')})"
        if k == "coalesce":
            return f"COALESCE({g('int')}, {g('int')})"
        if k == "neg":
            return f"(-{g('int')})"
        return gen_expr(rng, "int", cols, 3)
    if ty == "real":
        k = rng.choice(["arith", "arith", "abs", "coalesce", "mix"])
        if k == "arith":
            return f"({g('real')} {rng.choice(['+', '-', '*', '/'])} {g('real')})"
        if k == "mix":
            a, b = g("real"), g("int")
            if rng.random() < 0.5:
                a, b = b, a
            return f"({a} {rng.choice(['+', '-', '*', '/'])} {b})"
        if k == "abs":
            return f"ABS({g('real')})"
        return f"COALESCE({g('real')}, {g('real')})"
    if ty == "text":
        k = rng.choice(["cat", "upper", "lower", "coalesce", "leaf"])
        if k == "cat":
            return f"({g('text')} || {g('text')})"
        if k == "upper":
            return f"UPPER({g('text')})"
        if k == "lower":
            return f"LOWER({g('text')})"
        if k == "coalesce":
            return f"COALESCE({g('text')}, {g('text')})"
        return gen_expr(rng, "text", cols, 3)
    # bool
    k = rng.choice(["cmp", "cmp", "cmp", "and", "or", "not", "isnull", "in", "between", "like", "boolcmp"])
    if k == "cmp":
        t = rng.choice(["int", "int", "real", "text", "mix"])
        op = rng.choice(["=", "!=", "<>", "<", "<=", ">", ">="])
        if t == "mix":
            return f"({g('int')} {op} {g('real')})"
        return f"({g(t)} {op} {g(t)})"
    if k == "boolcmp":
        return f"({g('bool')} {rng.choice(['=', '!='])} {g('bool')})"
    if k == "and":
        return f"({g('bool')} AND {g('bool')})"
    if k == "or":
        return f"({g('bool')} OR {g('bool')})"
    if k == "not":
        return f"(NOT {g('bool')})"
    if k == "isnull":
        t = rng.choice(["int", "real", "text", "bool"])
        return f"({g(t)} IS {rng.choice(['', 'NOT '])}NULL)"
    if k == "in":
        t = rng.choice(["int", "text", "real"])
        items = ", ".join(g(t) if rng.random() < 0.4 else lit(rng, t) for _ in range(rng.randint(1, 4)))
        return f"({g(t)} {rng.choice(['', 'NOT '])}IN ({items}))"
    if k == "between":
        t = rng.choice(["int", "text", "real"])
        return f"({g(t)} {rng.choice(['', 'NOT '])}BETWEEN {g(t)} AND {g(t)})"
    return f"({g('text')} {rng.choice(['', 'NOT '])}LIKE {q(rng.choice(LIKE_PATS))})"


def gen_flat(rng, cols):
    """Unparenthesised expressions: exercises operator precedence/associativity."""
    ints = lambda: gen_expr(rng, "int", cols, 3)
    def arith():
        n = rng.randint(2, 4)
        s = ints()
        for _ in range(n - 1):
            s += f" {rng.choice(['+', '-', '*', '/', '%'])} {ints()}"
        return s
    def cmp():
        return f"{arith()} {rng.choice(['=', '<', '<=', '>', '>=', '!='])} {arith()}"
    s = cmp()
    for _ in range(rng.randint(0, 3)):
        s += f" {rng.choice(['AND', 'OR'])} {rng.choice(['', 'NOT '])}{cmp()}"
    return s


def sel_cols(tables, qualify=None):
    q = (len(tables) > 1) if qualify is None else qualify
    out = []
    for alias, t in tables:
        for c in t.cols:
            out.append((f"{alias}.{c.name}" if q else c.name, c.ty))
    return out


def gen_from(rng, tabs):
    """returns (from_sql, [(alias, Table)])"""
    t0 = rng.choice(tabs)
    if rng.random() < 0.55:
        return t0.name, [(t0.name, t0)]
    n = rng.choice([2, 2, 2, 3])
    chosen = [("t0", t0)]
    sql = f"{t0.name} AS t0"
    for i in range(1, n):
        t = rng.choice(tabs)
        al = f"t{i}"
        cur = sel_cols(chosen, True)
        new = [(f"{al}.{c.name}", c.ty) for c in t.cols]
        eq_pairs = [(a, b) for a in cur for b in new if a[1] == b[1] and a[1] in ("int", "text", "bool")]
        r = rng.random()
        if r < 0.65 and eq_pairs:
            a, b = rng.choice(eq_pairs)
            on = f"{a[0]} = {b[0]}"
            if rng.random() < 0.3:
                on += f" AND {gen_expr(rng, 'bool', cur + new, 2)}"
        elif r < 0.85 and [p for p in eq_pairs if p[0][1] == "int"]:
            a, b = rng.choice([p for p in eq_pairs if p[0][1] == "int"])
            on = f"{a[0]} {rng.choice(['<', '>', '<=', '!='])} {b[0]}"
        else:
            on = gen_expr(rng, "bool", cur + new, 1)
        kw = rng.choice(["JOIN", "INNER JOIN"])
        sql += f" {kw} {t.name} AS {al} ON {on}"
        chosen.append((al, t))
    return sql, chosen


def total_order(n, rng):
    """ORDER BY every output ordinal (some DESC) -> deterministic output."""
    return " ORDER BY " + ", ".join(f"{i + 1}{rng.choice(['', ' DESC'])}" for i in range(n))


def split_top(s):
    """split on top-level commas"""
    out, depth, cur, inq = [], 0, "", False
    for ch in s:
        if ch == "'":
            inq = not inq
        if not inq:
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            elif ch == "," and depth == 0:
                out.append(cur)
                cur = ""
                continue
        cur += ch
    out.append(cur)
    return out


def alias_items(items):
    return ", ".join(f"{e} AS a{i}" for i, e in enumerate(items))


def alias_order(n, rng):
    return " ORDER BY " + ", ".join(f"a{i}{rng.choice(['', ' DESC'])}" for i in range(n))


def gen_select(rng, tabs):
    from_sql, chosen = gen_from(rng, tabs)
    cols = sel_cols(chosen)
    kind = rng.choices(["plain", "agg", "group", "distinct", "noFrom", "flat"], [30, 15, 25, 8, 4, 8])[0]
    where = ""
    if rng.random() < 0.6 and kind != "noFrom":
        where = f" WHERE {gen_expr(rng, 'bool', cols, 1)}"
    if kind == "noFrom":
        e = [gen_expr(rng, rng.choice(["int", "real", "text", "bool"]), [], 1) for _ in range(rng.randint(1, 3))]
        return f"SELECT {', '.join(e)}", False
    if kind == "flat":
        return f"SELECT id FROM {tabs[0].name} WHERE {gen_flat(rng, [(c.name, c.ty) for c in tabs[0].cols])} ORDER BY 1", True
    if kind == "plain" and rng.random() < 0.15:
        t0 = chosen[0][1]
        star = rng.choice(["*", f"{chosen[0][0]}.*"])
        ncols = sum(len(t.cols) for _, t in chosen) if star == "*" else len(t0.cols)
        return f"SELECT {star} FROM {from_sql}{where}{total_order(ncols, rng)}", True
    if kind == "plain" and len(chosen) == 1 and rng.random() < 0.2:
        t0 = chosen[0][1]
        return f"SELECT * FROM {t0.name} WHERE id = {pk_lit(t0.cols[0], rng.randint(1, 45))}", False
    if kind == "plain":
        n = rng.randint(1, 4)
        items = ", ".join(gen_expr(rng, rng.choice(["int", "real", "text", "bool"]), cols, 1) if rng.random() < 0.8 else rng.choice(cols)[0] for _ in range(n))
        ordered = rng.random() < 0.5
        use_alias = ordered and rng.random() < 0.3
        if use_alias:
            items = alias_items([x.strip() for x in split_top(items)])
        s = f"SELECT {items} FROM {from_sql}{where}"
        if ordered:
            s += alias_order(n, rng) if use_alias else total_order(n, rng)
            if rng.random() < 0.5:
                s += f" LIMIT {rng.randint(0, 8)}"
                if rng.random() < 0.5:
                    s += f" OFFSET {rng.randint(0, 5)}"
        return s, ordered
    if kind == "distinct":
        n = rng.randint(1, 3)
        items = ", ".join(rng.choice(cols)[0] if rng.random() < 0.7 else gen_expr(rng, rng.choice(["int", "text"]), cols, 2) for _ in range(n))
        ordered = rng.random() < 0.5
        s = f"SELECT DISTINCT {items} FROM {from_sql}{where}"
        if ordered:
            s += total_order(n, rng)
            if rng.random() < 0.4:
                s += f" LIMIT {rng.randint(1, 6)}"
        return s, ordered
    def agg(c=None):
        f = rng.choice(["COUNT", "SUM", "MIN", "MAX", "AVG", "CNTSTAR"])
        if f == "CNTSTAR":
            return "COUNT(*)"
        if f == "COUNT":
            return f"COUNT({gen_expr(rng, rng.choice(['int', 'real', 'text', 'bool']), cols, 1)})"
        if f in ("SUM", "AVG"):
            return f"{f}({gen_expr(rng, rng.choice(['int', 'int', 'real']), cols, 1)})"
        return f"{f}({gen_expr(rng, rng.choice(['int', 'real', 'text']), cols, 1)})"
    def agg_item():
        r = rng.random()
        if r < 0.15:
            num = rng.choice(["COUNT(*)", f"SUM({gen_expr(rng, 'int', cols, 1)})", f"MAX({gen_expr(rng, 'int', cols, 1)})", f"AVG({gen_expr(rng, 'int', cols, 1)})"])
            return f"({num} {rng.choice(['+', '-', '*'])} {rng.randint(1, 3)})"
        if r < 0.22:
            return f"COALESCE({agg()}, 0)"
        return agg()
    if kind == "agg":
        n = rng.randint(1, 3)
        return f"SELECT {', '.join(agg_item() for _ in range(n))} FROM {from_sql}{where}", False
    # group
    gk = []
    for _ in range(rng.randint(1, 2)):
        gk.append(rng.choice(cols)[0] if rng.random() < 0.7 else gen_expr(rng, rng.choice(["int", "text"]), cols, 2))
    items = list(gk) + [agg_item() for _ in range(rng.randint(1, 2))]
    gb = ", ".join(str(i + 1) for i in range(len(gk))) if rng.random() < 0.25 else ", ".join(gk)
    s = f"SELECT {', '.join(items)} FROM {from_sql}{where} GROUP BY {gb}"
    if rng.random() < 0.4:
        s += f" HAVING {rng.choice(['COUNT(*) > 1', 'COUNT(*) >= 2', 'MAX(' + rng.choice(cols)[0] + ') IS NOT NULL', 'SUM(' + gen_expr(rng, 'int', cols, 2) + ') > 0', 'NOT (COUNT(*) = 1)'])}"
    ordered = rng.random() < 0.6
    if ordered:
        s += total_order(len(items), rng)
        if rng.random() < 0.3:
            s += f" LIMIT {rng.randint(1, 5)}"
    return s, ordered


def gen_dml(rng, tabs, state):
    t = rng.choice(tabs)
    r = rng.random()
    cols = [(c.name, c.ty) for c in t.cols]
    if r < 0.45:
        ncols = [c for c in t.cols]
        rows = []
        for _ in range(rng.randint(1, 3)):
            vals = []
            for c in ncols:
                if c.pk:
                    vals.append(pk_lit(c, rng.randint(1, state["maxid"] + 5)))
                else:
                    vals.append(lit(rng, c.ty, nullable=not c.notnull or rng.random() < 0.05))
            rows.append("(" + ", ".join(vals) + ")")
        if rng.random() < 0.5:
            return f"INSERT INTO {t.name} ({', '.join(c.name for c in ncols)}) VALUES {', '.join(rows)}"
        return f"INSERT INTO {t.name} VALUES {', '.join(rows)}"
    if r < 0.8:
        cands = [c for c in t.cols if not c.pk]
        sets = []
        for c in rng.sample(cands, rng.randint(1, min(2, len(cands)))):
            sets.append(f"{c.name} = {gen_expr(rng, c.ty, cols, 1)}")
        w = f" WHERE {gen_expr(rng, 'bool', cols, 1)}" if rng.random() < 0.8 else ""
        return f"UPDATE {t.name} SET {', '.join(sets)}{w}"
    w = f" WHERE {gen_expr(rng, 'bool', cols, 1)}" if rng.random() < 0.9 else " WHERE id = " + pk_lit(t.cols[0], rng.randint(1, state['maxid']))
    return f"DELETE FROM {t.name}{w}"


def mutate(rng, sql):
    """Token-level mutation for error-agreement fuzzing."""
    toks = sql.split(" ")
    if len(toks) < 3:
        return sql
    k = rng.choice(["drop", "dup", "swap", "kw"])
    i = rng.randrange(len(toks))
    if k == "drop":
        del toks[i]
    elif k == "dup":
        toks.insert(i, toks[i])
    elif k == "swap" and i + 1 < len(toks):
        toks[i], toks[i + 1] = toks[i + 1], toks[i]
    else:
        toks[i] = rng.choice(["WHERE", "FROM", ")", "(", "AND", "NULL", "1", "'x'", "SELECT", ",", "BY"])
    return " ".join(toks)


# ---- engines -----------------------------------------------------------

class SqliteEngine:
    name = "sqlite"
    def __init__(self):
        self.db = sqlite3.connect(":memory:", isolation_level=None)
    def run(self, sql):
        try:
            cur = self.db.execute(sql)
            if cur.description is not None:
                return {"ok": True, "kind": "rows", "rows": [list(r) for r in cur.fetchall()]}
            return {"ok": True, "kind": "affected", "n": cur.rowcount}
        except sqlite3.Error as e:
            return {"ok": False, "error": str(e)}
    def close(self):
        self.db.close()


class RaftsqlEngine:
    def __init__(self, binary, name, args):
        self.name = name
        self.p = subprocess.Popen([binary] + args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
    def run(self, sql):
        try:
            self.p.stdin.write(sql.replace("\n", " ") + "\n")
            self.p.stdin.flush()
            line = self.p.stdout.readline()
        except BrokenPipeError:
            line = ""
        if not line:
            return {"ok": False, "error": "CRASH: raftsql-sql process died"}
        return json.loads(line)
    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=5)
        except Exception:
            self.p.kill()


# ---- comparison ----------------------------------------------------------

def nv(v):
    if v is None:
        return ("n", None)
    if isinstance(v, bool):
        return ("i", int(v))
    if isinstance(v, int):
        return ("i", v)
    if isinstance(v, float):
        return ("f", v)
    return ("s", v)


def key(row):
    return tuple((t, round(x, 6) if t == "f" else x) if x is not None else (t, "") for t, x in row)


def feq(a, b):
    (ta, xa), (tb, xb) = a, b
    if ta != tb:
        # allow a REAL that happens to be integral to match across the int/float boundary? No: strict.
        return False
    if ta == "f":
        return math.isclose(xa, xb, rel_tol=1e-9, abs_tol=1e-9)
    return xa == xb


def same(a, b, ordered, ddl=False):
    if a["ok"] != b["ok"]:
        return False
    if not a["ok"] or ddl:
        return True  # both errored (messages differ by design) / DDL has no result to compare
    if a["kind"] != b["kind"]:
        return False
    if a["kind"] == "affected":
        return a["n"] == b["n"]
    ra = [[nv(v) for v in r] for r in a["rows"]]
    rb = [[nv(v) for v in r] for r in b["rows"]]
    if len(ra) != len(rb):
        return False
    if not ordered:
        ra.sort(key=key)
        rb.sort(key=key)
    return all(len(x) == len(y) and all(feq(p, q) for p, q in zip(x, y)) for x, y in zip(ra, rb))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--queries", type=int, default=1000)
    ap.add_argument("--bin", default="target/debug/raftsql-sql")
    ap.add_argument("--per-scenario", type=int, default=60)
    ap.add_argument("--mutations", type=float, default=0.05, help="fraction of statements that are mutated (error-agreement fuzz)")
    ap.add_argument("--show", type=int, default=15)
    ap.add_argument("--json", help="write stats JSON here")
    a = ap.parse_args()
    rng = random.Random(a.seed)
    tmp = tempfile.mkdtemp(prefix="difftest-")
    stats = dict(statements=0, selects=0, dml=0, ddl=0, mismatches=0, both_error=0, mutated=0,
                 mut_both_error=0, mut_sqlite_ok_mine_err=0, mut_sqlite_err_mine_ok=0, mut_both_ok_mismatch=0, scenarios=0,
                 rows_compared=0)
    reports = []
    infos = []
    scen = 0
    while stats["statements"] < a.queries:
        scen += 1
        stats["scenarios"] += 1
        engines = [SqliteEngine(),
                   RaftsqlEngine(a.bin, "raftsql-mem-hash", []),
                   RaftsqlEngine(a.bin, "raftsql-mem-nestedloop", ["--nested-loop"]),
                   RaftsqlEngine(a.bin, "raftsql-lsm", ["--engine", "lsm", "--dir", os.path.join(tmp, f"s{scen}")])]
        tabs = [gen_table(rng, f"t{i}") for i in range(rng.randint(2, 3))]
        state = {"maxid": 40}
        stmts = [(create_sql(t), "ddl", False) for t in tabs]
        for t in tabs:
            for _ in range(rng.randint(15, 40)):
                vals = []
                for c in t.cols:
                    vals.append(pk_lit(c, rng.randint(1, state["maxid"])) if c.pk else lit(rng, c.ty, nullable=not c.notnull))
                stmts.append((f"INSERT INTO {t.name} VALUES ({', '.join(vals)})", "dml", False))
        for _ in range(a.per_scenario):
            if rng.random() < 0.18:
                stmts.append((gen_dml(rng, tabs, state), "dml", False))
            else:
                s, o = gen_select(rng, tabs)
                stmts.append((s, "select", o))
        for sql, kind, ordered in stmts:
            mutated = False
            if kind == "select" and rng.random() < a.mutations:
                sql, mutated = mutate(rng, sql), True
            res = [e.run(sql) for e in engines]
            stats["statements"] += 1
            if mutated:
                stats["mutated"] += 1
                sl, mine = res[0], res[1:]
                if any((not m["ok"]) != (not mine[0]["ok"]) for m in mine):
                    stats["mismatches"] += 1
                    reports.append((scen, sql, "raftsql configs disagree among themselves on a mutated statement", res))
                elif not sl["ok"] and not mine[0]["ok"]:
                    stats["mut_both_error"] += 1
                elif sl["ok"] and not mine[0]["ok"]:
                    stats["mut_sqlite_ok_mine_err"] += 1  # SQLite is more permissive; acceptable if unsupported
                    infos.append((scen, sql, mine[0].get("error", "")[:200]))
                elif not sl["ok"] and mine[0]["ok"]:
                    stats["mut_sqlite_err_mine_ok"] += 1
                    reports.append((scen, sql, "MUTATED: SQLite rejects, raftsql accepts", res))
                elif not same(sl, mine[0], False):
                    stats["mut_both_ok_mismatch"] += 1
                    reports.append((scen, sql, "MUTATED: both accept but results differ", res))
                continue
            stats[{"select": "selects", "dml": "dml", "ddl": "ddl"}[kind]] += 1
            bad = None
            for m in res[1:]:
                if not same(res[0], m, ordered, kind == 'ddl'):
                    bad = m
                    break
            if not res[0]["ok"] and res[1]["ok"] is False:
                stats["both_error"] += 1
                if kind == "select":
                    stats["select_both_error"] = stats.get("select_both_error", 0) + 1
                    errs = stats.setdefault("select_errors", {})
                    k = res[0]["error"][:40]
                    errs[k] = errs.get(k, 0) + 1
            if res[0]["ok"] and res[0]["kind"] == "rows":
                stats["rows_compared"] += len(res[0]["rows"])
            if bad is not None:
                stats["mismatches"] += 1
                reports.append((scen, sql, "differs", res))
            if any(m["ok"] is False and str(m.get("error", "")).startswith("CRASH") for m in res[1:]):
                break
        for e in engines:
            e.close()
    shutil.rmtree(tmp, ignore_errors=True)
    print(json.dumps(stats))
    for scen, sql, why, res in reports[: a.show]:
        print(f"\n--- scenario {scen}: {why}\n{sql}")
        for name, r in zip(["sqlite", "mem-hash", "mem-nl", "lsm"], res):
            s = json.dumps(r)
            print(f"  {name:9s} {s[:300]}")
    for scen, sql, err in infos[: a.show]:
        print(f"\n[info] SQLite accepts, raftsql rejects: {sql}\n   -> {err.splitlines()[0] if err else err}")
    if a.json:
        json.dump(stats, open(a.json, "w"))
    sys.exit(1 if stats["mismatches"] or stats["mut_sqlite_err_mine_ok"] else 0)


if __name__ == "__main__":
    main()
