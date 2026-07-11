#!/usr/bin/env bash
set -euo pipefail

REQUESTS="${REQUESTS:-1000}"
RIPHT_PORT="${RIPHT_PORT:-19088}"
PHP_PORT="${PHP_PORT:-19089}"
BINARY="${BINARY:-target/release/examples/sink-http}"
RIPHT_PID=""
PHP_PID=""
TMP="$(mktemp -d)"

cleanup() {
    if [[ -n "$RIPHT_PID" ]] && kill -0 "$RIPHT_PID" 2>/dev/null; then
        kill "$RIPHT_PID"
        wait "$RIPHT_PID" 2>/dev/null || true
    fi
    if [[ -n "$PHP_PID" ]] && kill -0 "$PHP_PID" 2>/dev/null; then
        kill "$PHP_PID"
        wait "$PHP_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT

for command in oha php jq curl; do
    command -v "$command" >/dev/null || { echo "missing required command: $command" >&2; exit 2; }
done

if [[ ! -x "$BINARY" ]]; then
    cargo build --release -p ripht-server-sapi --example sink-http
fi

mkdir -p "$TMP/app/public"
cat >"$TMP/app/public/index.php" <<'PHP'
<?php
if (parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH) === '/sse') {
    header('Content-Type: text/event-stream');
    echo "data: first\n\n";
    flush();
    echo "data: second\n\n";
    flush();
    return;
}
header('Content-Type: text/plain');
header('X-Sink-Mode: buffered');
echo 'sink-http';
PHP

"$BINARY" --addr "127.0.0.1:$RIPHT_PORT" --root "$TMP/app" >"$TMP/ripht.log" 2>&1 &
RIPHT_PID=$!
php -S "127.0.0.1:$PHP_PORT" "$TMP/app/public/index.php" >"$TMP/php.log" 2>&1 &
PHP_PID=$!

wait_ready() {
    local url="$1"
    for _ in $(seq 1 200); do
        if curl --fail --silent --output /dev/null "$url"; then
            return 0
        fi
        sleep 0.025
    done
    echo "server did not become ready: $url" >&2
    return 1
}

wait_ready "http://127.0.0.1:$RIPHT_PORT/ordinary"
wait_ready "http://127.0.0.1:$PHP_PORT/ordinary"

ORDINARY="$(curl --fail --silent --dump-header "$TMP/ordinary.headers" "http://127.0.0.1:$RIPHT_PORT/ordinary")"
[[ "$ORDINARY" == "sink-http" ]] || { echo "Ripht ordinary body smoke failed" >&2; exit 1; }
grep -qi '^x-sink-mode: buffered' "$TMP/ordinary.headers" || { echo "Ripht ordinary header smoke failed" >&2; exit 1; }
SSE="$(curl --fail --silent --no-buffer "http://127.0.0.1:$RIPHT_PORT/sse")"
[[ "$SSE" == $'data: first\n\ndata: second' ]] || {
    echo "Ripht SSE smoke failed" >&2
    exit 1
}

NO_COLOR=true oha -n 25 -c 1 --no-tui --output-format quiet "http://127.0.0.1:$RIPHT_PORT/ordinary" >/dev/null
NO_COLOR=true oha -n 25 -c 1 --no-tui --output-format quiet "http://127.0.0.1:$PHP_PORT/ordinary" >/dev/null
NO_COLOR=true oha -n "$REQUESTS" -c 1 --no-tui --output-format json "http://127.0.0.1:$RIPHT_PORT/ordinary" >"$TMP/ripht.json"
NO_COLOR=true oha -n "$REQUESTS" -c 1 --no-tui --output-format json "http://127.0.0.1:$PHP_PORT/ordinary" >"$TMP/php.json"

for result in "$TMP/ripht.json" "$TMP/php.json"; do
    jq -e --arg requests "$REQUESTS" '.summary.successRate == 1 and (.statusCodeDistribution["200"] == ($requests | tonumber))' "$result" >/dev/null
done

RIPHT_MEAN="$(jq -r '.summary.average' "$TMP/ripht.json")"
RIPHT_P50="$(jq -r '.latencyPercentiles.p50' "$TMP/ripht.json")"
RIPHT_P95="$(jq -r '.latencyPercentiles.p95' "$TMP/ripht.json")"
PHP_MEAN="$(jq -r '.summary.average' "$TMP/php.json")"
PHP_P50="$(jq -r '.latencyPercentiles.p50' "$TMP/php.json")"
PHP_P95="$(jq -r '.latencyPercentiles.p95' "$TMP/php.json")"
MEAN_LIMIT="$(awk -v reference="$PHP_MEAN" 'BEGIN { scaled = 3 * reference; print (scaled > 0.00075 ? scaled : 0.00075) }')"
P95_LIMIT="$(awk -v reference="$PHP_P95" 'BEGIN { scaled = 3 * reference; print (scaled > 0.002 ? scaled : 0.002) }')"

print_ms() {
    awk -v seconds="$1" 'BEGIN { printf "%.3f", seconds * 1000 }'
}

printf 'ripht mean=%sms p50=%sms p95=%sms\n' "$(print_ms "$RIPHT_MEAN")" "$(print_ms "$RIPHT_P50")" "$(print_ms "$RIPHT_P95")"
printf 'php-s mean=%sms p50=%sms p95=%sms\n' "$(print_ms "$PHP_MEAN")" "$(print_ms "$PHP_P50")" "$(print_ms "$PHP_P95")"
printf 'limits mean=%sms p95=%sms\n' "$(print_ms "$MEAN_LIMIT")" "$(print_ms "$P95_LIMIT")"

awk -v actual="$RIPHT_MEAN" -v limit="$MEAN_LIMIT" 'BEGIN { exit !(actual <= limit) }' || { echo "Ripht mean latency gate failed" >&2; exit 1; }
awk -v actual="$RIPHT_P95" -v limit="$P95_LIMIT" 'BEGIN { exit !(actual <= limit) }' || { echo "Ripht p95 latency gate failed" >&2; exit 1; }
