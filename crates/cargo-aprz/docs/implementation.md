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
    AFD -->|cache miss with X-Azure-FDID| API[API Container App]
    API -->|read| BLB[(Blob catalog and artifacts)]
    API -->|claim and activity| TBL[(Table tracking)]
    API -->|enqueue| Q[(jobs-ondemand / jobs-refresh)]
    Q --> WRK[Worker Container App]
    WRK -->|save if still current| BLB
    ING[Scheduled ingest Job] -->|publish catalog| BLB
    REF[Scheduled refresh Job] -->|due target| Q
    WRK --> UP[Upstream APIs and repositories]
    API -->|OTLP/HTTP logs| COL[Shared internal OTel collector]
    WRK -->|OTLP/HTTP logs| COL
    ING -->|OTLP/HTTP logs| COL
    REF -->|OTLP/HTTP logs| COL
    COL --> DCE[Azure Monitor DCE]
    DCE --> DCR[Azure Monitor DCR]
    DCR --> LA[Log Analytics OTelLogs]
    AFD -. FrontDoorAccessLog .-> LA
```

The Origin updates activity and queues work only when needed. Workers run analyses and save results. The daily ingest job publishes a new catalog. The Origin records Claims and activity. Scheduled jobs keep large catalog loads and refresh scans separate from live requests.

## Key implementation decisions

Static `GET` resources win over a batch `POST` or gRPC interface because Front Door can cache each stable URL and because HTTP/2 already multiplexes requests efficiently. JSON keeps the protocol inspectable and supports additive schema evolution; Front Door supplies `br` or `gzip` compression.

Azure Storage fits the access patterns without a database server. Blob Storage holds Catalog Generations that cannot change after publication and independent analysis artifacts. Table Storage holds small, target-keyed operational records. Storage Queues carry tiny, at-least-once jobs. Writes succeed only if the stored value is still the expected value. Idempotent workers repeat work safely where Blob, Table, and Queue operations cannot form one atomic action.

One multi-subcommand `cargo-aprz-backend` binary keeps build, image, deployment, and runtime behavior aligned across all backend roles. Azure Container Apps runs `aprz-<env>-api` and `aprz-<env>-worker`; scheduled Container Apps Jobs run `aprz-<env>-ingest` and `aprz-<env>-refresh`. The app image is immutable by digest. Each Container Apps upgrade selects a new revision for the deployed `sha256` digest.

The deployment builds the locked release binary under WSL2 Ubuntu, using a target directory on the Linux filesystem. A thin `ubuntu:24.04` runtime image installs `tini`, Git, CA roots, and the matching Cargo executable, then starts the backend with `ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/cargo-aprz-backend"]`. The image build runs through ACR or a local Docker build and push. Deployment resolves the ACR manifest and passes its immutable `sha256` digest to `main.bicep`. Image builds reject a dirty worktree unless the operator supplies `-AllowDirty`.

Typed `observed` events use native OTel logs. The four backend roles send OTLP/HTTP to one internal `aprz-<env>-otelcol` Container App, which exports through the Azure Monitor DCE/DCR into `OTelLogs` with dynamic `Attributes`. Azure Front Door diagnostic settings send `FrontDoorAccessLog` records to `AzureDiagnostics`. Bicep deploys an Azure Monitor Workbook and a Log Analytics Query Pack for these two log boundaries.

When `APRZ_AFD_ID` is non-empty, the Origin accepts catalog and worker routes only from requests that carry the matching `X-Azure-FDID`. `/healthz` and `/readyz` remain available without that header so Container Apps and Front Door probes can reach them. The former is the liveness contract; the latter also gates traffic on initial Catalog readiness and Storage reachability.

## Implementation chapters

| Chapter | Scope |
| --- | --- |
| [Workspace and crates](implementation/workspace-and-crates.md) | Crate boundaries, dependency direction, shared identifiers, and toolchain constraints. |
| [Azure topology](implementation/azure-topology.md) | Compute, network, identity, image packaging, and Bicep resources. |
| [Storage and catalog](implementation/storage-and-catalog.md) | Blob Catalog Generations, Table Claims and tracking, Queues, and how the Origin combines responses. |
| [Workers and providers](implementation/workers-and-providers.md) | Ingest, source analysis, repository analysis, subprocess control, and upstream HTTP. |
| [Telemetry](implementation/telemetry.md) | Instrumentation, metric label limits, collector export, dashboards, workbooks, and queries. |
| [Local development and operations](implementation/local-dev-and-operations.md) | Azurite, full mode, WSL2 builds, image deployment, and `pre01`. |
