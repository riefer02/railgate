"""Test the deployment manifest, credential preflight, and rollout ordering."""

import base64
from copy import deepcopy
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

import yaml

import provision_organization as onboarding

REPO = onboarding.MANIFESTS


def spec():
    return onboarding.read_spec(REPO / "onboarding" / "organization.example.yaml")


def secrets():
    def secret(name, fields):
        return {
            "metadata": {"name": name},
            "data": {key: base64.b64encode(value.encode()).decode() for key, value in fields.items()},
        }

    def url(role, database):
        return f"postgres://{role}:local-fixture@postgres.data:5432/{database}?sslmode=verify-full"

    return [
        secret("api-gateway", {
            "DATABASE_URL": url("gateway_app", "gateway"),
            "AUTH_PEPPER": "fixture-pepper",
            "ADMIN_TOKENS": "fixture-admin",
            "METRICS_TOKEN": "fixture-metrics",
            "OAUTH_CLIENT_SECRET": "fixture-oauth",
        }),
        secret("api-gateway-migrate", {"DATABASE_URL": url("gateway_owner", "gateway")}),
        secret("api-runtime", {
            "RUNTIME_DATABASE_URL": url("runtime_app", "runtime"),
            "RUNTIME_NOTE_TOOL_SIGNING_KEY_PEM": "fixture-pem",
        }),
        secret("api-runtime-migrate", {"RUNTIME_DATABASE_URL": url("runtime_owner", "runtime")}),
    ]


class FakeCluster(onboarding.Kubectl):
    def __init__(self, failing_migration=None):
        super().__init__("isolated-fixture", "example-org")
        self.calls = []
        self.tenants = "no tenants"
        self.namespace_document = onboarding.namespace(self.org)
        self.credential_objects = secrets()
        self.failing_migration = failing_migration

    def run(self, *args, namespaced=True, data=None):
        self.calls.append((args, json.loads(data) if data else None))
        if args[:2] == ("get", "namespace"):
            return json.dumps(self.namespace_document) if self.namespace_document else ""
        if args[:2] == ("get", "secret"):
            return json.dumps({"items": self.credential_objects})
        if args[0] == "create" and data:
            obj = json.loads(data)
            if obj["kind"] == "Job":
                return "job.batch/" + obj["metadata"]["generateName"] + "fixture"
            if obj["kind"] == "Namespace":
                self.namespace_document = obj
        if args[0] == "wait" and self.failing_migration and self.failing_migration in args[-1]:
            raise onboarding.ProvisionError("fixture migration failed")
        if args[0] == "exec":
            if "list" in args:
                return self.tenants
            if "create" in args:
                self.tenants = f"{self.org}     active"
        return ""


class ProvisionTests(unittest.TestCase):
    def test_plan_only_trusts_configured_ingress_proxy_ranges(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "organization.yaml"
            document = yaml.safe_load((REPO / "onboarding" / "organization.example.yaml").read_text())
            document["network"]["trusted_proxies"] = ["192.0.2.10/32", "2001:db8::/64"]
            path.write_text(yaml.safe_dump(document))
            objects = onboarding.resources(onboarding.read_spec(path))
            gateway = next(obj for obj in objects if obj["kind"] == "ConfigMap"
                           and obj["metadata"]["name"] == "api-gateway")
            self.assertEqual(gateway["data"]["TRUSTED_PROXIES"], "192.0.2.10/32,2001:db8::/64")

            for unsafe_range in ("0.0.0.0/0", "::/0"):
                with self.subTest(unsafe_range=unsafe_range):
                    document["network"]["trusted_proxies"] = [unsafe_range]
                    path.write_text(yaml.safe_dump(document))
                    with self.assertRaisesRegex(onboarding.ProvisionError, "default route"):
                        onboarding.read_spec(path)

    def test_plan_uses_separate_namespaces_and_preserves_the_runtime_boundary(self):
        first = spec()
        second = ("second-org", *first[1:])
        a = onboarding.resources(first)
        b = onboarding.resources(second)
        self.assertTrue(all(obj["metadata"]["namespace"] == "railgate-example-org" for obj in a))
        self.assertTrue(all(obj["metadata"]["namespace"] == "railgate-second-org" for obj in b))
        self.assertNotIn("Secret", {obj["kind"] for obj in a + b})

        def find(objects, kind, name):
            return next(obj for obj in objects if obj["kind"] == kind and obj["metadata"]["name"] == name)

        for objects, tenant in ((a, "example-org"), (b, "second-org")):
            config = find(objects, "ConfigMap", "api-runtime")["data"]
            self.assertEqual(config["RUNTIME_ALLOWED_TENANTS"], tenant)
            self.assertEqual(config["RUNTIME_ALLOW_SHARED_DEPLOYMENT"], "false")
        gateway_policy = find(a, "NetworkPolicy", "api-gateway")
        self.assertTrue(all(
            peer.get("namespaceSelector") != {}
            for rule in gateway_policy["spec"]["egress"]
            for peer in rule["to"]
        ))
        runtime_rules = [rule for rule in gateway_policy["spec"]["egress"]
                         if any(port["port"] == 8081 for port in rule["ports"])]
        self.assertEqual(runtime_rules, [{
            "to": [{"podSelector": {"matchLabels": {onboarding.NAME_LABEL: "api-runtime"}}}],
            "ports": [{"port": 8081, "protocol": "TCP"}],
        }])
        for service in onboarding.SERVICES:
            deployment = find(a, "Deployment", service)
            serving = deployment["spec"]["template"]["spec"]["containers"][0]
            self.assertEqual(serving["envFrom"][0]["secretRef"]["name"], service)
            migration = onboarding.migration_job(service, deployment, first[0])
            job = migration["spec"]["template"]
            self.assertEqual(job["metadata"]["labels"][onboarding.NAME_LABEL], f"{service}-migrate")
            container = job["spec"]["containers"][0]
            self.assertEqual(serving["image"], container["image"])
            self.assertEqual(f"{service}-migrate", container["env"][0]["valueFrom"]["secretKeyRef"]["name"])
            self.assertNotIn(
                "envFrom", container,
                "a migration Job must not inherit the serving credential environment",
            )

    def test_secret_preflight_rejects_shared_databases_and_privileged_serving_login(self):
        values = secrets()
        onboarding.check_secrets(values, spec()[3])
        cases = (
            (2, 3, "gateway", "runtime_app", "runtime_owner", "separate databases"),
            (2, 3, "runtime", "runtime_owner", "runtime_owner", "distinct"),
            (0, 1, "gateway", "gateway_app", "unrelated_owner", "must target"),
        )
        for serving, migrate, database, app, owner, error in cases:
            with self.subTest(error=error):
                changed = deepcopy(values)
                if error == "must target":
                    database = "unrelated_database"
                key = "DATABASE_URL" if serving == 0 else "RUNTIME_DATABASE_URL"
                if error != "must target":
                    changed[serving]["data"][key] = self.encoded_url(app, database)
                changed[migrate]["data"][key] = self.encoded_url(owner, database)
                with self.assertRaisesRegex(onboarding.ProvisionError, error) as failure:
                    onboarding.check_secrets(changed, spec()[3])
                self.assertNotIn("sensitive-fixture", str(failure.exception))

    def test_prepare_refuses_an_unmanaged_namespace(self):
        cluster = FakeCluster()
        cluster.namespace_document["metadata"]["labels"] = {}
        with self.assertRaisesRegex(onboarding.ProvisionError, "not owned"):
            cluster.prepare(create=True)
        self.assertEqual(len(cluster.calls), 1)

    def test_database_query_cannot_override_verified_coordinates(self):
        with self.assertRaisesRegex(onboarding.ProvisionError, "Secret api-gateway"):
            onboarding.database_coordinates(
                "postgres://gateway:fixture@postgres.data/gateway?sslmode=verify-full&host=other",
                "api-gateway",
            )

    def test_migration_failure_leaves_serving_resources_untouched(self):
        cluster = FakeCluster(failing_migration="api-runtime")
        inputs = spec()
        with self.assertRaisesRegex(onboarding.ProvisionError, "api-runtime-migrate-fixture"):
            cluster.apply(onboarding.resources(inputs), inputs[2], inputs[3])
        writes = [doc for args, doc in cluster.calls if args[0] == "apply" and "--dry-run=server" not in args]
        self.assertEqual(len(writes), 1)
        self.assertEqual({"ConfigMap", "NetworkPolicy"}, {obj["kind"] for obj in writes[0]["items"]})
        self.assertTrue(all(args[0] not in ("exec", "rollout") for args, _ in cluster.calls))
        self.assertEqual(cluster.calls[-1][0][:3], ("delete", "configmap", "railgate-onboarding-lock"))

    def test_repeat_apply_keeps_the_existing_tenant_and_binds_the_gateway_route(self):
        cluster = FakeCluster()
        inputs = spec()
        for _ in range(2):
            cluster.apply(onboarding.resources(inputs), inputs[2], inputs[3])
        commands = [args for args, _ in cluster.calls]
        self.assertEqual(sum(args[-3:] == ("tenant", "create", "example-org") for args in commands), 1)
        routes = [args for args in commands if args[6:9] == ("admin", "route", "put")]
        self.assertEqual(len(routes), 2)
        for route in routes:
            self.assertEqual(route[route.index("--tenant") + 1], "example-org")
        for index, args in enumerate(commands):
            if args[0] == "rollout":
                self.assertGreaterEqual(sum(step[0] == "wait" for step in commands[:index]), 2)
        upstreams = [args for args in commands if args[6:9] == ("admin", "upstream", "put")]
        self.assertEqual(len(upstreams), 2)
        for upstream in upstreams:
            self.assertEqual(upstream[upstream.index("--exchange-scope") + 1], inputs[2]["exchange_scope"])

    def test_read_connector_requires_read_scope_at_both_boundaries(self):
        inputs = spec()
        connector = {"kind": "read", "url": "https://records.example.org", "customer": "customer-a"}
        environment = onboarding.environment(inputs[0], inputs[2], connector)
        self.assertEqual(environment["api-runtime"]["RUNTIME_REQUIRED_SCOPES"], "data:read")
        cluster = FakeCluster()
        cluster.configure_route(inputs[2], connector)
        route = cluster.calls[-1][0]
        scopes = [value for key, value in zip(route, route[1:]) if key == "--scope"]
        self.assertEqual(scopes, ["runtime:jobs", "data:read"])

    @staticmethod
    def encoded_url(role, database):
        return base64.b64encode(
            f"postgres://{role}:sensitive-fixture@postgres.data:5432/{database}?sslmode=verify-full".encode()
        ).decode()


if __name__ == "__main__":
    unittest.main()
