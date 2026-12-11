# Architecture

Railgate is two deployables: the governed HTTP/MCP gateway in `src/` and the durable agent
runtime in `runtime/`. They share a contract in `schemas/`, not a database or process.
This is the map an owner needs before changing something. It states the boundaries the
code relies on, who owns each piece of mutable state, and the checks that keep both true.
It is not a tour: each section ends in a rule you can be held to.

`AGENTS.md` holds the short list of invariants; this file explains them.

## The request path is a contract

```
client
  │
  ▼
request id → CORS/Origin → metrics → trace → panic guard → deadline → body limit
  │
  ▼
reject unsafe path → IP limit → authenticate → tenant limit → user limit
  → resolve route → authorize scopes → MCP policy → run sequence/ledger
  → upstream auth → bulkhead → breakers → proxy → audit at body completion
  │
  ▼
allowlisted upstream
```

Layer order in `src/app.rs` is not a style choice. The request id exists before anything
logs, the deadline covers body reads, and a panic becomes an envelope instead of a dropped
socket. Moving a layer silently changes one of those properties.

The pipeline order in `src/routes/upstream.rs` is equally deliberate: authentication runs
before route resolution so an unauthenticated caller cannot probe which prefixes exist,
and the IP limiter runs before the correlation-id parse so a malformed header cannot skip
the only control that applies pre-auth.

## The runtime boundary

The gateway is an ingress control point, not an execution engine. A separate agent
runtime owns jobs, workers, lease-based retries, cancellation, execution evidence,
approval admission/decision/consumption, and durable progress checkpoints. The runtime
exposes its job API on its own listener; the gateway can proxy it as a normal configured
upstream route and does not interpret job state. The gateway never owns job state, does
not mint an agent run id, and shares no database with the runtime. The one sanctioned
exception is the accounting artifact observer: it opens a single-connection, read-only
pool (`db::runtime_read_pool`) to the runtime's `output_completion_feed` view to register
completed output artifacts. It never writes to the runtime database. See
`src/admin/accounting/observer.rs`. The
target boundary in [ADR 0008](adr/0008-agent-runtime-boundary.md) has the gateway admit
and grant, proxy the control-plane job API, and record admission evidence; the wire
contract is [`schemas/job-api.v1.yaml`](../schemas/job-api.v1.yaml). The gateway
stamps every proxied request with `x-request-id`; the runtime persists it as the
job's internal `gateway_request_id` and includes it in its evidence envelope, so
admission and execution evidence can be correlated without either side reading
the other's tables ([ADR 0023](adr/0023-production-evidence-contract.md)).

The runtime is the independent `api-runtime` workspace under `runtime/`. It has its
own `Cargo.lock`, its own database, and its own migrations under
`runtime/migrations`; the gateway's `migrations/` never contains runtime tables, and
the gateway gate never builds the runtime. Its seams are `domain` (the pure job model,
the one transition table, and the approval action/hash rules), `contract` (wire DTOs and
evidence, with schema conformance tests), `store` (`JobStore` and `ApprovalStore`, with
Postgres and in-memory implementations), `auth` (`TokenValidator`),
`engine` (`Connector`), `connector` (the read-only HTTP reference), `credentials` (the
job-scoped credential seam), `worker`, `api`, and `evidence`. The
`contract::events` registry owns the durable `runtime.job.*` names, so the
append-only evidence vocabulary is not assembled with `format!`. See
[ADR 0010](adr/0010-runtime-substrate.md),
[ADR 0011](adr/0011-independent-cargo-workspaces.md), and
[ADR 0012](adr/0012-action-bound-approvals.md) for action-bound approvals, and
[ADR 0013](adr/0013-job-scoped-connector-credentials.md) for the connector credential
contract. The
cross-service identity, event, metric, and lifecycle map is [telemetry.md](telemetry.md).

Approval state is runtime-local: `domain/approval.rs` owns the action id and canonical
hashes, and `store/approval.rs` owns `action_intents`, `approval_requests`,
`approval_request_items`, `approval_decisions`, and `approval_consumptions`. The job
state machine has `awaiting_approval`; `AdmissionStore` provides atomic admission and
decision transactions. The API gates configured job types, exposes pending/per-job read endpoints to an
approver role, serves a dependency-free dashboard at `/dashboard` on its operations
listener (never the job API prefix), records
revocation/expiry/outcome events, per-item manifest decisions, and the worker consumes
the approved action under its lease before executing. A connector can return
`NeedsApproval`; the worker parks the job and resumes with the consumed actions.

## Browser assets

Every compiled browser page is TypeScript in [`web/src`](../web/src): the gateway system
health dashboard, the quality review, and the runtime approval console. The build,
type-generation, ESLint, and test-server tooling under [`web/`](../web) is TypeScript as
well; Node 22.18+ strips the types when it runs. `just js-build` bundles each entry into a
checked-in IIFE in the gateway or runtime tree, and the Rust binaries embed those outputs
with `include_str!`. The Docker build still needs no Node.

The API shapes are generated, never repeated. The runtime console imports the types
generated from [`schemas/job-api.v1.yaml`](../schemas/job-api.v1.yaml); the admin DTOs are
exported from the Rust types with `ts-rs`. `just js-types` regenerates both, and
`just types-check` rejects stale bindings. [`scripts/check-web.sh`](../scripts/check-web.sh)
rejects hand-written `.js` in shipped trees, inline `<script>` in compiled pages, and Node
imports in browser source.

## Module map and dependency direction

Solid arrows are compile-time dependencies; there are no cycles in production code.
Tests may import anything.

```
                    ┌──────────────┐
                    │    config    │  (fan-in 9: read-only types)
                    └──────────────┘
                           ▲
   ┌───────────┬───────────┼────────────┬──────────────┐
 state       routing     limits        net           retry
   ▲           ▲
 serve ────────┘
   │
   ▼
 app ──► routes ──► upstream.rs ──► auth, proxy, mcp, audit, limits, routing
                       │
                       └──────────► error (every failure crosses here)

 admin ──► accounts, keys, routes, audit_read  (one aggregate each)
   │            │
   │            └──► auth::store  (credentials)
   ├──► accounting, quality, ledger  (output accounting, review, per-run ledger)
   │            └──► observer: read-only runtime completion feed (the one cross-service read)
   └──► routing  (route compilation rules)
```

Rules checked by `scripts/check-architecture.sh`:

- **`state` is the composition root, and nothing it composes imports it.** `auth`,
  `proxy`, `routing`, `limits`, `retry`, `net`, `mcp` and `error` must not name
  `crate::state`. They take the handles they need (`AuthContext` is the example).
- **SQL belongs to the storage modules.** The data-plane modules never query. The
  control plane owns its own tables; credentials have exactly one owner (ADR 0006).
- **Metric names live in `src/metric_names.rs`.** A literal elsewhere is an unowned
  series that no alert watches.
- **Queries name their columns.** `SELECT *` is rejected; a view that grows silently is
  a read shape nobody reviewed.
- **Re-export explicit names, never a glob.** A `pub use module::*` hides the owner of a
  name from both `grep` and a reviewer.
- **The request path does not touch the filesystem.** Handlers move bytes; they do not
  read or write files.
- **Functions stay under 300 lines.** `clippy::too_many_lines` is denied; an intentional
  exception carries a documented `#[allow]`.
- **`ledger` owns the synchronous call ledger.** It may read the route snapshot and the
  principal, but it must not import `state`; the pipeline passes the pool and the
  identifiers it needs. The audit writer remains the only writer to `data_audit_events`.
- **`canonical` is a leaf.** It sorts JSON keys for the control-plane chain and the call
  ledger; both hash through it so the two encodings cannot drift.
- **`ttl_cache` is a leaf.** The credential cache and the MCP schema cache share it; the
  two callers do not import each other for a utility type.
- **`evidence` is a read-only projection.** It maps the audit read model into the
  cross-service envelope; it owns no state, writes nothing, and may read `audit`. The CLI
  is its only production caller; it must not grow into a second audit store.
- **`admin::outcomes` is a read-only projection.** It joins `call_ledger` to
  `data_audit_events` for the completeness report (ADR 0022); it owns no state and writes
  nothing. The ledger and audit writers remain the only writers to their tables.

The last two are review rules, not automated checks: keep them true in review.

`config` is a leaf and a hub at once: it may only depend on `net` (for egress parsing),
and everyone may depend on it. That is what lets a new setting be added in one file.

## One owner per aggregate

| Aggregate | Module | Sole writer | Notes |
|---|---|---|---|
| Credentials | `src/auth/store/` | `ApiKeyStore` impls | Rotation is one transaction; audit intent commits through `audit_outbox`; see ADR 0006 |
| Routes, upstreams | `src/admin/routes.rs` → `src/routing.rs` | admin (write), compiler (read) | The compiler re-validates every row at boot; the write path applies the same validators |
| Tenants, clients | `src/admin/accounts.rs` | `AdminService` | Status changes are audited, clear every replica's credential cache, and apply to OAuth as well as API keys; the auth store reads only the status columns for OAuth. Deletes are `RESTRICT`ed and reported as 409 |
| Control-plane audit | `src/admin/audit.rs` | append-only hash chain | Drained from the durable outbox; never edited; verified by a command (ADR 0003) |
| Data-plane audit | `src/audit.rs` | bounded queue, batch writer | Off the request path; may drop under the ADR 0003 contract, with the ADR 0021 loss budget. One `DataAuditEvent` field shape; a stored `DataAuditEntry` adds the row id. |
| Call ledger | `src/ledger.rs` | synchronous writer on opted-in routes | Per-run chain; `call_ledger`, `run_state`, `run_tools`; fail closed; see ADR 0007 |
| Configuration | `src/config.rs` | env at boot | Validated once; no module reads the environment |
| Errors | `src/error.rs` | `AppError` | The only way to produce an HTTP failure |
| Metrics | `src/metric_names.rs` | constants | `deploy/alerts.yml` is checked against them |

If a change needs to write a table from a module that is not listed, the answer is a
method on the owner, not a new query. That is how rotation became atomic.

## State ownership

Most request-path state is in-process, per replica, and bounded. The exception is the
opt-in per-run call ledger: `run_state`, `run_tools`, and `call_ledger` live in Postgres
because a run is sequential and its evidence must survive a replica restart (ADR 0007).
There is still no shared mutable state across a module boundary; `ledger` owns all three
tables, and the audit writer remains the only writer to `data_audit_events`.

| State | Owner | Bound |
|---|---|---|
| Route table snapshot | `routing::RouteTableHandle` (arc-swap) | replaced wholesale on version change |
| Compiled upstream clients | `routing::Upstream` (Arc) | one per (upstream, timeout, audience, scope); reused across table swaps |
| Credential cache | `auth::cache::CachedApiKeyStore` | TTL + entry cap, sharded; tombstoned locally; also caches account status for OAuth |
| Breakers | `limits::BreakerRegistry` | `MAX_TRACKED_UPSTREAMS`, cleared at the cap |
| Bulkheads | `limits::BulkheadRegistry` | same cap; permits per upstream |
| Retry budget | `retry::RetryPolicy` | one token bucket per upstream, `MAX_TRACKED_UPSTREAMS` |
| JWKS | `auth::oauth::JwksCache` | TTL + single-flight refresh |
| Exchange tokens | `auth::exchange::TokenExchange` | TTL + (tenant, user, audience) key |
| MCP tool schemas | `mcp::schema::SchemaCache` | TTL + fields per tool |
| Audit queue | `audit::ChannelAudit` | mpsc capacity; drops and counts |
| Audit outbox | `audit_outbox` (Postgres) | drained in bounded batches; commits with the credential mutation |
| Run sequence state | `ledger` (`run_state`) | one row per run; an in-process lock serialises its writers; retained whole |
| Run tool membership | `ledger` (`run_tools`) | bounded by `max_distinct_tools` or the hard 4096-tool ceiling |
| Readiness | `state::Readiness` | TTL + grace; OAuth replicas also require a cached JWKS |
| Outcome completeness | `admin::health::SystemHealth` | one report per replica, refreshed at most once a minute; not on the request path |

Runtime state is separate and never appears in these tables: `runtime/src/store` owns
`jobs` and the approval records (`action_intents`, `approval_requests`,
`approval_request_items`, `approval_decisions`, `approval_consumptions`) in the runtime
database. The gateway has no row and no query for any of them.

Per-replica enforcement is deliberate and measured; see ADR 0005 before making a limit
shared.

## How to change things

**A setting.** Add the field to the relevant `*Config` in `config.rs`, parse it in
`from_source`, validate the relations in `validate`, add an advisory if a safe-looking
value is operationally loud, and update `.env.example` + the README table. One test per
rule. No module reads the environment.

**A route field.** Add it to `RouteRow` and `RouteSpec`, validate it in `routing.rs`
(a public `validate_*` used by both the compiler and `admin/routes.rs`), thread it
through `CompiledRoute` and the OpenAPI document, then add a write-path test and a
compile-path test. Two copies of the rule is how they drift.

**A sequence rule.** Add the field to `SequencePolicy`, validate it in
`mcp::ToolPolicy::validate` (the one validator both the write path and the compiler
call), evaluate it in `ledger::decide` with a fixed `SequenceRule` name, and add a
boundary test plus a ledger row assertion. The rule name is a database value; renaming
it needs a migration.

**A metric.** Add the constant to `src/metric_names.rs` and use it. If an alert should
fire, add it to `deploy/alerts.yml`; the test fails if the rule names a metric the
process does not emit.

**A control-plane mutation.** Add the method to the aggregate module under `src/admin/`,
take `&Actor`, validate before the transaction, write the audit row in the same
transaction (`admin/audit.rs`), expose it in `admin/http.rs` and `admin/cli.rs`, and
document it in `docs/openapi.yaml`. The actor's scope check belongs in the HTTP adapter,
where the credential is known. If the mutation must commit inside the credential store,
queue an `AuditIntent` in `audit_outbox` from that transaction instead; do not follow a
committed mutation with a best-effort write.

**A new module.** It must be reachable without a cycle and must not import `state` unless
it is a composition root. If it owns mutable state, say what bounds it. Add it to this
document's map in the same commit.

## Known limits at organization scale

These are deliberate and documented rather than hidden. Capacity planning should start
here.

- **Every admin listing is keyset-paginated** — keys (per client), upstreams, routes,
  control-plane audit, data audit, and the run ledger: `limit` (default 100, max 1000)
  plus an opaque `cursor`, with the next cursor in the response body. Every sort key is
  immutable (`id`, `created_at`, `occurred_at`, `seq`), so inserts, deletes, and even an
  edit to a route's path prefix cannot move a row across a page boundary.
- **Rate limits and breakers are per replica** (ADR 0005). `RATE_LIMIT_REPLICAS` divides
  the local rate budgets for a static fleet, but uneven load still overshoots and an
  autoscaler moves the divisor. A breaker needs N × its threshold before every replica
  opens.
- **Control-plane writes serialise** on one advisory lock so the audit chain has a single
  writer (ADR 0003). Fine at operator speed; it is not a bulk-import path.
- **Route resolution is indexed by path segment.** A table swap reuses an upstream client
  when its configuration is unchanged, so a route edit does not drain every pool.
- **Control-plane strings are bounded before compilation.** Ids are at most 128 bytes,
  path/rewrite prefixes 2048, upstream base URLs 2048, exchange scopes 1024, methods
  16 × 32 bytes, route scopes 256 × 128 bytes, route tool policy 1 MiB, and API-key
  scope values 128 bytes with the service capping their count at 256. The admin write path and the compiler apply
  the same checks; the database carries matching `NOT VALID` constraints so a SQL
  writer cannot introduce a row the next reload would try to copy unbounded.
- **Data-plane audit is recorded when the response body completes.** A stream that fails
  after its headers is a `deny` with `stream_error` in the detail, not an allowed success.
  A long-lived SSE row is emitted at disconnect. A panic unwound by the outer guard is
  served as a 500 after the draft is dropped, so a panicking request has no audit row.
- **The call ledger is synchronous and opt-in.** An opted-in route pays one Postgres
  transaction per request (or per call in a batch) before dispatch. That is the price of
  evidence; routes without a `sequence` block do not pay it. See the measured p50/p99 in
  ADR 0007.
- **Audit verification is O(rows) and manual.** It pages, so memory is bounded, but a
  multi-million-row chain is a scheduled maintenance job, not a request-time check.
  `admin ledger verify` is the same shape for one run or a tenant.
- **Ledger retention deletes whole runs.** Eligible runs disappear as a unit, so
  every retained chain starts at `seq = 1`. Plain verification walks surviving rows.
  Verification against an independently retained manifest and tip distinguishes
  an anchored run with a confirmed prune tombstone from a missing anchored run.
  [Ledger anchors](ledger-anchors.md)
- **Run count is caller-controlled.** A caller can choose a fresh `X-Run-Id` and create
  another `run_state` row and chain; retention and the tenant/user rate limits bound the
  growth. A fresh run gets new per-run counters. An opt-in daily principal ceiling
  still accounts for configured charges across runs (ADRs 0007 and 0014).
- **The JWKS and exchange caches are per replica.** An IdP outage is absorbed per replica
  and a cold replica re-fetches on first use.
- **Approvals have their own retention window, then cascade.** A terminal job is kept
  until both `RUNTIME_JOB_RETENTION_DAYS` and `RUNTIME_APPROVAL_RETENTION_DAYS` (measured
  from the latest approval activity) elapse; `action_intents`, requests, decisions, and consumptions
  then cascade with the job. Unresolved consumptions hold the job and its history
  until an approver records a verified result. `GET /approvals/export` exists for
  a longer append-only archive. Without one, the database rows remain the only
  record (ADR 0012).

## Enforcement

`just check` is the gateway gate; `just check-all` adds the runtime workspace and the
JSON Schema/OpenAPI check. Pull requests also validate the alert rules,
workflows, and manifests. Image builds and assembled smoke run after merges
to main. Nightly checks add migration round-trips, held-out evaluation, and
the extended stack drills described in [Chaos testing](chaos.md).

| Check | Catches |
|---|---|
| `cargo fmt --check` | formatting drift |
| `scripts/check-architecture.sh` | dependency direction, table ownership, inline metric names |
| `cargo clippy -D warnings` | everything the compiler tolerates |
| `cargo test` | behaviour; `just check` runs the Postgres-backed tests through `test-db` |
| `cargo deny check` | licences, advisories, wildcards, unknown registries |

The architecture script is a set of greps on purpose: a violation is a line in the diff,
not a judgement call. If a rule cannot be expressed as a grep, it belongs in a test or in
`AGENTS.md`.

## Decisions

`docs/adr/` records why the non-obvious ones are the way they are, including what would
make them wrong:

- 0001 replicas and CI
- 0002 MCP resource server
- 0003 audit chain (control plane vs data plane)
- 0004 egress policy
- 0005 replica-local enforcement
- 0006 credential store ownership and atomic rotation
- 0007 synchronous per-run call ledger (supersedes the data-plane paragraph of 0003)
- 0008 agent runtime boundary (target: ingress admits and grants; runtime executes and proves)
- 0009 principal-scoped run identity (a run id is unique per principal, not per tenant)
- 0010 runtime substrate and repository layout (separate service, Postgres state machine)
- 0011 independent Cargo workspaces per service (separate lockfiles and gates)
- 0012 action-bound human approvals (admission, decisions, per-item decisions, revocation/expiry/outcomes, dashboard, retention, checkpoint wired)
- 0013 job-scoped connector credential contract (generic IdP-backed exchange remains open)
- 0014 signed call-ledger anchors and prune tombstones
- 0015 release and recovery (image provenance, rollback, retention)
- 0016 output quality and accounting (sampling, human review, invoices, artifact accounting)
- 0017 record-note dispatch, target receipts, and independent runtime evidence
- 0018 fleet metrics use Prometheus, not a bespoke aggregator

Cross-service correlation and the evidence envelope are specified in
[observability-evidence.md](observability-evidence.md).
