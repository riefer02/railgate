#!/usr/bin/env bash
# Rehearse the runtime retention procedure end to end against disposable
# PostgreSQL clusters: seed representative jobs, let the real retention task
# prune, take a logical backup, restore into a fresh cluster, and verify the
# restored jobs, evidence, migrations, and derived tenant counters.
#
# This is the operator drill referenced by docs/runbook.md. It prints one PASS
# line per assertion and tears its containers down on exit.
set -euo pipefail
cd "$(dirname "$0")/.."

source_db=
restored_db=
cleanup() {
    for container in "$source_db" "$restored_db"; do
        if [ -n "$container" ]; then
            docker rm -fv "$container" >/dev/null 2>&1 || true
        fi
    done
}
trap cleanup EXIT

start_db() {
    docker run -d --rm \
        -e POSTGRES_PASSWORD=drill \
        -e POSTGRES_DB=runtime \
        -p 127.0.0.1::5432 \
        postgres:18
}

db_port() {
    docker port "$1" 5432/tcp | head -1 | sed 's/.*://'
}

wait_db() {
    local container=$1
    for ((retry = 0; retry < 60; retry++)); do
        if docker exec "$container" pg_isready -h 127.0.0.1 -U postgres -d runtime -q; then
            return
        fi
        sleep 1
    done
    docker logs "$container" >&2
    return 1
}

psql_db() {
    local container=$1
    shift
    docker exec -i "$container" psql -X -q -U postgres -d runtime -v ON_ERROR_STOP=1 "$@"
}

count() {
    local container=$1
    local query=$2
    docker exec "$container" psql -X -qAt -U postgres -d runtime -c "$query"
}

assert_equal() {
    local label=$1
    local expected=$2
    local actual=$3
    if [ "$expected" != "$actual" ]; then
        echo "FAIL $label: expected '$expected', got '$actual'" >&2
        exit 1
    fi
    echo "PASS $label: $actual"
}

# The retention task and the startup reconcile are product code, so the drill
# runs the binary instead of reimplementing either in SQL.
cargo build --manifest-path runtime/Cargo.toml --bin api-runtime --locked >/dev/null

source_db=$(start_db)
restored_db=$(start_db)
wait_db "$source_db"
wait_db "$restored_db"
source_url="postgres://postgres:drill@127.0.0.1:$(db_port "$source_db")/runtime"
restored_url="postgres://postgres:drill@127.0.0.1:$(db_port "$restored_db")/runtime"

RUNTIME_DATABASE_URL="$source_url" runtime/target/debug/api-runtime migrate >/dev/null
# The restored cluster stays empty: the dump carries the schema and the
# applied-migration history, and restoring into an empty database is the
# operator path this drill measures.

# Representative enough for retention: four expired terminal jobs, one recent
# terminal job, and one running job with a live lease (the worker must not
# touch it). Evidence rows come from the lifecycle trigger.
psql_db "$source_db" <<'SQL'
INSERT INTO jobs (id, tenant_id, job_type, state, input, updated_at)
SELECT gen_random_uuid(), 'drill-expired', 'report.generate', 'succeeded', '{}',
       now() - interval '40 days'
FROM generate_series(1, 4);

INSERT INTO jobs (id, tenant_id, job_type, state, input, updated_at)
VALUES (gen_random_uuid(), 'drill-recent', 'report.generate', 'failed', '{}',
        now() - interval '1 day');

INSERT INTO jobs (id, tenant_id, job_type, state, input, lease_expires_at, claimed_by, attempts)
VALUES (gen_random_uuid(), 'drill-live', 'report.generate', 'running', '{}',
        now() + interval '1 hour', 'drill', 1);
SQL

assert_equal "seeded jobs" 6 "$(count "$source_db" 'SELECT count(*) FROM jobs')"
assert_equal "seeded evidence" 6 "$(count "$source_db" 'SELECT count(*) FROM runtime_evidence')"
assert_equal "seeded running slot" 1 "$(count "$source_db" 'SELECT COALESCE(sum(running), 0) FROM tenant_running')"

run_runtime() {
    local url=$1
    local log=$2
    shift 2
    (
        cd runtime
        RUNTIME_DATABASE_URL="$url" \
            RUNTIME_BIND=127.0.0.1:0 \
            RUNTIME_AUDIENCE=runtime \
            RUNTIME_ISSUER=http://127.0.0.1:9 \
            RUNTIME_JWKS_URL=http://127.0.0.1:9/jwks \
            RUNTIME_JOB_RETENTION_DAYS=30 \
            RUNTIME_RETENTION_INTERVAL_MS=500 \
            RUNTIME_WORKER_CONCURRENCY=1 \
            ./target/debug/api-runtime >"$log" 2>&1 &
        echo $!
    )
}

source_log=$(mktemp)
restored_log=$(mktemp)
trap 'rm -f "$source_log" "$restored_log"; cleanup' EXIT

stop_runtime() {
    local pid=$1
    kill -TERM "$pid" 2>/dev/null || true
    for _ in $(seq 1 50); do
        if ! kill -0 "$pid" 2>/dev/null; then
            return 0
        fi
        sleep 0.1
    done
    kill -KILL "$pid" 2>/dev/null || true
    return 0
}

runtime_pid=$(run_runtime "$source_url" "$source_log")
sleep 4
stop_runtime "$runtime_pid"

assert_equal "retention pruned expired jobs" 2 "$(count "$source_db" 'SELECT count(*) FROM jobs')"
assert_equal "evidence followed retention" 2 "$(count "$source_db" 'SELECT count(*) FROM runtime_evidence')"
assert_equal "live running slot survived retention" 1 "$(count "$source_db" 'SELECT COALESCE(sum(running), 0) FROM tenant_running')"
grep -q 'pruned terminal jobs' "$source_log" || {
    echo 'FAIL the retention task did not report a prune' >&2
    exit 1
}

dump=$(mktemp)
trap 'rm -f "$source_log" "$restored_log" "$dump"; cleanup' EXIT
docker exec "$source_db" pg_dump -U postgres -d runtime -Fc >"$dump"
[ -s "$dump" ] || {
    echo 'FAIL the backup is empty' >&2
    exit 1
}
echo "PASS logical backup: $(wc -c <"$dump" | tr -d ' ') bytes"

docker exec -i "$restored_db" pg_restore -U postgres -d runtime \
    --no-owner --no-privileges --exit-on-error --single-transaction <"$dump"
echo "PASS restore into a fresh cluster"

psql_db "$restored_db" <scripts/rebase-runtime-approval-feed.sql >/dev/null

assert_equal "restored jobs" 2 "$(count "$restored_db" 'SELECT count(*) FROM jobs')"
assert_equal "restored evidence" 2 "$(count "$restored_db" 'SELECT count(*) FROM runtime_evidence')"
assert_equal "restored migrations" \
    "$(count "$source_db" 'SELECT count(*) FROM _sqlx_migrations')" \
    "$(count "$restored_db" 'SELECT count(*) FROM _sqlx_migrations')"
assert_equal "restored running slot" 1 "$(count "$restored_db" 'SELECT COALESCE(sum(running), 0) FROM tenant_running')"
assert_equal "restored evidence matches the source" \
    "$(count "$source_db" 'SELECT count(*) FROM runtime_evidence')" \
    "$(count "$restored_db" 'SELECT count(*) FROM runtime_evidence')"

# A restore that copies jobs but not the derived counter table must repair
# itself before the first claim; this is the failure mode that would otherwise
# make every restored tenant look idle.
psql_db "$restored_db" -c "DELETE FROM tenant_running WHERE tenant_id = 'drill-live'" >/dev/null
assert_equal "counter removed before the repair" 0 "$(count "$restored_db" "SELECT count(*) FROM tenant_running WHERE tenant_id = 'drill-live'")"

runtime_pid=$(run_runtime "$restored_url" "$restored_log")
sleep 3
stop_runtime "$runtime_pid"

assert_equal "startup repaired the missing slot" 1 "$(count "$restored_db" "SELECT COALESCE(sum(running), 0) FROM tenant_running WHERE tenant_id = 'drill-live'")"
grep -q 'repaired tenant running counters at startup' "$restored_log" || {
    echo 'FAIL startup did not report the counter repair' >&2
    exit 1
}

echo "drill ok: retention pruned 4 expired jobs, the backup restored 2 jobs and 2 evidence rows into a fresh cluster, and startup repaired the derived slot"
