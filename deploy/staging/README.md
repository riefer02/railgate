# Staging isolation proof

Run `just staging-proof` to start this disposable stack, verify its contracts, and
tear it down. The stack uses the gateway and runtime images from this checkout,
Keycloak 26.3, PostgREST 13, and Postgres 18. It publishes loopback ports 18085,
18086, 18088, and 18089.

The proof obtains tokens for synthetic customers in two tenants from Keycloak, checks the
issued audience and scopes, and exercises the gateway's authenticated token
exchange. PostgREST validates the token for the data API and Postgres row-level
policy applies the tenant, customer, and read scope. Both tenants have a record
with the same customer ID. Each can see only its own records.

The proof submits jobs through the gateway and checks a successful read and
the fixed connector's partition restriction. It also verifies that foreign
approvers cannot read or cancel jobs, decide approvals, or see the other
tenant's approval lists, exports, and event feeds.

This stack uses a disposable realm, synthetic records, and a short-lived
fixture token for the runtime's fixed-partition provider. Verify operator
access to administration and independent archives in the actual deployment.
Use its IdP and target sandbox to validate delegated connector grants,
downstream idempotency, and reconciliation before enabling writes.
[Runtime tenant boundary](../../docs/runbook.md#runtime-tenant-boundary)

[Keycloak standard token exchange](https://www.keycloak.org/securing-apps/token-exchange)
and [PostgREST authentication](https://docs.postgrest.org/en/v13/references/auth.html)
describe the external contracts the fixture uses.
