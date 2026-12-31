# fulling-jobs

Rust library for #206 (#217, #218). Add this crate to the workspace and merge
206001_jobs.sql into the common sqlx 0.8 migration directory before deploying.
Run migrations as owner, then grant as in tests/runtime.sql to a separately
provisioned non-owner without superuser, role inheritance from owner or
BYPASSRLS. The test LOGIN is for a private socket only. PostgreSQL 16 tested.
All five tables force RLS. No extension is needed.

## API integration

* Start each READ COMMITTED transaction with begin(pool, trusted_tenant) or
  equivalent transaction-local set_config. Use one verified workspace per
  transaction. Never accept the tenant, Grant or queue assignment from a client.
  Commit before responding. Roll back the whole transaction on **any** error,
  including LostLease after inserting rows.
* The auth adapter must check the exact action and target in this transaction,
  holding policy version locks through commit. Grant.actor identifies the
  effective principal. Use a stable, nonempty generation digest covering the
  effective identity chain, policy versions, tenant revocation epoch and scope.
  Grant is an internal decision, not a policy engine. Recheck on replay,
  execution, external calls and every release. Only publish preauthorized rows,
  counts, gaps, progress, resource and evidence references. Rows and Release
  require authorization for the entire snapshot including lineage. This library
  only serves the original actor at the same generation. Recompute on change.
  Reauthorize evidence independently when dereferencing.
* enqueue with Submit(method, canonical_path), key, canonical request bytes
  (file digest and form fields for uploads), tier and credential-free worker
  input including immutable source versions. Only consume approval or create
  related resources when Registration.fresh. Keys are retained indefinitely.
  Replay returns the same id. Use get_job for current state. cancel uses the
  canonical POST path internally and requires owner or manager authorization.
  Poll and cancel expose state and sanitized failure only. Release adds progress
  and successful output. Supply server-defined Failure codes and request IDs.
* A trusted scheduler rotates tenant assignments and calls claim(pool, tenant,
  tenant_cap, lease_seconds). Use consistent caps across workers. Interactive
  jobs precede batch. Recheck Execute(id) for the lease actor before lock
  returns input and checkpoint. On definitive denial call Lease::revoked.
  heartbeat saves progress and recovery state. Keep network I/O outside
  transactions. Execution is at least once. Persist external effect identifiers
  and reconcile uncertain calls before retrying. In the final transaction,
  validate policy, lock the lease, apply local effects, finish and commit.
  Cancellation and finish serialize on the job row. A committed terminal state
  wins. Stale attempts must discard output.
* Success.gaps contains sanitized missing ranges, empty for complete results.
  Optional dataset rows must be JSON objects with optional real evidence_id.
  Job id identifies the immutable version. list_rows takes Rows(dataset_id),
  optional cursor and limit. It pins the latest version on first read, then
  uses opaque random database tokens valid for one hour. Commit read transactions
  to persist tokens. Expired tokens can be removed by tenant maintenance.
  Results are supplied in memory at publication and inserted in 500-row chunks.
* Map Invalid to 400, Forbidden to 403, Missing to 404, Conflict to 409
  IDEMPOTENCY_CONFLICT and Expired to 410 CURSOR_EXPIRED. LostLease stops the
  worker. Storage retains only SQLSTATE when available. Correlate with request
  ID and operation in service logs. Never log input, rows, tokens or bind values.

## Verification

Run cargo test -p fulling-jobs for unit tests. The explicitly ignored PostgreSQL
test requires a fresh disposable cluster with a jobs bootstrap user and private
trust Unix socket. It creates tables and a role and manipulates test timestamps.

```sh
JOBS_SOCKET="$private_socket_directory" JOBS_PORT=56206 cargo test -p fulling-jobs --test pg -- --ignored
```
