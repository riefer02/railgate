# Assist an organization onto Railgate

Use this procedure to give one organization a gateway and runtime in its own
namespace. Each organization uses its own databases, credential roles, and
configured tenant. All organizations can use the same verified image pair.

## Prepare the platform inputs

- Use an existing Kubernetes context with the ingress, monitoring, operator,
  and database network boundaries described in the [Kubernetes guide](../README.md).
  The namespace policies require a CNI that enforces them. List the IdP and
  connector HTTPS address ranges in the organization file. Include the
  Postgres range as well if it is outside the cluster's `data` namespace.
- Provision two empty databases and separate schema-owner and serving logins
  for each. Give each serving login access to its database and schema, with
  table, sequence, and migration-history privileges for its service. Set default
  privileges for the schema owner before migrations so the serving login can
  use new tables and sequences. Keep the four logins scoped to this organization.
- Configure tenant and user membership at the IdP. Set up the gateway token
  exchange client and distinct gateway and runtime audiences. The IdP must
  preserve the tenant, customer, and granted scopes in the exchanged token.
  Set `identity.exchange_scope` if the provider requires an explicit scope
  request for the runtime audience. Verify the provider caps the exchanged
  scopes to the caller's grant. The gateway route requires `runtime:jobs`.
  Reads also require `data:read`. The runtime checks the action scope for
  record notes.
- Set up the connector target. For `record-note`, configure the target public
  key and record grants as in the [record-note setup](../../../docs/record-note-tool.md#set-up-the-target-and-runtime).
  For `read`, use a credential scoped to the configured tenant and customer.

Copy [the example input](organization.example.yaml) and edit the tenant ID,
identity settings, connector, allowed networks, and verified release digests.
Use the same image pair listed in the release workflow. The input contains
deployment settings and references only. Store credentials in the platform
secret manager.

## Render and prepare

From the repository root, use a Python environment with the dependencies in
`scripts/requirements-ci.txt`. The cluster commands also require `kubectl`.

```bash
cp deploy/k8s/onboarding/organization.example.yaml .local/org-a.yaml
# Edit the copy for the organization.
python3 scripts/provision_organization.py plan .local/org-a.yaml
python3 scripts/provision_organization.py prepare .local/org-a.yaml --context "$KUBE_CONTEXT"
```

`plan` renders the namespace, configuration, and serving resources without
contacting the cluster. `prepare` creates a labeled namespace such as
`railgate-org-a` and checks its labels on repeat runs. It rejects an existing
namespace managed elsewhere.

Sync these Secrets into that namespace from the platform secret manager.
Use Postgres URLs with passwords and `sslmode=verify-full`. Point each pair of
serving and migration URLs at the same host, port, and database. The images
must trust the CA used by Postgres, the IdP, and the target.

| Secret | Keys |
| --- | --- |
| `api-gateway` | `DATABASE_URL` for the serving login, `AUTH_PEPPER`, `ADMIN_TOKENS`, `METRICS_TOKEN`, `OAUTH_CLIENT_SECRET` |
| `api-gateway-migrate` | `DATABASE_URL` for the gateway schema owner |
| `api-runtime` | `RUNTIME_DATABASE_URL` for the serving login and either `RUNTIME_NOTE_TOOL_SIGNING_KEY_PEM` or `RUNTIME_CONNECTOR_TOKEN` |
| `api-runtime-migrate` | `RUNTIME_DATABASE_URL` for the runtime schema owner |

## Apply and verify

```bash
python3 scripts/provision_organization.py apply .local/org-a.yaml --context "$KUBE_CONTEXT"
```

The command checks the Secret keys and database coordinates without printing
their values. It validates the serving manifests with the API server, runs
both migration Jobs, and updates the serving Deployments after migrations
complete. It waits for both rollouts and configures a tenant-bound gateway
`/agent` route to the runtime in the same namespace. The internal gateway-to-runtime
hop uses HTTP and the same-namespace network policy. Use TLS at the external
ingress.

Point the organization's private app route or ingress hostname at the
`api-gateway` Service in its namespace. Keep the admin and runtime-operations
Services private. Run a configured-target canary with an organization user
token and verify another tenant's token cannot use the route before opening
traffic. [Canary and rollout checks](../../../docs/runbook.md#publish-and-promote-a-release)

If a migration fails, correct the cause and rerun the same `apply`. SQLx skips
completed migrations. The command prints the generated Job name for inspection
with `kubectl describe job` or `kubectl logs job/<name>`. If the operator process
was killed, check for running Jobs and continuing rollouts before deleting
the `railgate-onboarding-lock` ConfigMap in that namespace and retrying.
Use the [release procedure](../../../docs/runbook.md#publish-and-promote-a-release)
for upgrades of an existing organization.

The platform team retains ownership of database and Secret creation, IdP
membership, ingress, backup scheduling, and credential rotation. To rotate a
Secret that supplies environment variables, sync it through the secret manager
and roll the affected workload.
