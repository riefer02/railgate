set shell := ["bash", "-uc"]

DATE := ""

default:
    @just --list

# --- gateway workspace ---

# Format the gateway workspace
fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

clippy:
    cargo clippy --all-targets --all-features --locked -- -D warnings

test:
    cargo test --all-targets --locked

# Sign ledger checkpoints for a closed UTC day
anchor-day $anchor_date=DATE:
    cargo run --quiet -- admin audit anchor-day "${anchor_date#DATE=}"

# Tests with Postgres enforced. Loads .env when present and refuses to run
# without DATABASE_URL, so a green local gate covers the database paths too.
test-db:
    @set -a; if [ -f .env ]; then . ./.env; fi; set +a; \
    : "${DATABASE_URL:?DATABASE_URL is not set: run 'just db-up' and add it to .env, or export it}"; \
    cargo test --all-targets --locked

# Dependency, license, and advisory policy
deny:
    cargo deny --all-features check

# Validate JSON Schema and OpenAPI documents (cached venv under .local/).
schema-check:
    @if [ ! -x .local/schema-venv/bin/python ]; then \
        python3 -m venv .local/schema-venv && \
        .local/schema-venv/bin/pip install -q --upgrade pip && \
        .local/schema-venv/bin/pip install -q -r scripts/requirements-ci.txt; \
    fi
    .local/schema-venv/bin/python scripts/check-schemas.py

# Module dependency direction and storage ownership (cheap greps)
architecture:
    ./scripts/check-architecture.sh

# Join the gateway/runtime evidence example
evidence-demo:
    ./scripts/evidence-demo.sh

# Run the synthetic RFI evaluation and print the held-out gate
eval-demo:
    cargo run --quiet -- eval demo

# Compare a candidate eval run to a frozen baseline
eval-gate cases baseline candidate:
    cargo run --quiet -- eval gate --cases {{cases}} --baseline {{baseline}} --candidate {{candidate}}

# Gateway gate; the runtime has its own gate below.
web-architecture:
    ./scripts/check-web.sh

check: fmt-check architecture web-architecture clippy test-db deny js-check types-check
    @echo "gateway checks passed"

# --- admin frontend workspace (web/) ---

# Install the admin UI dev dependencies once (Node 22.18+).
js-install:
    @if [ ! -d web/node_modules ]; then cd web && npm ci; fi

# Type-check, lint, format-check, unit-test, and verify the generated asset.
js-check: js-install
    cd web && npm run check

# Rebuild the checked-in browser assets after editing web/src.
js-build: js-install
    cd web && npm run build

# Compare the generated browser assets and wire types with their sources.
js-generated: js-install
    cd web && npm run check:types && npm run check:generated

# Regenerate the wire types: runtime OpenAPI in web/, health DTOs from Rust.
js-types: js-install
    cd web && npm run types
    cargo test --locked write_typescript_bindings -- --ignored
    cd runtime && cargo test --locked write_typescript_bindings -- --ignored

# Fail when the Rust-owned bindings were edited without regenerating them.
types-check:
    cargo test --locked exported_typescript_bindings_are_current

runtime-types-check:
    cd runtime && cargo test --locked exported_typescript_bindings_are_current

# Browser behavior and accessibility smoke tests.
js-e2e: js-install
    cd web && npx playwright install chromium && npm run test:e2e

# --- runtime workspace (its own Cargo.lock) ---

architecture-runtime:
    ./scripts/check-runtime-architecture.sh

fmt-runtime:
    cd runtime && cargo fmt --all

fmt-check-runtime:
    cd runtime && cargo fmt --all -- --check

clippy-runtime:
    cd runtime && cargo clippy --all-targets --all-features --locked -- -D warnings

test-runtime:
    cd runtime && cargo test --all-targets --all-features --locked

# Run the runtime Postgres tests in disposable schemas. The test role needs
# CREATE on the test database so each test can create its own schema.
test-db-runtime:
    @set -a; if [ -f .env ]; then . ./.env; fi; set +a; \
    : "${RUNTIME_DATABASE_URL:?RUNTIME_DATABASE_URL is not set: point it at a runtime test database}"; \
    cd runtime && cargo test --all-targets --all-features --locked

# Apply, reverse, and re-apply every gateway migration in a throwaway schema.
test-migrations:
    @set -a; if [ -f .env ]; then . ./.env; fi; set +a; \
    : "${DATABASE_URL:?DATABASE_URL is not set: point it at the gateway database}"; \
    ./scripts/check-gateway-migrations.sh

test-migrations-runtime:
    @set -a; if [ -f .env ]; then . ./.env; fi; set +a; \
    : "${RUNTIME_DATABASE_URL:?RUNTIME_DATABASE_URL is not set: point it at the runtime database}"; \
    ./scripts/check-runtime-migrations.sh

# Restore retained jobs and approval events into a fresh test cluster.
test-runtime-restore:
    bash scripts/check-runtime-restore.sh

# Rehearse runtime retention, a logical backup, and a restore into a fresh
# cluster, including the derived tenant-counter repair.
rehearse-runtime-restore:
    bash scripts/rehearse-runtime-retention-restore.sh

# Exercise the real note tool across a killed worker and restored runtime database.
test-record-note-recovery:
    cargo build --manifest-path runtime/Cargo.toml --bins --features mock-idp --locked
    python3 scripts/check_record_note_recovery.py

# Count active jobs that lack recorded admission scopes. Read-only.
runtime-rollout-status:
    @if [ -z "${RUNTIME_DATABASE_URL:-}" ] && [ -f .env ]; then set -a; . ./.env; set +a; fi; \
    : "${RUNTIME_DATABASE_URL:?set RUNTIME_DATABASE_URL to the database being checked}"; \
    psql -X -q -v ON_ERROR_STOP=1 "$RUNTIME_DATABASE_URL" -f scripts/runtime-rollout-status.sql

# Run previous and current runtime images against one disposable database.
test-runtime-rollout *args:
    python3 scripts/runtime_rollout.py {{args}}

deny-runtime:
    cd runtime && cargo deny --all-features --config ../deny.toml check

# Runtime gate; independent of the gateway's.
check-runtime: fmt-check-runtime architecture-runtime web-architecture js-generated runtime-types-check clippy-runtime test-runtime deny-runtime
    @echo "runtime checks passed"

# Both gates plus the document validators, when you want one command.
check-all: check check-runtime schema-check
    @echo "all checks passed"

run:
    cargo run -- serve

# Development-only identity provider: discovery, JWKS, user tokens, and RFC 8693
# exchange. Loopback bind; fixed key; never deploy.
mock-idp:
    cd runtime && cargo run --features mock-idp --bin mock-idp

# Local Postgres from compose.yml
db-up:
    docker compose up -d db

# Create the runtime's separate database in the local Postgres (needs `psql`).
db-up-runtime:
    @set -a; if [ -f .env ]; then . ./.env; fi; set +a; \
    : "${DATABASE_URL:?DATABASE_URL is not set}"; \
    psql "$DATABASE_URL" -c 'CREATE DATABASE api_runtime' 2>/dev/null || true

# Drop throwaway schemas left behind by an interrupted runtime Postgres test
# run. A clean run drops its own; a killed one does not.
db-clean-runtime:
    @set -a; if [ -f .env ]; then . ./.env; fi; set +a; \
    : "${RUNTIME_DATABASE_URL:?RUNTIME_DATABASE_URL is not set: point it at the runtime database}"; \
    psql "$RUNTIME_DATABASE_URL" -v ON_ERROR_STOP=1 -Atc \
      "SELECT format('DROP SCHEMA %I CASCADE;', nspname) FROM pg_namespace WHERE nspname LIKE 'runtime_test_%'" \
    | psql "$RUNTIME_DATABASE_URL" -v ON_ERROR_STOP=1

db-down:
    docker compose down

# Reclaim disk from throwaway builds. Dangling images and build cache only:
# named volumes (including the development database) are left untouched.
docker-prune:
    docker image prune -f
    docker builder prune -f

db-logs:
    docker compose logs -f db

# Register the demo upstream and route (idempotent)
demo-route:
    cargo run --quiet -- admin upstream put swapi --base-url https://swapi.dev/api
    cargo run --quiet -- admin route put swapi-people --prefix /swapi --upstream swapi --scope read

# Local MCP upstream for the policy/audit path: run `just mcp-stub` in one shell
# and `just mcp-route` in another. The stub is on loopback, which the default
# egress policy blocks, so these recipes relax it explicitly.
mcp-stub:
    UPSTREAM_EGRESS=allow-all cargo run --quiet --example mcp_stub

mcp-route:
    UPSTREAM_EGRESS=allow-all cargo run --quiet -- admin upstream put mcp-stub --base-url http://127.0.0.1:18100 --timeout-ms 30000
    UPSTREAM_EGRESS=allow-all cargo run --quiet -- admin route put mcp --prefix /mcp --upstream mcp-stub --method POST \
        --rewrite /mcp \
        --request-timeout-ms 120000 \
        --tool-policy '{"mode":"allow_list","roles":{"service":["search_tickets"]}}'

# Optional gateway front door for the runtime. Requires OAuth token exchange
# configured in the gateway; the runtime audience is `runtime`.
runtime-route:
    cargo run --quiet -- admin upstream put runtime --base-url ${RUNTIME_URL:-http://127.0.0.1:8081} --audience runtime
    cargo run --quiet -- admin route put runtime-jobs --prefix /agent --upstream runtime \
        --method POST --method GET --method DELETE --scope runtime:jobs

# Local end-to-end check of the gateway -> runtime route and dashboard.
smoke-runtime-proxy:
    ./scripts/runtime-proxy-smoke.sh

# Local multi-service chaos stack: gateway, runtime, mock IdP, fault upstream.
chaos-up:
    DB_HOST_PORT=15433 docker compose -p api-gateway-chaos -f compose.yml -f deploy/chaos/compose.yml up -d --build db runtime-db-init mock-idp chaos-upstream runtime runtime-b runtime-expiry gateway prometheus

chaos-down:
    DB_HOST_PORT=15433 docker compose -p api-gateway-chaos -f compose.yml -f deploy/chaos/compose.yml down -v

chaos-smoke:
    ./scripts/chaos_smoke.py

# Run a release-path job through both images and check its approval evidence.
release-smoke:
    ./scripts/chaos_smoke.py --mode release

# Measure a second tenant's time to start with and without a full first tenant.
queue-smoke:
    ./scripts/chaos_smoke.py --mode queue

# Prove the read-only staging contract with Keycloak and PostgREST.
staging-proof:
    python3 scripts/staging_contract.py

# Parse the Prometheus alert rules without starting a stack.
alerts-check:
    docker run --rm --entrypoint promtool -v "$PWD/deploy:/rules:ro" prom/prometheus:v3.1.0 check rules /rules/alerts.yml
    docker run --rm --entrypoint promtool -v "$PWD/deploy:/rules:ro" prom/prometheus:v3.1.0 test rules /rules/alerts.test.yml

docker:
    docker build -t api-gateway:dev .

# Three replicas, one Postgres, one load balancer, one MCP stub. See
# deploy/local/README.md for what it can and cannot prove.
cluster-up:
    docker compose -f deploy/local/compose.yml up -d --build --wait

cluster-down:
    docker compose -f deploy/local/compose.yml down -v

cluster-limit:
    ./scripts/cluster-limit-demo.sh

cluster-failover:
    ./scripts/cluster-failover-demo.sh

cluster-revocation:
    ./scripts/cluster-revocation-demo.sh

cluster-fault:
    ./scripts/cluster-fault-demo.sh

# Measures gateway overhead against a local stub upstream
bench:
    ./scripts/bench.sh

# Starts two replicas and proves revocation + route convergence across them
replicas:
    ./scripts/replicas.sh

# Mutation testing (slow, on demand only). Needs `cargo install cargo-mutants`.
mutants:
    cargo mutants --jobs 4

up:
    docker compose up -d --build

down:
    docker compose down
