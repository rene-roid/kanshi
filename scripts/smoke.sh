#!/usr/bin/env bash
# Builds kanshi, starts it against a scratch storage root, and checks that the
# dashboard, the vitals and the storage walk all answer. Runs the same way on
# Linux and on Windows (Git Bash), which is the point: CI is the only place the
# Windows build actually gets to run.
set -euo pipefail

port=${KANSHI_SMOKE_PORT:-8177}
bin=${KANSHI_SMOKE_BIN:-}
tmp=${RUNNER_TEMP:-$(mktemp -d)}
root="$tmp/kanshi-smoke-root"

if [ -z "$bin" ]; then
  cargo build --locked
  bin=${CARGO_TARGET_DIR:-target}/debug/kanshi
  [ "${RUNNER_OS:-}" = Windows ] || [ "${OS:-}" = Windows_NT ] && bin=$bin.exe
fi
mkdir -p "$root/folder"
head -c 1048576 /dev/urandom > "$root/folder/blob.bin"

rm -rf "$tmp"/kanshi-smoke.cache* "$tmp"/kanshi-smoke-history "$tmp"/dashboard.env
KANSHI_PORT=$port KANSHI_STORAGE_ROOTS="$root" KANSHI_CONFIG="$tmp/kanshi-smoke.env" \
  KANSHI_STORAGE_CACHE="$tmp/kanshi-smoke.cache" \
  KANSHI_HISTORY_DIR="$tmp/kanshi-smoke-history" KANSHI_HISTORY_INTERVAL=5 \
  "$bin" -open=false > "$tmp/smoke.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null || true; echo "--- kanshi output"; cat "$tmp/smoke.log"' EXIT

url=http://127.0.0.1:$port
for _ in $(seq 1 30); do
  curl -fsS "$url/healthz" >/dev/null 2>&1 && break
  sleep 1
done
curl -fsS "$url/healthz"; echo

echo "--- vitals"
curl -fsS "$url/api/vitals" | tee "$tmp/vitals.json"; echo
grep -q '"count":[1-9]' "$tmp/vitals.json"          # found CPU cores
grep -q '"memory":{"total":[1-9]' "$tmp/vitals.json" # and memory

echo "--- storage"
# The first listing queues the folder to be sized; later ones pick the size up.
for _ in $(seq 1 30); do
  curl -fsS "$url/api/storage/dir?root=0&path=" > "$tmp/storage.json"
  grep -q '"pending":0' "$tmp/storage.json" && break
  sleep 1
done
cat "$tmp/storage.json"; echo
grep -q '"name":"folder","size":[1-9]' "$tmp/storage.json"
curl -fsS "$url/api/storage/dir?root=0&path=folder" | grep -q '"file_count":1'
curl -fsS "$url/api/storage" | grep -q '"size":[1-9]'
test -s "$tmp/kanshi-smoke.cache"

echo "--- history, on without asking for it"
for _ in $(seq 1 30); do
  curl -fsS "$url/api/history" > "$tmp/history.json"
  grep -q '"points":\[\[' "$tmp/history.json" && break
  sleep 1
done
cat "$tmp/history.json"; echo
grep -q '"enabled":true' "$tmp/history.json"
grep -q '"points":\[\[' "$tmp/history.json"
curl -fsS "$url/api/history/at?t=$(date +%s)" | grep -q '"vitals"'

echo "--- settings, changed from the page"
curl -fsS -X POST -H 'X-Kanshi: 1' -H 'Content-Type: application/json' \
  -d '{"history_days":7,"poll_interval":2}' "$url/api/settings" | grep -q '"history_days":7'
grep -q 'KANSHI_HISTORY_DAYS="7"' "$tmp/dashboard.env"
if curl -fsS -X POST -d '{"history_days":0}' "$url/api/settings" 2>/dev/null; then
  echo "a request from another site was let through"; exit 1
fi

echo "--- page"
curl -fsS "$url/" | grep -q 'app.js?v='
curl -fsS "$url/api/access" | grep -q '"mode":"local"'
echo "smoke test passed"
