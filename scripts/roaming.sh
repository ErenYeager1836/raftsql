#!/usr/bin/env bash
# Second correct-system campaign with a different client behaviour: clients roam across nodes
# (re-attach to a random node on 30% of operations), two dedicated readers, short client timeout,
# mixed nemesis. Complements campaign.sh, where clients stay attached to the node they found.
set -u
bin=${1:-target/debug}
out=results/jepsen-roaming
mkdir -p "$out"
run() {
  local name=$1; shift
  echo "== $name"
  "$bin/raftsql-jepsen" "$@" --reattach 0.3 --reader-clients 2 --op-timeout-ms 500 --server-bin "$bin/raftsql-server" --dir "/tmp/raftsql-campaign/$name" > "$out/$name.json" 2> "$out/$name.err"
  echo "   exit=$? $(grep -o '"verdict": "[^"]*"' "$out/$name.json")"
  grep -q -E '"verdict": "(linearizable|invariant held)"' "$out/$name.json" || cp "/tmp/raftsql-campaign/$name/history.jsonl" "$out/$name.history.jsonl" 2>/dev/null
  rm -rf "/tmp/raftsql-campaign/$name"
}
for seed in 61 62 63 64 65 66; do
  run "roaming-register-n3-seed$seed" register --nodes 3 --seed $seed --duration 60 --clients 8 --keys 3 --base-port 27000
done
for seed in 71 72 73; do
  run "roaming-register-n5-seed$seed" register --nodes 5 --seed $seed --duration 60 --clients 8 --keys 3 --base-port 27400
done
echo CAMPAIGN-DONE
