#!/usr/bin/env python3
"""Print aggregate numbers for every results/ directory (used to fill the README)."""
import glob, json, collections, os

def load(pattern):
    out = []
    for f in sorted(glob.glob(pattern)):
        try:
            out.append((os.path.basename(f)[:-5], json.load(open(f))))
        except Exception:
            pass
    return out

def agg(rows):
    t = collections.Counter(); faults = collections.Counter()
    for _, d in rows:
        t["runs"] += 1
        for k in ("ops_ok", "ops_unknown", "ops_failed_definite", "history_ops_checked", "transfers_committed", "transfers_conflicted", "audits"):
            t[k] += d.get(k, 0)
        t["secs"] += d.get("duration_s", 0)
        t["viol_inv"] += len(d.get("invariant_violations", []))
        t["v:" + d["verdict"].split(" (")[0]] += 1
        for k, v in d.get("faults", {}).items():
            faults[k] += v
    t["faults_total"] = sum(faults.values())
    return t, faults

groups = {
 "main register n3": ("results/jepsen/register-n3-*.json",),
 "main register n5": ("results/jepsen/register-n5-*.json",),
 "main bank n3": ("results/jepsen/bank-n3-*.json",),
 "main bank n5": ("results/jepsen/bank-n5-*.json",),
 "BROKEN stale follower reads (no nemesis)": ("results/jepsen/BROKEN-stale-reads-n3-*.json",),
 "BROKEN stale follower reads (nemesis)": ("results/jepsen/BROKEN-stale-reads-nemesis-*.json",),
 "stress register (short election timeouts)": ("results/jepsen-stress/stress-register-*.json",),
 "stress bank n5 (short election timeouts)": ("results/jepsen-stress/stress-bank-*.json",),
 "roaming register n3": ("results/jepsen-roaming/roaming-register-n3-*.json",),
 "roaming register n5": ("results/jepsen-roaming/roaming-register-n5-*.json",),
 "BROKEN skip-read-quorum (leader isolation)": ("results/jepsen-leader-isolation/BROKEN-*.json",),
 "CONTROL correct (leader isolation)": ("results/jepsen-leader-isolation/CONTROL-*.json",),
}
tot = collections.Counter(); totf = collections.Counter()
for name, (pat,) in groups.items():
    rows = load(pat)
    if not rows:
        continue
    t, f = agg(rows)
    print(f"{name}: runs={t['runs']} wall={t['secs']:.0f}s ok_ops={t['ops_ok']} unknown_ops={t['ops_unknown']} history_ops={t['history_ops_checked']} "
          f"transfers={t['transfers_committed']} aborted={t['transfers_conflicted']} audits={t['audits']} faults={t['faults_total']} "
          f"verdicts={ {k[2:]: v for k, v in t.items() if k.startswith('v:')} }")
    if not name.startswith("BROKEN"):
        tot.update(t); totf.update(f)
print()
print("CORRECT-SYSTEM TOTALS:", {k: v for k, v in tot.items() if not k.startswith('v:')}, "faults by type:", dict(totf))
print("verdicts:", {k[2:]: v for k, v in tot.items() if k.startswith('v:')})

d = collections.Counter()
for f in glob.glob("results/difftest/seed*.json"):
    for k, v in json.load(open(f)).items():
        if isinstance(v, int):
            d[k] += v
print("\nDIFFTEST:", dict(d))
