# 0023. The production evidence contract

- Status: accepted
- Date: 2026-12-11
- Builds on [ADR 0007](0007-call-ledger.md), [ADR 0021](0021-call-outcomes-and-audit-loss.md),
  and [ADR 0022](0022-outcome-completeness.md)
- Respects [ADR 0008](0008-agent-runtime-boundary.md) and
  [ADR 0018](0018-fleet-metrics.md)

## Context

ADR 0022 measures the gap between durable admission and best-effort outcomes.
That leaves two questions open:

1. Should the gateway write a durable outcome row for every call (Step 3)?
2. Should something join gateway admission to runtime execution end to end?

The temptation is to answer both with "write more, join everything." That
answer confuses auditability with zero loss, and it crosses a boundary the
architecture deliberately draws.

The deciding asymmetry is where the side effect happens:

- **Admission is recorded before dispatch.** A failed write can deny the call,
  so admission can be fail-closed and genuinely gap-free.
- **An outcome is recorded after dispatch.** The call already happened. A
  failed write cannot deny it without lying, cannot retry without adding
  latency, and cannot drop silently without creating the gap. No design removes
  that; a durable outcome only shrinks the window and makes it explicit.

## Decision

Production evidence has three tiers with explicit guarantees.

### 1. Admission is durable and fail-closed

For a route whose evidence matters, set `sequence.require_run_grant=true`. The
ledger row is written synchronously before dispatch; a write failure denies the
call. The row is hash-chained and covered by signed anchors. Startup and every
route-table install warn for sequence routes that leave this optional
(ADR 0022).

This tier is the only one that can promise "no call happens without a durable
record," because it runs before the side effect.

### 2. Edge outcomes are durable but best-effort, and measured

The data-plane audit row is the edge outcome. It is written after the response
completes, through a bounded queue, and may drop under overload or crash.

Guarantees:

- **Production must audit.** `DATA_AUDIT_ENABLED=false` fails configuration
  validation when `APP_ENV=production`. An unaudited production deployment
  makes every outcome report vacuous, so it is not a supported production
  configuration. Development keeps the opt-out.
- **The gap is measured against a durable denominator.** ADR 0022 joins the
  ledger to the audit row; `unknown` and `unjoinable` are explicit.
- **The gap is budgeted and alerted.** ADR 0021 covers write loss;
  `OutcomeCompletenessBudget` and `OutcomeUnjoinableCalls` cover completeness.
- **The CLI and HTTP report fail on a gap**, so an operator can gate a periodic
  check.

The honest statement is not "every call has an outcome." It is: *every admitted
call is counted, and one without an outcome is reported as unknown rather than
silently treated as success.*

### 3. Per-call durable outcomes are deferred

Step 3 is not part of the production contract today. It is triggered by a
requirement, not by the existence of the metric:

- a contract or regulator requires per-call, zero-loss outcome evidence;
- accounting needs per-call status rather than per-request status;
- batch-level accountability requires one outcome per tool call; or
- `unknown`/`unjoinable` exceed the budget in real traffic.

If triggered, the shape is:

- insert a `pending` outcome row in the **same transaction as the admission
  ledger row**, keyed by `(tenant_id, principal, run_id, seq)`, so every
  admitted call has a row from the start;
- update it to terminal after the response;
- sweep stale `pending` rows into an explicit `unrecorded` state after a bound;
- state in the next ADR that the terminal update is best-effort and the crash
  window is between the upstream response and the commit.

The ADR must not describe this tier as zero-loss. It is per-call, explicit, and
narrower — not equivalent to admission.

## Separation of concerns

The gateway owns admission and the edge outcome. The runtime owns execution,
terminal state, approvals, and its evidence journal. ADR 0008 forbids the
gateway from reading runtime tables, and that boundary is why the gateway can
be reasoned about in isolation.

Therefore:

- **No cross-plane join.** A report that joins `call_ledger` to runtime `jobs`
  in the gateway would break the boundary and duplicate a signal the runtime
  owns.
- **Correlate, don't join.** The gateway already stamps every proxied request
  with `x-request-id`. The runtime persists it as `gateway_request_id` on the
  job and includes it in the evidence envelope. One id ties admission evidence
  to execution evidence for forensics, without either side reading the other's
  tables.
- **Execution completeness belongs to the runtime.** `runtime_jobs{state}`,
  queue and runnable age, retries exhausted, lease requeues, and evidence-emit
  failures already answer "did accepted work reach a terminal state?" The
  gateway does not need to answer it again.

For synchronous MCP tool calls there is no runtime job; the edge outcome is the
terminal outcome. The end-to-end question exists only for job-creating routes.

## Consequences

- "Auditable" means a stated guarantee plus detection of its violation, not the
  belief that a post-dispatch write can be made as reliable as a pre-dispatch
  one.
- Production cannot run unaudited, so the outcome report and its alerts are
  unconditional there.
- `unknown` remains the correct operational answer for a crash, a queue drop,
  or a response that outlives the settle window. It is measured and alerted;
  it is not hidden.
- The gateway hot path gains no new commit after dispatch.
- End-to-end forensics use one correlation id and two reports, not one joined
  table.
- Step 3 remains a deliberate, contract-driven decision instead of an
  accumulating debt.

## Revisit when

- a contract requires per-call, zero-loss evidence (then tier 3 above);
- billing or settlement must key on per-call status;
- the completeness budget is breached repeatedly in real traffic;
- an operator needs one joined view rather than two correlated reports — and
  even then, the join should be built where the execution state lives, not in
  the gateway.
