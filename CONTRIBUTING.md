# Contributing to Fulling

Start with [the product contract](docs/data-agent.md), [Rust architecture](docs/architecture.md)
and [dashboard behavior](docs/design.md). Propose a small end-to-end example
with expected results and denied cases before changing a data contract.

Use conventional commit prefixes. Include the affected policy boundary, sample
input, expected output and verification steps in the pull request. Use synthetic
fixtures and never commit provider credentials, private documents or customer data.

For Rust workspace changes, run these checks from the workspace root.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

For documentation, validate relative links, JSON examples and Mermaid syntax.
Keep suggested tuning parameters separate from measured results.
