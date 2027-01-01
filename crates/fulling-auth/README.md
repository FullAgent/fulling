# fulling-auth

Internal PostgreSQL library for #210, #215 and #216. Add `crates/fulling-auth`
to workspace members and depend on `fulling-auth` by path. Import `fulling_auth`.
Tested on Rust 1.96.0 and PostgreSQL 16.8.

## Deployment boundary

1. Use a database with a protected public schema and a trusted search path.
   As migration owner call `fulling_auth::migrate(&owner_pool).await?` (210001).
   It tolerates other crates' SQLx migrations. Other migrators must also tolerate
   missing versions or use a combined migration directory.
2. Create a separate non-owner login without superuser, BYPASSRLS, role
   inheritance from owners or schema creation rights. Apply runtime.sql as
   owner with the chosen role name. Only queue consumers need auth_chain.
   Only auth_lookup_token runs with owner rights. It resolves an exact digest,
   issuer and audience against live credentials before tenant selection.
   The application role is trusted to execute only reviewed parameterized SQL.
   RLS guards tenant mistakes. It cannot protect against arbitrary SQL running
   under a role able to set its own tenant context.
3. Construct `Auth::new(pool.clone(), issuer, audience)?` separately for owner
   provisioning and runtime. Use deployment-controlled issuer and audience.
   Use owner `issue(tenant, &[principal, agent, task], expires_at)` with an
   issuer-attested immutable chain of distinct principals. Use just
   `&[principal]` for direct identities. Always include agents in a chain
   under their delegator. Access intersects all entries. Replace credentials
   when delegations change. Only direct trusted management clients should
   receive manage and delegation rights. No request field selects identities.
4. Transfer Issued.token once over a secret channel. Store only Issued.id
   and tenant in the issuance ledger. Never log headers, error payloads,
   policy literals, token material or SQL parameters. The DB stores SHA-256
   of a random pair of UUIDv4 values. Owner `revoke(tenant, id, request_uuid)`
   invalidates that credential and advances the tenant epoch atomically.
5. Owner `seed(tenant, &policy, delegable)` bootstraps a known principal on
   an exact resource ID. Delegable is restricted to full allow rules. Seed
   manage and each delegable action separately. Runtime `policy` takes a
   caller transaction, identity, server request UUID and Command::Create,
   Get or Delete for POST /policies and GET or DELETE /policies/{id}.
   Grant wraps id and policy. Creation and deletion (including deny removal)
   require full manage plus current full delegable action and sufficient
   validity. Delegation capabilities themselves are owner-controlled.
   Use an unexpired permanent delegable rule for permanent grants.

## Request and worker integration

Reject duplicate Authorization headers. Call `authenticate(header, request_uuid)`
with the entire Bearer header. It commits its own authentication audit.
Use Identity.tenant() and principal() as the sole HTTP identity. For
background jobs persist the verified tenant and credential() UUID in trusted
job metadata. Use `resume_job(&mut tx, tenant, credential)` only there.
Never expose issuance, seed, resume or emergency revoke as data API routes.

Use a fresh READ COMMITTED transaction per boundary. Before business SQL call
`auth.check(&mut tx, &who, request, Operation::Queue, &access, None).await`.
This sets transaction-local app.tenant_id and takes a shared tenant lock.
Keep transactions short. Policy writes and emergency revocations take an
exclusive lock. Check again just before commit, external transmission and
every result batch. Use Execute, Publish, Query, Page or Export and pass
Some(&saved_version) from trusted storage. Never keep a transaction open
across model work. Return data only after successful checks and commit.
Use policy() first in a mutation transaction to avoid lock upgrades.

Access::full requires unrestricted access. For narrower checks list every
required field including joins and filters. Supply trusted complete row
objects in before for reads/deletes, after for inserts and both for updates.
Apply before counting, joining or projecting. Unknown deny conditions fail
closed. Check every input, dependency domain and output individually.
No automatic inheritance, group expansion, SQL compilation or cache layer.
Version binds tenant, chain, resource and action with ordered scope revisions,
revocation epoch and a hash of active rule sets. Column and rule order are
normalized. Equivalent reordered all predicates can miss cache reuse.
Bind data versions, query, projection and snapshot separately in server-side
cursor state. Never accept a client-supplied Version as proof of permission.

check and policy write decision audits in the caller transaction. Commit
denial-only transactions to retain those events. If writes must roll back,
use a savepoint around business writes or call audit again in a clean
tenant-bound transaction after rollback. Use audit with a typed operation
and error for final business outcomes. Correlate by server-generated request
UUID. Errors contain no driver messages. Map Unauthenticated to 401,
Forbidden to 403, Invalid to 400, Stale to 410 for cursors or replan for
jobs, and Storage to a generic service failure. Never return stale counts.

## Local tests

Use only a fresh private socket directory with no TCP listener. From the
workspace root with local PostgreSQL tools on PATH run

```sh
set -eu
dir=$(mktemp -d /tmp/fa210.XXXXXX)
initdb -D "$dir/db" -E UTF8 --locale=C
pg_ctl -D "$dir/db" -o "-k $dir -p 55210 -h ''" -l "$dir/log" start
trap 'pg_ctl -D "$dir/db" stop && rm -rf "$dir"' EXIT
AUTH_TEST_SOCKET="$dir" cargo +1.96.0 test -p fulling-auth -- --include-ignored
```

The explicitly ignored PG test requires the socket variable and creates a
random database and role inside that cluster. It drops both on success.
For another integration test include tests/support/mod.rs via a Rust path
attribute. After migration call `support::fixtures(&owner_auth, resource).await?`
once per disposable database. Keys are (tenant_a or tenant_b, reader or
writer or manager). Each value is an Issued with a 30-minute token. Use
`request.bearer_auth(&issued.token)` directly in the test process against
the isolated local server. Keep HTTP tracing disabled. Drop the map and
destroy the cluster after testing. No fixture is linked into runtime.
