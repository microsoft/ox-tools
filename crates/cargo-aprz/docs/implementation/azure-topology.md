# Azure topology

## Purpose

The Azure topology separates public reads, long-running analysis, catalog
ingest, and scheduled refresh work. Azure Container Apps runs the always-on
roles and scheduled Jobs, while every workload pulls the same immutable image.

## Resource topology

```mermaid
flowchart TB
    Client[Developer and CI client] -->|HTTPS + X-Azure-FDID on origin hop| AFD[Azure Front Door Standard]
    AFD -->|HTTPS| API[aprz-env-api<br/>Container App]
    API --> Storage[(Azure Storage)]
    Storage -->|queue scale| Worker[aprz-env-worker<br/>Container App]
    Worker --> Upstream[GitHub, Codeberg, crates.io,<br/>docs.rs, Codecov, Git hosts]
    Ingest[aprz-env-ingest<br/>scheduled Job] --> Storage
    Refresh[aprz-env-refresh<br/>scheduled Job] --> Storage
    Ingest --> Upstream
    Images[(Dedicated ACR Basic)] --> API
    Images --> Worker
    Images --> Ingest
    Images --> Refresh
    API --> LA[Log Analytics]
    Worker --> LA
    Ingest --> LA
    Refresh --> LA
    AFD --> LA
```

`main.bicep` names compute resources `aprz-<env>-api`,
`aprz-<env>-worker`, `aprz-<env>-ingest`, and `aprz-<env>-refresh`.
The API uses external Container Apps ingress on port 8080, and the worker has
no ingress. Queue scale rules monitor `jobs-ondemand` and `jobs-refresh`; the
worker scales from zero to ten replicas while reserving execution slots for
on-demand work. Ingest and refresh are ACA scheduled Jobs with separate CPU
and memory allocations.

Azure Front Door Standard ends public HTTPS connections, caches status
envelopes, and forwards to one API origin. Bicep passes the Front Door
identifier into the API as `APRZ_AFD_ID`. When configured, the API requires a
matching `X-Azure-FDID` on every route except `/healthz`. This origin
lock-down prevents callers from using the Container Apps ingress directly
while preserving infrastructure health probes.

## Identity and storage

One user-assigned workload identity serves the API, worker, Jobs, and ACR
pull. The identity receives Blob, Table, and Queue Data Contributor roles and
`AcrPull`. Each workload receives its client ID through `AZURE_CLIENT_ID`.
Application settings and container commands contain no Storage connection
strings, account keys, or registry credentials.

The production Storage account accepts Entra authentication. The backend uses
official `azure_identity` credentials with the same `fetch` transport that
backs provider HTTP. Local Azurite uses the direct REST adapter's Shared Key
authentication instead.

## Container image

`Deploy-FactService.ps1` builds the backend before packaging:

```text
WSL2 Ubuntu
  cargo build --release --locked
    --package cargo-aprz-backend
    --bin cargo-aprz-backend
    --target-dir $HOME/.cache/cargo-aprz-linux-target
        |
        v
thin ubuntu:24.04 runtime
  /usr/local/bin/cargo-aprz-backend
  /usr/local/bin/cargo
  git + CA roots + tini
```

The script stages the Linux binary, matching Cargo executable, and
`crates/cargo-aprz-backend/Dockerfile`. The runtime image contains no Rust
toolchain or repository source. It installs `tini`, Git, and CA roots and runs
as a non-root `aprz` user:

```dockerfile
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/cargo-aprz-backend"]
```

The deployment pushes the image to the dedicated ACR through `az acr build`
by default or through local `docker build` and `docker push` when the
operator selects Docker mode. It reads the resulting ACR manifest digest and
requires a `sha256:` value before passing it to `main.bicep`. Container Apps
therefore deploys an immutable image revision, not a mutable tag.

A normal image build rejects a dirty Git worktree. `-AllowDirty` explicitly
permits a build from uncommitted state, while `-SkipImageBuild` reuses an
existing tag and bypasses the worktree guard.

## Infrastructure and monitoring

`infra/bicep/main.bicep` creates the registry, Storage account, workload
identity, Log Analytics workspace, Container Apps environment, API, worker,
scheduled Jobs, Front Door, and monitoring resources. `deployCompute=false`
supports the registry-only bootstrap pass before an image exists.

Container Apps sends structured stdout to Log Analytics as
`ContainerAppConsoleLogs_CL`. Front Door diagnostic settings send access logs
to `AzureDiagnostics` under the `FrontDoorAccessLog` category. Bicep deploys an
Azure Monitor Workbook through `Microsoft.Insights/workbooks` and reusable
queries through `Microsoft.OperationalInsights/queryPacks`. The deployment
prints portal URLs for both. No OpenTelemetry Collector, Managed Prometheus,
or Grafana resource is deployed.

## Real-Azure validation

The `aprz-validation` resource group uses Entra-only Storage, disables shared
keys, and uses a user-assigned Managed Identity with GitHub OIDC federation for
`main` and pull requests. Tests run only when `ENABLE_AZURE_TESTS=1` and use
unique Blob container, Table, and Queue names.
