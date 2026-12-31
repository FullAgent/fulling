#!/bin/sh
# From the repository root. Uses only an isolated Unix socket and loopback TLS.
set -eu
set +x
umask 077
cargo +1.96.0 build --locked -p fulling-api --features offline --bins --example local
d=$(mktemp -d /tmp/fi211.XXXXXX)
cleanup() {
    if test -n "${server:-}"; then
        kill "$server" 2>/dev/null || :
        wait "$server" 2>/dev/null || :
    fi
    if test -f "$d/db/postmaster.pid"; then
        pg_ctl -D "$d/db" -m fast stop || return 1
    fi
    find "$d" -depth -delete
}
trap cleanup EXIT
trap 'exit 1' INT TERM
set -a
. crates/fulling-api/env.example
set +a
export FULLING_TEST_SOCKET="$d" FULLING_TEST_OBJECTS="$d/objects"
mkdir "$d/objects"
initdb -D "$d/db" -U owner -A trust -E UTF8 --locale=C >"$d/init.log"
pg_ctl -D "$d/db" -o "-k $d -p 55228 -h ''" -l "$d/pg.log" start
(cd "$d" && sh "$OLDPWD/crates/fulling-api/tests/ca.sh" >ca.log 2>&1)
export FULLING_TLS_CERT="$d/server.pem" FULLING_TLS_KEY="$d/server.key"
export SSL_CERT_FILE="$d/ca.pem"
export DATABASE_URL="postgresql://fulling_runtime@localhost:55228/postgres?host=$d"
unset OPENAI_API_KEY OPENAI_BASE_URL OPENAI_MODEL FULLING_EGRESS_TENANT FULLING_MAX_UNITS_PER_TOKEN FULLING_TENANT_UNITS
unset FULLING_API_PROFILE
port=18528
if test "${1:-}" = --mvp; then
    port=${FULLING_TEST_MVP_PORT:-19685}
    export FULLING_API_PROFILE=mvp
fi
if test "${1:-}" = --gateway; then
    port=18529
    export OPENAI_API_KEY=synthetic-only OPENAI_MODEL=qwen-flash OPENAI_BASE_URL=http://127.0.0.1:19229/v1
    export FULLING_EGRESS_TENANT=tenant_a FULLING_MAX_UNITS_PER_TOKEN=1 FULLING_TENANT_UNITS=10240
fi
export FULLING_BIND_ADDR=127.0.0.1:$port
export FULLING_PUBLIC_BASE_URL=https://127.0.0.1:$port/api/v1/
target/debug/examples/local
target/debug/fulling-api >"$d/http.log" 2>&1 &
server=$!
curl --noproxy '*' --retry 5 --retry-connrefused --cacert "$SSL_CERT_FILE" -fsS "$FULLING_PUBLIC_BASE_URL" >/dev/null
if test "${1:-}" = --serve; then
    printf 'Entry %s\nPrivate fixture directory %s\n' "$FULLING_PUBLIC_BASE_URL" "$d"
    wait "$server"
else
    cargo +1.96.0 test --locked -p fulling-api --features offline --test ingest -- --ignored
fi
