# Telemetry

## Purpose

Telemetry explains request, queue, provider, and job behavior with a
typed, zero-PII field set. The backend emits structured `observed` events
through native OpenTelemetry (OTel) instrumentation. Production sends OTLP
logs to one shared internal collector; local and fallback configurations keep
the same event shape on standard output.

## Deployed data flow

```mermaid
flowchart LR
    API[API Container App] -->|OTLP/HTTP| COL[aprz-env-otelcol<br/>internal Container App]
    Worker[Worker Container App] -->|OTLP/HTTP| COL
    Ingest[Ingest Job] -->|OTLP/HTTP| COL
    Refresh[Refresh Job] -->|OTLP/HTTP| COL
    COL --> DCE[Azure Monitor DCE]
    DCE --> DCR[Azure Monitor DCR<br/>Microsoft-OTel-Logs]
    DCR --> LOG[Log Analytics<br/>OTelLogs<br/>dynamic Attributes]
    AFD[Azure Front Door] --> DIAG[Diagnostic settings]
    DIAG --> AZ[AzureDiagnostics<br/>FrontDoorAccessLog]
    LOG --> WB[Azure Monitor Workbook]
    LOG --> QP[Log Analytics Query Pack]
    AZ --> WB
    AZ --> QP
```

Every backend role names its OTel service (`aprz-api`, `aprz-worker`,
`aprz-ingest`, or `aprz-refresh`) and attaches the service version and
`deployment.environment.name`. The OTel SDK batches native logs to the shared
`aprz-<env>-otelcol` Container App over internal OTLP/HTTP. The collector uses
the Azure authentication extension and exports to the environment's Azure
Monitor Data Collection Endpoint (DCE) and Data Collection Rule (DCR). The DCR
accepts the `Microsoft-OTel-Logs` stream and routes it to the Log Analytics
`OTelLogs` table. Queryable event dimensions are the dynamic `Attributes`
column. A failed OTLP destination configuration falls back to structured
stdout rather than preventing the backend process from starting.

The workload managed identity has `Monitoring Metrics Publisher` permission on
the DCR. The collector has no public ingress, and neither role sends collector
credentials in application configuration.

Azure Front Door sends the `FrontDoorAccessLog` diagnostic category to the same
Log Analytics workspace. Workbook and Query Pack KQL uses
`AzureDiagnostics` with `Category == 'FrontDoorAccessLog'` for edge cache and
HTTP status analysis.

## Structured fields

The backend uses typed `observed` event definitions. `CorrelationContext` and
`JobContext` attach a stable operational scope, while the event itself carries
only one of the approved field sets:

| Event family | Approved fields |
| --- | --- |
| API request | `path`, `http_status`, `artifact_status`, `duration_ms`, `operation`, `outcome` |
| Request scope | `correlation_id` |
| Worker job scope | `queue`, `queue_message_id`, `attempt`, `job_kind`, `target_key`, `package_name`, `package_version`, `repo_spec` |
| Operation | `operation`, `http_status`, `duration_ms`, `outcome`, `error_kind`, `error`, `retry_after_secs`, `rate_limit_remaining`, `upstream_service` |
| Upstream request | `operation`, `upstream_service`, `http_status`, `duration_ms`, `outcome`, `rate_limit_remaining` |
| Upstream deferral | `operation`, `upstream_service`, `http_status`, `retry_after_secs`, `rate_limit_remaining`, `outcome` |

These fields contain no caller identity, credentials, tokens, authorization
headers, raw archive or source contents, local workspace identities, or private
dependency names. Correlation and queue IDs identify operations, not people.
Package and repository values are canonical identifiers from the public
catalog. The backend records sanitized error categories and bounded diagnostic
text as `error`; it does not attach request bodies or provider credentials.

All seven upstream services use the same `UpstreamRateController` event model.
`upstream_service` is one of `github`, `codeberg`, `codecov`, `docs_rs`,
`crates_io`, `rustsec`, or `git`. A queue-visible deferral is therefore
distinguishable from a transport or provider failure without service-specific
telemetry conventions.

## Workbook and reusable queries

`infra/bicep/main.bicep` deploys:

- a shared `Microsoft.Insights/workbooks` resource for API latency and errors,
  worker outcomes, queue deferrals, Front Door cache status, scheduled jobs,
  warnings or errors, **Scale Events**, and **3rd-Party Service Health**;
- a `Microsoft.OperationalInsights/queryPacks` resource with reusable KQL for
  API requests, worker lifecycle, rate limits and poison jobs, edge status,
  scheduled runs, warnings or errors, service health, and scale events.

The Query Pack reads native backend logs from `OTelLogs` and projects event
properties from `Attributes`. Edge diagnostics continue to come from
`AzureDiagnostics`. Deployment outputs portal URLs for the Workbook, Query
Pack, and the Log Analytics **Logs** blade (`workspaceLogsPortalUrl`).

The shared `otelLogsKql` projection is the normalization point for Workbook
tiles and saved queries:

```kql
OTelLogs
| extend
    operation = tostring(Attributes.operation),
    job_kind = tostring(Attributes.job_kind),
    upstream_service = tostring(Attributes.upstream_service),
    http_status = toint(Attributes.http_status),
    duration_ms = todouble(Attributes.duration_ms),
    rate_limit_remaining = toint(Attributes.rate_limit_remaining),
    outcome = tostring(Attributes.outcome),
    retry_after_secs = tolong(Attributes.retry_after_secs)
```

For example, worker outcome analysis groups the normalized OTel event by job
kind and outcome:

```kql
OTelLogs
| extend operation = tostring(Attributes.operation),
         job_kind = tostring(Attributes.job_kind),
         outcome = tostring(Attributes.outcome)
| where operation == 'worker job completed'
| summarize jobs = count() by bin(TimeGenerated, 15m), job_kind, outcome
```

Front Door cache analysis reads the diagnostic category:

```kql
AzureDiagnostics
| where Category == 'FrontDoorAccessLog'
| summarize requests = count()
  by bin(TimeGenerated, 5m), cacheStatus_s, httpStatusCode_s
```

## Aggressiveness validation

The deployment values are operational contracts, so Workbook evidence must be
checked whenever concurrency, spacing, queue thresholds, or replica bounds
change:

- the API remains within 1..6 replicas; its scale rule targets 40 concurrent
  requests;
- the Worker remains within 0..8 replicas; queue rules use target depth 2 for
  `jobs-ondemand` and 8 for `jobs-refresh`;
- both Container Apps poll for 15 seconds and use a 300-second cool-down; a
  Worker gets a 300-second termination grace period;
- no scale rule repeatedly oscillates inside the 300-second cool-down;
- the provider health section shows each of the seven configured services and
  does not show sustained 429s or repeated `deferred` events attributable to
  one service;
- per-service observations remain bounded by the approved concurrency,
  spacing, cool-down, and refresh reserve in
  [Workers and providers](workers-and-providers.md#uniform-upstream-rate-control).

The **3rd-Party Service Health** KQL is the linked service-level validation:

```kql
OTelLogs
| extend event_body = tostring(Body)
| where event_body in ('upstream request', 'upstream rate limited')
| extend is_request = event_body == 'upstream request'
| extend upstream_service = tostring(Attributes.upstream_service),
         http_status = iff(is_request, toint(Attributes.http_status), int(null)),
         duration_ms = iff(is_request, todouble(Attributes.duration_ms), real(null)),
         rate_limit_remaining = iff(
           is_request,
           toint(Attributes.rate_limit_remaining),
           int(null))
| summarize
    requests = countif(is_request),
    throttled = countif(is_request and http_status == 429),
    server_errors = countif(is_request and http_status >= 500),
    p50_ms = percentile(duration_ms, 50),
    p95_ms = percentile(duration_ms, 95),
    min_rate_limit_remaining = minif(rate_limit_remaining, is_request),
    deferrals = countif(event_body == 'upstream rate limited')
  by upstream_service
| order by server_errors desc, throttled desc
```

The **Scale Events** section combines Container App replica metrics with
`ContainerAppSystemLogs_CL`. This query links the configured bounds to actual
scale activity without treating platform log text as application data:

```kql
ContainerAppSystemLogs_CL
| where Log_s has_any ('scale out', 'scale in', 'scaled out', 'scaled in', 'replica')
| summarize events = count()
  by bin(TimeGenerated, 1h), ContainerAppName_s, Log_s
| order by TimeGenerated desc
```

Treat exact concurrency and spacing checks as controlled-clock unit and
integration validation. The Workbook is the production guardrail for
unexpected deferrals, latency regressions, missing services, and scale
oscillation; it is not a substitute for those deterministic tests.
