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
export FULLING_BIND_ADDR=127.0.0.1:18528
export FULLING_PUBLIC_BASE_URL=https://127.0.0.1:18528/api/v1/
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
