# Workspace and crates

## Purpose

The workspace keeps user-facing orchestration small and places network-heavy collection in the backend. The dependency direction prevents the CLI from gaining Git, source-analyzer, or provider implementations by convenience.

## Terminology

- **Frontend Crate**: a workspace crate compiled into the local `cargo-aprz` command.
- **Backend Binary**: the Linux application that exposes one executable with role-specific subcommands.
- **Wire Contract Module**: the shared schema and canonical identifier code used at the HTTP boundary.

## Crate layout

```mermaid
flowchart TD
    CLI["cargo-aprz<br/>thin binary entry point"]
    LIB["cargo-aprz-lib<br/>commands, HTTP client, local aggregation,<br/>metrics, CEL, reports"]
    WIRE["cargo-aprz-protocol<br/>or a lightweight wire module"]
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

`crates/cargo-aprz-lib` owns the command dispatcher, HTTP/2 backend client, dependency-graph traversal, local raw-hosting aggregation, metric extraction, CEL evaluation, and report generation. It does not own local upstream analyzers. In particular, `ra_ap_syntax`, the `rustdoc-types-*` crates, `rustsec`, `mmap-rs`, Git process handling, advisory archive acquisition, and GitHub credential discovery do not ship in the CLI.

`crates/cargo-aprz-backend` is one Linux binary with these subcommands:

| Subcommand | Runtime role |
| --- | --- |
| `serve-api` | Axum origin for the public status-envelope resources and `/healthz`. |
| `run-worker` | Queue consumer for immutable version facts and evolving repository facts. |
| `run-ingest` | Daily crates.io and RustSec catalog generation publisher. |
| `run-refresh-sweep` | Hourly scanner that enqueues due activity-tracked targets. |

The shared wire types live in a small protocol crate when their dependency graph stays independent. If workspace ownership requires the types to remain in `cargo-aprz-lib`, the crate must expose only a narrow wire module and the backend must not depend on CLI-only command, evaluation, or report modules. The protocol crate remains the preferred direction because it gives both frontend and backend an explicit, minimal contract.

## Module ownership

The backend groups code by runtime responsibility:

```text
cargo-aprz-backend
  src/
    main.rs              -> clap dispatcher and role startup
    api/                 -> Axum routes, caching headers, origin composition
    storage/             -> Blob, Table, Queue adapters and key encoding
    ingest/              -> crates.io and RustSec streaming publication
    workers/             -> job dispatch, claims, providers, idempotence
    telemetry/           -> observed and OpenTelemetry setup
    config/              -> validated role settings
```

This boundary keeps role startup and tests close to the behavior they verify. Storage adapters expose domain operations rather than Azure SDK request builders, so API, ingest, and worker code share lifecycle rules without sharing container-wide state.

## Toolchain and dependency constraints

The workspace MSRV is Rust 1.97. The backend pins `ra_ap_syntax` 0.0.349 because later compatible releases require a newer compiler. Toolchain changes therefore remain explicit workspace decisions rather than incidental dependency updates.

The backend uses these dependency roles:

- `fetch` with Tokio and rustls provides direct HTTP transport without OpenSSL development packages or environment proxy discovery.
- `jiff` represents instants and civil dates; conversions at existing Chrono boundaries preserve negative fractional timestamp behavior.
- `offspring` owns Git and `cargo metadata` process trees and cancellation.
- `observed`, `observed_destination`, `azure_resource_detector`, and `opentelemetry-otlp` emit vendor-neutral telemetry.
- Azure SDK crates implement Managed Identity access to Blob, Table, Queue, and Key Vault.
- `tar`, `flate2`, `ra_ap_syntax`, and `cargo_metadata` implement immutable `.crate` analysis.

The backend does not introduce a database client. Its access patterns use point reads, conditional writes, paginated Table scans, and tiny Queue messages, so a database server would add schema and pooling work without simplifying the public resource model.

## Canonical identifiers

One identifier implementation must serve URL routing, deduplication, wire values, and storage key construction.

```text
crate identifier: preserve crate-name case and complete SemVer text, including +build
repository spec: host-aware normalization of (host, owner, repo)

canonical operation:
  "https://github.com/serde-rs/serde.git/tree/main"
       -> RepoSpec { host: "github.com", owner: "serde-rs", repo: "serde" }
```

SemVer identifiers preserve `+build` and case because two textual versions can be semantically distinct storage and URL inputs. Repository normalization strips credentials, query strings, fragments, extra path suffixes, an explicit port, and a terminal `.git`, while applying host-aware rules. The canonicalization function decodes path components safely and keeps encoded separators within a segment from becoming a path boundary.

Tests exercise parsing, serialization, URL construction, and storage-key round trips through the shared contract. The frontend and backend never each implement a near-equivalent canonicalization function.
