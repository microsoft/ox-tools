# Local development and operations

## Purpose

Local development provides a fast loop that does not require Azure and an optional Azure-connected mode. Deployment tooling builds once on the host, packages a thin image, and runs the same Bicep used by the developer and `pre01` environments.

## Minimal mode

Minimal mode runs host-native Azurite, local backend processes, direct CLI requests, and stdout telemetry. `scripts\Start-DevStack.ps1` reads the active mode and stack name from the repository-root gitignored `.aprz-devstack.json` configuration file:

```text
Start-DevStack.ps1
  |
  +-- Azurite 3.35.0
  |     Blob :10000  Queue :10001  Table :10002
  |     --inMemoryPersistence --skipApiVersionCheck --silent --loose
  |
  +-- run-ingest --filter-crates tokio,arty,serde
  +-- serve-api  -> http://localhost:8080
  +-- run-worker
  +-- daily run-refresh-sweep
  |
  +-- observed -> structured stdout
```

The script installs or discovers the pinned `azurite@3.35.0` command and starts all Blob, Queue, and Table endpoints. The in-memory persistence option gives each run a clean process-local store. The filtered ingest seeds the `tokio`, `arty`, and `serde` crate families quickly enough for an ordinary development loop. On first run, `Start-DevStack.ps1` creates schema-versioned JSON at `.aprz-devstack.json` with those filters, schedule timings, storage endpoints, and minimal-mode defaults. The file can override the crate-name prefixes, or disable filtering with an empty array. It also contains the fields that `Deploy-DevStack.ps1` supplies in full mode without introducing a production backend config file.

The production `cargo-aprz-backend` process accepts only `clap` command-line arguments and does not read this configuration file. `Start-DevStack.ps1` translates the local file into explicit CLI flags. If parsing or schema validation fails, the script exits with a clear instruction to delete and regenerate the local configuration file.

Because minimal Azurite uses in-memory persistence, every invocation starts with an empty catalog and runs the initial ingest before serving requests. `-IngestNow` explicitly requests that immediate ingest, and `-RefreshNow` requests an immediate refresh sweep after startup. The local configuration controls normal daily ingest and refresh timings. The default daily refresh timing is equivalent to `0 3 * * *`.

The CLI bypasses Front Door with either command-line or environment selection:

```powershell
cargo aprz crates tokio --backend-url http://localhost:8080
$env:APRZ_BACKEND_URL = 'http://localhost:8080'
```

The built-in default points to `pre01`; local development selects its URL explicitly.

## Full mode

Full mode runs local backend processes against a developer's Entra-only Azure
Storage account and exposes the API through a persistent anonymous Dev Tunnel.
`scripts\Deploy-DevStack.ps1 -StackName <name> -Location <region>
-Subscription <id>` creates the `aprz-dev-<name>` resource group, storage
account, and Dev Tunnel. Add `-WithFrontDoor` to deploy Azure Front Door
Standard; `-NoFrontDoor` explicitly selects the default direct-tunnel-only
deployment.

`Deploy-DevStack.ps1` writes the stack name, Storage account, Dev Tunnel ID,
direct URL, and optional Front Door URL to `.aprz-devstack.json`. It also maps
the configured `apiListen` port, which defaults to 8080. The signed-in Entra
user receives Blob, Table, and Queue Data Contributor roles. The Storage
account rejects shared-key authentication.

`scripts\Start-DevStack.ps1` sees the full-stack configuration, skips Azurite,
and passes `--storage-account <name>` to every backend role so the Azure SDK
uses the signed-in developer identity. It runs `devtunnel host <tunnel-id>`
beside `serve-api` and `run-worker`, monitors each process, and terminates all
of them on exit.

```mermaid
sequenceDiagram
    participant API as Local serve-api
    participant Host as devtunnel host
    participant Tun as Microsoft Dev Tunnel
    participant AFD as Azure Front Door
    participant CLI as cargo-aprz

    Host->>Tun: host persistent anonymous tunnel
    CLI->>Tun: direct GET with JSON accept
    Tun->>API: localhost:8080
    API-->>Tun: cacheable 200 OK envelope
    Tun-->>CLI: direct response
    CLI->>AFD: optional CDN verification GET
    AFD->>Tun: X-Tunnel-Skip-AntiPhishing-Page
    Tun->>API: localhost:8080
    API-->>AFD: cacheable 200 OK envelope
    AFD-->>CLI: edge response
```

Full mode API traffic avoids the Dev Tunnels anti-phishing interstitial through `Accept: application/json`. For optional CDN verification, `devstack.bicep` deploys a dev-only route-level `Microsoft.Cdn/profiles/ruleSets` resource. Its rule uses the `ModifyRequestHeader` action, sets `X-Tunnel-Skip-AntiPhishing-Page: true`, and has empty `conditions`. The `Microsoft.Cdn/profiles/afdEndpoints/routes` resource attaches it through `properties.ruleSets` and does not override a `Cache-Control` response header from the origin. The dev full-stack `Microsoft.Cdn/profiles/originGroups` resource contains one Dev Tunnel origin and omits `healthProbeSettings`, so AFD does not mark an offline tunnel degraded.

The direct Dev Tunnel URL is the primary local full-stack endpoint. It starts immediately and does not depend on Azure Front Door control-plane propagation. Startup prints that URL first and prints the Azure Front Door URL beside it as the optional CDN-verification path:

```powershell
Start-DevStack.ps1
# Local URL: http://127.0.0.1:8080
# Direct Dev Tunnel URL: https://...devtunnels.ms
# Azure Front Door URL: https://...azurefd.net
cargo aprz crates tokio --backend-url 'https://...devtunnels.ms'
$env:APRZ_BACKEND_URL = 'https://...devtunnels.ms'
```

To remove a deployed stack, run `Deploy-DevStack.ps1 -Destroy -StackName <name>
-Subscription <id>` or use the `-Unapply` alias. The command confirms the
deletion unless `-Force` is present, deletes the configured Dev Tunnel, deletes
the resource group, and resets `.aprz-devstack.json` to the minimal Azurite
defaults.

## Environment parity

| Area | Minimal mode | Full mode | `pre01` |
| --- | --- | --- | --- |
| Storage | Azurite 3.35.0 | Developer Azure Storage | `pre01` Azure Storage |
| API edge | Direct localhost | Direct Dev Tunnel; optional AFD verification | AFD Standard |
| Telemetry | Structured stdout | Structured stdout | Container Apps logs in Log Analytics |
| Catalog | `tokio`, `arty`, and `serde` by default; configurable or unfiltered | Filtered or full | Scheduled daily ingest |
| GitHub API | Unauthenticated GitHub access or local PEM | Unauthenticated GitHub access or Key Vault PEM | Unauthenticated GitHub access or Key Vault PEM |
| Azure credentials in CI | None | Not used by normal tests | Not used by normal tests |

## Azurite test harness

The test recipe that runs normal `cargo test` and `just anvil-pr-test` manages the Azurite process without editing any Anvil-owned file. It reuses a listening instance when one is available. Otherwise, it starts Azurite, checks each TCP endpoint for readiness for 30 seconds, and terminates the process tree it created in a `finally` path. Rust tests never start an Azurite process. They connect to the recipe's endpoints and clean up only the UUID-v4 containers, tables, and queues they create. Concurrent test processes can therefore share endpoints without sharing state.

CI installs Azurite, starts it, performs the readiness check, and sets `APRZ_REQUIRE_AZURITE=1`. With that variable, storage integration tests fail when Azurite is unavailable instead of silently skipping. Normal `cargo test` and `just anvil-pr-test` receive no Azure deployment credentials.

## Real-Azure test harness

The `aprz-validation` resource group uses Entra ID only, has shared Storage keys disabled, and keeps soft delete off. A user-assigned Managed Identity has GitHub OIDC federated credentials for `main` and `pull_request`. A small committed environment file contains only non-secret identifiers.

Real-Azure tests self-skip unless `ENABLE_AZURE_TESTS=1`. When the variable is
set, `APRZ_VALIDATION_STORAGE_ACCOUNT` must name the validation Storage account
or the test fails with an actionable error. Each run uses an isolated
`t<unix-seconds><short-random-value>` suffix in its Blob container, Table, and
Queue names and deletes all resources on exit. The validation account's Blob
lifecycle policy deletes old data left by interrupted runs.

The root `justfile` defines `just aprz-test-azure` outside the
`# >>> anvil-managed` block. The standalone
`.github/workflows/aprz-azure-tests.yml` workflow uses path filters for
`cargo-aprz*`, skips fork pull requests through
`head.repo.full_name == github.repository`, requests `id-token: write`, and
passes the validation Storage account through
`APRZ_VALIDATION_STORAGE_ACCOUNT`. This setup leaves every Anvil-managed file
unchanged.

## External provider test harness

Provider parsers and HTTP clients use local mock HTTP servers with trimmed real-world fixtures (crates.io CSVs, RustSec advisories, docs.rs rustdoc JSON, GitHub and Codeberg pagination and rate-limit headers, and Codecov JSON) plus temporary local bare Git repositories for blobless clone and `.github/workflows` inspection. These offline tests run on every `cargo test` and `just anvil-pr-test`.

Live upstream contract smoke tests self-skip unless `ENABLE_UPSTREAM_TESTS=1`. Each test performs one small read-only request against a stable public crate or repository (for example `serde` and a small Codeberg-hosted crate), covering `.crate` tarball analysis, docs.rs rustdoc JSON parsing, RustSec advisory ingestion, blobless Git cloning, one page of GitHub issues and pull requests, Codeberg issues and pull requests, Codecov coverage lookup, and streaming CSV header validation on `db-dump.tar.gz`.

The root `justfile` defines `just aprz-test-upstream` outside the `# >>> anvil-managed` block for local runs when changing provider code. A standalone daily scheduled workflow (`.github/workflows/aprz-upstream-smoke.yml`) runs `just aprz-test-upstream` once per day without gating pull requests or editing Anvil-managed files. Runtime health endpoints remain strictly internal (process and Azure Storage only), while dashboards monitor per-provider `ready` versus `unavailable` rates in `pre01`.

## `pre01` deployment

`scripts/Deploy-FactService.ps1` performs the production and pre-production
deployment. It requires an environment suffix, Azure region, and immutable image
tag:

```powershell
.\scripts\Deploy-FactService.ps1 `
    -Environment pre01 `
    -Location westus2 `
    -ImageTag 20261225.1
```

The default `Acr` build mode needs no local Docker daemon. It first deploys
`infra/bicep/main.bicep` with `deployCompute=false`, which creates the
`aprz-pre01` resource group dependencies and the dedicated ACR. It then runs
`az acr build` for
`crates/cargo-aprz-backend/Dockerfile` and deploys the API, worker, Jobs, and
Front Door with `deployCompute=true`. The Dockerfile uses a multi-stage Ubuntu
24.04 build, creates a locked release binary, copies that toolchain's `cargo`
executable, and runs as the non-root `aprz` user. Use `-BuildMode Docker` to
build the `linux/amd64` image locally, log in to ACR, and push instead.

Use `-SkipImageBuild` when the selected tag already exists in ACR. Use
`-RunIngestNow` after deployment to start the scheduled ingest Job manually.
`-FilterCrates <prefix>,<prefix>` supplies optional ingest smoke filters; omit
it for the full crates.io catalog. `-Subscription <id>` selects an Azure
subscription before deployment. The script uses `infra/bicep/main.bicep` so it
can also bootstrap environments other than `pre01`;
`infra/bicep/params/pre01.bicepparam` records the standard `pre01` parameters
for parameter-file deployments.

Container Apps creates a new revision for the immutable image tag. During the
short transition, Azure Front Door continues to serve cacheable `200 OK`
responses. Interrupted worker jobs become visible after their queue visibility
timeout expires. `offspring` terminates active child process trees before
replica cleanup.

The environment uses the API Container App and Azure Front Door default DNS
names. Front Door remains public, and the API Container App exposes only its
documented `/v1` resources and `/healthz` endpoint.
