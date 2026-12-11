# 0022. Outcome completeness is measured by a join, not a second write

- Status: accepted
- Date: 2026-12-11
- Builds on [ADR 0021](0021-call-outcomes-and-audit-loss.md)

## Context

ADR 0021 kept the data-plane audit best-effort and made its loss measurable.
That answers "how much did the queue drop?" but not the question an operator
asks next: **of the calls the gateway admitted, how many have a recorded
outcome at all?**

There are two ways to answer it:

1. write a durable outcome row for every call, on the request path; or
2. treat the durable ledger as the denominator and the existing audit row as
   the numerator, and count the difference as `unknown`.

The first is the long-term evidence design (a per-route, per-call outcome row).
It doubles the synchronous write for opted-in routes, adds a second failure
mode after dispatch, and still cannot cover a crash between upstream completion
and the commit. It is not the first step.

## Decision

Measure completeness before duplicating the write.

- **Admission is the denominator.** For a route whose admission evidence
  matters, set `sequence.require_run_grant=true`. Every tool call then needs a
  valid issuer-signed `railgate_run_id`, so a ledger row is mandatory. Startup
  warns for every sequence route that has not set it; the warning names the
  route and the fix.
- **The audit row is the numerator.** Join `call_ledger` to
  `data_audit_events` on `(tenant_id, request_id)`. Admission has a durable
  request id; the audit row carries the same one. A request that is younger
  than the settle window (default five minutes) is **pending**, not unknown,
  because its response may still be in flight.
- **`unknown` is explicit.** `unknown = settled admitted requests - known
  outcomes`. `unjoinable` counts ledger calls whose request id is missing, so
  a broken join cannot hide as a success.
- **Report it three ways, from one query:**
  - `api-gateway admin ledger outcomes --tenant … --hours … --settle-seconds …`;
  - `GET /v1/ledger/outcomes?tenant=…&hours=…&settle_seconds=…` on the admin
    listener (`audit:read`);
  - the governance card on the operator dashboard, using a one-hour window
    cached for sixty seconds so the five-second page poll never becomes a
    five-second database query. The card also names how many sequence routes
    do not require a run grant, so the conditional denominator is visible next
    to the report.
- **No new hot-path write.** The report is read-only. The audit keeps its
  bounded queue and drop metric; the completeness report makes the resulting
  gap visible against a durable denominator.

The join is per request, because the audit row is per request. A JSON-RPC
batch is one outcome for several calls; per-call outcome evidence is the
Step 3 design, not this report.

## Fleet signal

Added 2026-12-11. A per-replica dashboard card cannot answer a fleet question,
so every replica samples the same one-hour report every five minutes and
exports:

- `gateway_ledger_outcome_settled_requests`
- `gateway_ledger_outcome_unknown_requests`
- `gateway_ledger_outcome_unknown_ratio`
- `gateway_ledger_outcome_unjoinable_calls`
- `gateway_data_audit_enabled`

`OutcomeCompletenessBudget` fires at a ratio above 1% for 30 minutes at warning
severity. It uses the ratio directly, so there is no division and no `NaN` when
a deployment has no settled requests. `OutcomeUnjoinableCalls` fires on any
unjoinable call for 30 minutes: a ledger row without a request id can never be
matched to an outcome, which is the same condition that makes the CLI exit
non-zero. Every replica publishes the same global numbers, so both rules
aggregate with `max by ()`: identical values must not add up, and a stale
healthy replica must not dilute a real gap.

With `DATA_AUDIT_ENABLED=false` the completeness series are absent by design;
only the 0/1 switch is exported. An alert cannot page on a measurement the
deployment opted out of. Production now refuses to start with audit off: an
unaudited production deployment makes every guarantee on this page vacuous, so
it is a configuration error rather than an advisory. The opt-out remains for
development. The sampler runs whether or not the admin listener is enabled,
because an alert that silently never fires is worse than no alert. The
dashboard keeps its own sixty-second cache; both read the same report shape.

## Consequences

- An operator can now say "of 10,000 admitted requests, 9,997 have an outcome,
  2 are pending, and 1 is unknown" instead of "the queue dropped something."
- The number is honest about its own limits: a request in flight longer than
  the settle window is counted as unknown, and a crash before the audit write
  is indistinguishable from a drop. Both are visible as unknown, which is the
  correct operational answer.
- Admission policy and outcome measurement are separate controls. The first is
  a route setting; the second is a read-only report. Neither changes the
  request path.
- The dashboard's governance card degrades when the report has an unknown or an
  unjoinable call. The six-hour 0.1% alert from ADR 0021 remains the write-loss
  SLO; the card is the local, one-replica view and
  `OutcomeCompletenessBudget` is the fleet completeness signal.
- [ADR 0023](0023-production-evidence-contract.md) states the production
  contract these tiers serve: admission is fail-closed, edge outcomes are
  durable but best-effort and measured, and per-call durable outcomes wait for
  a contract.
- Domain success is still the runtime's record. A gateway `200` with a
  JSON-RPC tool error is an edge success; the runtime job state and evidence
  answer whether the work was correct.
- The report needs two indexes: `call_ledger (tenant_id, occurred_at)` and a
  partial `data_audit_events (tenant_id, request_id)`. They are the only schema
  change; no new table and no new writer.

## Revisit when

- a contract requires **per-call, zero-loss** outcome evidence — then add the
  per-route outcome row (new ADR, migration, and an explicit `unrecorded`
  state), accepting the extra commit and the remaining crash window;
- the one-hour dashboard query is too expensive at fleet scale — the sampler
  already exists for alerting; then let the dashboard read the sampler's last
  sample instead of querying on demand, leaving the CLI and HTTP report on
  demand;
- batches need per-call success — then the audit row must either carry one
  status per call or the outcome row must be per call.
