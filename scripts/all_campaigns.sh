#!/usr/bin/env bash
# Run every campaign in sequence (about 90 minutes on an 8-core machine, debug build).
set -u
cd "$(dirname "$0")/.."
cargo build --bins || exit 1
mkdir -p /tmp/raftsql-campaign
for s in roaming leader_isolation stress campaign; do
  echo "##### $s"
  scripts/$s.sh target/debug
done
echo ALL-CAMPAIGNS-DONE
