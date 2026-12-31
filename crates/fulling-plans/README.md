# Restricted renewal plans (#212, #223, #224)

Add `crates/fulling-plans` to the root workspace. Run the P0 auth and jobs migrations and
`fulling_plans::migrate(&owner)` as migration owner. Apply P0 grants including
auth_chain for credential checks, then substitute the application role in runtime.sql.
Use a separate non-owner role without superuser or BYPASSRLS. An administrator
enrols verified human credential UUIDs in fp_people under the tenant context.
Never grant the API role insert/delete on that table. Give each reviewer full
read on both inputs and manage on exactly one of plans.cost or plans.write.
The latter also needs write on contracts. Use the reviewer's configured purpose
to call approve_plan. Never accept a client-supplied identity or role.

## Data boundary

Trusted ingestion calls publish in its own tenant transaction with ordered
[contracts,customers], current effective rows, fiscal dates [from,before),
source versions, evidence references, extraction completeness and a server
quote in USD cents. A quote above threshold requires human review even with
inference disabled. Above budget the request fails. Cap combined rows at 1,000.
Use opaque, non-sensitive IDs. Snapshot metadata including completeness, version
and quote must be safe for every authorized reader of the resource pair.
Policies use the serialized row fields, including row.domain. Empty visible
inputs require full read on that source. Customers only match within domain.
Provide target version and current region on each writable contract. fp_targets
is the persistent region projection keyed by contract resource and ID.
Source writers must update this projection via compare_and_set and republish
affected pairs atomically. After a plan write refresh targets in the next
snapshot before another write plan. Every publish invalidates prior digests.
fp_history stores the previous region and version keyed by job.
The library does not edit arbitrary ingestion tables or public HTTP routes.

## HTTP adapter

Use jobs::begin(pool, identity.tenant()) for every call, with fulling_jobs
aliased as jobs. Construct Service with the authenticated Auth and request UUID.
Roll back on **any** error, including a conflicting enqueue, and commit before
responding. Record failed decisions via fulling_auth::audit in a fresh tenant
transaction after rollback. Successful resource checks are audited in-band.
Map storage errors to sanitized service errors. Never log bodies or tokens.

| operation | call | result |
| --- | --- | --- |
| createPlan | create_plan(tx, identity, key, PlanRequest) | 201 Plan |
| getPlan | get_plan(tx, identity, id) | 200 Plan |
| approvePlan | approve_plan(tx, identity, key, ApprovalRequest, Purpose) | 201 Approval receipt |
| runPlan | run_plan(tx, identity, key, Run) | Registration, poll job by id for 202 Job |

Pass references as in tests/pg.rs. Only READ and WRITE constants select
executable intents. Unknown wording pauses for clarification. The only write
copies matched regions to contract targets. Supported currencies are CNY and USD.
Only deterministic replay runs. No external inference, URLs, scripts or SQL input.
Separate humans approve cost and write. Individual receipts differ from the
single executor ticket obtained through getPlan after all approvals. Consumed
tickets report expired. Plans last 30 minutes, approvals at most 10 minutes.
Use identical keys and payloads on retry within validity. Jobs use the plan
digest as generation, authenticated principal as actor and /runs as path.

## Worker and results

The shared dispatcher claims via jobs::claim, inspects lease.lock input and
routes plan_id jobs to service.process(pool, tenant, &lease) after ending the
inspection transaction. process owns the publication transaction. On domain
failure it rolls back the savepoint and finishes the job failed. Lost leases
and database failures return an error for lease recovery. Size leases for
row-by-row checks. Poll using jobs::get_job with Poll, then call service.release_job for the
authorized result. Keep the job to plan association from the queue input.
For dataset ds_<job> call service.rows(tx, identity, plan_id, job_id, cursor,
limit) on every page. This fails closed on source or policy changes. Set
retention externally for temporary results, snapshots and idempotency keys
(keep keys at least 24 hours).

## Verification

Run cargo test -p fulling-plans -p fulling-renewals and cargo clippy -p
fulling-plans --all-targets -- -D warnings. For the lifecycle test use a new
disposable PG16+ cluster with a private /tmp/pl212.XXXXXX socket directory,
port 55212 and TCP disabled. Set PLAN_SOCKET to that directory and run
`cargo test -p fulling-plans --test pg -- --ignored`. The test creates a fresh
database and restricted login. Destroy the disposable cluster after testing.
