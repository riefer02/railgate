# Identity-provider token exchange and refresh

Provider research recorded on 2026-12-02. The deployed credential paths are documented
in the [runtime guide](../runtime/README.md#credential-provider).

The question was whether a generic delegated connector grant could rely on the
IdP issuing a refresh token, so a long job could outlive the user's access token.

Short-lived access tokens are the common denominator. Refresh-on-exchange depends
on the provider and client policy.

## What the providers actually do

| Provider | Exchange grant | Refresh token from the exchange? | Delegation claims |
|---|---|---|---|
| **RFC 8693** | `urn:ietf:params:oauth:grant-type:token-exchange` | The RFC says a refresh token is typically **not** issued when exchanging one temporary credential for another. | `act`/`may_act` are defined for delegation. |
| **Keycloak** 26.2+ | Standard token exchange V2, RFC 8693, enabled by default. | Only if the client enables **Allow refresh token in Standard Token Exchange**; default is **No**. Delegated exchange is transient and returns no refresh token. Exchanged access-token expiry is capped by the subject token. | Delegation (`act`/`may_act`) is preview and needs consent. |
| **Auth0** | Custom Token Exchange and On-Behalf-Of use RFC 8693. | Custom Token Exchange can return a refresh token if `offline_access` is requested and allowed by the tenant/policy. | Delegation/actor support is newer and feature-gated. |
| **Okta** | On-Behalf-Of token exchange, RFC 8693. | **No** for service apps: `offline_access` and OIDC scopes are rejected, so no refresh token. | `act` chain, maximum depth 5. |
| **Microsoft Entra ID** | On-Behalf-Of, but **not RFC 8693**: `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer` with `requested_token_use=on_behalf_of`. | Only when `offline_access` is requested; the token is bound to the middle-tier client. | No standard `act`; different claim model (`azp`, `appid`, `oid`, `tid`). |
| **Google** | No standard RFC 8693 exchange; Cloud STS / service-account impersonation issues short-lived tokens. | No refresh token from the exchange. | No `act`. |
| **AWS Cognito** | No standard token-exchange grant. | Not applicable. | Not applicable. |

Sources:

- RFC 8693, OAuth 2.0 Token Exchange (refresh-token guidance).
- Keycloak, [Configuring and using token exchange](https://www.keycloak.org/securing-apps/token-exchange).
- Auth0, [A Developer's Guide to Flexible Token Exchange](https://auth0.com/blog/developers-guide-flexible-token-exchange-auth0) and On-Behalf-Of token exchange docs.
- Okta, [Set up OAuth 2.0 On-Behalf-Of Token Exchange](https://developer.okta.com/docs/guides/set-up-token-exchange/main/).
- Microsoft, [OAuth 2.0 On-Behalf-Of flow](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-on-behalf-of-flow).
- Google, Cloud OAuth / service-account impersonation docs.

## Credential paths in Railgate

The gateway can exchange a caller token for a runtime-audience token on a configured
`/agent` route. The runtime validates that token and records the admitted scopes.
For downstream calls, the read connector uses a fixed-partition credential and
`records.note.create` issues a short-lived token after consuming the approval.
The note target checks the record grant when it commits the write.
[Staging isolation proof](../deploy/staging/README.md) ·
[Record-note credential](record-note-tool.md#set-up-the-target-and-runtime)

## Proposed generic downstream exchange

[ADR 0008](adr/0008-agent-runtime-boundary.md) and
[ADR 0013](adr/0013-job-scoped-connector-credentials.md) describe a generic delegated
connector provider. Its proposed baseline uses short-lived credentials and assumes
the deployment may have no refresh support.

- A short-lived access token, audience-scoped to the connector, with read-only
  scopes and `sub` / `act` / `tenant` / `customer_id` / `parent_request_id` /
  `run_id`.
- If the IdP issues the token at admission, its lifetime must cover queue time
  and execution. If the runtime holds a delegated grant, keep it encrypted or
  opaque and expire it with the job.
- Fail with reauthorization required when a job needs a credential after its
  expiry. Confirm the chosen provider's token and revocation behaviour before
  enabling it for dispatch.

Evaluate refresh as a per-deployment capability. Record what the chosen IdP issues.

- does the exchange return a refresh token, and under which client setting?
- is the refresh token bound to the actor client, the subject session, or both?
- does revoking the subject token revoke the exchanged refresh chain?
- can the runtime use it directly, or must the gateway broker the refresh?

Until those answers exist, persisting a refresh handle would be a promise the
runtime cannot keep on another IdP.

## Open decisions for generic exchange

1. **Token TTL vs. queue time.** If admission mints the token, a long queue can
   expire it before a worker claims the job. Either bound the queue by the token
   TTL (and fail fast), or mint at claim time through a gateway/IdP exchange.
2. **`job_id` in the token.** The runtime mints `job_id`; the gateway does not
   know it at admission. Putting `job_id` in the token needs a two-phase
   admission (reserve the id, then mint) or a second exchange. v1 can join on
   `run_id` + `parent_request_id` and add `job_id` later.
3. **Token storage.** Decide whether the runtime retains an encrypted or opaque
   grant or reacquires a credential at claim time.
4. **Downscoping.** One connector audience and read-only scopes per deployment;
   never reuse the inbound gateway token.
