#!/usr/bin/env bash
# Targeted stale-leader-read hunt: repeatedly isolate the current leader while dedicated reader
# clients keep reading from whichever node they are attached to and writers roam across nodes
# with a short client timeout.
#   - BROKEN-skip-read-quorum: leader serves reads without the ReadIndex quorum round. MUST be caught.
#   - CONTROL-correct: identical workload and faults against the real implementation. Must be clean.
set -u
bin=${1:-target/debug}
out=results/jepsen-leader-isolation
mkdir -p "$out"
common="--nodes 3 --duration 40 --clients 8 --keys 3 --reader-clients 3 --leader-isolation-only --reattach 1.0 --op-timeout-ms 400 --base-port 27000"
run() {
  local name=$1; shift
  echo "== $name"
  "$bin/raftsql-jepsen" register $common "$@" --dir "/tmp/raftsql-campaign/$name" --server-bin "$bin/raftsql-server" > "$out/$name.json" 2> "$out/$name.err"
  echo "   exit=$? $(grep -o '"verdict": "[^"]*"' "$out/$name.json")"
  if ! grep -q '"verdict": "linearizable"' "$out/$name.json"; then
    cp "/tmp/raftsql-campaign/$name/history.jsonl" "$out/$name.history.jsonl" 2>/dev/null
  fi
  rm -rf "/tmp/raftsql-campaign/$name"
}
for seed in 51 52 53 54 55 56; do run "BROKEN-skip-read-quorum-seed$seed" --seed $seed --unsafe-skip-read-quorum; done
for seed in 51 52 53 54 55 56; do run "CONTROL-correct-seed$seed" --seed $seed; done
echo CAMPAIGN-DONE
