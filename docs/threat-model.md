# Threat model

Scope: the gateway process, its Postgres database, the identity provider it trusts, the
runtime's separate database and worker role, and the trust boundary between callers and
upstreams. Out of scope: the upstream services themselves and the host OS.

## Runtime trust boundary

The runtime is a second service with its own Postgres database and its own access-token
validation. The gateway's gateway-owned headers are not trusted there, and the runtime
never reads the gateway database. It inherits these risks:

| Risk | Control | Residual |
|---|---|---|
| Forged runtime token | JWKS signature/issuer/audience/expiry, configurable claims, HTTPS JWKS in production | An IdP that mints a shared audience defeats this |
| Job access | The deployed runtime admits only configured tenant claims. Reads and cancellation look up the job by authenticated tenant and job ID. Within the tenant the API requires the requester with the original customer grant or an approver | Approvers can act across customers in their tenant. The IdP controls the role and tenant claims |
| Token/key substitution | No forwarded identity is believed; the runtime validates the token itself | `RUNTIME_JWKS_URL` over plaintext HTTP is a deployment error, not blocked outside production |
| Unbounded work | Shared per-tenant admission and running-claim limits, body ceiling, lease and max attempts | A tenant can accumulate backlog up to its configured admission cap |
| Evidence loss or rewrite | The runtime commits job lifecycle and approval evidence in Postgres. An operator can separately seal journal windows and compare note receipts with the target | Retention and database loss can remove unsealed events. The seal covers evidence visible at capture. Live stdout is best effort. [ADR 0017](adr/0017-record-note-tool-and-runtime-evidence.md) |
| Approval bypass | Before dispatch the worker checks the approved action against the admission grant and consumes it under its lease. The note target requires an action-scoped credential and an active record grant | An approval decision can queue work before the worker's scope check. The note signer trusts runtime approval state. Someone with the signing key can obtain the authority of an active target grant. [ADR 0012](adr/0012-action-bound-approvals.md), [ADR 0017](adr/0017-record-note-tool-and-runtime-evidence.md) |

## Trust boundaries

```
 untrusted caller ──▶ [ edge TLS terminator ] ──▶ [ gateway ] ──▶ [ upstream ]
                                                    │
                                                    ├──▶ [ Postgres ]
                                                    └──▶ [ IdP / JWKS ]
 operator ──▶ [ admin CLI / admin listener ] ───────┘
```

- The **caller** controls the request line, headers, and body. Nothing it sends is trusted.
- The **upstream** controls the response, including headers and status.
- The **operator** is trusted, but the admin token is still treated as a secret.
- **Postgres** is trusted; its contents are not exposed to callers.

## Threats and mitigations

| Threat | Mitigation | Residual risk |
|---|---|---|
| Credential theft from a database dump | Verifiers only, HMAC-SHA256 with a server pepper; the secret is never stored | A pre-upgrade v1 verifier is unpeppered until its next successful use, which rewrites it to v2; a leaked pepper plus a leaked dump is offline-crackable only if the secret is weak; secrets are 256-bit |
| Key guessing | 256-bit secrets, constant-time comparison, rate limits on the auth path | None practical |
| Key id enumeration | Lookup by id then constant-time verify; auth failures are indistinguishable | Timing on the id lookup remains theoretically observable |
| Stolen admin token | Separate listener, named tokens with scopes, per-source-IP request ceiling, production token length floor, wildcard binds refused unless explicitly allowed | No mTLS/OIDC yet; rotate the token; a network policy is still the boundary when the bind is public |
| SSRF through route config | Upstream allowlist enforced at write and compile; redirects disabled; credentials in URLs rejected; production requires HTTPS by default; resolved addresses filtered by `UPSTREAM_EGRESS` at connect time, IP literals at compile time | The default policy blocks loopback, link-local, carrier-grade NAT, and the common cloud metadata endpoints, not every provider's; `allow-all` and `UPSTREAM_REQUIRE_HTTPS=false` are explicit downgrades |
| Path confusion (authorize one path, forward another) | Dot segments, backslashes, and matrix-parameter `;`/`%3b` rejected before matching | Upstreams that double-decode other encodings (e.g. `%252e`) remain out of our control |
| Request smuggling | Hyper rejects ambiguous `Content-Length`/`Transfer-Encoding`; hop-by-hop and `Connection`-named headers stripped | Depends on hyper's parser |
| Upstream session cookies | `Set-Cookie` is stripped from every upstream response, so a cookie-based upstream session does not work through the gateway | Use a token or a per-route escape hatch when an upstream requires cookies |
| Credential leakage to upstreams | `Authorization`, `Cookie`, `Host`, and forwarded headers stripped before forwarding | Upstreams that need caller identity get an exchanged token, never the inbound one |
| Token accepted for another service | JWT validation checks signature, issuer, audience, expiry, and algorithm; ID tokens are rejected | An issuer that mints a shared audience defeats this; configure a unique audience per gateway |
| Token passthrough / confused deputy | The inbound token is never forwarded; RFC 8693 exchange mints a token for the upstream audience; the gateway never issues tokens | Depends on the IdP binding `audience` correctly and on the upstream validating it |
| Tool-policy bypass | `tools/call` is parsed on enforcing routes; `tools/list` is filtered; malformed bodies are refused rather than passed; a body on a non-POST method is refused rather than forwarded unparsed | An upstream that accepts non-JSON-RPC shapes or a route left in `off` mode bypasses tool policy by design. Methods other than `tools/call` (`resources/read`, `prompts/get`, and similar) are outside the tool allow-list and must be authorized by the runtime. |
| Prompt injection through tool output | Tool allow-lists, admission-gated approvals, response caps, and audit | The gateway cannot make an unsafe or over-broad tool safe; record-level authz belongs in the data layer |
| Cross-tenant route access | Optional `routes.tenant_id`; a tenant route is invisible to other tenants and never falls through to a shorter prefix | A shared route with broad scopes is reachable by every tenant by design |
| Browser origin abuse / DNS rebinding | `Origin` is validated against an exact allow-list when CORS is configured; preflight is answered before auth; upstream CORS headers are stripped | With CORS unset, browser clients are not origin-checked; an MCP deployment should configure the allow-list |
| Audit tampering or gaps | Control-plane rows are hash-chained and `admin audit verify` walks the chain; clearing a row's marker and hash, editing it, reordering it, or placing a row outside the chain after it started breaks verification. Credential mutations write their audit intent to `audit_outbox` in the same transaction, so a crash cannot leave an active key with no event. Per-call audit is route-gated with status-derived decisions, a bounded queue, and written/drop/write-failure metrics with the ADR 0021 loss budget; identifiers only | The chain is unkeyed and starts at the oldest retained row, so a writer who can recompute the suffix, clear a marker *and* rewrite what follows, or remove the oldest rows is not detected; export to an append-only sink for that threat. Data-plane audit still drops under sustained overload by design; the loss is measured and alerted, and a missing row is an unknown outcome, not a success. |
| Call-ledger tampering or gaps | Opted-in routes write the ledger row in the transaction that claims its sequence and deny dispatch if the write fails. The plain walk verifies retained rows, counters, and tool membership. External signed checkpoints detect rewritten or shortened anchored runs, and signed prune confirmations account for deliberate deletions | The plain walk trusts the database. External coverage begins when a checkpoint is signed. Preserve an independent manifest tip to detect rollback of the manifest tail. Someone with both the signing key and database write access can forge history. Callers can reset a per-run budget with a fresh ID unless a route requires an issuer-controlled run grant. |
| Secret leakage to logs | No secret is logged; upstream errors logged by kind, not `Display`; request ids sanitized; tool arguments are not audited | URL paths and tool arguments may still contain caller-chosen secrets if callers put them there |
| Resource exhaustion | Body limits, whole-request deadline, header-read timeout, connection cap, per-IP and per-tenant rate limits, a single-flight cached readiness probe that never holds its state lock across the ping. The opt-in call ledger adds one synchronous write and a caller-controlled run count | In-process limits are per replica; ledger growth is bounded by tenant/user rate limits and whole-run retention |
| Amplification via retries | Idempotent, body-less retries only, gated by a token-bucket retry budget | Retried requests still reach the upstream twice |
| Spoofed client identity | Forwarding headers are believed only from `TRUSTED_PROXIES`; the chain is walked right to left, skipping trusted hops | A misconfigured trusted CIDR lets a caller spoof its address |
| Tenant isolation failure | Tenant/client status checked per request for API keys and for OAuth (cached, invalidated over the revocation channel); scopes per route | A single cache entry serves one key; no cross-tenant sharing |
| Revocation lag | In-process revoke and account status changes invalidate immediately; cross-process via `pg_notify` names the affected tenant or client (a wildcard is the oversized-id fallback), with `AUTH_CACHE_TTL_SECS` only as the fallback for a disconnected listener | A replica whose listener is down still waits out the TTL |
| Per-user discovery disclosure | A filtered or merged response is marked `Cache-Control: private, no-store`, loses the upstream's validators, and carries `Vary: Authorization` | An intermediary that ignores HTTP caching directives |
| Metrics endpoint disclosure | `METRICS_TOKEN` gates `/metrics` and is required in production | Development deployments may still run with it unset |
| Credential rotation without an outage | New keys use `AUTH_PEPPER`; `AUTH_PREVIOUS_PEPPERS` keeps existing keys verifiable | Remove a previous pepper only after every key issued under it has been reissued or revoked; the cache lifetime is not the migration window |
| Container breakout | Distroless, non-root, no shell, no package manager | Standard container hardening still applies |

## Assumptions

- TLS terminates at a trusted edge (Caddy, nginx, a load balancer). The gateway surfaces
  `X-Forwarded-*` advisories by stripping client-supplied values.
- OAuth is delegated to the customer's identity provider. The gateway validates
  tokens and never issues them.
- Databases use a private network and credentials from a secret store. Both services
  require `sslmode=verify-full` with `APP_ENV=production`. Operators provision the CA
  trust and scope database grants to each deployment.
- Operators are identified by named admin tokens; scopes bound what each may do, but all
  scopes are still coarse (`config:write` covers every route and upstream).
- Operate one organization per deployment. Starting the runtime with multiple
  allowed tenants requires an explicit acknowledgement. Before opting in, verify IdP
  tenant and approver assignments, connector partitions, tenant-scoped administration,
  and audit archive access. [Runtime tenant boundary](runbook.md#runtime-tenant-boundary)

## Open work

- mTLS or OIDC for the admin listener, replacing static tokens.
- Distributed rate limiting so limits hold across replicas. `RATE_LIMIT_REPLICAS` only
  divides a static budget.
- A durable call-outcome record for routes whose contract requires one. The in-process
  audit queue stays best-effort under ADR 0021; a per-route ledger extension is the path,
  not a general-purpose audit sink.
- Tool-schema pinning and drift alerts. Generic delegated OAuth exchange and
  discovery for runtime connectors remain open.
- Opaque-token introspection, with an explicit outage policy.
- Static upstream credentials, if a customer cannot use token exchange: envelope
  encryption/KMS, rotation, and a documented residual risk. The reference connector's
  read-only static token refuses production unless
  `RUNTIME_CONNECTOR_ALLOW_STATIC_TOKEN=true` explicitly accepts that model.
- Record-level authorization remains in the MCP server or data API; the gateway must
  not become the only authorization layer.
- Independent evidence for the gateway control-plane audit remains open. The gateway
  call-ledger manifest and runtime journal archive cover separate evidence streams.
  [ADR 0014](adr/0014-ledger-anchors.md), [ADR 0017](adr/0017-record-note-tool-and-runtime-evidence.md)
- Review the deployment's scope policy and audit workflow before enabling write
  tools. For `records.note.create`, the worker consumes the payload-bound approval
  before issuing the credential and the target checks the per-record grant at commit.
  [Record-note tool and runtime evidence](adr/0017-record-note-tool-and-runtime-evidence.md)
