# HTTPS discovery (#207, #213, #214)

Use Rust 1.96, OpenSSL 3 and a fresh isolated PostgreSQL 16+ cluster. The binary
does no DDL. Only the anonymous GET works until an Authorizer is installed.
The HTTPS integration test injects a test policy and checks revocation.
No upload route exists even if OSS settings are supplied.

## Local verification

As a separate owner in psql on your private cluster, use a generated random
password from a password manager with the interactive password command.
Keep passwords out of shell history. A private PostgreSQL socket inside a
mode 0700 directory with TCP disabled can also use local trust for tests.

```sql
CREATE ROLE api213 LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
\password api213
CREATE DATABASE api213;
\connect api213
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT CONNECT ON DATABASE api213 TO api213;
-- Only for the explicitly invoked connection reuse test
CREATE TABLE probe(tenant_id text);
INSERT INTO probe VALUES ('a'),('b');
ALTER TABLE probe ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant ON probe USING (tenant_id=nullif(current_setting('app.tenant_id',true),''));
GRANT SELECT ON probe TO api213;
```

From the repository root, inject DATABASE_URL via a protected environment
using the runtime role. For the private socket example use
`postgresql://api213@localhost:55213/api213?host=/absolute/private/socket/dir`.
The process rejects table ownership and privileged database roles.

```sh
set -a
. crates/fulling-api/env.example
set +a
# Inject DATABASE_URL here, after loading the empty template.
certs=$(mktemp -d)
(cd "$certs" && sh "$OLDPWD/crates/fulling-api/tests/ca.sh")
export FULLING_TLS_CERT="$certs/server.pem" FULLING_TLS_KEY="$certs/server.key"
cargo +1.96.0 test --workspace
FULLING_TEST_DATABASE_URL="$DATABASE_URL" cargo +1.96.0 test -p fulling-api --test postgres -- --ignored
cargo +1.96.0 run -p fulling-api &
server=$!
# Once ready, expect 200 then 401
curl --cacert "$certs/ca.pem" -i "$FULLING_PUBLIC_BASE_URL"
curl --cacert "$certs/ca.pem" -i "${FULLING_PUBLIC_BASE_URL}capabilities"
kill "$server"
```

Delete the temporary certificate directory after testing. Never install its
CA globally. The public URL must be canonical HTTPS with a trailing slash,
ASCII unreserved path segments and no userinfo, query or fragment.

## Cloud deployment boundary (untested)

Terminate TLS at a trusted same-host gateway, preserve the full path, omit
both TLS variables and bind only 127.0.0.1:8080 behind it. Set the external
HTTPS directory explicitly. Never log headers, query strings or payloads.
Use protected secret injection and verified database TLS. Keep schema
ownership and migrations separate. Grant runtime roles only required DML.
Supply all five OSS variables together or leave all empty.

Register handlers by contract operationId in fulling_api::router. Each
handler must match the documented HTTP method, authorize each target and
revalidate in the transaction before release. Access contains verified
tenant, subject and candidate operations. Ignore identity from request data.
The middleware strips credentials, refreshes authorization and refuses
changed access before returning a buffered response. Avoid streaming
protected data without additional per-batch checks.
