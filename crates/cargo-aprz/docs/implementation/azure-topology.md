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
    API -->|OTLP/HTTP internal ingress| Collector[aprz-env-otelcol<br/>shared internal Container App]
    Worker -->|OTLP/HTTP internal ingress| Collector
    Ingest -->|OTLP/HTTP internal ingress| Collector
    Refresh -->|OTLP/HTTP internal ingress| Collector
    Collector --> DCE[Azure Monitor DCE]
    DCE --> DCR[DCR<br/>Microsoft-OTel-Logs]
    DCR --> LA[Log Analytics<br/>OTelLogs]
    Images[(Dedicated ACR Basic)] --> API
    Images --> Worker
    Images --> Ingest
    Images --> Refresh
    Images --> Collector
    AFD --> LA
```

`main.bicep` names compute resources `aprz-<env>-api`,
`aprz-<env>-worker`, `aprz-<env>-ingest`, `aprz-<env>-refresh`, and
`aprz-<env>-otelcol`. The API uses external Container Apps ingress on port
8080. The collector uses internal ingress only; Worker, ingest, and refresh
have no public origin. The Worker reserves queue execution slots for on-demand
work.

The Container Apps scale contract is:

| App | Minimum replicas | Maximum replicas | Scale rule | Polling | Cool-down |
| --- | ---: | ---: | --- | ---: | ---: |
| `aprz-<env>-api` | 1 | 6 | HTTP target of 40 concurrent requests | 15 s | 300 s |
| `aprz-<env>-worker` | 0 | 8 | Azure Queue target depth 2 for `jobs-ondemand`; target depth 8 for `jobs-refresh` | 15 s | 300 s |

The Worker sets `terminationGracePeriodSeconds: 300`, allowing a running job
to finish or release its queue-visible work during a scale-in. Ingest and
refresh are ACA scheduled Jobs with separate CPU and memory allocations.

Azure Front Door Standard ends public HTTPS connections, caches status
envelopes, and forwards to one API origin. Bicep passes the Front Door
identifier into the API as `APRZ_AFD_ID`. When configured, the API requires a
matching `X-Azure-FDID` on every route except `/healthz` and `/readyz`. This
origin lock-down prevents callers from using the Container Apps ingress
directly while preserving infrastructure health probes.

The API Container App uses `/readyz` for startup and readiness. Its startup
budget covers initial catalog loading, while readiness changes fail closed
after the process becomes initialized if Storage is unreachable. It uses
`/healthz` for liveness so a Catalog initialization retry does not restart an
otherwise healthy process. Front Door continues to probe `/healthz`; readiness
is an origin-local traffic gate rather than an edge-origin contract change.

## Identity and storage

One user-assigned workload identity serves the API, Worker, scheduled Jobs,
collector, and ACR pull. It receives Blob, Table, and Queue Data Contributor
roles and `AcrPull`. The collector's identity also receives **Monitoring
Metrics Publisher** on the DCR so the `azure_auth` collector extension can
acquire a `https://monitor.azure.com/.default` token. Each workload receives
its client ID through `AZURE_CLIENT_ID`. Application settings and container
commands contain no Storage connection strings, account keys, registry
credentials, or Azure Monitor ingestion keys.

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
identity, Log Analytics workspace, DCE, DCR, Container Apps environment, API,
Worker, shared collector, scheduled Jobs, Front Door, and monitoring
resources. `deployCompute=false` supports the registry-only bootstrap pass
before an image exists.

The shared collector receives native OTel logs and exports through the DCR
stream `Microsoft-OTel-Logs`; Log Analytics exposes them as `OTelLogs` with
event dimensions in dynamic `Attributes`. It enriches the stream with resource
attributes so `service.name`, service version, and deployment environment can
be queried alongside event fields. Front Door diagnostic settings send access
logs to `AzureDiagnostics` under the `FrontDoorAccessLog` category.

Bicep deploys an Azure Monitor Workbook through `Microsoft.Insights/workbooks`
and reusable queries through
`Microsoft.OperationalInsights/queryPacks`. The Workbook contains **Scale
Events** and **3rd-Party Service Health** sections in addition to API, Worker,
queue, and scheduled-job views. Deployment outputs portal URLs for the
Workbook, Query Pack, and the Workspace **Logs** blade. The KQL and acceptance
criteria for checking scale and provider aggressiveness are in
[Telemetry](telemetry.md#aggressiveness-validation).

## Real-Azure validation

The `aprz-validation` resource group uses Entra-only Storage, disables shared
keys, and uses a user-assigned Managed Identity with GitHub OIDC federation for
`main` and pull requests. Tests run only when `ENABLE_AZURE_TESTS=1` and use
unique Blob container, Table, and Queue names.
