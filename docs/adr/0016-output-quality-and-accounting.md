# 0016 — Output provenance, accounting, and quality

## 1. Execution provenance

Each runtime deployment can declare `RUNTIME_MODEL_ID`,
`RUNTIME_PROMPT_REVISION`, and `RUNTIME_TOOL_POLICY_VERSION` together.
Use opaque revision identifiers. The runtime saves the tuple at admission,
copies it to evidence, and refuses new dispatch under a different tuple.
Recovery of recorded outcomes still works. Legacy jobs and deployments
without labels retain unknown provenance. Enable the labels after all replicas
have upgraded. The labels describe the deployed configuration and rely on
operators to keep it accurate. The reference connector executes a deterministic
read and summary. A label does not attest to an external model invocation.
The reference connector sends the admission labels and job ID with its requests.
The gateway treats header labels as assertions. Its ledger hash covers those
labels through audit detail. Runtime labels stay outside the approval hash.

## 2. Artifact costs

The manual accounting path lets an operator register an artifact and copy its
originating ledger rows into a batch. Automatic runtime registration is described
in section 9. Use the runtime job ID when there is a
job so the artifact can be joined by tenant and job ID to authoritative
provenance. Artifact time is the time the operator records production.
Registration is independent of dispatch and late registration can place an
artifact in a later billing window. A stable external reference prevents
duplicate registrations in the artifact namespace. With no reference, confirm
whether a prior registration succeeded before retrying. Ledger coordinates,
decisions, recorded costs, and asserted provenance labels are copied before
retention. An attempt can
belong to a batch without a resulting artifact. An attempt with a known
output can be linked to that output.

Denied calls count as attempts and contribute their recorded cost of zero.
An allowed attempt that fails downstream still carries its admitted cost.
A retry is a distinct attempt carrying its own recorded cost. The batch's cost per
produced artifact shares the cost of unsuccessful attempts across produced
artifacts. A batch with no outputs has no calculated cost per artifact. The
ledger's cost is the configured admission charge. Actual provider settlement
requires evidence from the provider.

## 3. Fixture gate

Seven reference cases cover the normal CI path. The nightly gate also runs
sixteen held-out cases. The gate expects the exact declared behavior including
correct item counts, missing item arrays, malformed responses, and summaries.
Revise held-out cases through independent review to preserve their value.
These fixtures cover deterministic prompts and tool behavior. An integration
that adds a generative model must supply its own representative cases and
quality criteria.

## 4. Principal ceiling

A tenant can schedule a cost ceiling for each principal starting the following
UTC day. Calls in different runs charge the same database counter for an active
ceiling. Charging shares the ledger transaction, so a concurrent overspend
cannot commit. An over-budget batch uses the existing ledger failure response
and leaves all its run counters unchanged. This preserves the gateway handler
and sacrifices partial acceptance and a dedicated entitlement error for this
failure. The ceiling covers opt-in calls with a configured charge. Zero-cost
and unmetered routes remain outside the ceiling. The UTC boundary can allow
two days' spending in quick succession. The rolling ceiling is deferred.
A small-bucket design would bound the burst at the cost of retaining recent
principal spend and rounding the oldest bucket.

## 5. Price history

Record one effective price per tenant, unit kind, and UTC effective day.
Invoices select one unit kind for one inclusive billing period and use the
rate known at the end of the closed invoice day. Each unit kind represents a
separate pricing agreement. Artifact billing counts produced artifacts once,
while call billing counts allowed call units. Existing prices are retained,
and a new agreement leaves historical cost rows untouched. Call invoices
require retained ledger facts or a corresponding archive. Export invoice
inputs before ledger retention removes them. Currency identifies the
agreement. Conversion, settlement, and margin calculations remain external.

## 6. Service reconciliation

Read the two databases separately and match within tenant. The admission feed
requires a route dedicated to job creation and a retained successful `202`
audit row. Current deployments join on the job ID returned by the runtime and
classify a replay separately. Older rows can use a matching issuer-supplied
parent claim. Shared identifiers can be ambiguous,
and two independent snapshots plus asynchronous audit delivery can briefly
produce apparent gaps. Use closed reporting windows and review the report
before enabling alarms. The report reads one day on either side of the
reporting period to identify cross-window matches. Retention cutoffs and
refund or non-billable classifications must come from operator evidence.
Matching totals is never used to infer an explanation.

## 7. Corrective events

A named operator with `ledger:correct` appends one correction linked to an
existing row hash in the existing chained admin audit trail. The original
sequence, counters, cost, and hash remain available. The reason is a
controlled code. A correction records a disposition and does not itself issue
a refund or change a spend counter. Read the correction through `audit:read`.
Archive corrections before the existing audit retention deadline. Database
recovery has a separate restore procedure for outages or compromised data.

## 8. Daily quality

Run the scorer after the previous UTC day closes with one transient
observation per produced artifact. Rules check every output's shape.
Evidence checks examine exactly ten percent rounded up and validate cited
ledger references. Cited evidence must belong to the artifact. That check
does not verify each factual assertion in a summary. Fifteen high-priority
assignments rank a rules-based uncertainty weight times observed cost.
A database-seeded random draw supplies up to fifteen unranked assignments
from the entire eligible set, and assignments can overlap. One human verdict
is shared when the same artifact appears in both slices. The journal saves
identifiers, verdicts, reason codes, reviewers, and timestamps.
Trusted local review operators supply the reviewer identifier through the CLI.
The runtime collector feeds summaries and structured extractions into the
same scorer. Section 9 describes their rule and evidence contracts.
The scorer buffers up to eight MiB of observations per day. Larger batches
require a streaming scorer.

The correction rate counts known corrected outputs over all scored outputs
and is a lower bound when reviews are incomplete. The silent-error rate
uses reviewed randomly selected outputs that passed daily rules. The trend
includes sample coverage. Fifteen reviews can surface a doubling when the
underlying rate is high enough. They cannot estimate a precise rate or
reliably detect a doubling at a low baseline. A nightly cadence leaves a
morning regression invisible until the next day. The release gate remains
the primary control.

## 9. Output shapes and automatic registration

The output adapter classifies the runtime's successful terminal outcome and
projects it to the daily scorer with its evidence references. A summary is
bounded printable text and its release gate compares the exact answer. An
extraction is a bounded map of field identifiers to scalar answers. The
reference connector produces a field inventory as its structured extraction.
Each value describes the field's presence and JSON type. The held-out gate
compares keys and values structurally, allowing differences in JSON key order.
The scorer stores the same rule and evidence verdicts for both shapes.
Reference outputs cite retained allowed attempt coordinates. An output with
no coordinates fails a sampled evidence check. Rules, field semantics, and
fixtures can vary by document type within the same shape.

The gateway observes the runtime's successful, non-null outcomes through a
read-only Postgres connection. The runtime commits completion in its own
database, independently of accounting. A gateway transaction registers the
artifact and copies the attempt rollup. A transaction lock on the tenant and
runtime job ID serializes observers and manual registration. The operator
records a one-time cutover after handing off manual runtime registration.
Only completions at or after the cutover are eligible for automatic billing.
Earlier completions can have manual artifacts with no job link, so replaying
them would risk billing twice. A uniquely linked eligible artifact is reused.
The attempt rollup reads both ledger sources and durable copies. It can
attach a previously copied attempt in the same batch. Reconciliation reports
ambiguous job links and attempts assigned to a different batch.

The runtime commits the job, tenant, subject, completion time and output
shape to an append-only journal in the same transaction as the terminal
outcome. These records outlive job retention and keep missing artifacts
visible after an outage. They omit the outcome payload. If the job
expired before scoring, its output gets a failed rules verdict. The observer
pages and replays the completion records. This trades repeated reads and
retained metadata for recovery through a read-only connection. Failed and
cancelled runtime jobs produce no artifact.

Registration takes a shared tenant period lock before reading the clock.
Artifact invoicing and daily scoring take the exclusive lock. A registration
that commits across midnight is visible to a closer for the preceding day.
The scoring collector can race an in-flight registration outside the lock.
The scorer rejects that incomplete batch, and rerunning collection includes
the missing observation. Registration records the current open day, so
delayed recovery can place an output in a later billing window.

Attempts bind tenant, ledger principal, and the runtime job ID as run ID.
New automatic records use the runtime's OAuth subject in the gateway's
principal namespace. Legacy jobs without a subject have unknown attribution.
The reference connector uses GET, so an output without metered MCP calls
produces a zero-attempt rollup. The observer can recover invoice inputs
from a retained export after raw ledger pruning.

## 10. Reviewer access

The existing admin listener serves a static review page. The page keeps the
named reviewer token in memory and calls the shared queue and verdict service.
The service records the same verdict and audit action as the CLI. The browser
uses the token name as the reviewer. The CLI records its local actor and the
explicit reviewer identifier. An overlapping assignment shows both slices
and accepts one decision. The queue exposes artifact identifiers, evidence
coordinates, and rule verdicts. Reviewers who need the underlying output use
their existing access to it.

## 11. Invoice input retention

The whole-run ledger policy defaults to the existing 90-day deployment
setting. Tenants can set 30 through 36,500 days. The legacy zero deployment
setting keeps runs indefinitely for tenants without an override. Artifact
rows, copied attempts, prices, manifests, and closed invoices remain
available independently of raw ledger retention.

Export a run's invoice inputs before pruning. The export saves a durable
canonical payload with the exact run head, call facts, related artifact
metadata, and available prices. The manifest records its SHA-256 digest,
and the chained admin audit event anchors that digest. A failed delivery of
the export response leaves a retrievable manifest. A new ledger entry makes
the prior manifest insufficient for pruning. The worker records a refusal
for an expired head without a matching manifest, leaves the run intact,
and continues through the batch. Keeping exports in Postgres preserves
invoice inputs at the cost of retaining a smaller copy of the ledger.
Exports take the run lock while capturing inputs. A rollback refuses to drop
the archive if any call input is absent from the raw ledger.

Call invoices require both a retention window and an independent coverage
date. The default coverage begins on the first full UTC day after the guard's
coverage migration. Older periods require an audited operator attestation
that the inputs have been verified. Widening retention cannot extend coverage
by itself. Closed invoices remain readable.

The anchor covers a future cold archive if the retrieved payload bytes
match the anchored digest. Moving the payload would require independent
confirmation of durability and a successful read and digest check before
removing the database copy.

## 12. Other billable units

**Bill the thing the customer can point at and count themselves.** A unit
needs a stable business identifier, a visible count, and an agreement about
what counts again. Pick a single unit for each billed activity so a document
and its output cannot incur two charges for the same work.

| Candidate | Who can verify it | Retry treatment | Relationship to artifact billing |
| --- | --- | --- | --- |
| Page | A customer can count pages in a fixed, submitted file. A renderer has to define what a page means for reflowable or unpaginated sources. | Bind to the original revision and a stable page index. An internal retry consumes no additional page. A different render may change the count without any change to the source. | Often charges for the same work as the artifact derived from those pages. The agreement would need to choose one basis. |
| Source document | The submitter can compare distinct accepted source IDs and revisions against their submission manifest. The service must show how revisions and duplicates were classified. | Meter an accepted source revision once. Request replay, worker retry, and regenerating the resulting output reuse that identity. A genuinely new revision can count once under the agreement. | A defensible alternative when intake itself is the deliverable. Where the output is the deliverable, artifact billing already represents that work. |
| Megabyte stored | A customer can measure their original files. Replicas, compression, derived data, and stored duration require service-side measurement and definitions. | Idempotent writes should preserve the stored byte count. Duplicate copies and intermediate writes otherwise inflate usage. | Storage would need a separate service with a visible inventory and defined measurement interval. As a processing charge it is difficult to distinguish from the artifact price. |
| Minute of compute | The operator can inspect worker timings. The customer can observe elapsed time, which includes queueing and does not establish CPU or accelerator consumption. | Internal retries increase operator cost. Charging them also makes bills depend on service reliability and scheduling. | It typically charges for the same production work already represented by an artifact. |

Recommend **source document** only for an intake agreement that exposes a
customer-verifiable manifest of accepted revisions. Stable revisions make the
unit auditable for batches that produce multiple outputs or none. Pages need
rendering rules, stored bytes need an independent storage product, and
compute time is best kept as an internal cost measure. The available unit
kinds stay `call` and `artifact`.
