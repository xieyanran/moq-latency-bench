#!/usr/bin/env bash
# Runs every condition x mapping x repeat and stores the CSV logs under results/.
#
#   scripts/run-matrix.sh                 # full matrix, 30 s per run, 3 repeats
#   DURATION=10 REPEATS=1 scripts/run-matrix.sh
#   CONDITIONS="baseline severe" MAPPINGS="frame" scripts/run-matrix.sh
#
# Each run starts a fresh relay, the impairment proxy, the publisher, and then
# the subscriber (through the proxy). The publisher-to-relay link is not impaired.
set -u
cd "$(dirname "$0")/.."

RELAY="${RELAY:-.tools/bin/moq-relay-ietf}"
BIN="${BIN:-target/release}"
DURATION="${DURATION:-30}"
REPEATS="${REPEATS:-3}"
MAPPINGS="${MAPPINGS:-group frame}"
OUT="${OUT:-results}"
QUEUE_BYTES="${QUEUE_BYTES:-100000}"
RELAY_PORT=4443
PROXY_PORT=5443

[ -x "$RELAY" ] || { echo "relay not found at $RELAY (run scripts/setup.sh)"; exit 1; }
[ -f certs/localhost.crt ] || { echo "missing certs (run scripts/setup.sh)"; exit 1; }

all_conditions=$(grep -v '^\s*#' conditions.conf | awk 'NF==4 {print $1}')
CONDITIONS="${CONDITIONS:-$all_conditions}"

cleanup() { kill "$@" 2>/dev/null; wait "$@" 2>/dev/null; }

for cond in $CONDITIONS; do
  read -r _ delay loss rate < <(grep -E "^$cond[[:space:]]" conditions.conf)
  for rep in $(seq 1 "$REPEATS"); do
    for mapping in $MAPPINGS; do
      dir="$OUT/$cond/$mapping/r$rep"
      mkdir -p "$dir"
      echo "[$(date '+%T')] $cond (delay ${delay}ms, loss ${loss}%, rate ${rate}kbit) mapping=$mapping rep=$rep"

      RUST_LOG=warn "$RELAY" --bind "127.0.0.1:$RELAY_PORT" \
        --tls-cert certs/localhost.crt --tls-key certs/localhost.key > "$dir/relay.log" 2>&1 &
      relay=$!
      sleep 0.5

      "$BIN/impair" --listen "127.0.0.1:$PROXY_PORT" --target "127.0.0.1:$RELAY_PORT" \
        --delay-ms "$delay" --loss "$loss" --rate-kbit "$rate" --queue-bytes "$QUEUE_BYTES" \
        --seed "$rep" --stats "$dir/impair.json" > "$dir/impair.log" 2>&1 &
      proxy=$!

      "$BIN/probe-pub" "moqt://127.0.0.1:$RELAY_PORT" --tls-disable-verify \
        --mapping "$mapping" --duration $((DURATION + 10)) --log "$dir/sent.csv" > "$dir/pub.log" 2>&1 &
      pub=$!
      sleep 1

      "$BIN/probe-sub" "moqt://127.0.0.1:$PROXY_PORT" --tls-disable-verify \
        --duration "$DURATION" --log "$dir/recv.csv" > "$dir/sub.log" 2>&1

      cleanup $pub $proxy
      cleanup $relay
      printf '%s %s %s %s\n' "$delay" "$loss" "$rate" "$QUEUE_BYTES" > "$dir/condition.txt"
    done
  done
done
echo "[$(date '+%T')] matrix done"
