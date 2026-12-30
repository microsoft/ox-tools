# Development and deployment

## Overview

Developers can run and test the complete `cargo-aprz` client and Fact Service on
a Windows workstation with WSL2. The minimal local environment needs no cloud
account or cloud resources and supports a fast development loop. Its Azurite
integration tests run in the normal test workflow alongside real-Azure tests
that developers and CI can opt into when the required identity and credentials
are available.

Full local mode connects local Fact Service processes to a developer's
dedicated cloud resources. It supports tests that need real storage,
telemetry, dashboards, or public edge routing. The direct Dev Tunnel URL is
the primary development URL because it starts without CDN propagation delay.
An Azure Front Door URL remains available for optional CDN verification. The
shared `pre01` environment runs the complete service in the cloud. A developer
deploys it manually, without a complex CI/CD system.

## Environment comparison

| Area | Minimal local | Full local | Cloud `pre01` |
| --- | --- | --- | --- |
| Compute | Fact Service processes run on the developer's machine. | Fact Service processes run on the developer's machine. | Azure Container Apps runs the API and Worker; ACA scheduled Jobs run ingest and refresh. |
| Storage | Local storage emulator. | Dedicated per-developer cloud storage. | Shared `pre01` cloud storage. |
| Public edge routing | Direct local HTTP requests. | Public cloud edge routes to the developer's machine through a secure developer tunnel. | Public cloud edge routes to cloud-hosted service roles. |
| Public names | Localhost address. | Direct Dev Tunnel URL, with an optional Front Door URL. | Default cloud DNS names. |
| Telemetry | Structured tracing standard output. | Structured tracing standard output. | Container Apps logs in Log Analytics, Front Door diagnostics, an Azure Monitor Workbook, and a Log Analytics Query Pack. |
| Catalog | Catalog filtered to crate name prefixes `tokio`, `arty`, and `serde`. | The configured development filter or an unfiltered catalog. | Full catalog refreshed daily. |
| GitHub authentication | Unauthenticated access with reactive rate-limit backoff, and optional local GitHub App credentials. | Unauthenticated access with reactive rate-limit backoff, and optional developer GitHub App credentials. | Optional GitHub App credentials from cloud configuration. |
| Required cloud account | No. | Yes, with a dedicated developer resource group. | Yes, with access to the shared environment. |

```mermaid
flowchart LR
    subgraph Minimal["Minimal local"]
        MC[Client] --> MS[Local Fact Service]
        MS --> ME[Storage emulator]
        MS --> MT[Console telemetry]
    end

    subgraph Full["Full local"]
        FC[Client] --> FT[Secure developer tunnel]
        FC -. CDN verification .-> FE[Optional public edge]
        FE --> FT
        FT --> FS[Local Fact Service]
        FS --> FST[Cloud storage]
        FS --> FM[Console telemetry]
    end

    subgraph Pre01["Cloud pre01"]
        PC[Client] --> PE[Public edge cache]
        PE --> PS[Cloud Fact Service]
        PS --> PST[Cloud storage]
        PS --> PM[Log Analytics<br/>Workbook + Query Pack]
    end
```

## Local and cloud behavior

Local and cloud environments run the same Fact Service binary and expose the
same API contract. They use the same storage model, resource states, and Fact
formats. Catalog filtering, telemetry routing, public routing, and GitHub
authentication are environment settings, not application behavior.

Minimal local mode filters the catalog to crate name prefixes `tokio`, `arty`,
and `serde` to keep initial analysis fast and sends telemetry to the console.
It sends client requests directly to local HTTP endpoints. A gitignored local
configuration file, generated on first run, holds the developer's filter and
other local settings. The developer can replace the default prefixes,
override the filter, or select an unfiltered catalog.

The production `cargo-aprz-backend` binary has no configuration file; it
accepts settings only through CLI flags. The local startup script translates
the local configuration file into those flags. If a schema change makes the
local file incompatible, the script instructs the developer to delete it and
run again to generate a current file.

Full local mode uses the same local settings, writes telemetry to standard
output, and routes public requests through a secure developer tunnel.
`pre01` analyzes the full daily catalog and serves public traffic through the
edge cache with default cloud DNS names.

Both local and cloud operation support unauthenticated GitHub access. The
Worker reacts to `X-RateLimit-Remaining`, `X-RateLimit-Reset`, and
`Retry-After` when GitHub reports rate limiting. Developers can opt into GitHub App credentials when
they need higher request limits or tests that require authenticated access.
Cloud credentials remain environment settings; the client never receives
provider credentials.

## Local development workflow

`scripts/Deploy-DevStack.ps1` manages the full local environment. Deploy with
`-StackName <name> -Location <region> -Subscription <id>` and add
`-WithFrontDoor` when Front Door verification is needed; `-NoFrontDoor` keeps
the deployment on the direct Dev Tunnel path. The script provisions or reuses a
persistent anonymous Dev Tunnel and creates `aprz-dev-<name>`. Use
`-Destroy` (also accepted as `-Unapply`) with the same name and subscription to
remove both resources; `-Force` bypasses the confirmation prompt.

After provisioning, the script updates the gitignored repository-root
`.aprz-devstack.json` file with the stack name, Azure Storage account, Dev
Tunnel ID and URL, and optional Front Door URL. Teardown restores that file to
minimal Azurite mode.

`scripts/Start-DevStack.ps1` reads the active mode and settings directly from
the repository-root `.aprz-devstack.json` file. The script uses the configured
storage and routing environment automatically. It checks for the active
catalog manifest and runs an initial ingest when the manifest is absent. It
then follows the daily schedule by default, while the local configuration can
customize its timings.

Developers use `-IngestNow` to request an immediate ingest without waiting
for the schedule and `-RefreshNow` to request an immediate refresh sweep.
`-IngestNow` requests ingest even when a catalog manifest exists.
`-RefreshNow` runs refresh immediately in the configured environment.

Full mode waits for the Direct Dev Tunnel `/healthz` endpoint before normal
operation and supervises the tunnel host for the rest of the process. It
restarts after an unexpected exit, repeated health failures, or a long sleep
or resume gap while the local API remains healthy. Restart uses a bounded
backoff and keeps the local API, Worker, scheduled loops, and tunnel hosted
under one script lifecycle.

In full local mode, the direct Dev Tunnel URL is the primary URL for normal
development. The Azure Front Door URL stays available beside it when a
developer wants to verify CDN behavior. The Front Door origin group contains one Dev Tunnel origin and disables health
probes. A route-level header rule injects
`X-Tunnel-Skip-AntiPhishing-Page: true` for requests that Front Door forwards
to that origin, and the route honors the origin's `Cache-Control` response
header.

## Manual deployment model

A developer deploys `pre01` manually when the environment needs an update. WSL2
Ubuntu runs `cargo build --release --locked` with a Linux-filesystem target
directory so dependencies stay on the host network and Cargo does not write
into the image build. The deployment stages the resulting binary, the
matching Cargo executable, and a thin `ubuntu:24.04` Dockerfile that installs
Git, CA roots, and `tini`.

`ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/cargo-aprz-backend"]`
starts the same backend binary for every role. The script builds and pushes the
image to ACR, reads its immutable `sha256` digest, and passes that digest to
`main.bicep`. Container Apps creates a replacement revision from that digest.
The script rejects a dirty worktree unless the operator supplies
`-AllowDirty`; `-SkipImageBuild` reuses an already published tag.

The cloud topology runs `aprz-<env>-api`, `aprz-<env>-worker`, and scheduled
`aprz-<env>-ingest` and `aprz-<env>-refresh` resources. The API trusts
Front Door origin traffic only when `X-Azure-FDID` matches `APRZ_AFD_ID`;
`/healthz` and `/readyz` are the probe bypasses. Container Apps uses `/readyz`
for startup and readiness and `/healthz` for liveness, while Front Door keeps
the liveness path as its origin health probe. The public edge cache continues
to serve cacheable responses during a short replacement-revision transition.
Interrupted queue work becomes visible again for another Worker.

## Testing and CI boundary

Cloud integration testing is part of local and CI verification at the same
level as the local emulator tests. Each test chooses the narrowest backend
that exercises its contract.

Fast local integration tests use Azurite for Blob, Queue, and Table storage.
They run inside normal `cargo test` and `just anvil-pr-test`, so the standard
test path verifies storage and service behavior without Azure deployment
credentials. Each integration-test binary owns at most one shared Azurite
process. Every test receives unique Blob container, Table, and Queue names, so
parallel tests can share the emulator without sharing state.
`APRZ_REQUIRE_AZURITE=1` makes emulator setup failure fatal; otherwise the
dependent tests report a skip.

Realistic Azure integration tests run against a dedicated `aprz-validation`
Azure resource group. They use Entra ID authentication only and create
isolated resources named from `t<unix-seconds><short-random-value>` for each
test. The test deletes every created resource when it completes.

Developers run the realistic Azure tests with `just aprz-test-azure` and
`ENABLE_AZURE_TESTS=1` and
`APRZ_VALIDATION_STORAGE_ACCOUNT=<account-name>` after authenticating with an
identity that can access `aprz-validation`. CI runs the same tests in a
standalone workflow whose path filters select changes that can affect
`cargo-aprz` cloud integration. The workflow obtains Azure access through
GitHub OIDC and skips fork pull requests because GitHub cannot provide OIDC
tokens to those pull requests. Plain `cargo test` detects that realistic Azure
testing is disabled and self-skips those tests, which keeps fork and offline
test runs green without changes to Anvil-managed files.

Full-mode development verification uses the developer's dedicated resource
group and public routing. A developer also starts `pre01` deployment. Normal
validation does not deploy or mutate `pre01`.

### External provider verification

Third-party providers (crates.io, RustSec, docs.rs, GitHub, Codeberg, public
Git remotes, and Codecov) can change formats or rate limits independently of
repository changes. Verification uses a layered approach to catch both parser
bugs and upstream drift without making pull-request validation flaky:

- **Deterministic offline tests** run on every pull request inside `cargo test`
  and `just anvil-pr-test`. Provider clients run against local mock HTTP
  servers loaded with trimmed real-world response fixtures, and Git inspection
  runs against temporary local bare repositories. These tests verify parsing,
  pagination, decompression, backoff, and error-to-`unavailable` transitions
  with zero network dependency.
- **Live upstream contract smoke tests** run one small read-only request per
  provider against stable public crates and repositories. They self-skip unless
  `ENABLE_UPSTREAM_TESTS=1` is set. Developers run them locally with
  `just aprz-test-upstream` when modifying provider code, and a standalone
  daily scheduled CI workflow runs them to catch upstream format or API drift
  (such as a `rustdoc-types` format bump) within one day. They do not block
  pull requests because external outages and shared CI IP rate limits would
  cause unrelated failures.
- **Runtime observability in `pre01`** uses native `observed` OTel logs
  exported to one shared internal collector and then to the Azure Monitor
  DCE/DCR and `OTelLogs`, alongside Front Door records in
  `AzureDiagnostics` / `FrontDoorAccessLog`. The Bicep-deployed Workbook and
  Query Pack expose provider completion, deferral, poison, and operational
  outcomes, plus the linked service-health and scale-event views. The
  liveness endpoint checks process health and Azure Storage reachability. The
  readiness endpoint additionally requires the initial Catalog load. Neither
  probes third-party providers, so an external provider outage cannot restart
  healthy replicas.

See [Local development and operations](../implementation/local-dev-and-operations.md)
for the concrete scripts, Azurite configuration, Dev Tunnels supervision, and
Bicep modules.
