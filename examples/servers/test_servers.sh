#!/usr/bin/env bash
# Run the three example servers on the interpreter and as native code, and check every answer.
# Needs `lang` and `ionvm` built in release mode (CARGO_TARGET_DIR is honoured) and python3.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
target="${CARGO_TARGET_DIR:-$here/../../target}/release"
work="$(mktemp -d)"
server=""
cleanup() { [ -n "$server" ] && kill -9 "$server" 2>/dev/null; rm -rf "$work"; }
trap cleanup EXIT

run() { # name port kind flag
    "$target/lang" "$here/$1.mesh" -o "$work/$1.bin" > /dev/null
    "$target/ionvm" $4 "$work/$1.bin" > "$work/$1.log" 2>&1 &
    server=$!
    for _ in $(seq 50); do (echo > "/dev/tcp/127.0.0.1/$2") 2>/dev/null && break; sleep 0.1; done
    printf '%-12s %-9s ' "$1" "${4:-interp}"
    result="$(python3 "$here/load.py" "$2" 2000 20 "$3")"
    echo "$result"
    kill -9 "$server" 2>/dev/null; wait "$server" 2>/dev/null || true; server=""
    [[ "$result" == "2000 ok, 0 failed"* ]]
}

for flag in "" --native; do
    run web_server 8080 get "$flag"
    run http_shout 8088 post "$flag"
    run echo_server 9090 echo "$flag"
done
