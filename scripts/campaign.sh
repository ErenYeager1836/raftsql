#!/usr/bin/env bash
# Long fault-injection campaign. Writes one JSON report per run into results/jepsen/.
# usage: scripts/campaign.sh [BIN_DIR=target/debug]
set -u
bin=${1:-target/debug}
out=results/jepsen
mkdir -p "$out"
run() { # name args...
  local name=$1; shift
  echo "== $name"
  "$bin/raftsql-jepsen" "$@" --server-bin "$bin/raftsql-server" --dir "/tmp/raftsql-campaign/$name" > "$out/$name.json" 2> "$out/$name.err"
  echo "   exit=$? $(grep -o '"verdict": "[^"]*"' "$out/$name.json")"
  # keep the recorded history only when something went wrong
  if ! grep -q -E '"verdict": "(linearizable|invariant held)"' "$out/$name.json"; then
    cp "/tmp/raftsql-campaign/$name/history.jsonl" "$out/$name.history.jsonl" 2>/dev/null
  fi
  rm -rf "/tmp/raftsql-campaign/$name"
}
for seed in 1 2 3 4 5 6 7 8 9 10; do
  run "register-n3-seed$seed" register --nodes 3 --seed "$seed" --duration 60 --clients 8 --keys 4 --base-port 27000
done
for seed in 1 2 3 4; do
  run "register-n5-seed$seed" register --nodes 5 --seed "$seed" --duration 60 --clients 8 --keys 4 --base-port 27400
done
for seed in 1 2 3 4; do
  run "bank-n3-seed$seed" bank --nodes 3 --seed "$seed" --duration 45 --clients 8 --base-port 27800
done
for seed in 1 2; do
  run "bank-n5-seed$seed" bank --nodes 5 --seed "$seed" --duration 45 --clients 8 --base-port 28200
done
# deliberately broken variant: the pipeline MUST report violations
for seed in 1 2 3; do
  run "BROKEN-stale-reads-n3-seed$seed" register --nodes 3 --seed "$seed" --duration 15 --clients 8 --keys 4 --stale-follower-reads --no-nemesis --base-port 28600
done
for seed in 4 5; do
  run "BROKEN-stale-reads-nemesis-n3-seed$seed" register --nodes 3 --seed "$seed" --duration 30 --clients 8 --keys 4 --stale-follower-reads --base-port 28600
done
echo CAMPAIGN-DONE
