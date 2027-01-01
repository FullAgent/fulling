# Fulling

**An API-first, AI-native data service for documents and relational data.**

[API Reference (中文)](docs/api-reference.md) · [OpenAPI contract](docs/openapi.json) ·
[Health probes and offline release checks](crates/fulling-api/README.md#operational-probes-and-release-evidence)

Bring your own agent client. Use the HTTP API to retrieve evidence for your
own model or delegate an analysis to Fulling. The server owns access checks,
query execution, job state and data provenance. No Fulling UI is required.

Ask a question across contracts, spreadsheets and database tables. Trace each
answer back to its sources, refine the calculation in plain language, then
save it as a dashboard or a scheduled data workflow.

> **Document MVP** requires [FULLING_API_PROFILE=mvp](crates/fulling-api/README.md#document-mvp). This profile serves PDF upload, job status, keyword search and page evidence. The broader features below describe compatibility mode.
>
> **Unreleased V1.** [Run P0–P2 locally](crates/fulling-api/README.md). The Rust server provides HTTPS discovery, PostgreSQL authentication, policy management, job polling and cancellation, and result pages. The optional ingestion worker publishes PDF pages and approved PostgreSQL snapshots with versioned review corrections. [Optional server inference](docs/api-reference.md#gateway) supports limited Chinese expiry and regional renewal requests with independent preflight approval. Only the loopback provider is in the test scope. Authorized search, evidence retrieval and deterministic contract expiry and renewal plans are available. Approved read-only workflows publish versioned datasets for dashboards with optimistic edits and viewer checks. See the [P1 limits and offline test](crates/fulling-ingest/README.md).
> [Product specification (中文)](docs/data-agent.md) · [Architecture](docs/architecture.md) · [Dashboard design](docs/design.md)

[Example](#from-contracts-to-a-dashboard) · [Architecture](#architecture) · [Indexing](#understanding-data-at-ingestion) · [Retrieval](#finding-evidence-and-computing-results) · [Permissions](#permissions-and-sharing)

## From contracts to a dashboard

> Which contracts expire next quarter? Match them to customer accounts,
> show the contract value by region, and refresh the dashboard every Monday.

Fulling's first planned workflow starts with signed contracts and a PostgreSQL
customer table. The agent extracts contract IDs, dates, amounts and currencies,
then proposes a join on customer ID. You can inspect the join and the fiscal
quarter boundaries before saving the calculation.

**Illustrative dashboard output**

| Region | Currency | Expiring contract value | Matched contracts |
| --- | --- | ---: | ---: |
| East | CNY | 300,000 | 2 |
| East | USD | 50,000 | 1 |

Three of four contracts matched. The fourth has two possible customer accounts.
It goes into a review queue so neither account gets credited by mistake.
Currencies stay separate until you choose a conversion rule.

Clicking the CNY total would reveal the two contracts, the customer records
that determined their region, and the original pages supporting each amount.
A follow-up like “split this by account owner” changes the grouping while
keeping the same source records and matching rules.

## Architecture

The proposed implementation starts with a Rust API and independently scalable
Rust workers in one Cargo workspace. The browser client targets WebAssembly.
PostgreSQL and object storage hold persistent state. All model inference goes
through a gateway to approved third-party APIs.

```mermaid
flowchart TB
    UI["Web client · API · Scheduler"] --> API["Rust API and identity"]
    API --> Policy["Permission engine"]
    Policy --> Intake["Ingestion workers"]
    Policy --> Plan["Agent and query planner"]
    Plan --> Check["Validate types and access"]
    Check --> Exec["Search and data execution"]
    Exec --> View["Datasets and dashboards"]
    Intake --> PG[("PostgreSQL")]
    Intake --> Files[("Object storage")]
    Exec --> PG
    Exec --> Files
    Intake -.-> Gateway["Model gateway"]
    Plan -.-> Gateway
    Exec -.-> Gateway
    Gateway --> Models["Approved model APIs"]
```

Solid arrows show the main request and storage paths. Dotted arrows show
model calls. Workers recheck permissions before sending data to a provider,
committing a change or delivering a result.

| Component | Design choice | Practical benefit |
| --- | --- | --- |
| Model gateway | Centralize vision, extraction, embeddings, reasoning and reranking. | A tenant can restrict providers and data regions in one place. |
| Semantic catalog | Store metric definitions, units, dimensions and source relationships. | Two dashboards can use the same definition of revenue. |
| Rust executor | Validate typed plans and compile parameterized SQL. | Users can review joins and calculations before a workflow writes data. |
| PostgreSQL | Keep business tables, policies, job state and search indexes together initially. | Workers can publish a new index version and its metadata in one transaction. |
| Object storage | Retain versioned originals, evidence and exports. | A reviewer can open the exact source used for a past result. |

## Understanding data at ingestion

PDFs, Word documents, spreadsheets, presentations and images follow one
model-driven protocol. In-house Rust adapters help the model access bytes,
images, cells and source locations when direct upload is insufficient.
The model interprets the content. Rust checks the returned structure and
preserves the original values for review.

```mermaid
flowchart TD
    Doc["Upload a document"] --> Original["Version the original"]
    Original --> Model["Model extracts structure and facts"]
    Model --> Validate{"Can the value be verified?"}
    Validate -->|Yes| Facts["Typed facts with source locations"]
    Validate -->|No| Review["Review queue"]
    Review -->|Correct and recheck| Validate
    DB["Connect a relational table"] --> Schema["Inspect keys, types and definitions"]
    Facts --> Catalog["Shared semantic catalog"]
    Schema --> Catalog
    Catalog --> Index["Publish searchable version"]
```

- **Reuse the work.** Generate section summaries, contextual embeddings,
  likely questions and entity links at ingestion. When a section changes,
  rebuild its representations and dependent summaries. Keep the last complete
  version available while the replacement is being checked.
- **Keep evidence separate from interpretation.** Generated questions help
  find a passage. A citation points to the original page, cell or row.
  Incomplete extraction stays visible so missing content cannot look like zero.
- **Preserve business meaning.** A model can suggest that “sales” and
  “recognized revenue” are related. The catalog records the approved formula,
  date field, unit and grain before either term drives a calculation.

## Finding evidence and computing results

The planner separates mandatory conditions, such as region and expiry date,
from semantic intent, such as “customers reporting reliability problems.”
A high similarity score cannot override a required filter.

```mermaid
flowchart TD
    Q["Natural-language request"] --> Scope["Resolve identity and allowed data"]
    Scope --> P["Build and validate a typed plan"]
    P --> S["Semantic search"]
    P --> T["Full text, IDs and entities"]
    S --> Fusion["Fuse ranks and rerank evidence"]
    T --> Fusion
    P --> SQL["Filter and join all eligible rows"]
    SQL --> Calc["Compute exact aggregates"]
    Fusion --> Result["Answer, dataset or dashboard"]
    Calc --> Result
```

**For discovery**, search passages and section summaries in parallel with
keywords and exact identifiers. Weighted reciprocal rank fusion combines
ranked lists without assuming that vector and text scores share a scale.
A reranker can then evaluate the best candidates against the original question.

**For totals**, run the calculation over the complete authorized population.
A search for relevant contracts can return ten useful examples. A renewal
forecast must account for every eligible contract and report unresolved rows.
If classification is required, track coverage across the whole population
before publishing the metric.

## Reusable workflows and dashboards

A saved analysis has three independently versioned parts.

| Object | What it contains | What you can change |
| --- | --- | --- |
| Data | Documents, source tables and derived datasets | Pin a source version or follow the latest verified release. |
| Process | Extraction, classification, joins, filters, calculations and schedules | Correct a matching rule and rerun affected steps. |
| View | Charts, layout, filters, drill-downs and linked selections | Replace a chart or add a filter without re-extracting documents. |

Each run records its input versions, resolved date range, execution identity
and metric definitions. A failed refresh leaves the last successful timestamp
visible. Access to earlier results still depends on current permissions.

## Permissions and sharing

The proposed Rust permission engine evaluates **who can perform which action
on which resource, and over what data**. Read, write and manage are independent
grants. A regional sales manager might have the following scopes.

| Action | Resource | Scope |
| --- | --- | --- |
| Read | Customers | East region, excluding personal identification fields |
| Write | Customers | Follow-up status on accounts they own in the East region |
| Manage | Dashboards | Sharing settings on dashboards they created, within delegated limits |

Access defaults to denied. The agent operates within the intersection of
the caller's rights and its own grants. Field restrictions also apply to
join keys, filters and grouping. Writes must satisfy policy before and after
the change.

Sharing a dashboard shares its definition. Each viewer gets a fresh permission
check on the underlying data. Derived summaries retain source dependencies,
and a policy change invalidates cached access. If a document cannot be sent
to an approved model or safely reduced to authorized content, processing stops.

## How we will evaluate the redesign

Permission isolation is a release requirement. Within that boundary, the
priorities are semantic relevance, exact matching, latency and cost, in that
order. The [design proposal](docs/data-agent.md) describes the rollout and
acceptance cases.

- Test retrieval on paraphrases, exact IDs and questions spanning multiple
  sources. Compare recall and ranking quality across different access scopes.
- Reconcile dashboard totals against known SQL results, including duplicate
  keys, currency boundaries and unresolved matches.
- Test revocation during a running job, shared views, cached results and exports.
- Measure query latency, indexing throughput, storage and model spend under
  concurrent workloads before choosing a partitioning strategy.

[Contributing](CONTRIBUTING.md) · [MIT license](LICENSE)

## Run the Rust example

With stable Rust and Cargo installed, run the synthetic renewal example locally.

```sh
cargo run --locked -p fulling-renewals
cargo test --locked --workspace
```

The example consumes a pre-authorized in-memory snapshot. It groups contracts
by region and currency, keeps source IDs and flags ambiguous matches within
the allowed region. Unresolved regions are excluded. It illustrates the
calculation only. Persistence, authorization, model calls and UI are planned.

Document search and evidence support [opt-in future document reads](crates/fulling-api/README.md#optional-future-document-reads) for a direct principal in one tenant and domain. Migration 236001 and updated runtime grants are required.
