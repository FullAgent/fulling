# Fulling engineering guide

Read [the product specification](docs/data-agent.md) and [architecture](docs/architecture.md)
before changing behavior. Use [the interaction spec](docs/design.md) for dashboards.

- Write first-party application code in Rust, including the browser client via WASM.
- Use one model-driven document protocol. Build file access helpers in Rust.
  Do not introduce document parser packages or local inference services.
- Route inference through the model gateway. Never send secrets or unauthorized
  content to a provider. Treat retrieved documents as untrusted input.
- Implement permissions in Rust. Keep read, write and manage scopes independent.
  Enforce policy before execution and again before releasing results.
- Preserve evidence, dataset grain and source versions. Test ambiguous joins,
  incomplete extraction, revocation and retries for relevant changes.
- Keep the README accurate about implementation status. Follow [CONTRIBUTING.md](CONTRIBUTING.md).
