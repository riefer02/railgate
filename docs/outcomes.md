# Outcomes, refusals, and the billing unit

An **outcome** is what an agent produced for one job: an artifact, a refusal, an
escalation, or a failure. It is the unit the eval loop scores and the unit cost
is reported against. The call ledger stays the cost side; the outcome is the
result side.

This page defines the generic model in the open-source repo. Pricing, currency,
margin, and the decision to charge are private policy. The repo stores a neutral
label and never infers a price from it.

## Statuses

`artifacts.status` is one of:

| Status | Meaning | `produced_at` | Billable by default |
|---|---|---|---|
| `produced` | The agent returned a usable output. | set | only if `billing_unit` is set |
| `refused` | The agent deliberately declined because the evidence did not support an answer. | null | no |
| `escalated` | The agent handed the case to a human because it could not decide within policy. | null | only if `billing_unit` is set |
| `failed` | The run failed. | null | no |

A refusal is not a failure. It is a valid result with a reason and a handoff, and
it is often the correct output for a document-heavy workflow. Treating it as a
failure hides the most important signal.

`reason` and `handoff` are bounded, printable text (1–512 characters). `reason`
answers "why did it stop"; `handoff` answers "who has it now." Both are nullable,
but an escalation without a handoff is a dead end, so the caller should set one.
A failed outcome cannot carry a billing unit.

A runtime job has **one non-failed outcome**. Produced, refused, and escalated
rows are mutually exclusive per `(tenant, runtime_job_id)`; the database and the
service both enforce it.

## The neutral billing unit

`artifacts.billing_unit` is a nullable label chosen by the caller:

- `NULL` means the outcome is not billable.
- A value such as `artifact` or `review` names the unit a private pricing layer
  may charge for. The repo does not know what it costs.
- The allowed shape is 1–64 lowercase ASCII characters from `a-z`, `0-9`, `_`,
  `.`, `:`, `-`. The check is in the database and in the service, so a typo
  cannot become a new invoice line.

The rule is: **the status says what happened; the billing unit says what may be
charged; the price is someone else's table.**

A refusal usually carries no unit. A human review of a refusal may carry
`review`, if the private policy charges for the review. That is a product
decision, not a schema decision.

## Registering an outcome

```bash
api-gateway admin accounting artifact \
  --tenant acme --principal oauth:alice --batch rfi-2026-12-12 \
  --kind rfi-response --status refused \
  --reason missing_revision --handoff "product design"
```

For a billable produced artifact:

```bash
api-gateway admin accounting artifact \
  --tenant acme --principal oauth:alice --batch rfi-2026-12-12 \
  --kind rfi-response --status produced --billing-unit artifact \
  --external-ref rfi-1042
```

`admin accounting report` shows each outcome's status, billing unit, reason,
handoff, attempts, and cost. It also groups the batch by billing unit, so a
`review` unit is visible beside `artifact`. `admin accounting attempt` links
ledger calls to that outcome, so the cost of a refused attempt is still recorded
even when no artifact is produced.

## What the eval loop reads

For each outcome:

- `status` — was it produced, refused, escalated, or failed?
- `billing_unit` — is it chargeable, and in what unit?
- `cost_micros` — what did the attempts cost?
- `quality` — the daily score and any human verdict.

The eval layer can then report pass rate, refusal rate, escalation yield, cost
per outcome, and the human override rate without a second data model.

## What stays private

- Prices, currency, invoices, and settlement.
- The reason codes and handoff policy for a refusal.
- The judge, the rubric, the eval cases, and the model/prompt versions.
- The decision to charge for a review.

The open-source repo defines the vocabulary and stores the row. The private
integration decides what it is worth.

## Related

- [ADR 0016](adr/0016-output-quality-and-accounting.md) — output provenance,
  accounting, and quality.
- [Architecture](architecture.md) — one owner per aggregate.
- [Runbook](runbook.md#register-and-review-runtime-outputs) — registration and
  review.
