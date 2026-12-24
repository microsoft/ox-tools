# `cargo-aprz` implementation guide

## Overview

`cargo-aprz` separates shared fact collection from local policy evaluation. The CLI selects public crates.io dependencies, retrieves resources that do not depend on the caller, evaluates the user's policy, and creates reports. The backend collects public facts and builds cacheable JSON responses behind Azure Front Door.

The backend roles treat URLs as stable resource identities. The `serve-api` role combines stored facts into cacheable responses. Azure Front Door can then serve repeated reads, and the role does not need to keep request state.

## Terminology

- **Origin**: the `serve-api` role that combines stored facts when Front Door reaches it.
- **Catalog Generation**: an immutable, validated set of catalog data that the service publishes as one unit.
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
    WRK -->|save if still current| BLB
    ING[Scheduled ingest Job] -->|publish catalog| BLB
    SWP[Scheduled sweep Job] -->|due target| Q
    WRK --> UP[Upstream APIs and repositories]
    API -. OTLP .-> AM[Azure Monitor]
    WRK -. OTLP .-> AM
```

The Origin updates activity and queues work only when needed. Workers run analyses and save results. The daily ingest job publishes a new catalog. The Origin records Claims and activity. Scheduled jobs keep large catalog loads and refresh scans separate from live requests.

## Key implementation decisions

Static `GET` resources win over a batch `POST` or gRPC interface because Front Door can cache each stable URL and because HTTP/2 already multiplexes requests efficiently. JSON keeps the protocol inspectable and supports additive schema evolution; Front Door supplies `br` or `gzip` compression.

Azure Storage fits the access patterns without a database server. Blob Storage holds Catalog Generations that cannot change after publication and independent analysis artifacts. Table Storage holds small, target-keyed operational records. Storage Queues carry tiny, at-least-once jobs. Writes succeed only if the stored value is still the expected value. Idempotent workers repeat work safely where Blob, Table, and Queue operations cannot form one atomic action.

One multi-subcommand `cargo-aprz-backend` binary keeps build, image, deployment, and runtime behavior aligned across all backend roles. App Service runs the always-on `origin` and `worker` roles; scheduled Azure Container Apps Jobs run ingest and refresh sweeps. The release Linux binary is built in WSL2 and copied into a thin image because the deployment network does not permit dependency downloads during `docker build`.

An OpenTelemetry Collector sidecar keeps backend code independent of a telemetry vendor. Rust sends OTLP locally. The collector uses Managed Identity, connects to Azure Monitor, and converts cumulative counters into the format that Application Insights expects. Each backend process avoids custom cloud authentication. The `worker` role also does not pass its secrets to the collector.

## Implementation chapters

| Chapter | Scope |
| --- | --- |
| [Workspace and crates](implementation/workspace-and-crates.md) | Crate boundaries, dependency direction, shared identifiers, and toolchain constraints. |
| [Azure topology](implementation/azure-topology.md) | Compute, network, identity, image packaging, and Bicep resources. |
| [Storage and catalog](implementation/storage-and-catalog.md) | Blob Catalog Generations, Table Claims and tracking, Queues, and how the Origin combines responses. |
| [Workers and providers](implementation/workers-and-providers.md) | Ingest, source analysis, repository analysis, subprocess control, and upstream HTTP. |
| [Telemetry](implementation/telemetry.md) | Instrumentation, metric label limits, collector export, dashboards, workbooks, and queries. |
| [Local development and operations](implementation/local-dev-and-operations.md) | Azurite, full mode, WSL2 builds, image deployment, and `pre01`. |
