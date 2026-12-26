# cargo-aprz backend implementation

## Shared Storage identity

`FactStore` owns the resource names for one service namespace. Queue consumers, queue producers, and poison handling read those names from the store instead of reconstructing production defaults. This keeps production behavior stable while allowing isolated tests to share one Storage emulator.

## Credential initialization

`EntraTokenProvider` initializes one Azure Identity credential and caches the acquired `AccessToken` inside a `Mutex<TokenState>`, refreshing it when within five minutes of expiry. A configured App Service or container-app identity endpoint is authoritative: authentication failure in that mode returns an error instead of falling through to local tooling. Otherwise, the provider tries managed identity and then developer tools.

The provider supplies a `fetch_azure::HttpClient` transport built from the same Tokio-enabled `fetch::HttpClient` used by the backend, including HTTP allowance for local identity endpoints and tests.

## Origin middleware

Origin state carries the normalized Front Door identifier. Axum middleware checks the header before route handling while remaining inside request logging, so rejected requests produce normal request telemetry. The health probe path bypasses only the Front Door check; its handler still performs the liveness operation.

## Process ownership

Worker commands run through `offspring::Launcher` on a blocking Tokio task. A drop guard cancels the launcher when the asynchronous owner is dropped, and command-level timeouts provide the same tree cleanup for normal deadlines. Separate stdout and stderr captures apply bounded retention in the launcher while preserving non-zero exit diagnostics.

## Azurite lifecycle

The test support process is stored once per test binary in a process-wide slot and terminated through an exit callback. Each `Azurite` handle clones only the endpoint set and derives a short, valid storage suffix for its own resource names. Individual tests therefore control no child-process lifecycle.
