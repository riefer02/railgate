# 0018. Fleet metrics use Prometheus, not a bespoke aggregator

- Status: accepted
- Date: 2026-12-09

## Context

The admin dashboard is a per-replica read model. It now keeps a bounded
five-minute rolling window of the local request counters so its traffic
verdict is current without pretending a process-lifetime counter is a health
signal. It still cannot answer a fleet question: with three replicas, "is the
fleet healthy?" needs aggregation, retention, and a shared scrape target.

The repository already treats Prometheus as the alerting source:
[`deploy/alerts.yml`](../../deploy/alerts.yml) is a Prometheus rule file, and the
Kubernetes manifests expose `api-gateway-metrics` and `api-runtime-metrics`
Services for an external Prometheus. There is no production Prometheus in this
repository, and no reachable instance in development.

## Decision

Prometheus is the fleet time-series source. We will not build a custom metrics
store, aggregation service, or second scheduler.

When a Prometheus endpoint exists, the admin listener may add a thin,
server-side adapter:

- A fixed allowlist of PromQL queries. The browser never submits a query, a
  label, or a step.
- A short cache (10–15 seconds) and a hard timeout (1–2 seconds). Concurrent
  admin requests share one query run.
- Fail open: if Prometheus is unavailable, the dashboard keeps the local
  snapshot and labels the source as stale.
- The snapshot carries `source` and the window it describes. Local data stays
  per-replica; fleet data is explicitly labelled.
- Prometheus is reached only from the admin listener. The listener is private,
  the query URL is configuration, and credentials are secrets. The browser
  never receives the Prometheus URL or token.
- The adapter reuses the same expressions as the alert rules; it does not
  define a second threshold policy.
- Grafana, when present, owns fleet history and exploration. The gateway renders
  an operator link from `FLEET_URL` and links the runtime card to the runtime's
  own ops console; it never proxies either. A link is better
  than embedding it in the admin page.

The local dashboard remains the exact "what is wrong on this replica now?"
view: readiness, database pool, route table, breaker state, audit/ledger, and
the five-minute local traffic window. Fleet rates and history are not claimed
by the local page. The audit/ledger card also runs one bounded, cached SQL
report (outcome completeness, [ADR 0022](0022-outcome-completeness.md)); it is a
read model refreshed at most once a minute, not a metrics series.

## Query shape

If the adapter is built, the initial set is bounded and cheap:

```promql
sum(rate(gateway_requests_total{status=~"5.."}[5m]))
/
clamp_min(sum(rate(gateway_requests_total[5m])), 1e-9)

histogram_quantile(0.99,
  sum by (le) (rate(gateway_request_duration_seconds_bucket[5m])))

sum(gateway_ready)
count(up{job="api-gateway"})
min(gateway_oauth_jwks_ready)
max(gateway_oauth_jwks_age_seconds)
sum(gateway_audit_outbox_pending)
sum(gateway_audit_outbox_dead_lettered)
min(runtime_ready)
max(runtime_oldest_queued_seconds)
```

Any query that groups by tenant, tool, or another high-cardinality label is a
dashboard bug, not a feature.

## Consequences

- Deploying and operating Prometheus is a prerequisite for the fleet view. If
  the target cluster already scrapes the metrics Services, the application work
  is a small adapter. If it does not, the work is an infrastructure milestone,
  not a new product binary.
- The local dashboard must keep working during a Prometheus outage. Its local
  rolling window is the fallback, and the source badge must say so.
- The dashboard's `source` field is part of the read model now. A future
  adapter changes it to `prometheus`; the page does not change shape.
- A custom aggregator would duplicate Prometheus' storage, rollups, alert
  evaluation, and operational surface. That is the option this ADR rejects.

## What would make this wrong

- The deployment standardizes on a different metrics backend with an equally
  good query layer. Then the adapter should target that backend instead.
- The fleet never has more than one replica and never needs history. Then the
  local window is enough and the adapter is unnecessary.
- Someone proposes sending per-request data into the admin listener for
  aggregation. That is a custom time-series store under another name; reject it.
