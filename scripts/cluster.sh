#!/usr/bin/env bash
# Start / stop an N-node raftsql cluster as local processes.
#   scripts/cluster.sh start [N=3] [DIR=./data] [BIN_DIR=target/debug]
#   scripts/cluster.sh stop  [DIR=./data]
# Node i listens for SQL on 127.0.0.1:$((8000+i)) and Raft on 127.0.0.1:$((7000+i)).
set -euo pipefail
cmd=${1:-start}; n=${2:-3}; dir=${3:-./data}; bin=${4:-target/debug}
case "$cmd" in
  start)
    mkdir -p "$dir"
    for i in $(seq 1 "$n"); do
      peers=()
      for j in $(seq 1 "$n"); do
        [ "$j" = "$i" ] || peers+=(--peer "$j=127.0.0.1:$((7000+j))@127.0.0.1:$((8000+j))")
      done
      "$bin/raftsql-server" --id "$i" --data-dir "$dir/n$i" \
        --raft-listen "127.0.0.1:$((7000+i))" --client-listen "127.0.0.1:$((8000+i))" \
        "${peers[@]}" > "$dir/n$i.log" 2>&1 &
      echo $! > "$dir/n$i.pid"
    done
    echo "started $n nodes; connect with: $bin/raftsql-shell --connect $(seq -s, -f '127.0.0.1:%g' 8001 $((8000+n)))"
    ;;
  stop)
    dir=${2:-./data}
    for f in "$dir"/n*.pid; do [ -f "$f" ] && kill "$(cat "$f")" 2>/dev/null || true; rm -f "$f"; done
    ;;
  *) echo "usage: $0 start|stop"; exit 2;;
esac
