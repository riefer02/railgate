# 0020. Concurrent jobs cost pool wait, not pool slots

- Status: accepted
- Date: 2026-12-11

## Context

The runtime had one configuration rule tying two unrelated things together:
`RUNTIME_DB_MAX_CONNECTIONS` had to exceed `RUNTIME_WORKER_CONCURRENCY`. The
intent was safety — a worker should never wait on a connection — but the rule
prices a running job as if it held a connection for its whole life. It does not.
A worker claims, then the connector and the inference provider run with no
database connection held, then the worker transitions. Each database touch is a
statement or a short transaction.

The rule decides pod density and therefore the database connection budget of a
fleet:

- concurrency 4 per pod, one connection per slot → 5 connections per pod, and a
  1,000-job fleet needs 250 pods and 1,250 connections;
- concurrency 64 per pod on a pool of 8 → 16 pods and 128 connections for the
  same 1,000 jobs.

Managed Postgres commonly tops out between one and a few hundred connections,
so the difference between those two shapes is a PgBouncer requirement or not.

## Measurement

`runtime/examples/claim_bench` runs 64 claim loops (one per slot) against 16
tenants, 16k queued jobs, running limit 1000, 5 ms idle, and a fixed pool size.
The claim path is identical in every run; only the pool changes.

| Pool | Claims/s (8 s window) | claim p50 | claim p99 |
|---|---:|---:|---:|
| 72 | 642 | 5.59 ms | 160.8 ms |
| 16 | 666 | 5.65 ms | 205.5 ms |
| 8 | 866 | 5.96 ms | 205.8 ms |
| 4 | 748 | 5.74 ms | 205.7 ms |

A repeat of the 8 and 72 runs produced 611, 985, 641, and 704 claims/s in that
order. Run-to-run variance on this host exceeds the pool effect, and there is no
trend: a pool of four serves 64 concurrent slots as well as a pool of 72. The
p50 is set by the claim path and commit, not by connection acquisition.

The burst to size for is not steady-state claims. It is many slots renewing or
claiming in the same instant, and a pool that is too small turns that burst into
`acquire_timeout` errors and, at worst, a missed lease. Leave a floor and a
generous ratio rather than a per-slot guarantee.

## Decision

The rule becomes a ratio with a floor:

```text
db_max_connections >= max(2, ceil(worker_concurrency / 8))
```

The default (4 slots, 10 connections) and a dense pod (64 slots, 8 connections)
both pass. 64 slots on 4 connections does not. The floor keeps the API listener
and the lease sweep from starving behind a claim stampede; the ratio bounds the
worst-case queueing at eight slots per connection.

Renewals are the risk this rule accepts. A worker renews at a third of its
lease, and `acquire_timeout` is five seconds; if a slow query held every pooled
connection for longer than that, a renewal would fail and the lease would
eventually be requeued. `runtime_leases_lost_total`, `runtime_claim_seconds`, and the
`runtime_db_pool_in_use / runtime_db_pool_size` ratio catch that shape, and the
eight-to-one bound leaves ample headroom at the measured statement latency.

## Consequences

- Pod density is a choice again. Concurrency 64 with a pool of 8 is a supported
  shape, so a 1,000-job fleet is 16 pods and 128 connections.
- The database budget now scales with pods, not with jobs. That is the number to
  put in a deployment plan.
- The connection count is no longer a proxy for worker health. `runtime_claim_seconds`
  and lease-loss rates are; the pool alert is about saturation, not about
  matching the slot count.
- A deployment that raises concurrency without raising the pool is still
  rejected at boot, now at the point where the ratio, not the slot count, is
  wrong.
