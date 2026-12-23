# Azure topology

## Purpose

The Azure topology separates public reads, long-running analysis, catalog ingest bursts, and scheduled refresh work. Each service scales according to its actual workload while all backend roles pull the same immutable container image.

## Terminology

- **Origin Lock-Down**: the API App Service access rule that accepts requests only from its Front Door instance.
- **Sitecontainer Sidecar**: a companion container in an App Service Linux Web App, sharing the app network and configured through `sitecontainers`.
- **Consumption Free Grant**: Azure Container Apps Job usage that can run within the subscription's free allocation.
- **Managed Identity**: a Microsoft cloud identity assigned to an Azure resource; a user-assigned identity can be shared, while a system-assigned identity belongs to one resource.

## Resource topology

```mermaid
flowchart TB
    Client[Developer and CI client] -->|HTTPS| AFD[Azure Front Door Standard]
    AFD -->|200 OK origin traffic<br/>service tag plus X-Azure-FDID| API[API App Service for Linux]
    API --> Storage[(Azure Storage)]
    API -->|OTLP localhost:4318| AIC[API OTel sidecar]

    Storage --> Worker[Worker App Service for Linux]
    Worker --> Storage
    Worker --> Upstream[GitHub, Codeberg, crates.io,<br/>docs.rs, Codecov, git hosts]
    Worker -->|optional PEM| KV[Key Vault]
    Worker -->|OTLP localhost:4318| WIC[Worker OTel sidecar]

    Jobs[Scheduled Container Apps Jobs] --> Storage
    Jobs --> Upstream
    API ~~~ Worker
    Images[(Dedicated ACR Basic)] --> API
    Images --> Worker
    Images --> Jobs
    AIC --> Monitor[Application Insights<br/>Log Analytics<br/>Managed Prometheus]
    WIC --> Monitor
    Jobs --> Monitor
```

Azure Front Door Standard terminates public HTTPS, caches `200 OK` status envelopes, and applies `br` and `gzip` compression. In full local mode, a rules operation attaches `X-Tunnel-Skip-AntiPhishing-Page` when the origin is Microsoft Dev Tunnels. The API remains anonymous; callers do not supply Azure or backend credentials.

The API App Service runs the Axum `serve-api` role on its own Linux plan with HTTP/2 enabled, `/healthz`, and an OTel Collector in its sidecar container. Access Restrictions accept only `AzureFrontDoor.Backend` traffic whose `X-Azure-FDID` matches this environment. Direct access to the default `azurewebsites.net` name therefore does not bypass Front Door.

The Worker App Service runs `run-worker` on a separate Linux plan with `Always On = true`, a health endpoint, queue-depth scale-out, and a collector sidecar. The separate plans prevent API traffic and worker CPU or memory demand from competing at the host level. The Worker reserves concurrency for `jobs-ondemand`, so a busy refresh queue cannot starve interactive requests. A process receiving `SIGTERM` stops claiming work and terminates active child process trees before the App Service shutdown window closes.

Scheduled Azure Container Apps Jobs consume the same image:

| Job | Allocation and schedule | Reason |
| --- | --- | --- |
| `run-ingest` | Daily; 4 vCPU and 8 GiB RAM | Catalog parsing is CPU and memory intensive but brief; isolation avoids starving the API and Worker. |
| `run-refresh-sweep` | Hourly; 0.25 vCPU and 0.5 GiB RAM | The paginated Table scan is small and scales naturally to zero between runs. |

Consumption billing fits the short execution periods, and separate job identities produce clear ownership of ingest and queue activity.

## Credential-free identity

| Resource and operation | Identity | Azure role |
| --- | --- | --- |
| API reads and writes Azure Storage | API Managed Identity | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Worker reads and writes Azure Storage | Worker Managed Identity | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Ingest and refresh Jobs access Azure Storage | Job Managed Identities | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Worker reads the optional GitHub App key | Worker Managed Identity | Key Vault Secrets User |
| App Service and Jobs pull the backend image | Workload Managed Identities | `AcrPull` |
| Collector exports telemetry | Collector's workload identity | Monitoring Metrics Publisher plus the Azure Monitor ingestion assignment |

Connection strings and personal access tokens do not appear in app settings. GitHub App authentication uses a versionless Key Vault reference only in the Worker. The OTel sidecar receives no Worker secret settings.

## Container packaging

```text
WSL2 release build
        |
        v
cargo-aprz-backend Linux ELF
        |
        v
+--------------------------------------+
| thin Debian slim / Ubuntu image      |
|  tini (PID 1)                        |
|  git + cargo + ca-certificates       |
|  non-root runtime user               |
|  prebuilt cargo-aprz-backend         |
+--------------------------------------+
```

The Dockerfile performs no Cargo dependency download and no compilation. It copies the host-built Linux executable and installs only runtime packages. An exec-form entry point starts the selected backend subcommand under `tini`; `tini` forwards termination signals and reaps child processes that `offspring` terminates.

A dedicated ACR Basic stores the image. When the registry does not yet exist, `Deploy-Backend.ps1` deploys `modules/acr.bicep` first. It then pushes the image with a Git-SHA tag, resolves the immutable digest, and deploys the full `main.bicep` with that digest. App Service and Container Apps Jobs pull with `AcrPull`; registry credentials are never application secrets.

The API and Worker launch a stock `otel/opentelemetry-collector-contrib` image at version 0.148.0 or later through `sitecontainers`. The container starts with `--config=env:OTEL_CONFIG`, so the backend image does not embed collector configuration or a forked collector binary.

## Infrastructure as code

```text
infra/
  main.bicep
  modules/
    acr.bicep
    storage.bicep
    keyvault.bicep
    monitoring.bicep
    app-service.bicep
    jobs.bicep
    frontdoor.bicep
  dashboards/
    aprz-overview.json
    aprz-workbook.json
  params/
    pre01.bicepparam
    dev-full.bicepparam
```

`main.bicep` deploys these modules at resource-group scope. Parameter files select behavior without duplicating templates. The same templates produce `pre01` and a developer full-stack resource group; the latter substitutes the Dev Tunnel endpoint as the Front Door origin.

The Bicep dependency graph deliberately passes resource identifiers and identity principal IDs rather than generated secrets. This makes every application permission reviewable beside the workload that uses it.
