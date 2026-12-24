# Local development and operations

## Purpose

Local development provides a fast loop that does not require Azure and an optional Azure-connected mode. Deployment tooling builds once on the host, packages a thin image, and runs the same Bicep used by the developer and `pre01` environments.

## Minimal mode

Minimal mode runs host-native Azurite, local backend processes, direct CLI requests, and stdout telemetry. `scripts/dev-stack.ps1` selects it by default:

```text
dev-stack.ps1
  |
  +-- Azurite 3.35.0
  |     Blob :10000  Queue :10001  Table :10002
  |     --inMemoryPersistence --skipApiVersionCheck --silent --loose
  |
  +-- run-ingest --filter-crates tokio,serde
  +-- serve-api  -> http://localhost:8080
  +-- run-worker
  +-- periodic run-refresh-sweep
  |
  +-- observed -> structured stdout
```

The script installs or discovers the pinned `azurite@3.35.0` command and starts all Blob, Queue, and Table endpoints. The in-memory persistence option gives each run a clean process-local store. The filtered ingest seeds the `tokio` and `serde` families quickly enough for an ordinary development loop.

The CLI bypasses Front Door with either command-line or environment selection:

```powershell
cargo aprz crates tokio --backend-url http://localhost:8080
$env:APRZ_BACKEND_URL = 'http://localhost:8080'
```

The built-in default points to `pre01`; local development selects its URL explicitly.

## Full mode

Full mode runs local backend processes against a developer's Azure resource group, collector, Front Door, and Dev Tunnels. A developer runs `scripts/Deploy-DevStack.ps1 <name>` once to create `rg-aprz-dev-<name>`. The deployment includes real Azure Storage, Key Vault, Azure Front Door Standard, and Azure Monitor.

`scripts/dev-stack.ps1 --full-stack <name>` then runs the backend locally against that resource group. It starts a local collector that exports OTLP to the group's Azure Monitor resources. It exposes the local API through a persistent anonymous Microsoft Dev Tunnel and configures Front Door to use that tunnel as its origin.

The Dev Tunnel supervisor watches and restarts `devtunnel host` after failure or sleep.

```mermaid
sequenceDiagram
    participant API as Local serve-api
    participant Sup as Dev Tunnel supervisor
    participant Tun as Microsoft Dev Tunnel
    participant AFD as Azure Front Door
    participant CLI as cargo-aprz

    Sup->>Tun: user show / login if required
    Sup->>Tun: host persistent anonymous tunnel
    CLI->>AFD: GET with JSON accept
    AFD->>Tun: X-Tunnel-Skip-AntiPhishing-Page
    Tun->>API: localhost:8080
    API-->>AFD: cacheable 200 OK envelope
    AFD-->>CLI: edge response
```

The supervisor polls every 2 seconds for process exit, authentication-error output, or a wall-clock gap longer than 60 seconds. On any fault it stops the tunnel process, waits 5 seconds, checks login state, and restarts the host. The pause detection recovers from laptop sleep and connection suspension.

Full mode API traffic avoids the Dev Tunnels anti-phishing interstitial through `Accept: application/json`. Front Door also sends `X-Tunnel-Skip-AntiPhishing-Page: true` for the Dev Tunnel origin.

The CLI targets the Front Door endpoint whose origin is the Dev Tunnel:

```powershell
cargo aprz crates tokio --backend-url https://aprz-dev-name.azurefd.net
$env:APRZ_BACKEND_URL = 'https://aprz-dev-name.azurefd.net'
```

## Environment parity

| Area | Minimal mode | Full mode | `pre01` |
| --- | --- | --- | --- |
| Storage | Azurite 3.35.0 | Developer Azure Storage | `pre01` Azure Storage |
| API edge | Direct localhost | AFD through Dev Tunnels | AFD Standard |
| Telemetry | Structured stdout | Local collector to Azure Monitor | App Service collector to Azure Monitor |
| Catalog | `--filter-crates tokio,serde` | Filtered or full | Scheduled daily ingest |
| GitHub API | Unauthenticated GitHub access or local PEM | Unauthenticated GitHub access or Key Vault PEM | Unauthenticated GitHub access or Key Vault PEM |
| Azure credentials in CI | None | Not used by normal tests | Not used by normal tests |

## Azurite test harness

The test recipe that runs `cargo nextest` manages the Azurite process. It reuses a listening instance when one is available. Otherwise, it starts Azurite, checks each TCP endpoint for readiness for 30 seconds, and terminates the process tree it created in a `finally` path. Rust tests never start an Azurite process. They connect to the recipe's endpoints and clean up only the UUID-v4 containers, tables, and queues they create. Concurrent `cargo nextest` processes can therefore share endpoints without sharing state.

CI installs Azurite, starts it, performs the readiness check, and sets `APRZ_REQUIRE_AZURITE=1`. With that variable, storage integration tests fail when Azurite is unavailable instead of silently skipping. CI receives no Azure deployment credentials.

## WSL2 build and `pre01` deployment

The corporate network allows the host Cargo toolchain to fetch dependencies but does not allow those downloads inside `docker build`. `scripts/Deploy-Backend.ps1` therefore builds the native Linux executable through WSL2 and performs no compilation in Docker.

The deployment sequence performs these operations:

1. Build `cargo-aprz-backend` as a Linux release binary in the default WSL2 environment.
2. Build the thin image that contains `tini`, `git`, `cargo`, `ca-certificates`, a non-root user, and the prebuilt executable.
3. Deploy `modules/acr.bicep` first when the dedicated ACR does not yet exist.
4. Run `az acr login`, authenticate with the current Azure CLI session, and push the Git-SHA tag.
5. Resolve the image's `@sha256:...` digest.
6. Run `az deployment group create` for `rg-aprz-pre01`, using `main.bicep`, `pre01.bicepparam`, and the immutable digest.

`pre01` restarts App Service containers directly and has no deployment slots. During the short restart, Azure Front Door continues to serve cached `200 OK` responses. Interrupted worker jobs become visible after their queue visibility timeout expires. `offspring` terminates active child process trees before cleanup.

The environment uses default Azure DNS names. Front Door remains public while origin access stays limited to the `AzureFrontDoor.Backend` service tag and the environment's Front Door identifier.
