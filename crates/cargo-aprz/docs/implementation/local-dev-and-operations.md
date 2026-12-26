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

Because minimal Azurite uses in-memory persistence, every invocation starts with an empty catalog. `Start-DevStack.ps1` checks the active Storage account for `catalog-manifest.json` and runs the initial ingest when that manifest is absent. `-IngestNow` explicitly requests ingest even when the active catalog exists. `-RefreshNow` requests an immediate refresh sweep after startup. The local configuration controls normal daily ingest and refresh timings. The default daily refresh timing is equivalent to `0 3 * * *`.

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
direct URL, optional Front Door URL, OTLP logs endpoint, and Workspace Logs
blade URL to `.aprz-devstack.json`. It also maps the configured `apiListen`
port, which defaults to 8080. The signed-in Entra user receives Blob, Table,
and Queue Data Contributor roles plus `Monitoring Metrics Publisher` on the
DCR. The Storage account rejects shared-key authentication.

`scripts\Start-DevStack.ps1` sees the full-stack configuration, skips Azurite,
and passes `--storage-account <name>` to every backend role so the
`azure_identity` developer-tools credential uses the signed-in developer
identity. It also starts a local OTLP/HTTP collector. A native
`otelcol-contrib` on `PATH` uses `azure_auth.use_default`; otherwise the
`otel/opentelemetry-collector-contrib:0.148.0` Docker fallback receives an
Azure Monitor bearer token minted on the host with Azure CLI. That token
expires in about one hour, so restarting full mode renews it. The script runs
`devtunnel host <tunnel-id>` beside `serve-api` and `run-worker`, monitors
each process, and terminates all of them on exit. Before starting the tunnel,
the script checks Dev Tunnels login and waits for the direct tunnel `/healthz`
endpoint to become reachable.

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
# Log Analytics Logs: https://portal.azure.com/.../logs
cargo aprz crates tokio --backend-url 'https://...devtunnels.ms'
$env:APRZ_BACKEND_URL = 'https://...devtunnels.ms'
```

While full mode runs, the supervisor probes the direct tunnel every minute
only while the local `/healthz` endpoint remains healthy. It restarts an
unexpectedly exited tunnel host, restarts a tunnel after repeated failed
health probes, and uses a bounded backoff of 2, 5, 10, and 30 seconds. A long
supervisor loop gap indicates possible sleep or resume; after the API remains
healthy, the script restarts the tunnel to replace stale transport state.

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
| Telemetry | Structured stdout | Host collector to Azure Monitor DCE/DCR and `OTelLogs` | Shared internal collector Container App to Azure Monitor DCE/DCR and `OTelLogs` |
| Catalog | `tokio`, `arty`, and `serde` by default; configurable or unfiltered | Filtered or full | Scheduled daily ingest |
| GitHub API | Unauthenticated GitHub access or local PEM | Unauthenticated GitHub access or Key Vault PEM | Unauthenticated GitHub access or Key Vault PEM |
| Azure credentials in CI | None | Not used by normal tests | Not used by normal tests |

## Azurite test harness

Each integration-test binary owns at most one shared Azurite process. The
first test that needs Storage starts the process once and stores its endpoint
set in process-wide state. The daemon stays alive for the test binary and is
terminated by the registered process exit cleanup.

Every `Azurite` handle receives a unique valid suffix derived from the process
identity and a test counter. Blob containers, Tables, and Queues use that
suffix, so parallel tests in one binary do not share state. Tests do not own
or stop child processes individually.

When `APRZ_REQUIRE_AZURITE=1`, the harness fails the test immediately if it
cannot install or start Azurite. Without that variable, an unavailable
emulator makes Azurite-dependent tests skip with a diagnostic. Normal tests
receive no Azure deployment credentials; their Azurite requests use SharedKey
authentication.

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
`aprz-pre01` resource group dependencies and the dedicated ACR. The script
then runs `cargo build --release --locked` in WSL2 Ubuntu with a
Linux-filesystem `--target-dir`, stages the binary and matching Cargo
executable, and runs `az acr build` with the thin
`crates/cargo-aprz-backend/Dockerfile`. Use `-BuildMode Docker` to build the
`linux/amd64` image locally, log in to ACR, and push instead.

The Dockerfile uses `ubuntu:24.04`, installs `git`, CA roots, and `tini`, and
runs as the non-root `aprz` user. Its entry point is
`["/usr/bin/tini", "--", "/usr/local/bin/cargo-aprz-backend"]`. The script
resolves the pushed manifest's `@sha256:` digest and passes that immutable
value to Bicep for the compute deployment. It rejects a dirty Git worktree
unless the operator supplies `-AllowDirty`.

Use `-SkipImageBuild` when the selected tag already exists in ACR. Use
`-RunIngestNow` after deployment to start the scheduled ingest Job manually.
`-FilterCrates <prefix>,<prefix>` supplies optional ingest smoke filters; omit
it for the full crates.io catalog. `-Subscription <id>` selects an Azure
subscription before deployment. The script uses `infra/bicep/main.bicep` so it
can also bootstrap environments other than `pre01`;
`infra/bicep/params/pre01.bicepparam` records the standard `pre01` parameters
for parameter-file deployments.

Container Apps creates a new revision for the immutable image digest. During the
short transition, Azure Front Door continues to serve cacheable `200 OK`
responses. Interrupted worker jobs become visible after their queue visibility
timeout expires. `offspring` terminates active child process trees before
replica cleanup.

The environment uses the API Container App and Azure Front Door default DNS
names. Front Door remains public, and the API Container App exposes only its
documented `/v1` resources and `/healthz` endpoint.
