#!/usr/bin/env python3
"""Deploy one organization using an existing cluster, database pair, and Secrets."""

from __future__ import annotations

import argparse
import base64
from copy import deepcopy
from hashlib import sha256
import ipaddress
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import parse_qs, unquote, urlsplit

import yaml

MANIFESTS = Path(__file__).resolve().parents[1] / "deploy" / "k8s"
MANAGED_BY = "railgate-onboarding"
ORG_LABEL = "railgate.io/organization"
MANAGER_LABEL = "app.kubernetes.io/managed-by"
NAME_LABEL = "app.kubernetes.io/name"
SERVICES = ("api-gateway", "api-runtime")
INPUT_FILES = (
    "configmap.yaml", "deployment.yaml", "service.yaml", "networkpolicy.yaml",
    "scaling.yaml", "runtime.yaml", "runtime-scaling.yaml",
)
RUNTIME_URL = "http://api-runtime:8081"


class ProvisionError(Exception):
    """A configuration or deployment error safe to present to the operator."""


def mapping(value, required, optional=()):
    if not isinstance(value, dict) or set(required) - value.keys() or value.keys() - set(required) - set(optional):
        raise ProvisionError(f"Required fields are {', '.join(required) or 'none'}. Optional fields are {', '.join(optional) or 'none'}.")
    return value


def string(value, field):
    if not isinstance(value, str) or not value or value.strip() != value or any(ord(c) < 32 or ord(c) == 127 for c in value):
        raise ProvisionError(f"{field} must be a non-empty string without outer whitespace or control characters")
    return value


def https_url(value, field):
    raw = string(value, field)
    try:
        url = urlsplit(raw)
        _ = url.port
    except ValueError:
        raise ProvisionError(f"{field} must be an HTTPS URL") from None
    if (url.scheme != "https" or not url.hostname or url.username is not None or
            url.password is not None or url.query or url.fragment or any(c.isspace() for c in raw)):
        raise ProvisionError(f"{field} must be an HTTPS URL without credentials, query, or fragment")
    return raw


def organization_id(value):
    if not isinstance(value, str) or not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,52}[a-z0-9])?", value):
        raise ProvisionError("organization must be a 1–54 character lowercase DNS label")
    return value


def cidrs(value):
    if not isinstance(value, list):
        raise ProvisionError("network entries must be lists of CIDRs")
    try:
        return sorted({str(ipaddress.ip_network(cidr)) for cidr in value if string(cidr, "CIDR")})
    except ValueError:
        raise ProvisionError("network entry is not a valid CIDR") from None


def read_spec(path):
    with path.open() as source:
        raw = mapping(yaml.safe_load(source), ("organization", "images", "identity", "connector"), ("network",))
    org = organization_id(raw["organization"])
    images = mapping(raw["images"], ("gateway", "runtime"))
    for image in images.values():
        if not re.fullmatch(r"[^/\s]+/[^@\s]+@sha256:[0-9a-f]{64}", string(image, "image")):
            raise ProvisionError("images must be fully qualified and pinned by digest")

    identity = mapping(raw["identity"], (
        "issuer", "jwks_url", "token_endpoint", "client_id",
        "gateway_audience", "gateway_resource", "runtime_audience",
    ), ("exchange_scope",))
    for field in ("issuer", "jwks_url", "token_endpoint", "gateway_resource"):
        https_url(identity[field], field)
    for field in ("client_id", "gateway_audience", "runtime_audience"):
        string(identity[field], field)
    if "exchange_scope" in identity:
        string(identity["exchange_scope"], "exchange_scope")
    if identity["gateway_audience"] == identity["runtime_audience"]:
        raise ProvisionError("gateway and runtime require distinct token audiences")

    connector = mapping(raw["connector"], ("kind", "url"), ("customer", "collection_path"))
    https_url(connector["url"], "connector URL")
    if connector["kind"] == "read":
        string(connector.get("customer"), "connector customer")
        path = string(connector.get("collection_path", "/records"), "collection_path")
        if not re.fullmatch(r"/[A-Za-z0-9/_-]+", path) or "//" in path:
            raise ProvisionError("collection_path must be a fixed absolute path")
    elif connector["kind"] == "record-note":
        if "customer" in connector or "collection_path" in connector:
            raise ProvisionError("Omit customer and collection_path for the record-note connector")
    else:
        raise ProvisionError("connector kind must be read or record-note")

    network = mapping(raw.get("network", {}), (), ("gateway_https", "runtime_https", "postgres", "trusted_proxies"))
    networks = {key: cidrs(value) for key, value in network.items()}
    if {"0.0.0.0/0", "::/0"}.intersection(networks.get("trusted_proxies", [])):
        raise ProvisionError("network.trusted_proxies cannot include a default route")
    return org, images, identity, connector, networks


def namespace_name(org):
    return f"railgate-{org}"


def namespace(org):
    return {
        "apiVersion": "v1", "kind": "Namespace",
        "metadata": {
            "name": namespace_name(org),
            "labels": {ORG_LABEL: org, MANAGER_LABEL: MANAGED_BY},
        },
    }


def environment(org, identity, connector):
    gateway = {
        "OAUTH_ISSUER": identity["issuer"],
        "OAUTH_JWKS_URI": identity["jwks_url"],
        "OAUTH_TOKEN_ENDPOINT": identity["token_endpoint"],
        "OAUTH_CLIENT_ID": identity["client_id"],
        "OAUTH_AUDIENCE": identity["gateway_audience"],
        "OAUTH_RESOURCE": identity["gateway_resource"],
        "OAUTH_AUTHORIZATION_SERVERS": identity["issuer"],
        "OAUTH_DEFAULT_TENANT": org,
        "OAUTH_SCOPES_SUPPORTED": "runtime:jobs,data:read" if connector["kind"] == "read"
        else "runtime:jobs,records:note:write",
        "UPSTREAM_ALLOW_HOSTS": "api-runtime",
        "UPSTREAM_REQUIRE_HTTPS": "false",
        "UPSTREAM_EGRESS": "deny-link-local",
    }
    runtime = {
        "RUNTIME_ISSUER": identity["issuer"],
        "RUNTIME_JWKS_URL": identity["jwks_url"],
        "RUNTIME_AUDIENCE": identity["runtime_audience"],
        "RUNTIME_ALLOWED_TENANTS": org,
        "RUNTIME_ALLOW_SHARED_DEPLOYMENT": "false",
    }
    if connector["kind"] == "read":
        runtime.update(
            RUNTIME_CONNECTOR_BASE_URL=connector["url"],
            RUNTIME_CONNECTOR_COLLECTION_PATH=connector.get("collection_path", "/records"),
            RUNTIME_CONNECTOR_TENANT=org,
            RUNTIME_CONNECTOR_CUSTOMER=connector["customer"],
            RUNTIME_CONNECTOR_ALLOW_STATIC_TOKEN="true",
            RUNTIME_REQUIRED_SCOPES="data:read",
        )
    else:
        runtime.update(
            RUNTIME_NOTE_TOOL_URL=connector["url"],
            RUNTIME_APPROVAL_TYPES="records.note.create",
            RUNTIME_ACTION_SCOPES="records.note.create=records:note:write",
        )
    return {"api-gateway": gateway, "api-runtime": runtime}


def egress_rule(cidrs, port):
    return {
        "to": [{"ipBlock": {"cidr": cidr}} for cidr in cidrs],
        "ports": [{"port": port, "protocol": "TCP"}],
    }


def migration_policy(policy):
    service = policy["metadata"]["name"]
    metadata = deepcopy(policy["metadata"])
    metadata["name"] = f"{service}-migrate"
    # The base policies' database and DNS rules are the only egress needed here.
    rules = [rule for rule in policy["spec"]["egress"]
             if {port["port"] for port in rule["ports"]} <= {53, 5432}]
    return {
        "apiVersion": policy["apiVersion"], "kind": "NetworkPolicy", "metadata": metadata,
        "spec": {
            "podSelector": {"matchLabels": {NAME_LABEL: f"{service}-migrate"}},
            "policyTypes": ["Ingress", "Egress"], "ingress": [], "egress": rules,
        },
    }


def resources(spec):
    org, images, identity, connector, network = spec
    configs = environment(org, identity, connector)
    configs["api-gateway"]["TRUSTED_PROXIES"] = ",".join(network.get("trusted_proxies", []))
    candidates = []
    for filename in INPUT_FILES:
        with (MANIFESTS / filename).open() as source:
            candidates.extend(doc for doc in yaml.safe_load_all(source) if doc and doc["kind"] != "Secret")
    objects = []
    for resource in candidates:
        kind = resource["kind"]
        metadata = resource["metadata"]
        name = metadata["name"]
        metadata["namespace"] = namespace_name(org)
        metadata.setdefault("labels", {}).update({ORG_LABEL: org, MANAGER_LABEL: MANAGED_BY})
        if kind == "ConfigMap":
            resource["data"].update(configs[name])
        if kind == "Deployment":
            template = resource["spec"]["template"]
            data = next(doc["data"] for doc in candidates
                        if doc["kind"] == "ConfigMap" and doc["metadata"]["name"] == name)
            template["metadata"]["annotations"] = {
                "railgate.io/config-digest": sha256(json.dumps(data, sort_keys=True).encode()).hexdigest(),
            }
            template["spec"]["automountServiceAccountToken"] = False
            container = template["spec"]["containers"][0]
            container["image"] = images[name.removeprefix("api-")]
            # The onboarding policy takes precedence over keys in the supplied Secrets.
            container["envFrom"].reverse()
        if kind == "NetworkPolicy":
            # Keep database and DNS access from the base. Limit application egress
            # to the explicit target ranges and the runtime in this namespace.
            rules = [rule for rule in resource["spec"]["egress"]
                     if {port["port"] for port in rule["ports"]} <= {53, 5432}]
            resource["spec"]["egress"] = rules
            for rule in rules:
                if rule["ports"] == [{"protocol": "UDP", "port": 53}]:
                    rule["ports"].append({"protocol": "TCP", "port": 53})
            for port, key in ((443, f"{name.removeprefix('api-')}_https"), (5432, "postgres")):
                if network.get(key):
                    rules.append(egress_rule(network[key], port))
            if name == "api-gateway":
                rules.append({
                    "to": [{"podSelector": {"matchLabels": {NAME_LABEL: "api-runtime"}}}],
                    "ports": [{"port": 8081, "protocol": "TCP"}],
                })
            objects.append(migration_policy(resource))
        objects.append(resource)
    return objects


def migration_job(service, deployment, org):
    template = deployment["spec"]["template"]["spec"]
    container = deepcopy(template["containers"][0])
    binary = f"/usr/local/bin/{service}"
    variable = "DATABASE_URL" if service == "api-gateway" else "RUNTIME_DATABASE_URL"
    container["command"] = [binary, "admin", "migrate"] if service == "api-gateway" else [binary, "migrate"]
    container["env"] = [{"name": variable, "valueFrom": {
        "secretKeyRef": {"name": f"{service}-migrate", "key": variable},
    }}]
    # Schema commands read only the database URL. Keeping the serving envFrom
    # would hand the gateway migration Job AUTH_PEPPER, ADMIN_TOKENS, and the
    # OAuth client secret it never uses.
    container.pop("envFrom", None)
    for key in ("ports", "startupProbe", "livenessProbe", "readinessProbe", "lifecycle"):
        container.pop(key, None)
    return {
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {
            "generateName": f"{service}-migrate-", "namespace": namespace_name(org),
            "labels": {ORG_LABEL: org, MANAGER_LABEL: MANAGED_BY},
        },
        "spec": {
            "activeDeadlineSeconds": 300, "backoffLimit": 0, "ttlSecondsAfterFinished": 3600,
            "template": {
                "metadata": {"labels": {NAME_LABEL: f"{service}-migrate"}},
                "spec": {
                    "restartPolicy": "Never", "automountServiceAccountToken": False,
                    "securityContext": template["securityContext"], "containers": [container],
                    "volumes": template.get("volumes", []),
                },
            },
        },
    }


def secret_data(secret, required):
    name = secret["metadata"]["name"]
    data = secret.get("data", {})
    if data.keys() != set(required):
        raise ProvisionError(f"Secret {name} must contain only {', '.join(required)}")
    try:
        values = {key: base64.b64decode(value, validate=True).decode() for key, value in data.items()}
    except (ValueError, TypeError) as error:
        raise ProvisionError(f"Secret {name} has invalid encoded values") from error
    if any(not value.strip() or "CHANGE_ME" in value for value in values.values()):
        raise ProvisionError(f"Secret {name} has empty or placeholder values")
    return values


def database_coordinates(value, name):
    try:
        url = urlsplit(value)
        host = ((url.hostname or "").rstrip("."), url.port or 5432)
        principal = unquote(url.username or "")
        database = unquote(url.path.removeprefix("/"))
        options = parse_qs(url.query, keep_blank_values=True)
    except ValueError:
        raise ProvisionError(f"Secret {name} has an invalid database URL") from None
    if (url.scheme not in {"postgres", "postgresql"} or not host[0] or not principal or
            not database or "/" in database or not url.password or url.fragment or
            options.get("sslmode") != ["verify-full"] or
            options.keys() - {"sslmode", "sslrootcert", "application_name"}):
        raise ProvisionError(f"Secret {name} needs a scoped Postgres login and sslmode=verify-full")
    return host, database, principal


def check_secrets(items, connector):
    secrets = {secret["metadata"]["name"]: secret for secret in items}
    runtime_key = "RUNTIME_CONNECTOR_TOKEN" if connector["kind"] == "read" else "RUNTIME_NOTE_TOOL_SIGNING_KEY_PEM"
    keys = {
        "api-gateway": ("DATABASE_URL", "AUTH_PEPPER", "ADMIN_TOKENS", "METRICS_TOKEN", "OAUTH_CLIENT_SECRET"),
        "api-runtime": ("RUNTIME_DATABASE_URL", runtime_key),
    }
    databases = set()
    principals = set()
    for service, fields in keys.items():
        migration = f"{service}-migrate"
        try:
            serving_url = secret_data(secrets[service], fields)[fields[0]]
            migration_url = secret_data(secrets[migration], fields[:1])[fields[0]]
        except KeyError:
            raise ProvisionError(f"create both {service} and {migration} Secrets before applying") from None
        host, database, principal = database_coordinates(serving_url, service)
        owner_host, owner_db, owner = database_coordinates(migration_url, migration)
        if (host, database) != (owner_host, owner_db):
            raise ProvisionError(f"{service} serving and migration Secrets must target the same database")
        if (host, database) in databases:
            raise ProvisionError("gateway and runtime must use separate databases")
        if principal == owner or (host, principal) in principals or (host, owner) in principals:
            raise ProvisionError("use distinct gateway, runtime, and migration database logins")
        databases.add((host, database))
        principals.update({(host, principal), (host, owner)})


class Kubectl:
    def __init__(self, context, org):
        self.command = ["kubectl", "--context", context]
        self.org = org
        self.namespace = namespace_name(org)

    def run(self, *args, namespaced=True, data=None):
        command = self.command + (["--namespace", self.namespace] if namespaced else []) + list(args)
        process = subprocess.run(command, input=data, text=True, capture_output=True, check=False)
        if process.returncode:
            # Do not echo command output from a credentialed exec or Kubernetes Secret request.
            raise ProvisionError(f"kubectl {args[0]} failed in {self.namespace}. Inspect the cluster for details.")
        return process.stdout.strip()

    def prepare(self, create=False):
        current = self.run("get", "namespace", self.namespace, "--ignore-not-found", "-o", "json", namespaced=False)
        if not current:
            if not create:
                raise ProvisionError(f"run prepare for {self.namespace} before applying")
            self.run("create", "-f", "-", namespaced=False, data=json.dumps(namespace(self.org)))
            return
        labels = json.loads(current)["metadata"].get("labels", {})
        if labels.get(ORG_LABEL) != self.org or labels.get(MANAGER_LABEL) != MANAGED_BY:
            raise ProvisionError(f"{self.namespace} is not owned by this onboarding workflow")

    def apply(self, objects, identity, connector):
        self.prepare()
        secrets = [name for service in SERVICES for name in (service, f"{service}-migrate")]
        check_secrets(json.loads(self.run("get", "secret", *secrets, "-o", "json"))["items"], connector)
        if self.run("get", "configmap", "railgate-onboarding-lock", "--ignore-not-found", "-o", "name"):
            raise ProvisionError(f"onboarding already running or interrupted in {self.namespace}")
        self.run("create", "configmap", "railgate-onboarding-lock")
        try:
            self._deploy(objects, identity, connector)
        finally:
            self.run("delete", "configmap", "railgate-onboarding-lock", "--ignore-not-found")

    def _deploy(self, objects, identity, connector):
        workloads = {obj["metadata"]["name"]: obj for obj in objects if obj["kind"] == "Deployment"}
        prerequisites = [obj for obj in objects if obj["kind"] in {"ConfigMap", "NetworkPolicy"}]
        serving = [obj for obj in objects if obj["kind"] not in {"ConfigMap", "NetworkPolicy"}]
        for phase in (prerequisites, serving):
            self.apply_manifests(phase, "--dry-run=server")
        self.apply_manifests(prerequisites)
        for service in SERVICES:
            job = self.run("create", "-f", "-", "-o", "name",
                           data=json.dumps(migration_job(service, workloads[service], self.org)))
            print(f"Waiting for {job}", flush=True)
            try:
                self.run("wait", "--for=condition=complete", "--timeout=315s", job)
            except ProvisionError:
                raise ProvisionError(f"{job} did not complete in {self.namespace}. Inspect the Job before retrying.") from None
        self.apply_manifests(serving)
        for service in SERVICES:
            self.run("rollout", "status", f"deployment/{service}", "--timeout=300s")
        self.configure_route(identity, connector)

    def apply_manifests(self, objects, *options):
        self.run("apply", "--server-side", "--field-manager=railgate-onboarding", *options, "-f", "-",
                 data=json.dumps({"apiVersion": "v1", "kind": "List", "items": objects}))

    def configure_route(self, identity, connector):
        admin = ("exec", "deployment/api-gateway", "-c", "gateway", "--", "/usr/local/bin/api-gateway", "admin")
        tenants = self.run(*admin, "tenant", "list", "--limit", "2").splitlines()
        if tenants == ["no tenants"]:
            self.run(*admin, "tenant", "create", self.org)
        elif len(tenants) != 1 or tenants[0].split() != [self.org, "active"]:
            raise ProvisionError("the gateway database does not contain exactly one active tenant for this organization")
        exchange = ["--exchange-scope", identity["exchange_scope"]] if "exchange_scope" in identity else []
        self.run(*admin, "upstream", "put", "organization-runtime", "--base-url", RUNTIME_URL,
                 "--audience", identity["runtime_audience"], *exchange)
        read_scope = ["--scope", "data:read"] if connector["kind"] == "read" else []
        self.run(*admin, "route", "put", "organization-runtime", "--prefix", "/agent",
                 "--upstream", "organization-runtime", "--tenant", self.org, "--scope", "runtime:jobs", *read_scope,
                 "--method", "GET", "--method", "POST", "--method", "DELETE")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("plan", "prepare", "apply"))
    parser.add_argument("spec", type=Path, help="organization YAML file containing non-secret configuration")
    parser.add_argument("--context", help="explicit kubectl context for prepare or apply")
    args = parser.parse_args()
    if args.action != "plan" and not args.context:
        parser.error("--context is required for changes to a cluster")
    try:
        spec = read_spec(args.spec)
        org, _, identity, connector, _ = spec
        if args.action == "plan":
            print(yaml.safe_dump_all([namespace(org), *resources(spec)], sort_keys=False), end="")
        elif args.action == "prepare":
            Kubectl(args.context, org).prepare(create=True)
            print(f"{namespace_name(org)} is ready for organization-specific Secrets")
        else:
            Kubectl(args.context, org).apply(resources(spec), identity, connector)
            print(f"Organization {org} rolled out. Test /agent through your edge before admitting users.")
    except yaml.YAMLError:
        parser.exit(1, "onboarding spec or manifest is invalid YAML\n")
    except (ProvisionError, OSError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
