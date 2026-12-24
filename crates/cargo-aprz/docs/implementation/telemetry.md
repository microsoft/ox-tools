# Telemetry

## Purpose

Telemetry explains request, queue, provider, and job behavior. It does not put sensitive identifiers or identifiers with many possible values into metric labels. A local collector keeps Azure authentication and export configuration outside backend code.

## Terminology

- **Low-Cardinality Metric**: a numeric time series with labels drawn from small, fixed sets.
- **Events and Spans**: structured records that can contain target-specific identifiers.

## Instrumentation pipeline

```text
+-------------------------+     OTLP/HTTP     +-----------------------------+
| App Service role        | ----------------> | OTel Collector sidecar      |
| observed                | localhost:4318    | otel-contrib >= 0.148.0     |
| observed_destination    |                   | --config=env:OTEL_CONFIG    |
| azure_resource_detector |                   | Managed Identity            |
+-------------------------+                   +-------------+---------------+
                                                       |
                         +-----------------------------+--------------------+
                         |                                                  |
                         v                                                  v
              Managed Prometheus                            Log Analytics / Application Insights
              low-cardinality metrics                      events and spans
                         |                                                  |
                         +----------------------+---------------------------+
                                                v
                              Portal Grafana dashboards and Workbooks
```

Every backend role configures `observed`, `observed_destination`, and `azure_resource_detector`. `AzureResourceDetector::new()` enriches resources with available Azure platform identity. App Service roles export OTLP to their localhost sidecar at `http://localhost:4318`. Scheduled Container Apps Jobs export OTLP to the configured collector endpoint. Minimal mode emits the same structured telemetry to stdout when it has no OTLP endpoint.

## Cardinality boundary

Each Low-Cardinality Metric uses labels from a small, fixed set:

| Metric | Label set |
| --- | --- |
| `aprz_job_duration_seconds` | `job_kind`, `result` |
| `aprz_queue_depth` | `queue` |
| `aprz_origin_requests_total` | `route`, `status` |
| `aprz_github_quota_remaining` | no target-specific label |
| `aprz_worker_active_jobs` | `job_kind` |

`job_kind` contains only `code`, `docs`, `git`, `hosting`, or `coverage`. `route` contains the route template, not target values. `status` contains only `ready`, `pending`, or `unavailable`.

`repo_spec`, crate name, and version never appear as metric labels. Each identifier has many possible values, which would create expensive time-series growth in Managed Prometheus.

Events and Spans carry target identifiers when they support diagnosis. A worker completion span records `job_kind`, `repo_spec`, `crate_name`, `version`, and stage timings such as `git_clone_ms`, `tarball_ms`, `hosting_api_ms`, `coverage_api_ms`, and `rustdoc_ms`, together with `bytes_downloaded` and `result`. Event payloads omit secrets, request authorization values, GitHub App keys, raw archive content, and private local dependency names.

```mermaid
flowchart LR
    Event[One worker completion] --> Decision{Data type}
    Decision -->|small fixed label sets| Metric[Managed Prometheus metric]
    Decision -->|target and stage details| Trace[Log Analytics span or event]
    Metric --> Grafana[PromQL dashboard]
    Trace --> KQL[KQL table, Workbook, query pack]
```

Only `hosting` jobs emit GitHub quota checks and quota-related delays. The `git` and `coverage` job telemetry records no GitHub API quota wait because those jobs do not use that quota.

## Collector and Azure Monitor

App Service runs the standard `otel/opentelemetry-collector-contrib` image at version 0.148.0 or later as a sidecar. Bicep configures `sitecontainers` and passes `--config=env:OTEL_CONFIG`. The collector receives OTLP on localhost. It authenticates to Azure Monitor with Managed Identity and exports through the Data Collection Endpoint (DCE) and Data Collection Rule (DCR) created with Application Insights.

Low-cardinality operational metrics can export to Managed Prometheus in the Azure Monitor Workspace, Application Insights, or both. The Application Insights exporter uses delta temporality. Delta temporality reports only the change since the previous collection interval. The collector's `cumulativetodelta` processor converts cumulative counters for that route. The Managed Prometheus route groups duration values into exponential histograms and keeps cumulative counters for PromQL. The Rust application does not refresh Azure bearer tokens or include a DCE URL for each signal.

Scheduled jobs use a collector that fits their short lifetime. A collector in the job pod or a shared internal collector Container App receives OTLP and sends it to the cloud. The job process sends data only to that configured OTLP endpoint.

Azure Monitor Full Suite stores:

- low-cardinality metrics in the Azure Monitor Workspace through Managed Prometheus;
- traces and structured events in Application Insights and Log Analytics;
- Azure platform telemetry from Front Door, App Service, Storage, and scheduled jobs in the same monitoring boundary.

## Dashboards and queries from configuration

`monitoring.bicep` deploys operational views with the monitoring resources:

- free integrated Azure Monitor dashboards with Grafana through `Microsoft.Dashboard/dashboards@2025-09-01-preview` and `Microsoft.Dashboard/dashboards/dashboardDefinitions@2025-09-01-preview`;
- shared KQL Workbooks through `Microsoft.Insights/workbooks@2023-06-01`;
- reusable query-pack entries through `Microsoft.OperationalInsights/queryPacks/queries@2026-03-01`.

Dashboard JSON uses `loadTextContent('../dashboards/aprz-overview.json')`. Bicep substitutes Log Analytics and Managed Prometheus ARM IDs instead of storing environment-specific identifiers in the JSON.

```kql
dependencies
| where timestamp > ago(7d)
| where name == "worker.fact_job"
| where customDimensions.job_kind in ("git", "hosting", "coverage")
| summarize
    runs = count(),
    p50_ms = percentile(duration, 50),
    p95_ms = percentile(duration, 95),
    max_ms = max(duration)
  by job_kind = tostring(customDimensions.job_kind),
     repo_spec = tostring(customDimensions.repo_spec)
| top 10 by p95_ms desc
```

The Workbook includes operational tables for slow repository URL jobs, recently active targets, queue behavior, and time since the latest successful ingest. The integrated Grafana dashboard combines PromQL panels for Low-Cardinality Metrics with KQL panels for target-specific diagnosis.
