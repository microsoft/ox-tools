# Telemetry

## Purpose

Telemetry explains request, queue, provider, and job behavior without putting
secrets or high-cardinality target identifiers into operational metric labels.
The backend writes structured `tracing` events to standard output, and Azure
Container Apps collects that stream into the environment's Log Analytics
workspace.

## Deployed data flow

```mermaid
flowchart LR
    API[API Container App] --> LOG[Log Analytics<br/>ContainerAppConsoleLogs_CL]
    Worker[Worker Container App] --> LOG
    Ingest[Ingest Job] --> LOG
    Refresh[Refresh Job] --> LOG
    AFD[Azure Front Door] --> DIAG[Diagnostic settings]
    DIAG --> AZ[AzureDiagnostics<br/>FrontDoorAccessLog]
    LOG --> WB[Azure Monitor Workbook]
    LOG --> QP[Log Analytics Query Pack]
    AZ --> WB
    AZ --> QP
```

Every backend role configures the shared `tracing` subscriber with an
environment filter and a structured stdout formatter. The local and test
environments use the same event shape in the terminal or a captured log
buffer. Container Apps writes production stdout to
`ContainerAppConsoleLogs_CL`.

Azure Front Door sends the `FrontDoorAccessLog` diagnostic category to the same
Log Analytics workspace. Workbook and Query Pack KQL uses
`AzureDiagnostics` with `Category == 'FrontDoorAccessLog'` for edge cache and
HTTP status analysis.

This version does not deploy an OpenTelemetry Collector, OTLP export,
Prometheus, or Grafana. Those systems are not part of the runtime dependency,
resource topology, or dashboard contract.

## Structured fields

The backend includes stable low-cardinality fields such as:

| Event family | Representative fields |
| --- | --- |
| API request | route, HTTP status, artifact status, duration |
| Worker job lifecycle | job kind, outcome, duration, stage |
| Queue and rate-limit deferral | queue, delay, rate-limit state |
| Scheduled jobs | role, start, completion, outcome |

`tracing` events can include target-specific identifiers such as a crate name
or `repo_spec` because Log Analytics stores them as event data rather than as
metric dimensions. Event payloads omit secrets, authorization values, GitHub
App keys, raw archive contents, and private local dependency names.

Only hosting jobs emit GitHub quota deferrals. Git and coverage jobs do not
consume GitHub API quota, so their events do not report GitHub quota waits.
The scheduler scopes reactive `X-RateLimit-*` and `Retry-After` behavior to
`github.com`; Codeberg requests remain independent.

## Workbook and reusable queries

`infra/bicep/main.bicep` deploys:

- a shared `Microsoft.Insights/workbooks` resource for API latency and errors,
  worker outcomes, queue deferrals, Front Door cache status, scheduled jobs,
  and warnings or errors;
- a `Microsoft.OperationalInsights/queryPacks` resource with reusable KQL for
  API requests, worker lifecycle, rate limits and poison jobs, edge cache
  status, scheduled runs, and recent warnings or errors.

The Query Pack reads backend logs directly from
`ContainerAppConsoleLogs_CL` and edge diagnostics from `AzureDiagnostics`.
The deployment outputs portal URLs for both resources.

For example, worker outcome analysis groups the structured stdout event by
the `job_kind` and `outcome` fields:

```kql
ContainerAppConsoleLogs_CL
| where Log_s has 'worker job completed'
| extend job_kind = extract(@"job_kind=([^\s]+)", 1, Log_s)
| extend outcome = extract(@"outcome=([^\s]+)", 1, Log_s)
| summarize jobs = count() by bin(TimeGenerated, 15m), job_kind, outcome
```

Front Door cache analysis reads the diagnostic category:

```kql
AzureDiagnostics
| where Category == 'FrontDoorAccessLog'
| summarize requests = count()
  by bin(TimeGenerated, 5m), cacheStatus_s, httpStatusCode_s
```
