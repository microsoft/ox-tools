# cargo-aprz backend design

## Purpose

The cargo-aprz backend turns public crate and repository data into bounded facts for the fact service. Independent ingestion, worker, refresh-sweep, and API roles share Azure Storage but can scale and restart separately.

## Authentication

Azure Storage accepts either a Shared Key for local Azurite development or an Entra bearer token in deployed environments. The bearer provider uses Azure Identity's managed identity credential first. If no managed identity is available and no managed identity endpoint is explicitly configured, it falls back to a developer-tools credential for local development. `AZURE_CLIENT_ID` selects a user-assigned managed identity when present.

Azure Identity sends all HTTP traffic through `fetch_azure`, backed by the service's `fetch` client.

## Public Origin

The public Origin serves catalog, worker-artifact, liveness, and readiness routes. `/healthz` reports process liveness and Azure Storage reachability. `/readyz` additionally remains unavailable until the initial Catalog load completes. Both probe paths bypass the Azure Front Door identifier check, return `Cache-Control: no-store`, and remain visible to infrastructure that does not add the origin lock header.

When `APRZ_AFD_ID` configures a non-empty Azure Front Door identifier, every other route must present that identifier in `X-Azure-FDID`. Missing or mismatched identifiers return `403 Forbidden`, and an empty value leaves the check disabled.

## Worker processes

Workers bound each external command by time and captured output. The process launcher places the command in a dedicated process tree and terminates the complete tree when the command times out or the requesting asynchronous operation is cancelled. This prevents descendants from outliving a worker job.

## Ingest and schema compatibility

Crate archives and the RustSec archive accept concatenated gzip members. The docs.rs worker accepts rustdoc JSON formats supported by its registered rustdoc type parsers and rejects unsupported formats.

## Test isolation

Each integration-test binary owns at most one shared Azurite process. Tests use unique Storage container, table, and queue names so parallel tests do not share state. `APRZ_REQUIRE_AZURITE=1` makes unavailable Azurite a hard test failure; otherwise Azurite-dependent tests report a skip and return.
