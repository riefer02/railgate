# Runtime capacity model

This is the arithmetic for a hybrid deployment: Postgres holds the queue, a
fleet of stateless workers executes jobs, and a third-party provider serves the
model. It exists so a deployment plan can be checked before traffic arrives
instead of inferred from an incident.

Measured inputs come from [`runtime/examples/claim_bench.rs`](../runtime/examples/claim_bench.rs)
and [ADR 0019](adr/0019-claim-path-capacity.md); the pool rule is
[ADR 0020](adr/0020-concurrency-costs-pool-wait.md).

## The formula

```text
slots              = replicas × RUNTIME_WORKER_CONCURRENCY
running capacity   = min(slots, tenants × RUNTIME_TENANT_RUNNING_LIMIT)
connections        = replicas × RUNTIME_DB_MAX_CONNECTIONS
jobs/s ceiling     ≈ measured claim+transition rate of the database
```

The middle line is the one that surprises people. `RUNTIME_TENANT_RUNNING_LIMIT`
is per tenant and shared across replicas, so a deployment with one allowed
tenant runs at most that many jobs **in total**, no matter how many pods are
added. The k8s manifest ships 4 and 4, which is a safe default and a four-job
ceiling. `runtime_tenants_saturated` and the queue-age alert both fire in that
state; the fix is configuration, not more replicas.

The last line is deliberately vague: it is a property of the database's commit
path, not of the runtime. A job writes a claim transaction, a transition, and
two evidence rows, so it costs two commits. Measure the target database:

```text
RUNTIME_DATABASE_URL=... cargo run --release --example claim_bench -- \
  --workers 64 --tenants 16 --jobs 20000 --running-limit 1000 --seconds 30
```

Use the `claimed/s` figure as the ceiling for *job completions* on that
database. It is not a target; it is the point where the write path, not the
queue, decides latency. The author's development host (Postgres in Docker on a
laptop, fsync on) measures 600–900 jobs/s; a server database should be higher,
and `synchronous_commit=off` shows how much of the figure is fsync.

## What one slot costs

- **Memory:** a tokio task and its job state, kilobytes to low megabytes. Slots
  are cheap; the provider call, not the slot, is the expensive part.
- **Connection:** none while the job runs. A connection is used for the claim,
  each transition, and each lease renewal (every `lease/3`, 20 s by default).
- **Provider concurrency:** one in-flight model call per step, so roughly one
  per running job while it is generating.

## Worked shapes

| Deployment | Slots | Connections | Binding constraint |
|---|---:|---:|---|
| One org, one replica, concurrency 8 | 8 | 8 × pool 6 | provider or tenant running limit |
| One org, 2 replicas × 32 | 64 | 2 × 8 = 16 | provider rate limits |
| One org, 8 replicas × 64 | 512 | 8 × 8 = 64 | provider, then queue admission |
| 16 tenants, 4 replicas × 16 | 64 | 4 × 4 = 16 | per-tenant running limit |

The 512-slot row is the useful one. At 512 running jobs, a two-minute average
job completes about 4.3 jobs/s — far below the measured commit ceiling — and
64 connections is one PgBouncer-free pool per replica. What is not free is 512
concurrent model calls: check the provider's tokens-per-minute and
requests-per-minute quota before promising that shape, and shard across
providers or keys if it binds.

## Sizing a new deployment

1. Set `RUNTIME_WORKER_CONCURRENCY` to the jobs one pod should hold (16–64 for
   agent work that waits on a provider).
2. Set `RUNTIME_TENANT_RUNNING_LIMIT` to `min(tenant_job_limit, slots)` for a
   one-org deployment; for a shared deployment, keep it below total slots so
   one tenant cannot starve the rest.
3. Set `RUNTIME_DB_MAX_CONNECTIONS` to at least `ceil(concurrency / 8)`, and at
   least 2. Raise it only if the pool gauge says so.
4. Raise `RUNTIME_TENANT_JOB_LIMIT` if queued work plus running work per tenant
   can exceed 1000; it is the admission cap, not a rate limit.
5. Set the provider budget: concurrent calls ≈ slots, tokens/minute ≈
   slots × tokens per step × steps per minute. This is the number to reconcile
   against the contract.

## Signals before a wall

| Signal | Meaning | First move |
|---|---|---|
| `runtime_claim_seconds` p99 > 50 ms | claim path or database write path under pressure | check pool ratio and database write latency; do not add workers blindly |
| `runtime_db_pool_in_use / runtime_db_pool_size` > 0.9 | connections, not slots, are the limit | find the slow statement before raising the pool |
| `runtime_tenants_saturated` | a tenant is at its running limit | raise `RUNTIME_TENANT_RUNNING_LIMIT` or add tenants |
| `runtime_oldest_queued_seconds` rising | admission exceeds execution | compare slots to demand, then provider latency |
| `runtime_leases_lost_total` | renewals are missing | pool starvation or a paused process |
| `runtime_jobs_failed_total{code="max_attempts"}` | upstream failures exhausting the retry budget | inspect the connector/provider, not the queue |

## The ceilings, in order

1. **Provider quota** in a hybrid deployment. The runtime can hold thousands of
   slots; the model contract cannot.
2. **Per-tenant running limit** when it is left at the default in a one-org
   deployment. Cheap to fix, easy to miss.
3. **Commit throughput** of Postgres. Two commits per job; measured, not
   guessed, and far above agent-job arrival rates at realistic sizes.
4. **Connection count** only when pods are dense enough to exceed the pool or
   the server's `max_connections`; solved by the eight-to-one rule or PgBouncer.
