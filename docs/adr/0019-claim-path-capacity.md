# 0019. Claim-path capacity is bounded by the queued backlog

- Status: accepted
- Date: 2026-12-11

## Context

The runtime is deployed in the hybrid shape: durable queue in Postgres, a fleet
of stateless worker replicas, and a third-party inference provider. That removes
the GPU from the capacity model and leaves one queue, one database, and N
workers. The question this record answers is which of those N workers can be
added without making the queue slower.

`claim_next` ([`runtime/src/store/postgres.rs`](../../runtime/src/store/postgres.rs))
was a single READ COMMITTED transaction:

1. a `saturated` CTE that group-bys every `running` job by tenant;
2. a candidate query that takes the globally oldest queued job whose tenant is
   not in that set;
3. `pg_try_advisory_xact_lock` on that tenant;
4. the claim itself, which re-counts the tenant's running jobs with
   `NOT EXISTS (... OFFSET limit - 1)`;
5. commit.

Each step is defensible. The composition has a cost that is not obvious from
reading it: when every tenant is saturated, the candidate query's filter is
false for every queued row, so finding "nothing claimable" means walking the
whole backlog. That is the outage shape — not a slow query, but a cheap-looking
query executed once per idle worker per second.

## Measurement

`runtime/examples/claim_bench.rs` drives the real `PgJobStore` and records claim
latency. Host: Apple M5 Pro, Postgres 18 in Docker on loopback, release build,
`max_connections` 100, `synchronous_commit` on unless stated. Windows of 8–12
seconds. Reproduce with:

```text
RUNTIME_DATABASE_URL=postgres://.../api_runtime \
  cargo run --release --example claim_bench -- \
    --workers 64 --tenants 16 --jobs 16000 --preload-running 100 \
    --running-limit 4 --idle-ms 1000 --seconds 10
```

Before is the CTE-based claim; after is the counter-based claim described below.

| Scenario (workers / tenants / queued / limit) | p50 before | p50 after | p99 before | p99 after |
|---|---:|---:|---:|---:|
| 1 / 1 / 20k / 1000 | 2.07 ms | 1.96 ms | 7.14 ms | 5.18 ms |
| 64 / 1 / 20k / 1000 | 2.07 ms | 1.96 ms | 7.14 ms | 5.18 ms |
| 8 / 16 / 16k / 1000 | 0.95 ms | 1.03 ms | 6.27 ms | 7.18 ms |
| 64 / 16 / 16k / 1000 | 1.99 ms | 2.16 ms | 6.75 ms | 5.25 ms |
| 8 / 16 / 15.9k / 4, all saturated, idle 1 s | **15.4 ms** | **2.3 ms** | 22.1 ms | 5.3 ms |
| 8 / 100 / 99.6k / 4, all saturated, idle 1 s | **171.9 ms** | **2.3 ms** | 214.6 ms | 5.6 ms |
| 64 / 16 / 16k / 4, 1 s jobs, fixed idle 1 s | 4.99 ms | 7.80 ms | 212.5 ms | 221.9 ms |
| 64 / 16 / 16k / 4, 1 s jobs, adaptive idle | 4.99 ms | 6.01 ms | 212.5 ms | 219.3 ms |

Completed jobs per second in the two steady-state rows: 11.4 before, 34.6 after
with the fixed idle interval, and 63.0 after with the adaptive retry (the slot
ceiling is 64). A single hot tenant completes 191–259 jobs/s on this host, a
ceiling set by commit fsync rather than by the claim.

The three effects, in the order they were found:

**1. Saturated backlog makes every claim O(queued).** From 15.9k to 99.6k queued
rows, p50 went from 15.4 ms to 171.9 ms — about 1.9 µs per queued row per
attempt. The 50k-running/10k-queued case was *faster* than the 1k-running/
59k-queued case (36.5 ms vs 106 ms), which confirmed the cost tracked the
backlog, not the running set. After the change, latency at both sizes is within
noise of 2 ms.

**2. The claim always targeted the globally oldest tenant.** All workers raced
for the same tenant's lock, so 96–97% of attempts returned empty even with a
healthy backlog and capacity. An empty claim then slept `RUNTIME_WORKER_IDLE_MS`
(1 s) plus jitter, so a spurious empty cost a whole second of a slot. In the
steady-state run the fleet completed 11.4 jobs/s against a 64/s ceiling.

**3. Throughput is commit-bound before it is CPU-bound.** 8 workers reached 255
jobs/s and 64 workers 298 with fsync on; 64 workers reached 1,169 with
`synchronous_commit=off`. A job costs a claim transaction, a transition, and two
trigger inserts (`runtime_evidence`, `runtime_output_completions`). The
Docker-on-macOS fsync number is not a production number; the shape is: more
workers do not raise it.

### Why the backlog is bounded

Admission counts `queued`, `running`, and `awaiting_approval` against
`RUNTIME_TENANT_JOB_LIMIT` (default 1000). The old claim's worst case was
therefore `tenants × 1000` rows, not "everything ever submitted". The admission
cap is load-bearing for claim latency, not only for fairness.

## Decision

### A counter selects, the exact count decides

`tenant_running (tenant_id, running)` holds one row per tenant. It is maintained
by an `AFTER INSERT OR UPDATE OF state OR DELETE` trigger on `jobs`
([`0030_tenant_running`](../../runtime/migrations/0030_tenant_running.up.sql)),
so every state path — transition, retry, cancel, lease requeue, retention delete
— adjusts it without any caller remembering to. The source of truth remains
`jobs`.

The claim now:

1. asks the counter for up to eight tenants with a free slot, each contributing
   its oldest runnable job, ordered by that job's age;
2. takes `pg_try_advisory_xact_lock` on the first tenant it can lock and moves on
   when it cannot;
3. runs the original `NOT EXISTS (... OFFSET limit - 1)` count inside the
   update, so the cap is still decided by `jobs`, not by the derived table;
4. commits; the trigger increments the counter.

The counter is a filter, not the authority. That split is deliberate: a restored
or manually edited counter can be stale, and a stale counter must never over-admit.
The exact count costs one index scan bounded by the tenant's running limit (four
rows by default), not by the backlog.

The window of eight is what keeps a fleet busy. With one candidate, every idle
worker races for the same tenant and all but one lose; with eight, the winners
are spread across tenants. It costs at most eight index probes per claim and
keeps per-tenant FIFO; cross-tenant ordering can move a job by up to eight
positions, which the queue-age SLO does not distinguish.

### A blocking counter lock was measured and rejected

The first implementation took `SELECT running FROM tenant_running ... FOR UPDATE`
and used the counter as the cap. It is the obvious design and it is wrong here:
a row lock is held until commit, and commit includes an fsync. On a single
tenant that serialised every claim and every completion behind the fsync and
dropped throughput from 217 to 27 jobs/s (8x worse). `try_` plus the exact count
keeps the fast path non-blocking.

### Empty claims retry quickly, then back off

`next_idle_backoff` starts at 50 ms and doubles to `RUNTIME_WORKER_IDLE_MS`.
A worker that just finished a job is the best candidate for the slot it freed;
sitting out a full second while another tenant has work is lost capacity. A
store error still waits the full idle interval, so a failing database is not
polled harder. With this, the steady-state run reaches 63 of 64 slots.

### Reconciliation is part of the design, not an afterthought

`reconcile_slots` rebuilds the table from `jobs` in one statement: at startup
before the first claim, and every tenth lease sweep. A restore that copies
`jobs` but not the derived table would otherwise make every restored tenant
invisible to the claim. The scan is O(active jobs), runs every five minutes by
default, and repairs drift from a manual write as well. A claim that commits
during the scan can leave a count one high or low until the next pass; the
counter is a fairness cap, and the next sweep converges.

### Do not move to a broker

The measured failure was a query shape plus an off switch, not a missing queue.
After the change the saturated claim is ~2 ms and the bottleneck is the commit
budget: a claim transaction, a transition, and two trigger inserts per job. That
budget is addressed by writing less per job or sharding Postgres, not by adding
a broker.

## Consequences

- A full queue no longer costs more to look at than an empty one. Claim latency
  is flat in backlog size, and the pre-change knee (100k rows → 172 ms) is gone.
- The counter row is a per-tenant hot row: two updates per job, serialised per
  tenant. At 16 tenants and hundreds of jobs per second this is not the
  bottleneck; a deployment needing thousands of jobs per second per tenant would
  need to shard the counter before it needs a broker.
- Adding workers is a real capacity lever again, up to the commit ceiling. The
  runbook still asks operators to watch `runtime_claim_seconds` before scaling,
  because the commit budget, not the claim, is the next wall.
- The restore path has an explicit recovery step in `reconcile_slots`, tested by
  a store test that inserts a job without a counter row and proves the repair.

## Verification

- `cargo test --locked store::postgres` covers the cap under concurrent claims,
  counter movement through completion and cancellation, stale-counter repair,
  and a restored job with no counter row.
- `just test-migrations-runtime` applies and reverses `0030` with the rest.
- `claim_bench` asserts zero counter drift after every run.
