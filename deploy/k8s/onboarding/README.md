# Assist an organization onto Railgate

Use this procedure to give one organization a gateway and runtime in its own
namespace. Each organization uses its own databases, credential roles, and
configured tenant. All organizations can use the same verified image pair.

## Deployment and tenant boundaries

The default operating model is one Railgate deployment per organization. An
organization's deployment consists of gateway and runtime replicas, their
databases, and scoped credentials. Several deployments can share a Kubernetes
cluster, ingress, Postgres server, identity provider, and secret manager.
Kubernetes RBAC, network policies, and database grants scope access.
Availability depends on the shared services each deployment uses.

A hosted application can offer one sign-in and one customer portal. The portal
checks the user's organization membership and selects the organization's
gateway from trusted deployment records. An optional subdomain can select a
route through a shared ingress. The gateway and runtime still validate the
caller and tenant. The portal can show organization-scoped job and approval
status through the runtime API, subject to job ownership and approver roles.
Keep the gateway admin dashboard and runtime operations console private to
operators.

The workflow in this guide starts with an operator and prepared platform
inputs. A subscription product supplies its own signup, billing, organization
membership, and provisioning trigger. It can invoke the same workflow after
approving an organization and make the workspace available after the canary
passes.

## Prepare the platform inputs

- Use an existing Kubernetes context with the ingress, monitoring, operator,
  and database network boundaries described in the [Kubernetes guide](../README.md).
  The namespace policies require a CNI that enforces them. List the IdP and
  connector HTTPS address ranges in the organization file. Include the
  Postgres range as well if it is outside the cluster's `data` namespace.
  Set `network.trusted_proxies` to the ingress peer CIDRs the gateway actually
  sees. For direct traffic, leave the list empty. An empty list behind an edge
  proxy makes calls share its per-IP bucket and records its address in audit.
- Provision two empty databases and separate schema-owner and serving logins
  for each. Give each serving login access to its database and schema, with
  table, sequence, and migration-history privileges for its service. Set default
  privileges for the schema owner before migrations so the serving login can
  use new tables and sequences. Keep the four logins scoped to this organization.
  Verify each login's database grants before onboarding. The Secret preflight
  compares connection settings within one organization. Record database ownership
  in the deployment inventory and enforce access with Postgres grants.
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
Services private.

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

## Checklist before opening traffic

- Record the organization and its dedicated database pair in the deployment
  inventory. Confirm the serving and migration logins cannot connect to other
  organizations' databases.
- Verify both image attestations against the expected source commit. Record the
  pair of digests and confirm both deployments are ready.
- Exercise the configured connector through the edge using the procedure below.
  Confirm the gateway attributes the request to the caller, and verify a
  foreign tenant's token cannot use the route. Confirm only operators can reach
  the administration and runtime operations listeners.
- Set the organization's retention windows and schedule encrypted backups of
  both databases. Record who can access the backups, archives, and signing
  keys. Schedule evidence exports before the corresponding retention deadlines
  and retain them separately from the source databases. Rehearse a restore and
  compare the restored state with independently retained evidence and target
  receipts. [Backup and restore](../../../docs/runbook.md#back-up-and-restore) ·
  [Runtime evidence archive](../../../docs/record-note-tool.md#seal-and-verify-runtime-evidence) ·
  [Gateway call-ledger anchors](../../../docs/ledger-anchors.md)

### Verify the configured connector

For `read`, use the [read canary](../../../docs/runbook.md#run-the-configured-target-release-canary)
with the edge URL, a token scoped to the fixture partition, and its expected
result.

For `record-note`, use a dedicated fixture record and distinct requester and
approver tokens for the organization. Grant the requester access to the fixture
record at the target. Use the short-lived gateway tokens at the edge.

1. Submit the [note input](../../../docs/record-note-tool.md#set-up-the-target-and-runtime)
   to `POST /agent/jobs` with a fresh `note_id` and a stable `Idempotency-Key`
   for this test. Save the job ID. Confirm `GET /agent/jobs/{jobId}` reaches
   `awaiting_approval` and that the target has no receipt for the fixture note.
2. Use the approver token on `GET /agent/jobs/{jobId}/approvals` to obtain the
   approval ID. Send `{"decision":"allow"}` to
   `POST /agent/approvals/{approvalId}/decision` and expect `202`.
3. Confirm the job reaches `succeeded`. Compare the `target_receipt` in the
   approval event feed with the independent receipt for the fixture `note_id`.
   Keep the result with the rollout record. [Read an independent receipt](../../../docs/record-note-tool.md#reconcile-a-lost-confirmation)

## Operate a fleet of deployments

Keep one deployment record per organization with its tenant ID, cluster,
namespace, endpoint, database and secret references, running image digests, and
last canary and restore results. Keep the desired image pair and non-secret
settings in version control or the deployment system. Reuse the same verified
image pair across organizations. Roll it out to a canary deployment first, then
promote in batches. The gateway and runtime databases hold each organization's
durable state across pod replacements and releases.

| Fault | Impact and recovery |
| --- | --- |
| Gateway or runtime pod fails | Healthy replicas can serve while the pod is replaced. The runtime recovers abandoned jobs after the lease expires and the sweep runs. Check target receipts before retrying an uncertain write. |
| Worker node or availability zone fails | Replicas spread across healthy nodes can keep serving if the dependencies and capacity remain available. Zone tolerance depends on workload placement and the availability of Postgres, ingress, and the IdP. |
| A cluster or shared dependency fails | Every organization that relies on that dependency can be affected. A cluster replacement needs its deployment configuration, credential access, and recoverable databases. Compare the restored state with retained evidence and use target receipts to reconcile uncertain writes. |

Measure upgrade and recovery time with one representative deployment before
expanding the fleet. Use Prometheus for fleet health and the private Railgate
dashboards for replica and runtime operations. If the outage impact of one
cluster exceeds the recovery objectives, divide organizations among independently
recoverable clusters and database groups. Shared ingress, identity providers,
and other common dependencies can still affect multiple groups. [Fleet monitoring](../../../docs/adr/0018-fleet-metrics.md) ·
[Backup and restore rehearsal](../../../docs/runbook.md#back-up-and-restore)
