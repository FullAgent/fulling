# fulling-search (#209, #221, #222)

Add crates/fulling-search to workspace members and a path dependency from the
caller. As migration owner run fulling_auth::migrate then
fulling_search::migrate(&owner).await (209001, SQLx ignore_missing). Apply
both runtime.sql files with the actual role substituted on a protected search
path. Use a non-owner without superuser or BYPASSRLS. A separate HTTP role
needs SELECT on both search tables and UPDATE(active) on search_heads for
FOR SHARE. Only trusted Rust SQL may set tenant context.

## Publication mapping

The ingestion worker resumes the verified job identity, checks P0 Publish
authorization for all dependencies and writes the complete immutable version
inside the same short READ COMMITTED transaction as ingestion publication.
Before commit repeat P0 checks against saved versions, audit and complete the
job through the existing job protocol. Roll back both writes on any failure.
Never map HTTP fields directly into Publication. Use authoritative IDs from
the ingestion catalog. Domain IDs must be distinct, reserved P0 resource
keys. Grant full read on both resource and domain. A restricted column or
row grant alone cannot release full page or row evidence. Split heterogeneous
domains into separately governed resources. No table dependencies on ingestion.

```rust
use fulling_search::{publish, Publication, Source, Locator};
let pages = [Source {
    evidence_id: "ev_19".into(),
    locator: Locator::Page { page: 4 },
    text: "合同于 2027-03-31 到期。".into(),
}];
publish(&mut tx, Publication {
    tenant: who.tenant(), domain_id: "domain:east",
    resource_id: "doc_42", version: 3, sources: &pages,
}).await?;
```

For a table supply one Source per row with Locator::Row { row_id: stable_key }
and canonical original row JSON text. Supply one entry per one-based page
or stable row ID, a fresh tenant-unique opaque evidence ID per version and
locator, and deterministic ordering for retries. Maximum 100000 entries,
256 KiB each and 64 MiB total text. Empty or incomplete versions must stay
unpublished. Same active version and digest replay safely. A conflicting,
withdrawn or older version fails. On removal call withdraw(&mut tx, tenant,
resource_id, version) in that same transaction. A higher version replaces
the visible head. Old references fail closed. Keep immutable rows for
provenance according to operator retention policy.

## HTTP adapter

Authenticate each request with P0. Construct
`Service { pool: &runtime, auth: &auth, who: &identity, request: server_uuid }`.
POST /search takes strict Search JSON. Serialize service.search(input).await?
as Hits. GET /evidence/{id} serializes service.get_evidence(id).await? as
Hit. Map Forbidden (including missing/inactive references) to uniform 404,
Unauthenticated to 401, Invalid to 400, Stale to 410 and Storage to generic
503. Disable body and parameter logging, enforce HTTP size/time limits,
never cache responses and treat excerpts as untrusted data.

Search permits 100 resource IDs and 512-byte query and IDs. It ranks literal
matches first then Chinese character pairs (first 16), breaking ties by
evidence ID. Excerpts cover up to 600 characters. Evidence returns the full
projected page or row. This is a bounded lexical scan with a five-second SQL
statement timeout. No model, remote fetch or semantic ranking. Full read
checks precede scoring and paging. P0 shared locks and publication locks
span final version checks and audit commit. V1 Search/Hits only define limit
(default 10, max 100), no totals or cursor. Service::page(input, offset)
is for internal live paging up to offset 100000. It recomputes permissions
and rankings each call and does not pin snapshots across publication changes.
Do not expose offset as a V1 cursor.

## Local verification

With PostgreSQL 16+ tools on PATH in a disposable private directory run

```sh
set -eu
dir=$(mktemp -d /tmp/search209.XXXXXX)
initdb -D "$dir/db" -E UTF8 --locale=C
pg_ctl -D "$dir/db" -o "-k $dir -p 55209 -h ''" -l "$dir/log" start
trap 'pg_ctl -D "$dir/db" stop && rm -rf "$dir"' EXIT
SEARCH_TEST_SOCKET="$dir" cargo +1.96.0 test -p fulling-search -- --include-ignored
```

The ignored test creates a random database and runtime role inside the
disposable cluster. Destroy the cluster after the run.
