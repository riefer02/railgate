# Runbook

Operational procedures for the gateway. Every command assumes the same environment as the
server: at minimum `APP_ENV` and `DATABASE_URL`; production also needs `AUTH_PEPPER` and
`UPSTREAM_ALLOW_HOSTS`, and audience management needs the `OAUTH_*` block. The CLI talks to
Postgres directly and does not read admin tokens. It does **not** migrate automatically;
run `api-gateway admin migrate` explicitly (or let `serve` apply migrations on boot).
The shell examples use `$ADMIN`, `$TOKEN`, `$AUDITOR_TOKEN`, and `$METRICS_TOKEN`
from your environment; define them from `ADMIN_TOKENS`/`METRICS_TOKEN` first.
`$RUN_ID` is the caller's `X-Run-Id` value, not the gateway request id.

## Health

Open `http://$ADMIN_BIND/dashboard` and enter an admin token with `config:read`. The page
shows one card per subsystem and a JSON snapshot is available at
`GET /v1/system/health`. Use it for a first look; use Prometheus for fleet-wide rates and
history. The same checks are scriptable:

```bash
curl -sf localhost:8080/health   # process alive
curl -sf localhost:8080/ready    # route table fresh; database reachable (or cached)
curl -s -H "Authorization: Bearer $TOKEN" localhost:9090/v1/system/health \
  | jq '{status, checks: [.checks[] | {title, status, summary}]}'
curl -s -H "Authorization: Bearer $METRICS_TOKEN" localhost:8080/metrics \
  | grep -E 'gateway_(requests|circuit|upstream)'
```

`/ready` fails when the route table has not refreshed within its staleness window, when the
compiler rejected the current configuration, when OAuth readiness is enabled and
the replica has no usable JWKS, or when Postgres has been unreachable for longer
than the credential cache can cover. Set `OAUTH_JWKS_REQUIRED_FOR_READINESS=false` only when API-key traffic must stay
in rotation through an identity-provider outage. A short database blip is tolerated on purpose:
the process can still serve from cache, and draining the fleet would turn the blip into an
outage. It does **not** mean the process is unhealthy: keep it running so it can recover.

## Rotate a customer's key

```bash
api-gateway admin key rotate <key-id>
```

Issues a replacement with the same client, scopes, and remaining lifetime, then revokes the
old key in one transaction. An already-expired key is refused (`409`); issue a new key
instead. The token is printed once. If the old key is missing or already revoked, no
replacement is inserted, so you never leave an unprinted active key behind.

## Rotate the key pepper

Set the new value in `AUTH_PEPPER`, move the old value into `AUTH_PREVIOUS_PEPPERS`, and
roll the fleet. New keys use the new pepper; keys issued with the old one keep verifying.
Keep the old pepper until every API key issued under it has been rotated or revoked.
`AUTH_CACHE_TTL_SECS` is irrelevant here: the cached value is a verifier, and every cache
miss or restart must still derive it with the pepper the key was issued under. Removing
the entry earlier makes those keys fail immediately.

## Revoke access

```bash
api-gateway admin key revoke <key-id>
```

Immediate in this process and broadcast to every replica over Postgres `LISTEN/NOTIFY`.
The cache TTL (`AUTH_CACHE_TTL_SECS`) is only the fallback if a replica's listener drops.

Suspend a client or a whole tenant through the control plane. The change is audited and
invalidates that account's cached credentials on every replica immediately, so it does
not wait for `AUTH_CACHE_TTL_SECS`:

```bash
api-gateway admin client suspend acme-app
api-gateway admin tenant suspend acme
```

Reactivate with `client activate` / `tenant activate`. Both actions require the
`tenants:write` admin scope, and `tenant list` / `client list` require `accounts:read`.

Suspension applies to **every** auth method. API keys carry the account status in
the credential row; OAuth has no such row, so the gateway checks the account
status through the same cache and revokes it over the same channel. A tenant
that is suspended therefore stops OAuth traffic too, not only API-key traffic.
If a replica's listener is down, both fall back to `AUTH_CACHE_TTL_SECS`. Deleting an
OAuth-only tenant is not a suspension: the row is gone, unknown is active, and its
tokens are admitted again. Suspend before deleting, or revoke at the identity provider.

During a rolling upgrade, replicas still running the previous build do not understand the
`tenant:`/`client:` invalidation payloads; finish the rollout before relying on immediate
suspension across the fleet. Until then, those replicas fall back to
`AUTH_CACHE_TTL_SECS`.

## Revoke an OAuth user

The gateway does not hold a user directory. Disable the person in the identity
provider, and their access token stops working when it expires. Access-token
lifetime is the revocation SLA for JWT credentials; if the customer requires
immediate revocation, lower the token lifetime or add an introspection/revocation
check in front of sensitive routes, and accept the availability cost.

## JWKS outage or key rotation

Symptoms: OAuth requests return `503 service_unavailable`, logs mention
`JWKS unavailable`, or every token returns `401 invalid_token` after a rotation.

- A `503` means the gateway cannot fetch the issuer's key set and has no cached key
  for the token. Check `OAUTH_JWKS_URI` and the issuer's availability. Do not change
  the gateway's issuer/audience to "fix" an outage.
- An unknown `kid` triggers one refresh per cooldown (`10 s`). A rotation inside that
  window is delayed, not rejected forever.
- A matching cached key can serve requests during a background refresh. After
  `OAUTH_JWKS_MAX_AGE_SECS` (3600 by default), authentication fails closed until
  a refresh succeeds. Background refresh continues for replicas outside rotation.
- Check `gateway_oauth_jwks_age_seconds`,
  `gateway_oauth_jwks_refresh_failures_total`, and alert on
  `gateway_auth_failures_total{reason="oauth_unavailable"}`.

## Token exchange failure

Symptoms: a route with an audience returns `502 upstream_auth_failed`, or `503` on
the authorization server.

Check `OAUTH_TOKEN_ENDPOINT`, the client credentials, and whether the IdP permits
the `audience` and scope. The gateway never falls back to forwarding the inbound
token: that would be token passthrough. Failures are not retried as a tool call.

## Roll back a route change

Route versions are not kept as rows yet, so rollback means re-running the previous
definition. Keep route definitions in version control next to your deploy config:

```bash
api-gateway admin route put billing-v1 \
  --prefix /v1/billing --upstream billing --scope billing:read
```

A replica that fails to load a new table keeps serving the last good snapshot and logs
`route table refresh failed`. One invalid row rejects the whole snapshot, so remove or
disable the routes that reference a host before removing it from `UPSTREAM_ALLOW_HOSTS`,
and apply an `UPSTREAM_REQUIRE_HTTPS` change after the stored URLs satisfy it.

When editing an upstream over HTTP, omit the fields you do not mean to change.
`PUT /v1/upstreams/{id}` preserves the stored `timeout_ms`, `audience`, and
`exchange_scope`; an explicit `null` clears the audience or scope and stops token
exchange for that upstream. The CLI `upstream put` is a full definition and applies
its flag defaults.

## Circuit breaker stuck open

```bash
curl -s localhost:8080/metrics | grep gateway_circuit_open_total
```

The breaker re-probes after `CIRCUIT_COOLDOWN_SECS`. If it keeps reopening, the upstream is
still failing; fix the upstream or raise `CIRCUIT_FAILURE_THRESHOLD` temporarily. Restarting
the gateway also resets breakers, because they are in-process.

## Who changed what

```bash
api-gateway admin audit list --limit 50
curl -s "$ADMIN/v1/audit?limit=50" -H "Authorization: Bearer $TOKEN"
```

Rows carry the actor bound to the admin token, the action, the subject, the source IP, and
the request id from the response. Tokens can be scoped (`config:read`, `keys:write`, …), so
`actor` answers *who* and the token's scopes bound *what they could do*. A `route.put` row
includes the `sequence` policy when one is present, so a budget or flow-rule change is
visible in the control-plane trail.

## Audit integrity

```bash
api-gateway admin audit verify
```

Walks the control-plane chain from the oldest retained row and exits non-zero at the first
row that does not verify. Rows written before the chain (or by a replica that had not been
upgraded) are counted as outside the chain, not trusted. A mixed-version rollout can
therefore look like a break until every replica runs the current version: verify after the
upgrade, not during it. The chain is unkeyed and anchored at the oldest retained row, so it
detects edits and reordering, not a writer who recomputes the suffix or prunes the head.

Credential mutations queue their audit intent in `audit_outbox`. A row that fails five
times is left in place with `attempts` and `last_error` set, stops blocking later rows, and
raises `gateway_audit_outbox_dead_lettered_total`. Inspect it with:

```sql
SELECT id, actor, action, subject, attempts, last_error
FROM audit_outbox
WHERE attempts >= 5
ORDER BY id;
```

A backlog is `gateway_audit_outbox_pending`; it should return to zero within a second on a
healthy database.

## Decommission

Delete from the leaves up; foreign keys refuse to orphan rows, so a wrong order returns
`409` rather than losing data.

```bash
api-gateway admin route rm billing-v1
api-gateway admin upstream rm billing     # 409 while routes still reference it
api-gateway admin key revoke <key-id>
api-gateway admin client rm acme-app      # 409 while keys still exist
api-gateway admin tenant rm acme          # 409 while clients OR routes still exist
```

To take a route out of service without deleting it, re-register it disabled:

```bash
api-gateway admin route put billing-v1 --prefix /v1/billing --upstream billing --disabled
```

## Audit retention

`AUDIT_RETENTION_DAYS` (default 90) prunes `audit_events` at boot and every six hours. Set
it to `0` to keep everything forever, and make sure the table is backed up if you do.

Per-call data-plane audit is pruned separately by `DATA_AUDIT_RETENTION_DAYS`
(default 90). The synchronous call ledger uses that window by default and prunes whole
runs (`call_ledger`, `run_state`, and `run_tools`) after the checks in the
[ledger anchors runbook](ledger-anchors.md).
Watch `gateway_data_audit_dropped_total` and
`gateway_data_audit_write_failures_total`: a non-zero rate means the queue or the
database cannot keep up, and the audit trail has gaps. A dropped or failed audit
row means the call's **outcome is unknown**, not that it succeeded. The loss ratio
is `(dropped + write_failures) / (written + dropped + write_failures)` from
`gateway_data_audit_events_total`; the error budget is 0.1% over six hours, and
`reason="closed"` is a lifecycle defect, not load
([ADR 0021](adr/0021-call-outcomes-and-audit-loss.md)).

The ledger does not drop; a ledger write failure is a denial and is visible as
`gateway_sequence_denials_total` with `rule="ledger_write_failed"`. Writers for
one run are serialized in-process, so a burst of parallel calls with the same
`x-run-id` queues instead of exhausting the optimistic retry budget; the database
CAS remains the cross-replica guard. The ledger answers admission, not outcome:
it is written before dispatch.

### Check admission and outcome completeness

On a route where admission evidence must be mandatory, set
`sequence.require_run_grant=true` in the tool policy. Every tool call then needs a
valid issuer-signed `railgate_run_id`, so no caller can skip the ledger by omitting
`X-Run-Id`. Startup warns for every sequence route that has not set it, and the
gateway repeats that warning whenever a new route table is installed, so a route
written through the admin API or the CLI is flagged within one refresh interval
instead of at the next restart.

The gateway compares durable admission with the best-effort outcome row:

```bash
api-gateway admin ledger outcomes --tenant acme --hours 24 --settle-seconds 300
# outcome completeness for tenant `acme`, last 24h (settle 300s):
#   settled requests:  10000
#   known outcomes:    9997
#   unknown outcomes:  3 (0.03%)
#   pending:           2
#   unjoinable calls:  0
```

The command exits non-zero when `unknown` or `unjoinable` is non-zero, so it can
gate a periodic check. `GET /v1/ledger/outcomes?tenant=acme&hours=24&settle_seconds=300`
returns the same JSON with the `audit:read` scope, plus `audit_enabled`: with
`DATA_AUDIT_ENABLED=false` no outcome row is written, so every settled request
reports as unknown and that field says why. Production refuses to start with
audit off, so that field is `false` only in development. The CLI prints the same
caveat when nothing matched. The `/dashboard` audit card shows
the same report for the last hour and caches it for a minute. It also shows an
`Admission optional routes` count: those sequence routes do not require a run grant,
so their ledger rows are only written when the caller sends `X-Run-Id`.

The report joins `call_ledger` to `data_audit_events` on `(tenant_id, request_id)`.
`pending` is younger than the settle window and may still be in flight; `unknown`
means an admitted request with no audit row; `unjoinable` counts ledger calls with
no request id. It is a per-request view: a batch is one outcome for several calls.
Domain success is still the runtime's job state and evidence, not this report
([ADR 0022](adr/0022-outcome-completeness.md)).

For a fleet view, each replica samples the same one-hour report every five
minutes and exports `gateway_ledger_outcome_unknown_ratio` with the settled and
unknown counts. `OutcomeCompletenessBudget` warns when the ratio stays above 1%
for 30 minutes; unknown includes in-flight responses past the settle window,
crashes, and queue drops, so run the report before treating it as loss.
`OutcomeUnjoinableCalls` warns on any ledger call without a request id: that
row can never be joined to an outcome, so it is a code-path defect rather than
loss, and the CLI exits non-zero on it too. The gauges are global: aggregate
with `max by ()`, never `sum`, because identical per-replica values must not
add up. In development with `DATA_AUDIT_ENABLED=false` the completeness series
do not exist and `gateway_data_audit_enabled` is `0`; production does not start
with audit off. For a job-creating route, the runtime stores the gateway's
`x-request-id` on the job, so an incident can move from a ledger or audit row to
the runtime job (and its evidence) by request id without joining the two
databases ([ADR 0023](adr/0023-production-evidence-contract.md)).

Runtime approvals are not in the gateway database. Migration `0010_approvals` rejects
updates, and every approval row references `jobs` with `ON DELETE CASCADE`. A terminal
job is kept until both `RUNTIME_JOB_RETENTION_DAYS` and `RUNTIME_APPROVAL_RETENTION_DAYS`
(from the latest approval activity; default 90, `0` keeps them forever) have elapsed, then the
approval rows cascade. Export or archive approvals for a longer audit policy before
production write tools. The runtime has admission, decisions, per-item decisions, revocation, expiry,
outcomes, a dashboard, worker consumption, and the connector checkpoint (ADR 0012).

## Roll back a tool policy

Tool policy is part of the route row. A route PUT that omits `--tool-policy`, `--tenant`,
`--scope`, or the enable flags preserves the stored value; only an explicit value changes
it. To turn policy off:

```bash
api-gateway admin route put mcp \
  --prefix /mcp --upstream corp-mcp --method POST \
  --tool-policy '{"mode":"off","roles":{}}'
```

`off` stops inspecting MCP bodies; it does not widen route scopes. Prefer narrowing
the allow-list over turning policy off. A policy without a `sequence` object also removes
the ledger opt-in; omitting `--tool-policy` preserves the stored policy, including its
sequence block.

## Inspect data-plane audit

```bash
api-gateway admin audit data --limit 20
api-gateway admin audit data --limit 20 --tenant acme \
  --since 2026-11-01T00:00:00Z
curl -s "$ADMIN/v1/data-audit?limit=20&tenant=acme" -H "Authorization: Bearer $AUDITOR_TOKEN"
```

To keep reading older rows, pass the previous page's `next_cursor` back as `--cursor`
(HTTP: `cursor`). The listing is newest-first and keyset-paged, so rows written while you
page do not shift the boundary.

Rows carry identifiers and decisions, never payloads or tokens. `subject` is the
OIDC `sub`, not an email; resolve it through the IdP if a human-readable identity is
needed. Export rows to the customer's SIEM if the contract requires it.

## Call ledger and sequence policy

A route opts in with a `sequence` object inside its tool policy, and a request opts in
with a well-formed `X-Run-Id`. Both are required: without a run id the feature is off,
with no ledger row and no policy evaluation. If admission evidence must be mandatory,
set `sequence.require_run_grant=true`: every tool call then needs a valid issuer-signed
`railgate_run_id`, and startup warns for every sequence route that omits it.

```bash
api-gateway admin route put mcp \
  --prefix /mcp --upstream corp-mcp --method POST \
  --tool-policy '{
    "mode":"allow_list",
    "roles":{"support":["search","read"]},
    "sequence":{
      "max_calls":40,
      "max_distinct_tools":8,
      "deny_after":[{"tool":"export_*","then":["outbound_*"]}],
      "unit_cost_micros":{"search":100,"*":1}
    }
  }'
```

The run is the only scope, so there is no `window` field. `max_calls` counts allowed
calls; v1 units are calls, so there is no separate unit limit. Rows written before this
release may carry the legacy `rule=max_units`; the migration folded the effective limit
(the smaller of `max_calls` and `max_units`) into `max_calls`.
`max_distinct_tools` and `deny_after` use the run's actual tool membership. A denial
writes a ledger row with its rule and never reaches the upstream. A JSON-RPC batch that
the **sequence policy** partially denies forwards only the allowed calls and returns
per-item errors for the rest. If the upstream answers that batch with non-JSON or a
non-2xx status, the gateway still returns a local response for every id, marking the
forwarded calls "may have executed". A batch that fails the **allowlist** or argument
validation is rejected whole and answers every request id; nothing executes. A ledger
write failure denies the call: evidence is not optional on an opted-in route.

Read one run's ledger:

```bash
curl -s "$ADMIN/v1/runs/$RUN_ID/ledger?tenant=acme&principal=oauth:user-1&limit=100" \
  -H "Authorization: Bearer $AUDITOR_TOKEN"
```

`tenant` and `principal` are required. The principal is the run namespace:
`oauth:<sub>` or `key:<client_id>`. A run under another tenant or principal is
`404`, never `403`. The listing is
oldest-first and keyset-paged by `seq`; pass the previous page's `next_cursor` back as
`cursor`. `audit:read` is a global admin scope: the `tenant` parameter scopes the query,
not the credential. Tenant-scoped admin roles remain future work (ADR 0002).

Verify a run or every run in a tenant:

```bash
api-gateway admin ledger verify --tenant acme --principal "$PRINCIPAL" --run "$RUN_ID"
api-gateway admin ledger verify --tenant acme
```

`--principal` is the OAuth subject (`oauth:<sub>`) or the API-key client id
(`key:<client_id>`); a run id is unique only inside `(tenant, principal)`. Both commands
exit non-zero at the first break and print the tenant, principal, run, and `seq` that
failed. A tenant walk checks runs in `(principal, run_id)` order and stops at the first
broken run, so the reported break is deterministic. A run removed by whole-run retention between listing
and verification is skipped and counted as such, not reported as a break. The check
covers: the first row links to genesis, every `seq` increments by one, every
`prev_hash` matches the preceding `chain_hash`, every recomputed `chain_hash` matches its
row, the final row matches `run_state.last_seq`/`last_hash`, the derived
`calls`/`units`/`distinct_tools`/`cumulative_cost_micros` counters match the rows, and
`run_tools` membership matches the distinct allowed tools and their first `seq`. A
deleted middle row, a deleted tail, an edit, a reorder, a `seq` gap, a counter edit, or a
membership edit is a break.

`gateway_ledger_chain_breaks_total` is incremented by the verification path. There is no
background verifier; if you want an alert, schedule `admin ledger verify` and scrape the
process that runs it, or add a verifier as a separate task.

If it reports a break:

1. Stop treating that run's ledger as evidence. Do not "repair" the chain by recomputing
   hashes in place; that destroys the only signal you have.
2. Preserve the database state before any retention job runs: take a snapshot or export
   the affected `(tenant_id, principal, run_id)` rows from `call_ledger`,
   `run_state`, and `run_tools`.
3. Compare the first break with the audit rows for the same request ids and with the
   upstream's own logs. The chain is unkeyed and lives beside the rows it covers; a
   database writer can recompute a suffix, so the break is evidence of an inconsistency,
   not proof of who caused it.
4. If the break is a missing tail, check whether the run was pruned as a whole. Whole-run
   retention removes `run_state` too; a surviving `run_state` with missing rows is not
   retention.
5. Rotate or restrict database credentials before restoring from a trusted backup. If the
   run was anchored, compare the restored rows with the signed manifest using the
   [ledger anchors runbook](ledger-anchors.md#investigate-an-alarm).

Ledger retention removes whole runs together with their state and tool
membership. The default follows `DATA_AUDIT_RETENTION_DAYS` (90 days by
default). A finite window has a 30-day floor. Set a tenant override with
`admin accounting retention --tenant TENANT --days 60`.

Run `admin accounting export-inputs --tenant TENANT --principal PRINCIPAL
--run RUN_ID` to save invoice inputs and a digest for the current run head.
The returned manifest carries the exact payload string. Recover it later
with `admin accounting read-export --manifest UUID`. Verify the SHA-256 of
the UTF-8 payload bytes against the digest in the `invoice.export_inputs`
audit event. An expired run stays intact until a matching export and signed checkpoint
cover the current head. See the [ledger anchors runbook](ledger-anchors.md) to configure
the manifest, schedule checkpoints, and verify prune tombstones.
Look for the pruning warning and inspect `ledger_retention_refusals` for the
run and head that were refused. Roll out the guard on every gateway replica
before relying on it. Audit retention still applies independently.

Call invoice coverage starts on the first full UTC day after the coverage
migration. To invoice an earlier period, verify that the raw ledger and
exports cover it, then run `admin accounting record-invoice-coverage --tenant
TENANT --from YYYY-MM-DD --evidence-ref REFERENCE`. This records the operator's
attestation. A longer retention policy leaves the coverage date in place.
Previously closed invoices remain available. The retention down migration
refuses rollback while archived call inputs are absent from the raw ledger.

## Register and review runtime outputs

Set `ARTIFACT_RUNTIME_DATABASE_URL` on the gateway to a dedicated runtime
Postgres credential with SELECT access to `output_completion_feed`.
Use `sslmode=verify-full` in production. Apply both workspaces' migrations and
ensure every runtime tenant exists in the gateway. Finish the manual handoff
and run `admin accounting start-registration` once to set the cutover. The
worker bills completions recorded from that timestamp. Repeating the command
returns the original timestamp. Preserve the existing manual workflow for
pre-cutover outputs and keep the runtime and gateway clocks synchronized.

After an outage, run `scripts/reconcile_services.py` for the affected
completion windows. `artifact_registration_started_at` shows the cutover.
Completion metadata survives runtime job retention, and gaps remain visible
in `artifact_differences`. The scorer marks an expired outcome as a rules
failure. If collection misses an in-flight registration at day close,
rerun collection after it commits.

Open `/quality/review` on the admin listener after scoring the day. Use a
named admin token with `quality:review`, then enter the tenant and UTC date.
Reviewer names allow letters, digits, underscore, period, colon, at sign,
and hyphen. The page focuses each assignment in turn. Tab to the decision,
use the arrow keys to change it, then tab to the reason code and press Enter
to save and advance. Queue evidence
references identify the allowed ledger attempts attached to the artifact.

## Roll back below this release

`routes.tenant_id` and `tool_policy` are security attributes that older binaries do not
understand. A mixed-version rollout or a rollback below this release can serve a
tenant-bound MCP route to every tenant and ignore tool policy. Treat this release as
**forward-only** unless this query returns zero:

```sql
SELECT count(*) FROM routes
WHERE tenant_id IS NOT NULL OR tool_policy->>'mode' <> 'off';
```

If it is non-zero, drain the old version, remove or re-scope those routes deliberately,
and only then roll back. The schema down migration drops `data_audit_events`; export it
first. Rolling back below this release also drops `call_ledger`, `run_state`, and
`run_tools`; export the ledger first if it is evidence.

The sequence policy shape is forward-only too. An older admin binary writes `window` with
every sequence policy, and this release rejects that field. Finish the rollout before
changing a sequence policy; a policy written by the old binary would fail route compile.

The audit chain tolerates one rolling-upgrade shape. A replica from before the `chained`
marker writes a valid `row_hash` but leaves `chained=false`; the verifier treats it as a
legacy hashed row, verifies its contents, and continues. A row with **no hash** after the
chain has started is still a break — that is the shape a blanked hash produces. Finish the
rollout so new rows carry the marker, and run `admin audit verify` afterwards.

## Roll out run grants and action receipts

Complete the gateway rollout before configuring `sequence.require_run_grant` or
`max_cost_micros`. A gateway that predates these fields rejects policies containing
them. The issuer controls `railgate_run_id`. End each grant before ledger retention
can remove its run, and apply the budget consistently across governed routes.
Configured costs are admission charges. Provider billing and execution order
belong to the downstream system.

Each runtime replica serves the job API and runs workers. Roll the runtime
replicas against their existing Postgres database. The queue and approval
history live there. The gateway can roll independently. Keep the same tenant
job limit and approval configuration on every runtime replica during the rollout.

### Upgrade across migration 0020

A legacy job is any job admitted by a binary that did not record caller scopes.
This includes jobs submitted to an old replica while the new version is rolling
out. A fresh installation has no such jobs. The submission pause below is
specific to crossing this migration.

1. Pause regular job submissions before the upgrade. Keep the existing API
   available for reading job status and deciding approvals. Point
   `RUNTIME_DATABASE_URL` at the target runtime database and run
   `just runtime-rollout-status`. It reports queued, running, and
   approval-waiting jobs without recorded scopes, grouped by type and state.
2. Let the old workers finish eligible work. Resolve held approvals or record
   which jobs will need fresh admission. Run the status command again while
   submissions are still paused and account for any remaining rows before
   rolling the replicas. New workers refuse new scoped dispatch for legacy jobs
   with `approval_scope_changed`. A retry with the old idempotency key returns the
   original job. For a fresh submission, use a fresh key and acquire any
   required approval. Verify previous target effects before resubmitting work
   that may already have dispatched.
3. Roll the replicas, let old workers shut down gracefully, then confirm every
   replica is on the new version before enabling new approval operations or
   changing policy. Run the configured-target canary and resume producers.

Adding a new approval gate requires a fresh admission for previously ungated
queued jobs of that type. Runtime migrations have a five-minute statement
deadline and a five-second lock deadline. Rehearse against a recent snapshot
if the target has a large approval history. In a local checkout, run
`just test-runtime-rollout` to exercise the previous and current images with
actual in-flight and approval-waiting jobs on a disposable database.

The previous runtime image rejects the upgraded schema on startup. Prefer a
forward fix once migration 0020 has run. If a database rollback is necessary,
pause runtime traffic and workers, export the approval feed and reconciliation
receipts, and account for jobs and target effects after the chosen recovery
point. Recover the database to a compatible version before starting old binaries.
Reversing migrations 0019 and 0021 leaves affected consumptions without a
confirmed result in the approval records. For a gateway rollback, remove the
new policy fields before replacing the binaries.

## Back up and restore

Seal runtime journal windows into an independently retained archive before pruning.
The record-note tool also keeps receipts at its target for reconciliation after a
runtime recovery. [Record-note setup and evidence verification](record-note-tool.md)

Back up Postgres on a schedule and test a restore into an empty database before relying on
it. The gateway and runtime databases are independent: a gateway restore does not restore
jobs or approvals, and vice versa.

- Gateway: `data_audit_events`, `audit_events`, `api_keys`, `clients`, `tenants`,
  `upstreams`, `routes`, and, when a route opts into a sequence policy, `call_ledger`,
  `run_state`, `run_tools`, and `ledger_anchors` must be in the same snapshot. A ledger restored without its
  `run_state` cannot verify the chain.
- Runtime: restore jobs, approvals, events, consumptions, checkpoints, and the
  runtime evidence journal from the same snapshot. With physical recovery, start archiving
  from an empty cursor if the archive was ahead of the recovery point. Deduplicate
  by `event_id`.
- After a restore, run `api-gateway admin ledger verify --tenant <id>` for every tenant
  with sequence routes and compare the restored audit head with the last exported row.
  Verify anchored runs against the independently retained manifest and tip before
  resuming checkpoint writes or retention.
- Prefer point-in-time recovery for the ledger and approvals because their
  continuity depends on the recovery point.

After a logical runtime restore to a different Postgres cluster, keep runtime
writers and archive readers paused. The restored feed contains transaction
IDs from the source cluster. Reassign them on the destination as the table owner.

```bash
psql "$RUNTIME_DATABASE_URL" -X -v ON_ERROR_STOP=1 \
  -f scripts/rebase-runtime-approval-feed.sql
```

The repair preserves event IDs and payloads. Clear the saved archive cursor,
then resume export when the runtime is back and deduplicate by `event_id`.
Before starting a runtime that can write to a target, use target-side history
to account for actions that may have executed after the recovery point. Once
the runtime is up, verify archive pagination and check the reconciliation queue.
Run `just test-runtime-restore` to rehearse this on fresh clusters with repository
fixtures. A passing drill reports 130 replayable events, 16 preserved unresolved
attempts, a working resume cursor, and one identified post-backup commit. Rehearse
separately with a representative deployment backup to measure its recovery targets.

For a deployment recovery drill, record a probe job's ID, submission time,
terminal state, journal event IDs, and target receipt in an independent archive.
After a fault or point-in-time restore, stop writes, compare both restored
databases and the target with that archive, and classify missing events by
recovery point. Measure time until the configured-target canary passes and
the newest transaction recovered on each database. Compare those results with
the deployment's chosen recovery targets before enabling write connectors.

### Rehearse ledger retention against a backup

Use a recent backup from the deployment in an isolated database pair. Keep the
independent ledger manifest, its pinned tip, and the runtime evidence archive
with the recovery record. To capture a logical backup pair for the drill, pause
submissions and drain writers first if the expected result needs matching
cross-service history. Use Postgres service entries for the source and empty drill
databases and inject their credentials separately from the shell commands.

```bash
umask 077
pg_dump --dbname=service=gateway-source --format=custom --file="$BACKUP_DIR/gateway.dump"
pg_dump --dbname=service=runtime-source --format=custom --file="$BACKUP_DIR/runtime.dump"
pg_restore --dbname=service=gateway-drill --exit-on-error --single-transaction \
  --no-owner --no-privileges "$BACKUP_DIR/gateway.dump"
pg_restore --dbname=service=runtime-drill --exit-on-error --single-transaction \
  --no-owner --no-privileges "$BACKUP_DIR/runtime.dump"
psql --dbname=service=runtime-drill -X -v ON_ERROR_STOP=1 \
  -f scripts/rebase-runtime-approval-feed.sql
```

The restore commands target empty databases that the operator has already
created. Use the drill database URLs for the CLI and evidence tools. With the
manifest key and independent tip available, check the restored gateway.

```bash
DATABASE_URL="$DRILL_GATEWAY_DATABASE_URL" api-gateway admin audit verify \
  --anchors "$DRILL_MANIFEST" --manifest-tip "$SAVED_MANIFEST_TIP"
```

At a matching recovery point, the restored runs report `ok` and already
retained tombstones report `pruned`. Account for any later manifest entries
before running retention. Configure a writable copy of the manifest for the
isolated drill. Select an expired run whose last call has been anchored and
export invoice inputs for its current head before pruning.

```bash
export DATABASE_URL="$DRILL_GATEWAY_DATABASE_URL"
export LEDGER_MANIFEST_PATH="$DRILL_MANIFEST"
api-gateway admin accounting export-inputs \
  --tenant "$TENANT" --principal "$PRINCIPAL" --run "$RUN_ID"
api-gateway admin audit prune-ledger --tenant "$TENANT"
api-gateway admin audit verify --anchors "$DRILL_MANIFEST" \
  --tenant "$TENANT" --principal "$PRINCIPAL" --run "$RUN_ID"
```

The selected run must report `pruned` against the updated drill manifest.
Restore the original backup into another empty gateway database and verify it
against the original pinned manifest. The same run must report `ok` at its
original signed head. Keep the target receipt with the independent runtime
archive so a restored job's uncertain action can be reconciled. Record elapsed
recovery time and the most recent recovered transaction for each database.
[Ledger prune commands](ledger-anchors.md#prune-a-run)

### Rehearse runtime retention and restore

`just rehearse-runtime-restore` runs the operator path with the runtime's own
retention task: it seeds four expired terminal jobs, one recent terminal job,
and one running job with a live lease, lets retention prune, takes a logical
backup, restores it into a fresh PostgreSQL cluster, and verifies the result.
It prints one `PASS` line per assertion and ends with
`drill ok: retention pruned 4 expired jobs, ...`.

Run it before relying on the retention procedure, and again after a schema or
retention change. The drill uses disposable containers and removes them on exit.

The equivalent operator commands against a deployment copy are below. Use the
server-major `pg_dump`; a mismatched client fails with a version error.

```bash
# 1. Prune: retention is automatic. On a copy, run the runtime with
#    RUNTIME_JOB_RETENTION_DAYS=30 and RUNTIME_RETENTION_INTERVAL_MS=500 until
#    the log reports "pruned terminal jobs", or verify the scheduled run's counts.
# 2. Back up:
pg_dump --dbname=service=runtime-source --format=custom --file="$BACKUP_DIR/runtime.dump"
# 3. Restore into an empty database, then rebase the feed's transaction IDs:
pg_restore --dbname=service=runtime-drill --exit-on-error --single-transaction \
  --no-owner --no-privileges "$BACKUP_DIR/runtime.dump"
psql --dbname=service=runtime-drill -X -v ON_ERROR_STOP=1 \
  -f scripts/rebase-runtime-approval-feed.sql
# 4. Verify counts and the derived counter:
psql --dbname=service=runtime-drill -X -c \
  "SELECT state, count(*) FROM jobs GROUP BY state ORDER BY state"
psql --dbname=service=runtime-drill -X -c \
  "SELECT tenant_id, running FROM tenant_running ORDER BY tenant_id"
```

| Check | Expected result |
|---|---|
| Expired terminal jobs after retention | Removed; their evidence rows cascade with the job |
| Recent terminal and live running jobs | Retained |
| `tenant_running` after restore | Same per-tenant totals as the source |
| `_sqlx_migrations` | Same count as the source; the restored binary applies nothing |
| A missing `tenant_running` row | Recreated at startup; the log says `repaired tenant running counters at startup` |
| Restored evidence | Same event IDs and count as the source |

Last rehearsal: 2026-12-11, `api-runtime 0.2.1`. The drill seeded 6 jobs and 6
evidence rows, retention removed the 4 expired jobs, the dump restored 2 jobs
and 2 evidence rows into a fresh cluster, and startup repaired a deleted
`drill-live` counter from 0 to 1.

Approvals and the approval feed are covered by `just test-runtime-restore`
(fixtures) and the chaos smoke's job-retention scenario. Run them alongside this
drill before relying on the whole retention path.

To replay retained job lifecycle events without using stdout, grant a private
export role `SELECT` on `job_lifecycle_evidence` and run:

```bash
python3 scripts/export_job_evidence.py --tenant <tenant> --after <cursor>
```

Start at `0:0`. Append by `event_id` and advance the saved cursor only after the
archive confirms the page. Comparisons should allow for a running transaction
and gateway audit delivery. Retention removes journal rows with the job, so
schedule export and check cursor progress before those rows expire.

## Rotate an admin token

`ADMIN_TOKENS` is read at boot. Add the new `name:token` entry alongside the old one,
roll the fleet, switch callers, then remove the old entry and roll again. A token removed
from the list stops working only after the process restarts; revoke any credential the old
token could reach in the same window. The audit actor is the entry's name, so keep names
stable across a rotation.

## Recover a stuck approval queue

`GET /approvals?limit=...` is the pending queue; `/dashboard` is the same read model.
Check `runtime_approvals_requested_total` against `runtime_approvals_consumed_total` and
`runtime_jobs_failed_total{code="approval_expired"}`.
The expiry sweep fails `awaiting_approval` jobs once the request TTL passes and emits
`runtime.job.approval_expired`. If a request was decided but its job did not resume, look
for a lost lease (`runtime_leases_lost_total`) or a failed `decide_and_resume`; the
approval decision is committed once, so retry the decision endpoint only after reading the
record. Use `GET /approvals/export` for a snapshot and `GET /approvals/events`
for continuous archiving. Save the event cursor after committing each page to
the destination. An empty page can reflect an open database transaction. Retry
with the same cursor.

Use `GET /approvals/reconciliation` to find terminal jobs with unresolved
consumptions. Filter by `job_id` when investigating a specific cancellation or
`approval_outcome_unknown` failure. Retention holds the job and its approval
history until all attempts are resolved. Older transient-failure receipts still
leave the result uncertain. The worker stops for review if the connector
cannot safely repeat the action.

Confirm that the original attempt can no longer execute and verify the action ID
against the target's execution or deduplication history. A tenant approver other
than the requester can then submit the attempt number, `executed` or
`not_executed`, and a reason to
`POST /approvals/{approvalId}/items/{actionId}/reconcile`. Use identifiers in the
reason and keep credentials and target payloads out. The receipt preserves the
job's terminal state. Escalate if the target cannot establish the result.

## Run the configured-target release canary

For `record-note`, use the [note canary](../deploy/k8s/onboarding/README.md#verify-the-configured-connector).
The decision endpoint checks the approver's role and tenant. The worker checks
the action's required scopes against the admission grant before dispatch. An
allowed decision can return `202` and the worker can still refuse the action.

Use a short-lived bearer token for a dedicated read-only fixture partition.
Set `RUNTIME_CANARY_TOKEN` through the deployment's secret mechanism. Point the
canary at the gateway's configured runtime route to exercise token exchange,
job admission, worker dispatch, and the connector read.

```bash
python3 scripts/runtime_canary.py \
  --base-url https://gateway.example/agent \
  --expected-outcome 'list: 1 items across 1 page(s)'
```

The canary fails if the job ends in failure, produces an unexpected outcome, or
exceeds the deadline. The staging proof uses the same canary with Keycloak and
PostgREST.

## Operate output accounting and quality

The observer registers eligible runtime outputs after the
[cutover](#register-and-review-runtime-outputs). For pre-cutover or non-runtime
outputs, use `admin accounting artifact` with a tenant, principal, and batch.
Supply `--job-id` for runtime work and an opaque `--external-ref` when needed.
Use `admin accounting attempt` with the same
batch key and the source run and sequence to copy each ledger attempt.
Link the attempt with `--artifact` when the output is known. The command
returns the source `ledger_id` for evidence checks. Use
`admin accounting report` to read totals and per-artifact costs.

To investigate a tagged output, read its `runtime_job_id` from the artifact
report and select that row's `provenance` from the runtime's `jobs` table,
matching the artifact's tenant as well as its job ID.
Keep tagged jobs on replicas with the same execution identifiers until they
finish. If a revision changes while jobs are queued, the worker reports
`execution_config_changed` and those jobs need fresh admission.

Use `admin accounting spend-limit` to schedule a principal cap for tomorrow
UTC. Use `admin accounting price` for a dated agreement and
`admin accounting invoice` with one unit kind and a closed UTC period.
The attribution report defaults to the last
`ACCOUNTING_ATTRIBUTION_WINDOW_DAYS` (90) ending now. Pass `--from`/`--to`
(RFC 3339, half-open) or the HTTP `from`/`to` parameters for a historical
window; set the setting to `0` to remove the default lower bound.
Use `--close` to save the priced units and total while the underlying facts
are retained. Later reads with the same period and invoice day return the
saved invoice. A new call invoice requires a period inside the configured
retention window and the verified input coverage. Recover and verify historical
facts before recording an earlier coverage date.
For an erroneous ledger sequence, submit a correction to
`POST /v1/ledger/corrections` with a named operator token granted
`ledger:correct`. Use the existing ledger read endpoint to obtain the
exact sequence and hash, then read the filed correction by ID.

Schedule `scripts/reconcile_services.py` after the audit pipeline has flushed.
Configure the two database connections, one dedicated job-admission route,
and the retained-since cutoffs for each service. Inspect both lists and counts
before enabling `--alarm`. Explicit refund and non-billable dispositions
can be passed as a JSON array of tenant, request ID, and category records
with keys `tenant_id`, `request_id`, and `category`.

For runtime-linked artifacts, schedule
`python3 scripts/score_runtime_quality.py --tenant <tenant>` after midnight UTC
with read access to both databases and the gateway admin binary available.
The adapter uses successful completion metadata, retained outcomes, and linked
ledger IDs. An expired outcome receives a failing rules verdict.
For other outputs, schedule `api-gateway admin quality score --tenant
<tenant>` and pipe a JSON array from the deployment's output source into stdin.
Each element needs `artifact_id` and `output`. Supply an object with a `summary`
string or a `fields` map of scalar extraction values. Include `evidence_refs` as an array of
source ledger IDs. The nightly command rejects missing or repeated
observations and scores yesterday by default. Use `quality queue` to read
assignments, `/quality/review` or `quality review` for human verdicts, and `quality trend` for
ninety days of coverage and rates. Keep observation payloads out of files
and logs. Use reason codes and opaque reviewer identifiers.

## Database outage

Symptoms: `/ready` returns 503, authenticated requests return `503 service_unavailable`,
logs show `credential store query failed`.

The route table keeps serving from memory, and the credential cache keeps working for its
TTL. Neither is a substitute for the database. Restore Postgres; the pool reconnects on its
own.

Routes without a `sequence` policy keep proxying from the in-memory route table and the
credential cache. Routes that opt into the ledger fail closed while the database is
unavailable: the call is denied with a JSON-RPC error and an audit row carrying
`sequence_rule="ledger_write_failed"`. That is deliberate; a call with no evidence is the
thing the ledger exists to prevent.

## Overload

Symptoms: `429` and `503` rates rising, `gateway_request_duration_seconds` climbing.

Shedding is the intended behaviour. Check whether the cause is traffic (raise
`RATE_LIMIT_*`) or a slow upstream (breaker opens, `gateway_upstream_requests_total` shows
5xx). Do not disable limits to "fix" an upstream problem.

## Graceful restart

`SIGTERM` stops accepting connections and drains for `SHUTDOWN_DRAIN_SECS` (25 s default).
Orchestrators must allow a matching grace period; the compose file uses 30 s. A drain
timeout logs `drain timed out; exiting with connections still open` and exits 0.

## Runtime

The agent runtime (`runtime/`) is a separate service with its own database and metrics.
It validates tokens itself against the IdP's JWKS. The arithmetic for slots,
connections, tenants, and provider quota is in the
[capacity model](runtime-capacity.md). Its API is exposed on its own
listener; the gateway can proxy it as a configured `/agent` upstream route with OAuth
exchange. The gateway does not interpret job state.

The job API and the operations surface are separate listeners. `RUNTIME_BIND` carries
`/jobs` and `/approvals`; `RUNTIME_OPS_BIND` carries `/health`, `/ready`, `/metrics`, and
`/dashboard`. Only the API listener is reachable through `/agent`, and the operations
service/policy should be private to monitoring and operators. On a single-listener local
run, leave `RUNTIME_OPS_BIND` unset.

- **Cold start / JWKS outage.** `/ready` returns 503 when the replica has no usable
  key set. Background refresh continues through an outage. At
  `RUNTIME_JWKS_MAX_AGE_SECS` (3600 by default), authentication fails closed until
  refresh succeeds. Check `runtime_jwks_age_seconds`, the API's 503 count, and pod logs.
- **Database outage.** `/ready` also depends on the store ping. Statements are bounded by
  `statement_timeout` 15 s and `lock_timeout` 5 s; a stuck pool shows `runtime_store_errors_total`.
- **Queueing.** All unfinished jobs count against the tenant cap, including jobs
  awaiting approval and delayed retries. New submissions at capacity return
  `429 tenant_job_limit`. Check `runtime_oldest_queued_seconds` and connector
  latency before raising the cap.
- **Claim capacity.** `runtime_claim_seconds` and
  `runtime_claim_attempts_total{outcome="empty"}` describe the worker's view: how
  long a claim attempt took, and how often it found nothing. Claims are flat in
  backlog size: a trigger-maintained per-tenant counter selects candidates, the
  exact per-tenant count still enforces the cap, and an empty claim retries in
  50 ms before doubling to `RUNTIME_WORKER_IDLE_MS`
  ([ADR 0019](adr/0019-claim-path-capacity.md)). The remaining ceiling is the
  database write path (a claim, a transition, and two evidence inserts per job),
  so replicas help until claim latency and write latency rise together. Claim
  p99 above 50 ms means look before adding workers: check the database's write
  path and the tenant count first. A restore that copies `jobs` without
  `tenant_running` is repaired at startup; the runtime logs `repaired tenant
  running counters at startup` when it happens.
- **Queue visibility.** The ops listener's `/ops/summary` and the dashboard's
  queue panel show the same current state: `runtime_jobs{state}`,
  `runtime_tenants_saturated`, `runtime_approvals_pending`,
  `runtime_approvals_expiring_within_hour`, and
  `runtime_worker_heartbeat_age_seconds`. A queued backlog, saturated tenants, or a
  rising approval backlog has a matching alert. Terminal job counts are retained
  rows, not a time window.
- **Leases.** The default lease is 60 s and the worker renews it every 20 s while a
  connector runs; the sweep runs every 30 s. A crashed worker is recovered after the
  lease expires. Under a healthy database and available workers, the sweep can
  release the claim within lease + sweep. `RUNTIME_JOB_LEASE_MS` and
  `RUNTIME_LEASE_SWEEP_MS` tune that SLO.
- **Shutdown.** `SIGTERM` stops the listener, signals workers immediately, and shares one
  `RUNTIME_SHUTDOWN_DRAIN_MS` budget across HTTP drain and in-flight jobs. A job that
  outlives it recovers by lease; its next claim increments `attempts`. A deploy can
  therefore consume one attempt, and `runtime_jobs_failed_total{code="max_attempts"}`
  means a job survived too many deploys without completing.
- **Evidence.** One raw JSON envelope per stdout line, independent of `RUST_LOG`.
  Export committed job and approval evidence from Postgres for recovery. Use
  `runtime_evidence_emitted_total` to monitor the separate live stdout stream.
- **Retention.** `RUNTIME_JOB_RETENTION_DAYS` deletes terminal jobs and their idempotency
  keys. A replay after retention starts a new job by design.
- **Cancellation.** The job owner with the original customer grant or a tenant
  approver can cancel idempotently. The worker observes the lost claim at lease
  renewal. The target can still complete an external request it accepted.
- **Approvals.** The runtime records the approval and consumes the exact approved action
  before dispatch. Configure `RUNTIME_ACTION_SCOPES` for each write type. The record-note
  target also checks the requester's expiring record grant when the write commits. Review
  the deployment's scope policy and audit workflow before enabling writes.
  [Record-note setup](record-note-tool.md#set-up-the-target-and-runtime)
- **Decision-time scope limits.** The decision API checks the approver's tenant and role.
  It can record an approval without rechecking the requester's admitted scopes. Before
  dispatch, the worker checks the approved action and current policy against the
  original grant. An approval can therefore put a job in the queue that later fails
  with `approval_scope_changed`.
- **Migration.** The runtime uses its own database. Production startup verifies
  the schema history. Run `api-runtime migrate` with the candidate runtime image
  and a separate migration credential first.

### Runtime tenant boundary

The [assisted organization workflow](../deploy/k8s/onboarding/README.md)
prepares a namespace, applies migrations, and rolls out a single-organization
gateway and runtime from a verified release pair.

The runtime uses the signed `tenant` claim as the organization boundary for jobs,
approvals, and their evidence. The signed `customer_id` claim identifies a data
partition within that tenant. Give organizations that need isolation from each
other distinct tenant IDs. Approvers can act across customers in their own tenant.

Before upgrading a runtime that uses `APP_ENV=production`, set
`RUNTIME_ALLOWED_TENANTS` to the exact tenant claim value your IdP issues and roll
out the setting on every runtime replica. A missing allowlist prevents startup.
This gives operators control over which tenants can use a particular deployment.
The job and approval API returns `401` for a valid token from an unlisted tenant.
The runtime allowlist is configured separately from the gateway's tenant records.

| Onboarding change | Operator action |
| --- | --- |
| A user or customer data partition within an admitted tenant | Assign the user's tenant, customer grant, and scopes in the IdP and authorize their records at the target. The existing allowlist entry covers that tenant's users and partitions. The note tool checks grants per record. The fixed read connector serves one configured tenant and customer partition. |
| An organization on its own deployment | Set the deployment's allowlist to its tenant ID. This is the supported deployment model. |
| An organization on a shared deployment | Extend the comma-separated allowlist, set `RUNTIME_ALLOW_SHARED_DEPLOYMENT=true`, and roll out the same configuration on all runtime replicas. Rehearse this in isolation before sharing a deployment. |

Run [`just staging-proof`](../deploy/staging/README.md) for the fixture, then
repeat its boundary checks with the deployment's IdP and target sandbox.
Check how the IdP maps subjects that appear in more than one tenant. Confirm
that a foreign tenant cannot read or cancel a job, decide its approval, see
its approval export or event feed, or use its downstream data grants.
Verify gateway administration, direct database readers, archive distribution,
and target grant assignment separately before sharing the deployment.

### What the shared-deployment boundary covers

| Boundary | Evidence |
| --- | --- |
| The same subject in two tenants | `runtime/src/api/tests.rs` `a_job_is_visible_only_inside_its_tenant_even_for_the_same_subject`: tenants `acme` and `other` both carry subject `user-1`, and the job is visible only inside its tenant |
| Another subject in the same tenant | `a_job_is_not_readable_by_another_subject_in_the_same_tenant` |
| A foreign tenant reading, cancelling, or deciding | `just staging-proof`: the foreign tenant gets `404` for the job, its approvals, and its decision |
| An approver acting across customers inside one tenant | `just staging-proof`: the `customer-b` approver reads and decides the `customer-a` requester's job |
| Approval export and event-feed scope | `just staging-proof`: both contain only the caller's job |
| An unlisted tenant's token | `just staging-proof`: the runtime answers `401` |
| The downstream connector partition | `just staging-proof`: a job from another customer or tenant fails with `connector_failed`, "outside the connector data partition" |
| The shared-operation acknowledgement | `runtime/src/config/tests.rs` `multiple_runtime_tenants_require_explicit_acknowledgement`: multiple tenants require `RUNTIME_ALLOW_SHARED_DEPLOYMENT=true`, and the flag without an allowlist is rejected |
| Archive and direct database readers | Operator boundary: the evidence export role can read every tenant's rows by grant. Keep it private to the archive job and never distribute it to tenants; the API's approval feed and export are the tenant-scoped paths. |

Last verification: 2026-12-11, `just staging-proof` on `main`: Keycloak tenant
boundaries held for jobs, approvals, and approval evidence; exchange and
PostgREST tenant and customer isolation passed; the reference job and the
connector partition guard passed.

Drain or cancel a tenant's admitted jobs before removing it from the list.
The allowlist applies to API callers. Workers can still process already
admitted work, and evidence stays in the database until its retention period.

## Deploy checklist

1. `just check-all` is green (gateway, runtime, and schemas).
2. Use the [release procedure](#publish-and-promote-a-release). Apply migrations
   separately, then verify schema history with the serving roles.
3. `AUTH_PEPPER`, `ADMIN_TOKENS`, and `METRICS_TOKEN` come from the secret store, never
   from the image. Production rejects a short admin token and a missing metrics token.
4. `UPSTREAM_ALLOW_HOSTS` is non-empty in production. `UPSTREAM_REQUIRE_HTTPS` stays true
   unless the upstream is internal and the network is the boundary. Both production
   database URLs use `sslmode=verify-full` and a trusted CA.
5. `ADMIN_BIND` is loopback or private. A wildcard/public bind requires
   `ADMIN_ALLOW_PUBLIC_BIND=true` and a NetworkPolicy or mesh in front of it.
6. `/ready` is in the load balancer; `/health` is the liveness probe.
7. Scrape `/metrics` from the monitoring network only.
8. `TRUSTED_PROXIES` names the edge proxy's actual address on the network the
   gateway sees. Verify it end to end: send a request through the edge and confirm
   the audit row (or the upstream's `X-Forwarded-For`) shows the caller, not the
   proxy. If it shows the proxy, every caller shares one per-IP bucket and the audit
   address is wrong.
9. If OAuth is enabled, `OAUTH_AUDIENCE` is this endpoint's unique audience, the
   issuer metadata advertises PKCE `S256`, and `/.well-known/oauth-protected-resource`
   is reachable without a token.
10. `CORS_ALLOWED_ORIGINS` lists exact browser origins (if any); server-to-server
    connectors do not need it. A wildcard is rejected at boot. If OAuth is enabled,
    allow egress from the gateway to the IdP's `OAUTH_JWKS_URI` and
    `OAUTH_TOKEN_ENDPOINT` on 443; a default-deny NetworkPolicy will otherwise block
    every OAuth request.
11. `DATA_AUDIT_ENABLED` is true and the data-audit tables are in the backup set. If any
    route uses a `sequence` policy, include `call_ledger`, `run_state`, `run_tools`,
    and `ledger_anchors`. Close each UTC day and verify it against the separately
    retained manifest and tip. [Ledger anchors](ledger-anchors.md)
12. Tool policies are `off` or an explicit allow-list; a route left in `off` mode
    is a deliberate decision, not an oversight.
13. The runtime has its own database and migrations. Run `just test-migrations-runtime`
    before deploying, set `RUNTIME_DATABASE_URL` independently of `DATABASE_URL`, and
    allow egress to the IdP's JWKS URL and the connector host from the runtime pod.
    Set the [runtime tenant allowlist](#runtime-tenant-boundary) before promoting the image.
    `RUNTIME_APPROVAL_TYPES` is empty until an approval policy is configured.
14. Back up the runtime job and approval tables. Archive job lifecycle evidence and
    `GET /approvals/events` before their respective retention windows. Verify
    target-side idempotency and reconciliation in the target sandbox before enabling
    a write connector.
15. A configured production reference connector requires
    `RUNTIME_CONNECTOR_TENANT` and `RUNTIME_CONNECTOR_CUSTOMER`. If a static read
    credential is explicitly enabled, bind its origin and permissions to that
    partition. Use delegated credentials for writes.

## Publish and promote a release

Merging to `main` runs CI and publishes a commit-tagged pair after both Rust
gates and image smoke tests pass. The publish job scans the same images and
creates signed provenance and SBOM attestations. Its step summary records the
gateway and runtime digest references. Use those references as the release
manifest. A GitHub Release can link a version tag to the same tested commit.

Configure a `main` ruleset in GitHub to require a pull request and the fast CI
checks. Keep extended stack and source scanning workflows on their nightly
schedule. Set each package's intended registry visibility when it first exists.

1. Record the running digest pair, database recovery points, and configuration
   versions. Verify the candidate digest attestations against the repository.
2. Restore a recent snapshot in the target's rehearsal environment. Measure
   lock waits while applying migrations from the candidate images. Verify
   old and new API behavior across the transition. Record whether the prior
   binary starts against the resulting schema and measure recovery if it cannot.
3. Pause producers and drain incompatible work when changing admitted scopes,
   provenance, connector permissions, or claim policy. Keep the previous
   serving workloads running only if the rehearsal proved compatibility.
4. Run `api-gateway admin migrate` and `api-runtime migrate` as one-off jobs
   with schema-owner database credentials. Serving credentials need read access
   to `_sqlx_migrations` and the appropriate table privileges. Check the
   post-migration schema from the new images with those serving credentials.
5. In the deployment pipeline, run the configured-target canary against the
   candidate route before promoting traffic. Check edge client attribution,
   private operations endpoints, and queue age. Record the digest pair and
   canary output in the deployment log.
6. If the canary fails, halt promotion. Use the recorded rollback when the
   previous schema and image pair are compatible. Otherwise pause writes,
   recover forward or restore to the rehearsed recovery point, and reconcile
   against the archive and target receipts before reopening submissions.
