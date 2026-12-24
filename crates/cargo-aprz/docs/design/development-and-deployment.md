# Development and deployment

## Overview

Developers can run and test the complete `cargo-aprz` client and Fact Service on
a Windows workstation with WSL2. The minimal local environment needs no cloud
account or cloud resources and supports a fast development loop.

Full local mode connects local Fact Service processes to a developer's cloud
resources. This mode supports tests that need real storage, telemetry,
dashboards, or public edge routing. The shared `pre01` environment runs the
complete service in the cloud. A developer deploys it manually, without a
complex CI/CD system.

## Environment comparison

| Area | Minimal local | Full local | Cloud `pre01` |
| --- | --- | --- | --- |
| Compute | Fact Service processes run on the developer's machine. | Fact Service processes run on the developer's machine. | All Fact Service roles run in the cloud. |
| Storage | Local storage emulator. | Dedicated per-developer cloud storage. | Shared `pre01` cloud storage. |
| Public edge routing | Direct local HTTP requests. | Public cloud edge routes to the developer's machine through a secure developer tunnel. | Public cloud edge routes to cloud-hosted service roles. |
| Public names | Localhost address. | Per-developer cloud edge name. | Default cloud DNS names. |
| Telemetry | Console and standard output. | Cloud telemetry ingestion and per-developer dashboards. | Cloud telemetry ingestion and full shared dashboards. |
| Catalog | Small filtered catalog, such as the `tokio` and `serde` crate families. | Filtered catalog for development, with the option to run a larger catalog. | Full catalog refreshed daily. |
| GitHub authentication | Gentle unauthenticated access, with optional local GitHub App credentials. | Gentle unauthenticated access, with optional developer GitHub App credentials. | Optional GitHub App credentials from cloud configuration. |
| Required cloud account | No. | Yes, with a dedicated developer resource group. | Yes, with access to the shared environment. |

```mermaid
flowchart LR
    subgraph Minimal["Minimal local"]
        MC[Client] --> MS[Local Fact Service]
        MS --> ME[Storage emulator]
        MS --> MT[Console telemetry]
    end

    subgraph Full["Full local"]
        FC[Client] --> FE[Public edge]
        FE --> FT[Secure developer tunnel]
        FT --> FS[Local Fact Service]
        FS --> FST[Cloud storage]
        FS --> FM[Cloud telemetry]
    end

    subgraph Pre01["Cloud pre01"]
        PC[Client] --> PE[Public edge cache]
        PE --> PS[Cloud Fact Service]
        PS --> PST[Cloud storage]
        PS --> PM[Cloud telemetry]
    end
```

## Local and cloud behavior

Local and cloud environments run the same Fact Service binary and expose the
same API contract. They use the same storage model, resource states, and Fact
formats. Catalog filtering, telemetry routing, public routing, and GitHub
authentication are environment settings, not application behavior.

Minimal local mode filters the catalog to keep initial analysis fast and sends
telemetry to the console. It sends client requests directly to local HTTP
endpoints. Full local mode can use the same filters while writing telemetry to
cloud ingestion and routing public requests through the edge and a secure
developer tunnel. `pre01` analyzes the full daily catalog and serves public
traffic through the edge cache with default cloud DNS names.

Both local and cloud operation support gentle, unauthenticated GitHub access
subject to rate limits. Developers can opt into GitHub App credentials when
they need higher request limits or tests that require authenticated access.
Cloud credentials remain environment settings; the client never receives
provider credentials.

## Manual deployment model

A developer deploys `pre01` manually when the environment needs an update. The
workflow compiles the Linux Fact Service binary on the host workstation through
WSL2, where the corporate network permits dependency downloads. The compiled
binary then goes into a single container image that can run each service role.

The developer packages that image, applies the environment's declarative
infrastructure, and points the service roles at the immutable image. Deployment
allows brief downtime while containers restart. This keeps the operational
model simple. During the restart, the public edge cache continues to serve
cacheable responses and protects callers from short Origin interruptions.
Background work returns to the queue after an interruption. The service
processes that work when the replacement roles become available.

## Testing and CI boundary

Automated unit and integration tests use minimal local mode in developer
workstations and CI. They connect to the local storage emulator and require no
cloud deployment credentials. This boundary lets the repository verify the
client, service API, storage behavior, and application roles with the same
binary and data model used by full local mode and `pre01`.

A developer starts full-mode verification because it uses a dedicated cloud
resource group and public routing. A developer also starts `pre01` deployment.
CI does not create or deploy cloud environments.

See [Local development and operations](../implementation/local-dev-and-operations.md)
for the concrete scripts, Azurite configuration, Dev Tunnels supervision, and
Bicep modules.
