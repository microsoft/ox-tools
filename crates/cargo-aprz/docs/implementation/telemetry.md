# Telemetry

## Purpose

Telemetry explains request, queue, provider, and job behavior without making sensitive or high-cardinality identifiers into metric labels. A local collector keeps Azure authentication and export configuration outside backend code.

## Terminology

- **Low-Cardinality Metric**: a numeric time series with labels drawn from small, bounded sets.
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

Each Low-Cardinality Metric uses labels from a small, finite set:

| Metric | Label set |
| --- | --- |
| `aprz_job_duration_seconds` | `job_kind`, `outcome` |
| `aprz_queue_depth` | `queue` |
| `aprz_origin_requests_total` | `endpoint_tier`, `status_class` |
| `aprz_github_quota_remaining` | no target-specific label |
| `aprz_worker_active_jobs` | `job_kind` |

`repo_spec`, crate name, and version never appear as metric labels. Their unbounded values would create expensive time-series growth in Managed Prometheus.

Events and Spans carry those identifiers where they support diagnosis. A worker completion span records `repo_spec`, `crate_name`, `version`, `git_clone_ms`, `tarball_ms`, `hosting_api_ms`, `bytes_downloaded`, and `outcome`. Event payloads omit secrets, request authorization values, GitHub App keys, raw archive content, and private local dependency names.

```mermaid
flowchart LR
    Event[One worker completion] --> Decision{Data type}
    Decision -->|bounded operation dimensions| Metric[Managed Prometheus metric]
    Decision -->|target and stage details| Trace[Log Analytics span or event]
    Metric --> Grafana[PromQL dashboard]
    Trace --> KQL[KQL table, Workbook, query pack]
```

## Collector and Azure Monitor

App Service runs the stock `otel/opentelemetry-collector-contrib` image at version 0.148.0 or later as a sidecar. Bicep configures `sitecontainers` and passes `--config=env:OTEL_CONFIG`. The collector receives OTLP on localhost, authenticates to Azure Monitor with Managed Identity, and exports through the Data Collection Endpoint (DCE) and Data Collection Rule (DCR) provisioned with Application Insights.

Low-cardinality operational metrics can export to Managed Prometheus in the Azure Monitor Workspace, Application Insights, or both. The Application Insights exporter needs delta temporality, which reports change since the previous collection interval; the collector's `cumulativetodelta` processor converts cumulative counters for that route. The Managed Prometheus route uses exponential histogram aggregation for duration distributions and retains cumulative counters for PromQL. The Rust application does not implement Azure bearer-token refresh or embed per-signal DCE URLs.

Scheduled jobs use a collector strategy suited to their short lifetime: a collector in the job pod or a shared internal collector Container App receives OTLP and owns cloud export. The job process sends only to that configured OTLP endpoint.

Azure Monitor Full Suite stores:

- low-cardinality metrics in the Azure Monitor Workspace through Managed Prometheus;
- traces and structured events in Application Insights and Log Analytics;
- Azure platform telemetry from Front Door, App Service, Storage, and scheduled jobs in the same monitoring boundary.

## Declarative dashboards and queries

`monitoring.bicep` deploys operational views with the monitoring resources:

- free integrated Azure Monitor dashboards with Grafana through `Microsoft.Dashboard/dashboards@2025-09-01-preview` and `Microsoft.Dashboard/dashboards/dashboardDefinitions@2025-09-01-preview`;
- shared KQL Workbooks through `Microsoft.Insights/workbooks@2023-06-01`;
- reusable query-pack entries through `Microsoft.OperationalInsights/queryPacks/queries@2026-03-01`.

Dashboard JSON uses `loadTextContent('../dashboards/aprz-overview.json')`. Bicep substitutes Log Analytics and Managed Prometheus ARM IDs instead of storing environment-specific identifiers in the JSON.

```kql
dependencies
| where timestamp > ago(7d)
| where name == "worker.repo_analysis"
| summarize
    runs = count(),
    p50_ms = percentile(duration, 50),
    p95_ms = percentile(duration, 95),
    max_ms = max(duration)
  by repo_spec = tostring(customDimensions.repo_spec)
| top 10 by p95_ms desc
```

The Workbook includes operational tables for slow repository processing, recently active targets, queue behavior, and time since the latest successful ingest. The integrated Grafana dashboard combines PromQL panels for bounded metrics with KQL panels for target-specific diagnosis.
