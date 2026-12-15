#!/usr/bin/env python3
"""Aggregate results/jepsen/*.json into totals + a markdown table."""
import glob, json, collections, os, sys

rows = []
for f in sorted(glob.glob("results/jepsen/*.json")):
    try:
        d = json.load(open(f))
    except Exception:
        continue
    rows.append((os.path.basename(f)[:-5], d))

def tot(filter_fn):
    t = collections.Counter()
    faults = collections.Counter()
    n = 0
    for name, d in rows:
        if not filter_fn(name):
            continue
        n += 1
        t["runs"] += 1
        for k in ("ops_ok", "ops_failed_definite", "ops_unknown", "history_ops_checked", "transfers_committed", "transfers_conflicted", "audits"):
            t[k] += d.get(k, 0)
        t["secs"] += d.get("duration_s", 0)
        t["verdict:" + d["verdict"].split(" (")[0]] += 1
        t["invariant_violations"] += len(d.get("invariant_violations", []))
        for k, v in d.get("faults", {}).items():
            faults[k] += v
    return t, faults

groups = [
    ("register, 3 nodes, nemesis", lambda n: n.startswith("register-n3")),
    ("register, 5 nodes, nemesis", lambda n: n.startswith("register-n5")),
    ("bank, 3 nodes, nemesis", lambda n: n.startswith("bank-n3")),
    ("bank, 5 nodes, nemesis", lambda n: n.startswith("bank-n5")),
    ("BROKEN stale reads, no nemesis", lambda n: n.startswith("BROKEN-stale-reads-n3")),
    ("BROKEN stale reads, with nemesis", lambda n: n.startswith("BROKEN-stale-reads-nemesis")),
]
print("| campaign | runs | wall s | ops completed | ops unknown | histories checked | verdicts | faults injected |")
print("|---|---|---|---|---|---|---|---|")
for title, fn in groups:
    t, faults = tot(fn)
    if not t["runs"]:
        continue
    verdicts = ", ".join(f"{k[8:]}: {v}" for k, v in t.items() if k.startswith("verdict:"))
    f = ", ".join(f"{k} {v}" for k, v in sorted(faults.items())) or "none"
    ops = t["ops_ok"] if "bank" not in title else t["transfers_committed"]
    print(f"| {title} | {t['runs']} | {t['secs']:.0f} | {ops} | {t['ops_unknown']} | {t['history_ops_checked']} | {verdicts} | {f} |")
print()
for title, fn in groups:
    t, _ = tot(fn)
    if "bank" in title and t["runs"]:
        print(f"{title}: {t['transfers_committed']} committed transfers, {t['transfers_conflicted']} aborted by SI conflict, {t['audits']} audits, {t['invariant_violations']} invariant violations")
