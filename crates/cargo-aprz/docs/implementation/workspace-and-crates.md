# Workspace and crates

## Purpose

The workspace keeps user-facing command coordination small and places network-heavy collection in the backend. The dependency rules prevent the CLI from taking on Git, source-analyzer, or provider code as a shortcut.

## Crate layout

```mermaid
flowchart TD
    CLI["cargo-aprz<br/>thin binary entry point"]
    LIB["cargo-aprz-lib<br/>commands, HTTP client, local aggregation,<br/>metrics, CEL, reports"]
    WIRE["cargo-aprz-protocol<br/>shared protocol"]
    BACK["cargo-aprz-backend<br/>API, worker, ingest, refresh"]
    AZ["Azure SDK and provider dependencies"]
    ANA["ra_ap_syntax, rustdoc types,<br/>tar, git, offspring"]

    CLI --> LIB
    LIB --> WIRE
    BACK --> WIRE
    BACK --> AZ
    BACK --> ANA
```

`crates/cargo-aprz` remains the thin executable boundary. It delegates command parsing and execution to `cargo-aprz-lib`.

`crates/cargo-aprz-lib` contains the command dispatcher, HTTP/2 backend client, dependency-graph traversal, local raw-hosting aggregation, metric extraction, CEL evaluation, and report generation. It does not contain local upstream analyzers. In particular, the CLI does not include `ra_ap_syntax`, the `rustdoc-types-*` crates, `rustsec`, `mmap-rs`, Git process handling, advisory archive downloads, or GitHub credential discovery.

`crates/cargo-aprz-backend` is one Linux binary with these subcommands:

| Subcommand | Runtime role |
| --- | --- |
| `serve-api` | Axum Origin for the public status-envelope resources and `/healthz`. |
| `run-worker` | Queue consumer for version facts that do not change after collection and repository facts that can change. |
| `run-ingest` | Creates and publishes daily crates.io and RustSec Catalog Generations. |
| `run-refresh-sweep` | Hourly scanner that enqueues due activity-tracked targets. |

The CLI and `cargo-aprz-backend` depend on a dedicated shared protocol crate or module. Its dependency graph contains schema and canonical identifier code but no backend-only analysis dependencies or CLI-only command, evaluation, and report modules.

## Module ownership

The backend groups code by runtime responsibility:

```text
cargo-aprz-backend
  src/
    main.rs              -> clap dispatcher and role startup
    api/                 -> Axum routes, caching headers, response assembly
    storage/             -> Blob, Table, Queue adapters and key encoding
    ingest/              -> crates.io and RustSec stream processing and saving
    workers/             -> job dispatch, Claims, providers, idempotence
    telemetry/           -> observed and OpenTelemetry setup
    config/              -> validated role settings
```

This boundary keeps role startup and tests close to the behavior they verify. Storage adapters expose domain operations instead of Azure SDK request builders. API, ingest, and worker code can share lifecycle rules without sharing state across the container.

## Toolchain and dependency constraints

The workspace MSRV is Rust 1.97. The backend pins `ra_ap_syntax` 0.0.349 because later compatible releases require a newer compiler. Toolchain changes therefore remain explicit workspace decisions rather than incidental dependency updates.

The backend uses these dependency roles:

- `fetch` with Tokio and rustls provides direct HTTP transport. It does not require OpenSSL development packages or read proxy settings from the environment.
- `jiff` represents instants and civil dates; conversions at existing Chrono boundaries preserve negative fractional timestamp behavior.
- `offspring` starts Git and `cargo metadata`, manages their child processes, and cancels them.
- `observed`, `observed_destination`, `azure_resource_detector`, and `opentelemetry-otlp` emit vendor-neutral telemetry.
- Azure SDK crates implement Managed Identity access to Blob, Table, Queue, and Key Vault.
- `tar`, `flate2`, `ra_ap_syntax`, and `cargo_metadata` analyze the published `.crate` archive, which does not change.

The backend reads individual records, updates records only when the stored value has not changed, scans Table data one page at a time, and sends tiny Queue messages.

## Canonical identifiers

One identifier implementation must serve URL routing, deduplication, wire values, and storage key construction.

```text
crate identifier: preserve crate-name case and complete SemVer text, including +build
repository spec: host-aware normalization of (host, owner, repo)

canonical operation:
  "https://github.com/serde-rs/serde.git/tree/main"
       -> RepoSpec { host: "github.com", owner: "serde-rs", repo: "serde" }
```

SemVer identifiers preserve `+build` and case because build metadata distinguishes URL and storage identities even when SemVer precedence treats those versions as equivalent. Repository normalization strips credentials, query strings, fragments, extra path suffixes, an explicit port, and a terminal `.git`, while applying host-aware rules. The canonicalization function decodes path components safely and keeps encoded separators within a segment from becoming a path boundary.

Tests exercise parsing, serialization, URL construction, and storage-key round trips through the shared protocol. The CLI and `cargo-aprz-backend` use that protocol for canonicalization.
