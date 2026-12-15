#!/usr/bin/env bash
# Short-election-timeout stress campaign: far more elections and leader flaps per minute.
set -u
bin=${1:-target/debug}
out=results/jepsen-stress
mkdir -p "$out"
run() {
  local name=$1; shift
  echo "== $name"
  "$bin/raftsql-jepsen" "$@" --server-bin "$bin/raftsql-server" --dir "/tmp/raftsql-campaign/$name" > "$out/$name.json" 2> "$out/$name.err"
  echo "   exit=$? $(grep -o '"verdict": "[^"]*"' "$out/$name.json")"
  if ! grep -q -E '"verdict": "(linearizable|invariant held)"' "$out/$name.json"; then
    cp "/tmp/raftsql-campaign/$name/history.jsonl" "$out/$name.history.jsonl" 2>/dev/null
  fi
  rm -rf "/tmp/raftsql-campaign/$name"
}
for seed in 21 22 23 24; do
  run "stress-register-n3-seed$seed" register --nodes 3 --seed "$seed" --duration 45 --clients 10 --keys 3 --election-ms 100,200 --base-port 27000
done
for seed in 31 32 33; do
  run "stress-register-n5-seed$seed" register --nodes 5 --seed "$seed" --duration 45 --clients 10 --keys 3 --election-ms 100,200 --base-port 27400
done
for seed in 41 42; do
  run "stress-bank-n5-seed$seed" bank --nodes 5 --seed "$seed" --duration 45 --clients 10 --election-ms 100,200 --base-port 27800
done
echo CAMPAIGN-DONE
