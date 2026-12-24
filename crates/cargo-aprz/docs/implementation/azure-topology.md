# Azure topology

## Purpose

The Azure topology separates public reads, long-running analysis, short runs that load a large catalog, and scheduled refresh work. Each service scales to its workload, while all backend roles pull the same container image. Once published, that image cannot change.

## Resource topology

```mermaid
flowchart TB
    Client[Developer and CI client] -->|HTTPS| AFD[Azure Front Door Standard]
    AFD -->|HTTPS requests<br/>service tag plus X-Azure-FDID| API[API App Service for Linux]
    API --> Storage[(Azure Storage)]
    API -->|OTLP localhost:4318| AIC[API OTel sidecar]

    Storage --> Worker[Worker App Service for Linux]
    Worker --> Storage
    Worker --> Upstream[GitHub, Codeberg, crates.io,<br/>docs.rs, Codecov, git hosts]
    Worker -->|optional PEM| KV[Key Vault]
    Worker -->|OTLP localhost:4318| WIC[Worker OTel sidecar]

    Jobs[Scheduled Container Apps Jobs] --> Storage
    Jobs --> Upstream
    Jobs -->|OTLP configured endpoint| JOC[Job OTel collector]
    API ~~~ Worker
    Images[(Dedicated ACR Basic)] --> API
    Images --> Worker
    Images --> Jobs
    AIC --> Monitor[Application Insights<br/>Log Analytics<br/>Managed Prometheus]
    WIC --> Monitor
    JOC --> Monitor
```

Azure Front Door Standard ends public HTTPS connections, caches `200 OK` status envelopes, and applies `br` and `gzip` compression. `frontdoor.bicep` defines the dev full-stack anti-phishing override as a route-level Rule Set. A `Microsoft.Cdn/profiles/ruleSets` resource contains a `rules` entry with an `ModifyRequestHeader` action that sets `X-Tunnel-Skip-AntiPhishing-Page: true` and leaves `conditions` empty. `frontdoor.bicep` attaches that Rule Set to `Microsoft.Cdn/profiles/afdEndpoints/routes` through `properties.ruleSets`. Deployment enables this resource only for dev full-stack; the `pre01` deployment omits it. The API remains anonymous. Callers do not provide Azure or backend credentials.

The API App Service runs the Axum `serve-api` role on its own Linux plan. It enables HTTP/2, exposes `/healthz`, and runs an OTel Collector in a sitecontainer sidecar. Access Restrictions accept only `AzureFrontDoor.Backend` traffic with this environment's `X-Azure-FDID` value. A direct request to the default `azurewebsites.net` name cannot bypass Front Door.

The Worker App Service runs `run-worker` on a separate Linux plan with `Always On = true`, a health endpoint, queue-depth scale-out, and a collector sidecar. Separate plans prevent API traffic and worker CPU or memory demand from competing on the same host. The Worker reserves processing slots for `jobs-ondemand`, so a busy refresh queue cannot block interactive requests. A process that receives `SIGTERM` stops claiming work. It also terminates active child process trees before the App Service shutdown window closes.

Scheduled Azure Container Apps Jobs consume the same image:

| Job | Allocation and schedule | Reason |
| --- | --- | --- |
| `run-ingest` | Daily; 4 vCPU and 8 GiB RAM | Catalog parsing is CPU and memory intensive but brief; isolation avoids starving the API and Worker. |
| `run-refresh-sweep` | Daily at `0 3 * * *`; 0.25 vCPU and 0.5 GiB RAM | The paginated Table scan is small and scales naturally to zero between runs. |

Consumption billing fits the short run times. Separate job identities also make it clear which job loaded the catalog or added queue work.

## Credential-free identity

A Managed Identity gives an Azure resource an identity for authorization without stored credentials. Multiple resources can share a user-assigned identity. A system-assigned identity belongs to one resource.

| Resource and operation | Identity | Azure role |
| --- | --- | --- |
| API reads and writes Azure Storage | API Managed Identity | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Worker reads and writes Azure Storage | Worker Managed Identity | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Ingest and refresh Jobs access Azure Storage | Job Managed Identities | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Worker reads the optional GitHub App key | Worker Managed Identity | Key Vault Secrets User |
| App Service and Jobs pull the backend image | Workload Managed Identities | `AcrPull` |
| Collector exports telemetry | Collector's workload identity | Monitoring Metrics Publisher plus the Azure Monitor ingestion assignment |

App settings do not contain connection strings or personal access tokens. Only the Worker uses a versionless Key Vault reference for GitHub App authentication. The OTel sidecar receives no Worker secret settings.

## Container packaging

```text
WSL2 release build
        |
        v
cargo-aprz-backend Linux ELF
        |
        v
+--------------------------------------+
| thin Ubuntu image                    |
|  tini (PID 1)                        |
|  git + cargo + ca-certificates       |
|  non-root runtime user               |
|  prebuilt cargo-aprz-backend         |
+--------------------------------------+
```

The Dockerfile uses Ubuntu as the base image. It does not download Cargo dependencies or compile code. It copies the host-built Linux executable and installs only runtime packages. An exec-form entry point starts the selected backend subcommand under `tini`. `tini` forwards termination signals and removes finished child processes that `offspring` terminates.

A dedicated ACR Basic stores the image. Deployment tooling saves the image digest, which cannot change, and uses that digest in `main.bicep`. App Service and Container Apps Jobs pull with `AcrPull`. Registry credentials never become application secrets.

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

`main.bicep` creates these modules at resource-group scope. Parameter files select behavior without copying templates. The same templates create `pre01` and a developer resource group for full mode. Every deployment sets `--storage-container` to `aprz`; the single Blob container holds the catalog, generations, and worker artifacts.

The dev full-stack Origin Group at `Microsoft.Cdn/profiles/originGroups` contains one Dev Tunnel origin and omits `healthProbeSettings`. Azure Front Door therefore disables health probing for that group and does not mark a temporarily offline Dev Tunnel degraded. The direct Dev Tunnel URL remains the primary local full-stack endpoint; the Azure Front Door URL remains available for explicit CDN verification.

The Bicep dependency graph passes resource identifiers and identity principal IDs instead of generated secrets. Reviewers can therefore check each application permission next to the workload that uses it.

## Real-Azure validation environment

The `aprz-validation` resource group uses Entra ID authentication for Storage, disables shared Storage keys, and disables soft delete. A user-assigned Managed Identity uses GitHub OIDC federated credentials for `main` and `pull_request`. The repository commits only non-secret identifiers for this environment in a small environment file.

Real-Azure tests run only when `ENABLE_AZURE=1`. Without that variable, they self-skip. When it is set, missing environment configuration fails the test run. Every test creates isolated `aprz-it-<uuid>` Blob container, Table, and Queue names, deletes them on exit, and relies on a cleanup sweep for interrupted runs.

The root `justfile` owns a `just aprz-test-azure` recipe outside the `# >>> anvil-managed` section. A standalone `.github/workflows/aprz-azure-tests.yml` workflow runs it for paths matching `cargo-aprz*`, skips fork pull requests with `head.repo.full_name == github.repository`, requests `id-token: write`, and runs the cleanup sweep through an `if: always()` step. This Azure test setup does not modify Anvil-managed files.
