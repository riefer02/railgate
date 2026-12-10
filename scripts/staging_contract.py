#!/usr/bin/env python3
"""Prove read, job, approval, and tenant boundaries with Keycloak and PostgREST."""

from __future__ import annotations

import base64
import json
import os
import subprocess
import time
from uuid import uuid4

from chaos_smoke import ROOT, create_job, http, wait_for, wait_job
from runtime_canary import run_canary

ISSUER = "http://keycloak:8080/realms/railgate-proof"
IDP = "http://127.0.0.1:18085/realms/railgate-proof/protocol/openid-connect"
GATEWAY = "http://127.0.0.1:18086"
RECORDS = "http://127.0.0.1:18089/records"
COMPOSE = [
    "docker", "compose", "-p", f"railgate-staging-proof-{uuid4().hex[:8]}",
    "-f", "deploy/staging/compose.yml",
]


def compose(*args: str, check: bool = True) -> None:
    subprocess.run([*COMPOSE, *args], cwd=ROOT, check=check)


def login(user: str, scopes: str) -> str:
    status, value = http("POST", f"{IDP}/token", form={
        "grant_type": "password", "client_id": "proof-cli",
        "username": user, "password": "local-proof-user", "scope": scopes,
    })
    assert status == 200, f"Keycloak login failed ({status})"
    return value["access_token"]


def exchange(source: str, audience: str, scopes: str) -> str:
    access = "urn:ietf:params:oauth:token-type:access_token"
    status, value = http("POST", f"{IDP}/token", form={
        "grant_type": "urn:ietf:params:oauth:grant-type:token-exchange",
        "client_id": "gateway-broker", "client_secret": "local-proof-broker",
        "subject_token": source, "subject_token_type": access,
        "requested_token_type": access, "audience": audience, "scope": scopes,
    })
    error = value.get("error", "") if isinstance(value, dict) else ""
    assert status == 200, f"Keycloak exchange for {audience} failed ({status}, {error})"
    return value["access_token"]


def verify_claims(
    token: str, customer: str, scopes: set[str], audiences: set[str],
    *, tenant: str = "staging-tenant",
) -> str:
    # Inspect claim contents. The services verify signatures on every request below.
    payload = token.split(".")[1]
    claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
    aud = claims["aud"]
    assert set([aud] if isinstance(aud, str) else aud) == audiences, "unexpected token audience"
    assert set(claims["scope"].split()) == scopes, "unexpected granted scopes"
    assert claims["iss"] == ISSUER, "unexpected issuer"
    assert claims["tenant"] == tenant, "unexpected tenant"
    assert claims["customer_id"] == customer, "unexpected customer grant"
    assert claims.get("sub"), "the issuer did not include the subject"
    return claims["sub"]


def configure_route(
    name: str, origin: str, audience: str, exchange_scope: str,
    prefix: str, required_scopes: tuple[str, ...], methods: tuple[str, ...],
    rewrite: str | None = None,
) -> None:
    admin = ("exec", "-T", "gateway", "/usr/local/bin/api-gateway", "admin")
    compose(*admin, "upstream", "put", name, "--base-url", origin,
            "--audience", audience, "--exchange-scope", exchange_scope)
    extra = ["--rewrite", rewrite] if rewrite is not None else []
    method_args = [arg for method in methods for arg in ("--method", method)]
    scope_args = [arg for scope in required_scopes for arg in ("--scope", scope)]
    compose(*admin, "route", "put", name, "--prefix", prefix, "--upstream", name,
            *method_args, *scope_args, *extra)


def read_records(url: str, bearer: str, *, wait: bool = False) -> list[str]:
    deadline = time.monotonic() + (30 if wait else 0)
    while True:
        status, body = http("GET", url, token=bearer)
        if status == 200:
            return [record["id"] for record in body]
        error = body.get("error", body.get("code")) if isinstance(body, dict) else None
        if isinstance(error, dict):
            error = error.get("code")
        assert wait and status in {404, 503} and time.monotonic() < deadline, (
            f"authenticated record read failed ({status}, {error})"
        )
        time.sleep(0.25)


def prove_runtime_isolation(base: str, requester: str, approver: str, partner: str) -> None:
    fixture = {"tool": "list"}
    job = create_job(requester, "records.review", fixture, base)
    partner_job = create_job(partner, "records.review", fixture, base)
    assert http("GET", f"{base}/jobs/{job}", token=approver)[0] == 200
    for caller, foreign_job in ((partner, job), (approver, partner_job)):
        for method in ("GET", "DELETE"):
            assert http(method, f"{base}/jobs/{foreign_job}", token=caller)[0] == 404
        assert http("GET", f"{base}/jobs/{foreign_job}/approvals", token=caller) == (200, [])
    assert http("GET", f"{base}/approvals", token=requester)[0] == 403

    for caller, other, own_job in ((approver, partner, job), (partner, approver, partner_job)):
        status, pending = http("GET", f"{base}/approvals", token=caller)
        assert status == 200 and [row["job_id"] for row in pending] == [own_job]
        status, records = http("GET", f"{base}/approvals/export", token=caller)
        assert status == 200 and [row["request"]["job_id"] for row in records] == [own_job]
        approval = records[0]["request"]["id"]
        status, _ = http("POST", f"{base}/approvals/{approval}/decision",
                         {"decision": "deny"}, token=other)
        assert status == 404, "a foreign approver could decide the approval"

        deadline = time.monotonic() + 15
        while True:
            status, events = http("GET", f"{base}/approvals/events", token=caller)
            assert status == 200
            assert all(row["job_id"] == own_job for row in events), "foreign evidence in feed"
            if events:
                break
            assert time.monotonic() < deadline, "the caller's approval evidence was not visible"
            time.sleep(0.25)
        if caller == approver:
            status, _ = http("POST", f"{base}/approvals/{approval}/decision",
                             {"decision": "deny"}, token=caller)
            assert status == 202, "the tenant's own approver could not decide the approval"
    print("Keycloak tenant boundaries held for jobs, approvals, and approval evidence", flush=True)


def prove() -> None:
    compose("up", "-d", "db", "keycloak")
    wait_for(f"{IDP}/certs")
    status, jwks = http("GET", f"{IDP}/certs")
    assert status == 200 and jwks["keys"], "Keycloak did not publish signing keys"
    os.environ["PROOF_JWKS"] = json.dumps(jwks)

    requested = "data:read runtime:jobs"
    first = login("customer-a", requested)
    second = login("customer-b", requested)
    partner = login("partner-approver", requested)
    unlisted = login("unlisted-approver", requested)
    limited = login("customer-a", "runtime:jobs")
    inbound_scopes = {"identity", "gateway-audience", "data:read", "runtime:jobs"}
    gateway_audiences = {"gateway-api", "gateway-broker"}
    subject = verify_claims(first, "customer-a", inbound_scopes, gateway_audiences)
    assert verify_claims(second, "customer-b", inbound_scopes, gateway_audiences) != subject
    assert verify_claims(
        partner, "customer-a", inbound_scopes, gateway_audiences, tenant="partner-tenant"
    ) != subject
    verify_claims(
        unlisted, "customer-a", inbound_scopes, gateway_audiences, tenant="unlisted-tenant"
    )

    scoped_records = exchange(first, "records-api", "records-audience data:read")
    assert verify_claims(
        scoped_records, "customer-a", {"identity", "records-audience", "data:read"}, {"records-api"}
    ) == subject
    no_read_scope = exchange(first, "records-api", "records-audience")
    assert verify_claims(
        no_read_scope, "customer-a", {"identity", "records-audience"}, {"records-api"}
    ) == subject
    runtime_token = exchange(first, "runtime-api", "runtime-audience data:read")
    assert verify_claims(
        runtime_token, "customer-a", {"identity", "runtime-audience", "data:read"}, {"runtime-api"}
    ) == subject

    os.environ["PROOF_RECORDS_ACCESS_TOKEN"] = scoped_records
    compose("up", "-d", "--build", "records", "gateway", "runtime")
    wait_for(f"{GATEWAY}/ready")
    wait_for("http://127.0.0.1:18088/ready")

    assert read_records(RECORDS, scoped_records, wait=True) == ["record-a"]
    assert http("GET", RECORDS, token=first)[0] == 401, "target accepted the gateway audience"
    assert read_records(RECORDS, no_read_scope) == [], "target ignored the read scope"
    configure_route("records", "http://records:3000", "records-api",
                    "records-audience data:read", "/restricted", ("data:read",), ("GET",), "/records")
    through_gateway = f"{GATEWAY}/restricted"
    assert read_records(through_gateway, first, wait=True) == ["record-a"]
    assert read_records(through_gateway, second) == ["record-b"]
    assert read_records(through_gateway, partner) == ["record-partner"]
    assert read_records(through_gateway + "?id=eq.record-partner", first) == []
    assert read_records(through_gateway + "?id=eq.record-a", partner) == []
    assert read_records(through_gateway + "?id=eq.record-b", first) == []
    assert http("GET", through_gateway, token=limited)[0] == 403, "gateway accepted missing read scope"
    print("Keycloak exchange and PostgREST tenant and customer isolation passed", flush=True)

    configure_route("runtime", "http://runtime:8081", "runtime-api",
                    "runtime-audience data:read", "/agent", ("runtime:jobs", "data:read"),
                    ("GET", "POST", "DELETE"))
    base = f"{GATEWAY}/agent"
    # Wait for the gateway to install the route using a read-only readiness probe.
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        status, _ = http("GET", f"{base}/jobs/not-a-job", token=first)
        if status == 400:
            break
        assert status == 404, f"runtime route did not authorize the caller ({status})"
        time.sleep(0.25)
    else:
        raise AssertionError("runtime route did not converge")

    status, _ = http("POST", f"{base}/jobs",
                     {"type": "records.read", "input": {"tool": "list"}}, token=limited)
    assert status == 403, "job admission accepted missing read scope"
    status, error = http("POST", f"{base}/jobs",
                         {"type": "records.read", "input": {"tool": "list"}}, token=unlisted)
    assert status == 401 and error.get("message") == "invalid token", (
        "the runtime did not reject the unlisted tenant's token"
    )

    result = run_canary(base, first, "list: 1 items across 1 page(s)")
    assert result["customer_id"] == "customer-a", "runtime canary used the wrong customer grant"

    for caller in (second, partner):
        wrong_partition = create_job(caller, "records.read", {"tool": "list", "limit": 5}, base)
        rejected = wait_job(caller, wrong_partition, {"succeeded", "failed"}, base=base)
        assert rejected["state"] == "failed" and rejected["error"]["code"] == "connector_failed", rejected
        assert "outside the connector data partition" in rejected["error"]["message"], rejected
    print("Gateway → runtime → PostgREST reference job and partition guard passed", flush=True)
    prove_runtime_isolation(base, first, second, partner)


if __name__ == "__main__":
    try:
        prove()
    except Exception:
        compose("logs", "--tail=30", "gateway", "runtime", "records", "keycloak", check=False)
        raise
    finally:
        # --rmi local removes the throwaway images built for this UUID-named
        # project; without it every run leaves a fresh set behind forever.
        compose("down", "-v", "--rmi", "local", check=False)
