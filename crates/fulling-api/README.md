# P0–P2 HTTPS service

This implements discovery, policy creation, lookup and deletion, job polling,
owner cancellation and authorized result pages. See the [API contract](../../docs/api-reference.md).
Discovery and the two operational probes are anonymous. The server does no DDL. There are no test
routes or default credentials. Optional [server inference](../../docs/api-reference.md#gateway) requires explicit configuration. Append `--gateway` to the offline script to exercise the local mock. For the full P1 and P2 path
run `sh crates/fulling-api/tests/p1.sh` from the repository root. See
[ingestion, search and plans](../fulling-ingest/README.md) for prerequisites,
credentials, permissions and supported fields.

## Reproduce P0 on a clean local workspace

Use Rust 1.96, PostgreSQL 16+ binaries and OpenSSL 3 on PATH. Run as a normal
user from the repository root with a free loopback port 8443. Use a fresh
shell with tracing disabled. The example requires a disposable private
socket directory, TCP disabled, a fresh owner cluster and port 55213.
Local trust is confined to this private directory. Do not reuse this setup
for a shared database.

```sh
set -eu
umask 077
cargo +1.96.0 build --locked -p fulling-api --bins --examples
set -a
. crates/fulling-api/env.example
set +a
export FULLING_TEST_SOCKET=$(mktemp -d /tmp/f213.XXXXXX)
d=$FULLING_TEST_SOCKET
export PGDATA="$d/db"
initdb -U owner -A trust -E UTF8 --locale=C
pg_ctl -l "$d/pg.log" -o "-k $d -p 55213 -h ''" start
(cd "$d" && sh "$OLDPWD/crates/fulling-api/tests/ca.sh")
export FULLING_TLS_CERT="$d/server.pem" FULLING_TLS_KEY="$d/server.key"
export SSL_CERT_FILE="$d/ca.pem"
export DATABASE_URL="postgresql://fulling_runtime@localhost:55213/postgres?host=$d"
target/debug/examples/local
target/debug/fulling-api >"$d/http.log" 2>&1 &
server=$!
curl --retry 5 --retry-connrefused --cacert "$SSL_CERT_FILE" -fsS "$FULLING_PUBLIC_BASE_URL"
```

The test CA lasts one day. Only the process trusts its public certificate.
The fixture initializes migrations twice and checks all nine versions.
It creates separate owner, HTTP and worker roles. Runtime receives no
schema privileges beyond usage. The worker uses the Rust queue to publish a
five-row incomplete dataset ds with one evidence reference ev to source doc,
plus a queued job for cancellation in each tenant. The P0 fixture exercises generic manifests independently of the P1 producer.

The file `$d/fixtures` is created with mode 0600. Its tokens expire after
30 minutes. Do not print or commit the file.

| Tenant | Reader token | Writer token | Manager token | Completed job ID | Queued job ID |
| --- | --- | --- | --- | --- | --- |
| tenant_a | `tenant_a_reader` | `tenant_a_writer` | `tenant_a_manager` | `tenant_a_published` | `tenant_a_pending` |
| tenant_b | `tenant_b_reader` | `tenant_b_writer` | `tenant_b_manager` | `tenant_b_published` | `tenant_b_pending` |

Keep shell tracing and automatic export disabled when loading the file. The reader has full read on ds, doc and ev. The writer
has write only on ds. The manager has manage and a separate delegable read
on ds. Management alone confers no data access. For a manual discovery check
use a shell builtin and stdin, keeping the token out of command arguments.

```sh
set +x
set +a
. "$d/fixtures"
printf 'Authorization: Bearer %s\n' "$tenant_a_reader" |
  curl --cacert "$SSL_CERT_FILE" -fsS -H @- "${FULLING_PUBLIC_BASE_URL}capabilities"
```

Restart without re-running the initializer. Run the destructive live test
once per fresh fixture. It cancels the queued job and revokes then restores
read access in tenant_a. Earlier snapshots remain invalid.

```sh
kill "$server"
wait "$server" || true
target/debug/fulling-api >"$d/restart.log" 2>&1 &
server=$!
curl --retry 5 --retry-connrefused --cacert "$SSL_CERT_FILE" -fsS "$FULLING_PUBLIC_BASE_URL"
cargo +1.96.0 test --locked -p fulling-api --test live -- --ignored
kill "$server"
wait "$server" || true
pg_ctl -D "$d/db" stop
case "$d" in /tmp/f213.??????) rm -rf -- "$d" ;; esac
```

Exit this temporary shell to discard fixture variables. For the other
explicit PostgreSQL tests see [auth](../fulling-auth/README.md) and
[jobs](../fulling-jobs/README.md). The connection reuse test takes an
isolated database with a separate api213 LOGIN role. As owner run

```sql
CREATE ROLE api213 LOGIN NOSUPERUSER NOBYPASSRLS;
CREATE TABLE probe(tenant_id text);
INSERT INTO probe VALUES ('a'),('b');
ALTER TABLE probe ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant ON probe USING (tenant_id=nullif(current_setting('app.tenant_id',true),''));
GRANT SELECT ON probe TO api213;
```

Point FULLING_TEST_DATABASE_URL at this database as api213 and run
`cargo +1.96.0 test -p fulling-api --test postgres -- --ignored`.

## Deployment boundary (cloud untested)

Use fulling_api::backend::migrate as migration owner with a protected
search path. The embedded sqlx migrations use 206001, 207001, 209001, 210001, 211, 212001, 225001, 235001 and 236001.
Provision a separate login without ownership, inherited owner rights,
superuser, schema creation, role creation, database creation or BYPASSRLS.
Use [auth grants](../fulling-auth/runtime.sql) including auth_chain, then
[search](../fulling-search/runtime.sql), [plans](../fulling-plans/runtime.sql)
and [HTTP grants](runtime.sql) for the combined API and worker role. Issue tokens through the trusted provisioning library only.

Set FULLING_ISSUER and FULLING_AUDIENCE explicitly. Inject DATABASE_URL
and keys via protected runtime configuration. Use verified database TLS.
Terminate HTTPS directly with FULLING_TLS_CERT and FULLING_TLS_KEY, or omit
both and bind only 127.0.0.1:8080 behind a same-host TLS gateway preserving
the full path. Set FULLING_PUBLIC_BASE_URL to a canonical HTTPS directory
with trailing slash. Never log headers, queries, policy literals or bodies.

Capabilities are candidates. Each registered handler must authorize its
target inside a tenant transaction and check before release. Results require
the original actor and full read on the entire manifest including every
evidence ID. Producers must bind all source versions, immutable query digest,
credential ID and dataset to the trusted Manifest. A partial grant never
releases a subset or count. Current implementation scans scopes on discovery
and revalidation and checks evidence for the entire snapshot per page.
Large-scale performance, retention cleanup and cloud rollout remain untested.

## Scheduled datasets and dashboards

Run `sh crates/fulling-api/tests/p1.sh` with the prerequisites above. The
offline build uses local objects, an isolated socket (55228) and temporary
TLS on loopback (18528). Add `--serve` for a fresh empty fixture. Use the
printed entry URL and the private fixtures file. Follow the entry links for
each identity and locate operations by operationId. The ingest test shows
how to register, upload and resolve synthetic inputs.

Use createPlan with one reviewed PDF for contract expiry or a PDF and
customer table for next-quarter totals. For example, use intent
`schedule 0 9 * * 1 Asia/Shanghai`. The minute, hour and weekday support
a single integer or wildcard, Sunday is 0. Day and month must be wildcards.
The timezone controls the trigger. Quarter boundaries use P1's UTC calendar.
Use `schedule * * * * * UTC` for a smoke test. The final plan step gives
the executor and dataset_id. An independent registered human reviews getPlan
and calls approvePlan. The executor reloads getPlan and submits createWorkflow
with the matching cron, timezone, name, plan_id, digest and approval_id.
The ticket authorizes one registration. Every run and read checks live
credentials, policy versions, source and domain access and approver scope.

Grant full read on all inputs, domains and connections. The executor needs
write on workflows and datasets. The approver needs manage on plans.schedule.
Manage on workflows permits removeWorkflow. Viewers need datasets read and
their own full source access. Dashboard definitions require dashboards read
for lookup or write for create and patch. These are tenant-wide collection
grants. Partial source access fails closed. List rows with listRows after
the first successful publication. Only saved workflow outputs are supported.
Use createDashboard with dataset_id and optional workflow ID as
source_process_id. Patch using base_revision and ops such as
`[{"op":"rename","name":"West"}]` or set_widgets with a widgets array.
Tables select scalar output fields, metrics use amount, bars and lines
pair region or currency with amount.

Workers run with ingestion enabled. Each PostgreSQL transaction locks a due
workflow with SKIP LOCKED and publishes one immutable batch per UTC minute.
Disconnect or transaction timeout releases the claim. Downtime can skip
intermediate minutes. Each run rebuilds from the latest committed P1 versions,
without reimporting upstream data. Failed or empty batches preserve the last
success. Authorization changes can pause delivery and require a new plan.
No scheduled business updates, exports, arbitrary cron expressions, model
calls, external notifications or workflow history endpoint are supported.

## Document MVP

Set `FULLING_API_PROFILE=mvp` explicitly before launching `fulling-api`.
Unset selects compatibility mode. Other values, including an empty string,
fail startup. Use the existing TLS listener or a same-host HTTPS terminator
with a loopback backend. Keep infrastructure health probes separate.
The release needs the existing migrations and runtime grants, issuer and
audience, a private S3-compatible HTTPS bucket (all five FULLING_OSS_*
variables) and a nonempty FULLING_INGEST_TENANTS list. No model credentials
are needed. Provision tenant credentials, fi_domains and policies using the
trusted administrator. No policy or review endpoints are enabled.

Start at GET /api/v1/ and use the Bearer-protected specification and
capabilities. Only uploadDocument, getJob, search and getEvidence are
registered as business operations. Disabled paths return 404. The worker
only claims document ingestion. No plan execution or workflow scheduler
starts. Use dedicated MVP tenants and storage. Do not run unrestricted
workers against their queues.

Upload a PDF with extractable text on every page (up to 200 pages) to a
writable domain, defaulting to default. Poll the job as the submitting actor
with unchanged authorization. Use resource_id to search after trusted
provisioning grants read on both the domain and document. Existing resource
policies also constrain writes. Follow evidence_id to the page excerpt.
Unconfirmed structured fields remain incomplete even when original text
can be searched. Empty-text pages can prevent indexing. No OCR, review
resolution, structured analysis or table import is included.

Run `sh crates/fulling-api/tests/p1.sh --mvp` from the repository root with
Rust 1.96, PostgreSQL 16 tools, curl and OpenSSL. This uses loopback TLS
on 19685, a private PostgreSQL socket and temporary local test objects.

### Optional future document reads

Disabled by default. Stop old writers, apply backend::migrate as owner
(includes auth migration 236001), then apply the new SELECT grants in
fulling-auth/runtime.sql and the two INSERT grants in fulling-api/runtime.sql.
Keep the origin ledger and historical jobs and versions through upgrades.
Runtime cannot update the ledger or configure grants. No new service, image
dependency or HTTP operation is required.

After provisioning a direct principal and domain with normal Read and Write,
use an Auth instance on the trusted owner pool in bootstrap code:

```rust
admin.future_documents("tenant_a", "writer", "default", true).await?;
// Later, disable this generation and all reads derived from it.
admin.future_documents("tenant_a", "writer", "default", false).await?;
```

Only fresh PDF names submitted directly by that principal while enabled
qualify. The first committed submission reserves the ID even on failure.
Only its own version 1 can qualify, and only for search and evidence while
active, with current domain Read and no applicable deny. Delegated chains
need ordinary grants. A replacement, retry or re-enable cannot renew a
binding. Ordinary policies remain independent. The feature does not grant
write, manage, catalog or plan access.

Run the MVP fixture above with FULLING_TEST_MVP_PORT set to a free loopback
port. It generates two random names after one grant, then exercises a new
generation and explicit denial. Before cleanup it checks three original
versions and auth_audit counts (FutureGrant 2, FutureRevoke 1, RecordOrigin 3).
Resource hashes identify domains for administration and documents for origins.
Join auth_origin with auth_future by tenant_id and generation and with
auth_original_version by tenant_id, resource_id and job to inspect provenance.

## Operational probes and release evidence

Use the same TLS listener and trusted CA as the API. Keep the probes internal.
Anonymous GET requests to the following root paths bypass the business router.
They are absent from capabilities and OpenAPI, even when the API is mounted
under a custom prefix. Discovery stays at the configured HTTPS directory.

| Path | Response |
| --- | --- |
| `/livez` | 200 whenever the process can respond. No dependency calls. |
| `/readyz` | 200 after runtime identity, selected grants and zero-row reads of key tables pass. 503 on any failure or a two-second deadline. |

Both return empty bodies and only one application header, `X-Fulling-Revision`.
The probes become reachable after existing startup checks and listener binding.
A database failure during startup can therefore mean no listener. Readiness
checks the effective role, schema creation, database CREATE/TEMP, membership,
selected ledger privileges and core reads. Use a dedicated restricted role.
A shared database with default PUBLIC TEMP rights can fail readiness. The
probe does not audit every grant or check object storage, model access, job
progress or evidence quality. Verify upload, completion, search and evidence
separately with an authorized identity. MVP still requires explicit
`FULLING_API_PROFILE=mvp` and its normal document ingestion settings.

### Build from a reviewed commit

Use a clean full checkout and Rust 1.96. Compare HEAD against the independently
approved full commit first. From the repository root run

```sh
set -eu
context=$(sh scripts/release-context.sh)
cd "$context"
cat REVISION
FULLING_BUILD_REVISION="$(cat REVISION)" cargo build --locked --offline --release -p fulling-api --bins
```

The script exports tracked regular Git blobs for Cargo, Rust, migrations and
the contract. It skips local configuration, fixtures, examples and build output.
Use an approved dependency cache and a clean build environment. Check the
exported file list before packaging. In a Linux builder run the same Cargo
command in the exported directory. Copy only the service executable and public
CA bundle into the runtime image. Keep the comparator on the operator host.
Record the exact revision, target and resulting platform manifest separately.
A change to the build input requires a new artifact. A previous image digest
cannot identify a patched build. The final digest cannot be embedded in the
binary that determines it.

Cargo captures `FULLING_BUILD_REVISION` at compile time. A missing value, an
all-zero value or anything other than 40 lowercase hexadecimal digits produces
`unknown`. Runtime settings cannot override the header. This is a build claim,
not proof that an approved source or artifact is running.

### Offline comparison

Collect two independent JSON files. Each is one object with exactly these
fields, no duplicates. This synthetic example is for format testing only.

```json
{"schema_version":1,"revision":"1234567890abcdef1234567890abcdef12345678","platform":"linux/amd64","manifest_digest":"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}
```

* Release evidence comes from the reviewed commit and the selected OCI image
  manifest for the release platform. Verify the descriptor size and SHA256
  against the manifest bytes and confirm OS/architecture from its config.
* Runtime evidence comes from the probe header, actual platform and resolved
  running image manifest for **one instance at the same time**. Pin that
  instance when probing. Never copy missing values from the release file.
  A tag, local archive checksum, image configuration ID or multi-platform
  index digest is insufficient. If the runtime cannot supply the platform
  manifest, leave the evidence incomplete.

Run `target/release/compare-release release.json running.json` offline. It
prints only a verdict and never prints the input or a diagnostic path.
Records are limited to 16 KiB each. The first release targets linux/amd64.
linux/arm64 is also recognized for platform comparison. Digest values require
`sha256:` and exactly 64 lowercase hex digits, excluding all zeros.

| Output | Exit | Meaning |
| --- | --- | --- |
| match | 0 | Both records are valid and equal. |
| mismatch | 1 | Both are valid but revision, platform or digest differs. |
| unknown | 2 | Missing, unreadable, malformed, unsupported or incomplete evidence. |

The comparator cannot infer a digest's object type from its text, establish
record provenance, authenticate a process or certify business readiness.
