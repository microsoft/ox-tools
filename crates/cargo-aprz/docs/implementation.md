# `cargo-aprz` implementation guide

## Overview

`cargo-aprz` splits shared fact collection from local policy evaluation. The CLI selects public crates.io dependencies, retrieves caller-independent resources, evaluates the user's policy, and renders reports. The backend collects public facts and materializes cacheable JSON resources behind Azure Front Door.

The backend roles treat URLs as stable resource identities. The `serve-api` role composes stored facts as cacheable resources, which lets Azure Front Door absorb repeated reads and keeps the role stateless.

## Terminology

- **Origin**: the `serve-api` role that composes stored facts when Front Door reaches it.
- **Catalog Generation**: an immutable, validated set of catalog data published as one unit.
- **Claim**: an expiring Table record that coordinates requests for one pending job.

## Architecture flow

```mermaid
flowchart LR
    CLI[cargo-aprz CLI] -->|HTTP/2 GET| AFD[Azure Front Door]
    AFD -->|cache miss| API[API App Service]
    API -->|read| BLB[(Blob catalog and artifacts)]
    API -->|claim and activity| TBL[(Table tracking)]
    API -->|enqueue| Q[(jobs-ondemand / jobs-refresh)]
    Q --> WRK[Worker App Service]
    WRK -->|conditional upsert| BLB
    ING[Scheduled ingest Job] -->|catalog publication| BLB
    SWP[Scheduled sweep Job] -->|due target| Q
    WRK --> UP[Upstream APIs and repositories]
    API -. OTLP .-> AM[Azure Monitor]
    WRK -. OTLP .-> AM
```

The origin updates activity and queues work only when needed. Workers own analysis and artifact publication; daily ingest owns catalog publication; the origin records claims and activity. Scheduled jobs isolate catalog ingest bursts and refresh scanning from the live request path.

## Key implementation decisions

Static `GET` resources win over a batch `POST` or gRPC interface because Front Door can cache each stable URL and because HTTP/2 already multiplexes requests efficiently. JSON keeps the protocol inspectable and supports additive schema evolution; Front Door supplies `br` or `gzip` compression.

Azure Storage fits the access patterns without a database server. Blob Storage holds immutable catalog generations and independent analysis artifacts. Table Storage holds small, target-keyed operational records. Storage Queues carry tiny, at-least-once jobs. Conditional writes and idempotent workers provide correctness at the service boundaries where Blob, Table, and Queue operations are not atomic together.

One multi-subcommand `cargo-aprz-backend` binary keeps build, image, deployment, and runtime behavior aligned across all backend roles. App Service runs the always-on `origin` and `worker` roles; scheduled Azure Container Apps Jobs run ingest and refresh sweeps. The release Linux binary is built in WSL2 and copied into a thin image because the deployment network does not permit dependency downloads during `docker build`.

An OpenTelemetry Collector sidecar keeps backend code vendor-neutral. Rust emits OTLP locally, while the collector handles Managed Identity, Azure Monitor endpoints, and temporality conversion. This avoids custom cloud authentication in each process and prevents `worker` secrets from reaching the collector.

## Implementation chapters

| Chapter | Scope |
| --- | --- |
| [Workspace and crates](implementation/workspace-and-crates.md) | Crate boundaries, dependency direction, shared identifiers, and toolchain constraints. |
| [Azure topology](implementation/azure-topology.md) | Compute, network, identity, image packaging, and Bicep resources. |
| [Storage and catalog](implementation/storage-and-catalog.md) | Blob generations, Table claims and tracking, Queues, and origin composition. |
| [Workers and providers](implementation/workers-and-providers.md) | Ingest, source analysis, repository analysis, subprocess control, and upstream HTTP. |
| [Telemetry](implementation/telemetry.md) | Instrumentation, cardinality boundaries, collector export, dashboards, workbooks, and queries. |
| [Local development and operations](implementation/local-dev-and-operations.md) | Azurite, full mode, WSL2 builds, image deployment, and `pre01`. |
