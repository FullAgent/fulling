# P1 ingestion, evidence and renewal analysis

## Reproduce locally

Use Rust 1.96, PostgreSQL 16+ tools and OpenSSL 3 on PATH, a normal Unix user
and free loopback port 18528. Run from the repository root with tracing off.

```sh
sh crates/fulling-api/tests/p1.sh
```

The script creates and removes a private PG cluster (socket only, port 55228),
CA, private object directory, short-lived test credentials and HTTPS listener.
It applies migrations twice. The runtime is a non-owner without BYPASSRLS or
superuser. The offline feature requires an explicit local directory, no OSS
credentials and a loopback listener. Production builds have no file fallback.

For manual QA use `sh crates/fulling-api/tests/p1.sh --serve`. It prints the
entry URL and directory. Trust only that directory's ca.pem for the client.
Use the protected fixtures file described in the [API guide](../fulling-api/README.md)
without printing tokens. Stop with Ctrl-C. The automatic test uses a fresh
cluster and revokes its own writer at the end.

1. Discover the authenticated OpenAPI URL and capabilities from the entry.
   Use tenant_a_writer. Use a new Idempotency-Key per mutation.
2. Upload multipart name renewal.pdf and file containing a PDF with one
   contract per page. Register the managed table with name customers,
   connection_id crm, schema public, table customers. Both use domain default.
   Poll each Job until terminal and read its resource_id. Identical request
   keys replay the job. Different content with the same key returns 409.
3. List pending reviews by resource_id. Resolve incomplete_row_2 with
   `{"override_value":{"region":"west"},"reason":"verified"}`. Resolve
   uncertain_page_1 with a verified record such as
   `{"override_value":{"id":"Synthetic","customer_id":"c2","expires_on":"2027-03-31","currency":"USD","cents":12345},"reason":"verified"}`.
   Use a real next-quarter date for renewal analysis. A PDF page containing
   exactly the typed JSON record can be read directly. Other layouts require
   confirmation. Text-only corrections support search. They cannot supply
   missing financial fields. No OCR, semantic inference or network model runs.
4. Search with query and resource_ids. Follow evidence_id through getEvidence
   to the page or row. Search accepts limit only. A new resource version
   invalidates old search references and plan snapshots. Original inputs,
   immutable units and correction history remain protected in PostgreSQL.
5. Use intent 逐合同列出到期日及证据 with one document ID, or
   按地区和币种汇总下季度到期合同金额 with document then table ID.
   Append 并写回客户地区 for the write variant. Other wording pauses for
   clarification. Inspect unresolved, coverage, preview, digest and expiry
   before running. Next quarter uses UTC calendar boundaries. CNY and USD
   stay separate. No rounding or FX conversion. No model fees are incurred.
6. For write plans use the separate tenant_a_manager human credential to
   inspect and approve with plan_id and digest. Only the executor retrieves
   approval_id from getPlan. Run, poll, read result.dataset_id via listRows
   and follow row evidence. Writes update the versioned fp_targets region
   projection with CAS and history. Customer tables and PDF bytes stay intact.
   tenant_a_reader has no grants on the inputs. Tenant B is isolated.

## Runtime configuration and trust

Follow the [migration and role instructions](../fulling-api/README.md).
Use the five FULLING_OSS_* settings in env.example and a comma-separated
FULLING_INGEST_TENANTS worker allowlist. Use a private HTTPS S3-compatible
bucket supporting conditional creation. Keys are tenant and content hashes.
The worker reads back and verifies bytes before publication. No cloud endpoint
has been tested. Absent OSS configuration leaves the P0 routes available.

As administrator with tenant context, register fi_domains and fi_sources.
Each source maps an exact approved connection, domain, namespace and relation
to an ordered JSON array of flat records and a monotone watermark. Replace
records and watermark atomically from a consistent PostgreSQL export. Each
registration pins the full current export in its job transaction. Upstream
refresh automation, federated connections and incremental CDC are outside this
adapter. The API role can only read this catalog. No HTTP input is executed as
SQL or used as an endpoint. Customer analysis expects nonempty string id,
customer_id and region.

Creation needs full domain write and tables also require connection read.
Once scoped, resource writes require explicit resource write. Reads require
resource and domain read, plus connection read for tables. Grant the returned
resource ID through trusted provisioning before reading new names. The local
fixture pre-grants renewal.pdf and customers. Human reviewers must be enrolled
by an administrator in fp_people with exactly one purpose grant as documented
in [plans](../fulling-plans/README.md). Revoke permissions through P0.
Rust consumers use Context::snapshot in jobs::begin with an explicit version
and recheck before releasing derived data. Roll back the transaction on error.

Limits include 8 MiB per PDF, 200 pages, 2 MiB text total, 256 KiB per page,
4 MiB per table export, 10,000 rows, 128 columns, 240 KiB per input row,
256 open reviews per publication and 1,000 combined rows per plan. Split
oversized inputs before resubmission. Invalid or oversized snapshots fail
without publishing a partial version. Corrupt uploads may fail asynchronously.
Inspect the terminal error before submitting a new key after fixing storage.
Crash recovery reclaims expired leases. Run the parser on Linux with process
memory isolation in production. macOS applies the CPU and wall limits only.
Operators must configure retention for job inputs, historical snapshots,
orphaned objects and audit data, keeping idempotency records at least 24 hours.
