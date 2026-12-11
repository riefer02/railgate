# 0021. Durable admission, audited outcomes, and an explicit audit loss budget

- Status: accepted
- Date: 2026-12-11

## Context

The gateway keeps two per-call records, and they deliberately differ:

- The **call ledger** ([ADR 0007](0007-call-ledger.md)) is durable and
  synchronous. It records the admission decision, the sequence, the cost, and
  the chain hash before dispatch. A ledger failure denies the call.
- The **data-plane audit** (`data_audit_events`) records the call outcome —
  status, latency, stream completion, and failures that happen after admission.
  It is off the request path and bounded ([ADR 0003](0003-audit-chain.md)); when
  the queue is full or the database is slow, events are dropped and a counter
  moves.

That split answers two different questions:

| Question | Record |
|---|---|
| Was this call allowed to leave the gateway, in what order, and at what cost? | Call ledger |
| Did the call succeed, how long did it take, and did the response finish? | Data audit |
| Who changed a route, key, or tenant? | Control-plane audit chain |

The gap is that the **outcome** question is best-effort while the admission
question is durable. An incident review that finds no audit row cannot tell
"the call never happened" from "the row was dropped". Two answers were on the
table: make outcomes durable, or state the audit's availability contract and
make the loss measurable. This ADR chooses the second and defines the first as
a separate, per-route change.

## Decision

Keep `data_audit_events` off the request path and bounded. Do not add a
synchronous audit write to every request.

State the contract instead:

- **Admission is durable.** For a route that opts into a sequence policy, the
  ledger row is evidence. A missing ledger row means the call was not allowed.
- **Outcomes are operational evidence with a loss budget.** A missing audit row
  means the outcome is *unknown*, not that the call succeeded. This is the
  sentence operators must apply during an incident.
- **The loss is measured, not implied.** Every event that reaches the sink is
  counted once, on one side of the boundary, unless the process dies with it in
  flight:
  - `gateway_data_audit_events_total` — rows written to `data_audit_events`;
  - `gateway_data_audit_dropped_total{reason}` — events that did not enter the
    queue, split into `full` (backpressure) and `closed` (the writer task is
    gone, which is a defect rather than load);
  - `gateway_data_audit_write_failures_total` — events that entered the queue
    but did not reach the table.

  The loss ratio is
  `(dropped + write_failures) / (written + dropped + write_failures)`, so a
  failed insert is in the same budget even though the event had already left the
  queue. Events still queued when a process is killed, or lost when a shutdown
  drain times out, are outside the ratio: the counters die with the process, and
  `gateway_data_audit_shutdown_timeouts_total` is a separate alert. That is a
  known blind spot, not a claim that the budget covers a crash.

- **The budget is explicit.** At most 0.1% of routed requests may lose their audit
  row over six hours, and any `reason="closed"` drop is a bug. The default queue
  is 1,024 events with a 100-row batch; a 10k-call/s site absorbs roughly a
  tenth of a second of writer stall before dropping, which is the intended
  shape: short stalls are free, a database outage is not.
- **Shutdown drains.** A deploy stops accepting requests first, then gives the
  writer the remaining drain budget. A timeout is
  `gateway_data_audit_shutdown_timeouts_total`, not a silent loss.

## Why not a durable outbox

The control-plane audit uses a durable `audit_outbox` ([ADR 0006](0006-credential-store-ownership.md))
because control-plane mutations are low-volume and losing one hides a policy
change. Per-call data is a different volume class.

| Alternative | Why not |
|---|---|
| **Synchronous audit insert per request** | Puts Postgres on every route's path, doubles the write for opted-in routes (which already write the ledger), and turns a database blip into a latency spike for callers who did not ask for that trade. |
| **Durable audit outbox** | Moves the same queue into a table. The writer can still fall behind; the backlog then grows without bound, and a second drain lifecycle and dead-letter path come with it. It buys durability at the cost of a new store sized for per-call data whose whole purpose is to avoid the request path. |
| **Write the outcome into the ledger row** | The row is already chained and hashed before dispatch. Updating it would break the chain; a second chained outcome row per call changes the one-row-per-call accounting and doubles the synchronous writes. |
| **Retry a dropped event in-process** | There is nowhere to put it: the queue is full, which is why it was dropped. A retry loop would block the request path or duplicate the same pressure. |
| **No metric, "best effort" in the docs** | Hides the loss. An SLO needs a numerator and a denominator. |

## Consequences

- The ledger and the audit are complementary, not redundant. An auditor uses
  the ledger for admission and the audit for outcome; neither is a substitute
  for the other.
- A dropped audit row is an unknown outcome, not a success. The runbook says so
  and the alert names the loss ratio.
- [ADR 0022](0022-outcome-completeness.md) measures the remaining gap: it joins
  the durable ledger to the audit row and reports admitted requests with a
  known, pending, or unknown outcome. It deliberately does not add the
  synchronous outcome write.
- A route whose contract requires durable outcomes cannot get them from config.
  It needs a ledger extension: an outcome row linked to the admission row, in
  the same per-run chain, written after the response completes. That is a new
  design, not a switch, and it would be opt-in for the same reason the ledger
  is.
- The same reasoning applies to the runtime: job lifecycle evidence is durable
  and can be sealed into a signed archive; operational metrics are not.

## Revisit when

- a contract requires call outcomes as auditable evidence — then extend the
  ledger with an outcome row (new ADR, migration, and per-route opt-in);
- the six-hour loss ratio exceeds the budget repeatedly — then the first lever
  is queue depth and batch size, the second is a dedicated audit database or
  sink, and a synchronous write is still the last resort;
- `reason="closed"` appears — then fix the shutdown order; it is never normal.
