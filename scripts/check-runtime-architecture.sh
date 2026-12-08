#!/usr/bin/env bash
#
# Runtime module boundaries. The gateway script greps `src/`; this one greps the
# runtime's independent workspace. A violation is a line in the diff.

set -euo pipefail

cd "$(dirname "$0")/.."

architecture_label="runtime architecture"
# shellcheck source=scripts/architecture-checks.sh
source scripts/architecture-checks.sh

# `domain` is pure: no adapters, no database, no HTTP, no sqlx.
check "domain must not import an adapter, sqlx, or axum" \
    "crate::(store|api|engine|evidence|worker)|sqlx::|axum::" \
    runtime/src/domain

# SQL belongs to the store. The API/worker/domain/contract depend on the port.
check "SQL belongs to runtime/src/store" \
    "sqlx::query" \
    runtime/src/api.rs runtime/src/worker.rs runtime/src/domain \
    runtime/src/contract.rs runtime/src/engine.rs runtime/src/evidence.rs \
    runtime/src/auth.rs

# The API must not import the database driver directly.
check "the API must use the JobStore port" \
    "sqlx::" \
    runtime/src/api.rs

# Rule 10: a query names the columns it reads; a view does too.
if matches=$(grep -REni 'select[[:space:]]+\*' runtime/src --include='*.rs' 2>/dev/null); then
    report_violation "queries name their columns instead of SELECT *" "$matches"
fi

# Rule 47: explicit re-exports only.
if matches=$(grep -REn 'pub(\([a-z]+\))? use [^;]*::\*' runtime/src --include='*.rs' 2>/dev/null); then
    report_violation "re-export explicit names, never a glob" "$matches"
fi

# Rule 15: the API and worker do not touch the filesystem.
if matches=$(grep -REn 'std::fs::|tokio::fs::' runtime/src/api.rs runtime/src/worker.rs runtime/src/connector --include='*.rs' 2>/dev/null); then
    report_violation "no filesystem access in the API or worker" "$matches"
fi

finish_architecture_checks
