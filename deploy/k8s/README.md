# Kubernetes manifests

For a repeatable first deployment into a shared cluster, use
[assisted organization onboarding](onboarding/README.md). The guide also
describes [tenant boundaries](onboarding/README.md#deployment-and-tenant-boundaries)
and [shared infrastructure outages](onboarding/README.md#operate-a-fleet-of-deployments).

Apply order: `configmap.yaml`, `secret.yaml` (from `secret.example.yaml`),
`deployment.yaml`, `service.yaml`, `scaling.yaml`, `networkpolicy.yaml`. The runtime
has the same set in `runtime.yaml` and `runtime-scaling.yaml`.

The manifests pin a published image pair from the same verified `main` build.
The pair runs on Linux amd64 nodes. Promote both digests together from the
release workflow summary and use that pair for the migration jobs and canary.
[Default image build](https://github.com/riefer02/railgate/actions/runs/48173374262) ·
[Release and migration procedure](../../docs/runbook.md#publish-and-promote-a-release)

Configure the following for your cluster before applying the manifests:

- **Secrets.** `secret.example.yaml` is a shape, not a value. Set
  `DATABASE_URL`, `AUTH_PEPPER`, `ADMIN_TOKENS`, `METRICS_TOKEN`, and the runtime
  `RUNTIME_DATABASE_URL` from your secret manager. Use `sslmode=verify-full`.
  For a private CA, mount its trust bundle and point `sslrootcert` at that file.
- **Identity provider.** `RUNTIME_ISSUER` and `RUNTIME_JWKS_URL` are examples. Add the
  IdP's CIDR to the runtime NetworkPolicy egress placeholder; a public issuer is not a
  pod IP. Without it `/ready` stays `503`.
  Set `RUNTIME_ALLOWED_TENANTS` to the tenant claim value issued by that IdP before
  promoting a runtime that enforces the allowlist.
  [Runtime tenant boundary](../../docs/runbook.md#runtime-tenant-boundary)
- **Upstreams.** `UPSTREAM_ALLOW_HOSTS` names internal hosts. Add an `ipBlock` rule for
  every external upstream and keep `UPSTREAM_REQUIRE_HTTPS` true.
- **Client address.** `TRUSTED_PROXIES` must name the ingress controller's pod CIDR, or
  every caller shares the ingress pod's rate-limit bucket.
- **Operations listener.** Probes and `api-runtime-metrics` use port 8082
  (`RUNTIME_OPS_BIND`); keep it private to monitoring and operators. Only the job API on
  8081 is exposed through the gateway.
- **Metrics scrape.** `METRICS_TOKEN` is required in production, so the Prometheus
  job must send `Authorization: Bearer <token>` (for example `bearer_token_file`)
  to `api-gateway-metrics:8080` and to the runtime operations listener on 8082.
  Without it the first scrape is a 401 and the sample `GatewayDown` alert fires.
- **Limits.** `RATE_LIMIT_REPLICAS` covers the gateway HPA maximum plus the
  rolling-update surge (`maxReplicas` + `maxSurge`). Set the
  same runtime admission and running limits on every replica. Allow up to 12
  Postgres connections per gateway replica and 10 per runtime replica at the
  sample settings, plus surge replicas, migrations, and operator sessions.
- **Placement.** Both deployments require two eligible worker nodes for their
  minimum replica count. Use a zone-spread overlay when the production cluster
  spans zones and rehearse losing one node while jobs and requests are active.
- **Scaling.** The sample HPAs use CPU. With a Prometheus-to-Kubernetes metrics
  adapter, export `max(runtime_oldest_runnable_seconds)` as an external metric
  and merge [the optional queue scaling patch](runtime-queue-scaling.patch.yaml)
  into the runtime HPA. CPU remains a second signal. Check ramp-up,
  stabilization, Postgres pool headroom, and the effect of tenant caps before
  raising the HPA maximum.
- **Job backend.** A production runtime refuses to start unless exactly one
  backend is configured: the reference connector (`RUNTIME_CONNECTOR_BASE_URL`
  plus `RUNTIME_CONNECTOR_TENANT` and `RUNTIME_CONNECTOR_CUSTOMER`) or the
  record-note tool (`RUNTIME_NOTE_TOOL_URL` and its signing key). The sample
  leaves both commented out; uncomment and fill one in before applying, or the
  pod exits with a configuration error. Scope the connector origin and its read
  credential to that partition.

Apply database migrations with schema-owner credentials before starting the
serving deployments. For a first local run with bundled Postgres and an IdP,
use the [Compose quick start](../../README.md#quick-start).
