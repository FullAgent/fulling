# Fulling

**Fulling is an AI-native data agent for documents and relational data.**
The goal is to let people describe a data task in plain language, inspect how
the result was calculated, and turn it into a dashboard or a recurring workflow.

> **Refactor in progress.** This repository currently runs the v3 Next.js
> application. The Rust data agent described below is the target architecture.
> Read the [design proposal (中文)](docs/data-agent.md) or
> [run the current application](#run-the-current-application).

## From contracts to a dashboard

> Which contracts expire next quarter? Match them to customer accounts,
> show renewal value by region, and refresh the dashboard every Monday.

This is the first end-to-end workflow we want to support.

1. **Understand the documents.** Extract dates, amounts and customer identifiers
   from contracts. Keep a link from each value to the original page or cell.
2. **Connect the records.** Match contracts to customers in PostgreSQL. Set aside
   ambiguous matches for review so they cannot silently inflate the totals.
3. **Compute the result.** Apply the company's fiscal calendar, group by region
   and currency, and let the user inspect the rows behind each number.
4. **Save the work.** Keep the transformation and dashboard definitions together.
   Recheck access on every refresh and whenever someone opens a shared view.

## Design choices

| Area | Direction |
| --- | --- |
| Document understanding | One model-driven pipeline. In-house Rust adapters help models access content and locate evidence. |
| Retrieval | Combine semantic search with exact identifiers, full text and SQL filters. |
| Execution | Models propose typed operations. Rust validates them and runs computations in Rust or PostgreSQL. |
| Access | Grant read, write and manage independently, each with its own resource and data scope. |
| Storage | Keep originals and artifacts in object storage. Keep relational data, metadata, policies and indexes in PostgreSQL. |
| Inference | Route all inference through approved third-party APIs, including vision, embeddings and reranking. |

## Run the current application

Use Node.js 24.18+ and npm 11. The public app starts with sign-in disabled.

```sh
npm ci
npm run dev
```

Open [localhost:3000](http://localhost:3000). The authenticated v3 workspace
requires PostgreSQL and GitHub OAuth. **It stores kubeconfigs in plaintext.**
Review the [setup and credential boundary](docs/v3-development.md) before
configuring credentials.

[Contributing](CONTRIBUTING.md) · [v3 architecture](docs/architecture.md) · [MIT license](LICENSE)
