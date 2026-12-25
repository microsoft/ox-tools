# Azure topology

## Purpose

The Azure topology separates public reads, long-running analysis, short runs that load a large catalog, and scheduled refresh work. Each service scales to its workload, while all backend roles pull the same container image. Once published, that image cannot change.

## Resource topology

```mermaid
flowchart TB
    Client[Developer and CI client] -->|HTTPS| AFD[Azure Front Door Standard]
    AFD -->|HTTPS| API[API Container App]
    API --> Storage[(Azure Storage)]

    Storage -->|queue scale| Worker[Worker Container App]
    Worker --> Storage
    Worker --> Upstream[GitHub, Codeberg, crates.io,<br/>docs.rs, Codecov, git hosts]
    Worker -->|stdout and platform logs| Monitor

    Jobs[Scheduled Container Apps Jobs] --> Storage
    Jobs --> Upstream
    Jobs -->|stdout and platform logs| Monitor
    API ~~~ Worker
    Images[(Dedicated ACR Basic)] --> API
    Images --> Worker
    Images --> Jobs
    API -->|stdout and platform logs| Monitor[Log Analytics]
```

Azure Front Door Standard ends public HTTPS connections, caches `200 OK` status envelopes, and applies `br` and `gzip` compression. `devstack.bicep` defines the dev full-stack anti-phishing override as a route-level Rule Set. A `Microsoft.Cdn/profiles/ruleSets/rules` resource uses the `ModifyRequestHeader` action to set `X-Tunnel-Skip-AntiPhishing-Page: true` with no conditions. `devstack.bicep` attaches that Rule Set to `Microsoft.Cdn/profiles/afdEndpoints/routes` through `properties.ruleSets`. Deployment enables this resource only for dev full-stack; the `pre01` deployment omits it. The API remains anonymous. Callers do not provide Azure or backend credentials.

The API Container App runs the Axum `serve-api` role with external ingress on port 8080. It uses 1 vCPU and 2 GiB RAM so it can build the full catalog index without competing with request serving. A startup probe allows the initial catalog load to complete in the background. The service exposes `/healthz` for startup, liveness, readiness, and Azure Front Door health probes. Container Apps HTTP scaling keeps at least one API replica available and scales out to ten replicas as concurrent requests increase.

The Worker Container App has no ingress. Managed-identity Azure Queue scale rules monitor `jobs-ondemand` and `jobs-refresh`; the worker scales from zero to ten replicas. The Worker reserves processing slots for `jobs-ondemand`, so a busy refresh queue cannot block interactive requests. A process that receives `SIGTERM` stops claiming work and terminates active child process trees before its replica exits.

Scheduled Azure Container Apps Jobs consume the same image:

| Job | Allocation and schedule | Reason |
| --- | --- | --- |
| `run-ingest` | Daily; 2 vCPU and 4 GiB RAM | Streaming Catalog parsing is CPU intensive but memory bounded; isolation avoids starving the API and Worker. |
| `run-refresh-sweep` | Daily at `0 3 * * *`; 0.25 vCPU and 0.5 GiB RAM | The paginated Table scan is small and scales naturally to zero between runs. |

Consumption billing fits the short run times. Separate job identities also make it clear which job loaded the catalog or added queue work.

## Credential-free identity

A Managed Identity gives an Azure resource an identity for authorization without stored credentials. Multiple resources can share a user-assigned identity. A system-assigned identity belongs to one resource.

| Resource and operation | Identity | Azure role |
| --- | --- | --- |
| API reads and writes Azure Storage | Fact Service workload identity | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Worker reads and writes Azure Storage | Fact Service workload identity | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Ingest and refresh Jobs access Azure Storage | Fact Service workload identity | Storage Blob Data Contributor, Storage Table Data Contributor, Storage Queue Data Contributor |
| Apps and Jobs pull the backend image | Fact Service workload identity | `AcrPull` |

The deployment creates one user-assigned workload identity that all Fact Service roles use. Each Container App and Job receives that identity's client ID through `AZURE_CLIENT_ID`, allowing the backend token provider to select it explicitly from the Container Apps and IMDS identity endpoints. Application settings and container commands contain no connection strings or registry credentials.

## Container packaging

```text
Ubuntu 24.04 builder
        |
        v
cargo-aprz-backend Linux ELF
        |
        v
+--------------------------------------+
| thin Ubuntu image                    |
|  git + cargo + ca-certificates       |
|  non-root runtime user               |
|  prebuilt cargo-aprz-backend         |
+--------------------------------------+
```

`crates/cargo-aprz-backend/Dockerfile` uses multi-stage Ubuntu 24.04 builds. The builder installs the pinned Rust 1.99.1 toolchain and creates a locked release build. The runtime stage installs only `ca-certificates` and `git`, then copies the matching `cargo` executable because the code provider runs `cargo metadata --offline --no-deps`. The process runs as the non-root `aprz` user and uses an exec-form entry point to launch the selected backend subcommand. Platform SIGTERM handling remains in the backend process.

A dedicated ACR Basic stores the image. The Container Apps and Jobs pull it with `AcrPull`; registry credentials never become application secrets.

## Infrastructure as code

```text
infra/
  bicep/
    main.bicep
    params/
      pre01.bicepparam
```

`infra/bicep/main.bicep` creates the registry, Storage account, workload identity, Log Analytics workspace, Container Apps environment, API and worker Container Apps, scheduled Jobs, and Azure Front Door. `deployCompute=false` supports a registry-only first pass before the image exists. `infra/bicep/params/pre01.bicepparam` selects the `pre01` environment and its daily schedules. `filterCrates` stays empty for the full catalog; smoke deployments can supply one or more crate-name prefixes. Every workload sets `--storage-container aprz`; the single namespace holds the catalog, generations, and worker artifacts.

The dev full-stack Origin Group at `Microsoft.Cdn/profiles/originGroups` contains one Dev Tunnel origin and omits `healthProbeSettings`. Azure Front Door therefore disables health probing for that group and does not mark a temporarily offline Dev Tunnel degraded. The direct Dev Tunnel URL remains the primary local full-stack endpoint; the Azure Front Door URL remains available for explicit CDN verification.

The Bicep dependency graph passes resource identifiers and identity principal IDs instead of generated secrets. Reviewers can therefore check each application permission next to the workload that uses it.

## Real-Azure validation environment

The `aprz-validation` resource group uses Entra ID authentication for Storage, disables shared Storage keys, and disables soft delete. A user-assigned Managed Identity uses GitHub OIDC federated credentials for `main` and `pull_request`. The repository commits only non-secret identifiers for this environment in a small environment file.

Real-Azure tests run only when `ENABLE_AZURE_TESTS=1`. Without that variable,
they self-skip. When it is set,
`APRZ_VALIDATION_STORAGE_ACCOUNT` must name the validation Storage account or
the test fails. Every run creates isolated
`t<unix-seconds><short-random-value>` Blob container, Table, and Queue names
and deletes them on exit.

The root `justfile` owns a `just aprz-test-azure` recipe outside the
`# >>> anvil-managed` section. A standalone
`.github/workflows/aprz-azure-tests.yml` workflow runs it for paths matching
`cargo-aprz*`, skips fork pull requests with
`head.repo.full_name == github.repository`, and requests `id-token: write`.
This Azure test setup does not modify Anvil-managed files.
