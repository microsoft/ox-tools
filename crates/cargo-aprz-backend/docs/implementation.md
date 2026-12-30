# cargo-aprz backend implementation

## Shared Storage identity

`FactStore` owns the resource names for one service namespace. Queue consumers, queue producers, and poison handling read those names from the store instead of reconstructing production defaults. This keeps production behavior stable while allowing isolated tests to share one Storage emulator.

## Credential initialization

`EntraTokenProvider` initializes one Azure Identity credential and caches the acquired `AccessToken` inside a `Mutex<TokenState>`, refreshing it when within five minutes of expiry. A configured App Service or container-app identity endpoint is authoritative: authentication failure in that mode returns an error instead of falling through to local tooling. Otherwise, the provider tries managed identity and then developer tools.

The provider supplies a `fetch_azure::HttpClient` transport built from the same Tokio-enabled `fetch::HttpClient` used by the backend, including HTTP allowance for local identity endpoints and tests.

## Origin middleware

Origin state carries the normalized Front Door identifier and an atomic readiness flag. Axum middleware checks the header before route handling while remaining inside request logging, so rejected requests produce normal request telemetry. `/healthz` and `/readyz` bypass only the Front Door check; their handlers still perform their health operations.

The readiness flag starts false for the lazy API startup path. Initial catalog publication writes the flag with Release ordering after the Storage schema and cached index are ready. `/readyz` loads with Acquire ordering so a successful readiness response cannot observe pre-initialization Catalog state. It then verifies current Storage reachability. `/healthz` checks Storage without waiting for Catalog initialization, allowing the process to remain alive while initialization retries.

Worker-backed `pending` responses use `ClaimEntity.created_at` to calculate
`retry_after_seconds = clamp(30, 600, now - created_at)`. A missing or
a legacy timestamp that is not positive uses 30 seconds. This payload hint changes with
Claim age, while `Cache-Control` remains exactly `public, max-age=30`.

## Native telemetry

The backend uses typed `observed` events and native OTel logs rather than
formatting application events into platform stdout text. Each process has a
stable service name and resource attributes for version and deployment
environment. Zero-PII event fields contain operational IDs, canonical public
package/repository values, status, duration, outcome, and rate-limit
diagnostics, but no caller identity, credentials, request body, raw source, or
private workspace value.

When an OTLP endpoint is configured, production sends batched OTLP/HTTP logs
to the shared internal `aprz-<env>-otelcol` Container App. The collector
exports through the Azure Monitor DCE/DCR stream `Microsoft-OTel-Logs`, which
lands in `OTelLogs`; event dimensions remain under dynamic `Attributes`.
Without a valid OTLP destination, structured stdout logging remains available.
The collector identity has `Monitoring Metrics Publisher` on the DCR.

Full local development starts the same OTLP path through a native
`otelcol-contrib` on `PATH`, using `azure_auth.use_default`. When that binary
is unavailable, `Start-DevStack.ps1` runs the pinned collector image with an
Azure Monitor bearer token minted on the host by Azure CLI; that token expires
in about one hour and restarting the stack mints a replacement.

## Upstream admission and retry state

`UpstreamRateController` uniformly governs `github`, `codeberg`, `codecov`,
`docs_rs`, `crates_io`, `rustsec`, and `git`. The exact policies are:

| Service | Concurrency | Spacing | Fallback cool-down | Refresh reserve |
| --- | ---: | ---: | ---: | ---: |
| `github` | 2 | 250 ms | 60 s | 100 |
| `codeberg` | 2 | 500 ms | 60 s | 20 |
| `codecov` | 2 | 500 ms | 60 s | 10 |
| `docs_rs` | 2 | 500 ms | 60 s | 0 |
| `crates_io` | 4 | 200 ms | 60 s | 0 |
| `rustsec` | 1 | 1 s | 60 s | 0 |
| `git` | 2 | 500 ms | 60 s | 0 |

Each GET disables transport-level retries so 429, qualifying 403, and
503-with-`Retry-After` responses become queue-visible deferrals. Numeric and
HTTP-date `Retry-After` values are supported; the effective delay is the later
of that value and quota reset. Missing timing data uses the 60-second fallback.

The durable table is `ServiceRateState`, not `GithubQuota`. Each shared row
contains optional `remaining`, `reset_at`, and `cooldown_until`. State updates
use an ETag CAS merge: read the row and ETag, preserve unreported fields,
extend reset/cool-down deadlines, conditionally replace, and retry after a
precondition failure by re-reading and re-merging. This prevents concurrent
service observations from dropping a longer cool-down.

All refresh work applies the resolved service's reserve uniformly before
provider admission. A service with a zero reserve relies only on actual
exhaustion/cool-down behavior. On-demand work remains independent from refresh
quota reservation, and one service's cool-down never controls another service.

## Process ownership

Worker commands run through `offspring::Launcher` on a blocking Tokio task. A drop guard cancels the launcher when the asynchronous owner is dropped, and command-level timeouts provide the same tree cleanup for normal deadlines. Separate stdout and stderr captures apply bounded retention in the launcher while preserving non-zero exit diagnostics.

The ACA Worker remains bounded by the 0..8 replica range, polling every 15
seconds with a 300-second cool-down and termination grace period. The API uses
1..6 replicas, an HTTP target of 40 concurrent requests, and the same 15/300
second polling/cool-down pair. Worker queue thresholds are 2 for
`jobs-ondemand` and 8 for `jobs-refresh`.

## Azurite lifecycle

The test support process is stored once per test binary in a process-wide slot and terminated through an exit callback. Each `Azurite` handle clones only the endpoint set and derives a short, valid storage suffix for its own resource names. Individual tests therefore control no child-process lifecycle.
