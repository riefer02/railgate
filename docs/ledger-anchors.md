# Operate signed call-ledger anchors

## Configure storage and key custody

Use one manifest per gateway database and keep it outside Postgres. Point
`LEDGER_MANIFEST_PATH` at a file on a volume or filesystem-backed object storage of
your choice. The mount must support append, file locking, and durable sync. Every
process allowed to anchor or prune that database must use the same file. Keep a separate
retained copy of the file and its verified tip. The Postgres writer should have no access
to the file or the signing key.

Apply gateway migrations and stop older gateway replicas before enabling the new retention
path. Older binaries can prune without publishing tombstones. Provision the file once as
the account that runs anchor and prune commands.

```sh
api-gateway admin migrate
export LEDGER_MANIFEST_PATH=/var/lib/railgate-evidence/ledger.jsonl
(umask 077; mkdir -p "$(dirname "$LEDGER_MANIFEST_PATH")"; : >> "$LEDGER_MANIFEST_PATH")
```

Inject `LEDGER_MANIFEST_KEY` from the secret store as 32 random bytes encoded in hex.
`openssl rand -hex 32` generates a key for a new manifest. Use the same key on every restart
and keep it in a different trust boundary from the database backup. HMAC verification uses
the same secret as signing, so give it only to auditors trusted with signing authority.
The command opens an existing file. A missing or partially written manifest needs recovery
from a trusted copy before writers resume.

In a deployment with separate database roles, give the manifest writer `SELECT` and
`INSERT` on `ledger_anchors` and revoke `UPDATE`, `DELETE`, and `TRUNCATE` from any broader
application grants that include that table. Verifiers need read access to
`call_ledger`, `run_state`, and `run_tools`. They can use a manifest copy and set only
`LEDGER_MANIFEST_KEY` with `--anchors FILE`.

## Close a day and verify it

Schedule the checkpoint after UTC midnight and allow the prior day's in-flight requests
to commit. Run it daily. Backfill prior retained days with the same command. The command
covers all tenants by default and accepts `--tenant TENANT` through the CLI.

```sh
DAY=2026-12-07  # choose a closed UTC day with ledger calls
just anchor-day DATE="$DAY"
api-gateway admin audit anchor-day "$DAY"    # equivalent when using the installed binary

api-gateway admin audit verify --anchors "$LEDGER_MANIFEST_PATH"
api-gateway admin audit verify --anchors "$LEDGER_MANIFEST_PATH" \
  --tenant "$TENANT" --principal "$PRINCIPAL" --run "$RUN_ID"
```

An anchor covers the current head of each run that had rows on the selected day. A rerun
preserves published anchors and also picks up runs that became visible after the earlier
snapshot. `appended` and `indexed` both read `0` when the rerun has nothing to add.
An alarm under `refused` means that run was skipped. Inspect it before trusting the day's
coverage. Keep run IDs unique within each principal's namespace across retention.

Save `manifest_tip` from a valid verification independently from the live manifest. A later
verification can confirm that the saved line is still in the file while accepting newer
records.

```sh
api-gateway admin audit verify --anchors "$LEDGER_MANIFEST_PATH" \
  --manifest-tip "$SAVED_MANIFEST_TIP"
```

The manifest proves the latest checkpoint for each run. An ordinary append after that
checkpoint is allowed and `observed_rows` can exceed the signed `row_count`. Until the new
rows are anchored, a valid recomputation of that extension is outside the signed coverage.

## Prune a run

Retention runs at gateway boot and every six hours when the gateway has both manifest
settings. If the gateway runs without the signing key, schedule the same prune path as a
separate command with access to the key and file. Ledger runs are retained when there is
no configured signer. Data-plane audit retention has its own timer.

The effective window is `DATA_AUDIT_RETENTION_DAYS` or the tenant override set with
`admin accounting retention --tenant TENANT --days DAYS`. For an expired run, close the day
of its last call so the checkpoint covers the current head and export its invoice inputs.

```sh
api-gateway admin audit anchor-day "$LAST_CALL_UTC_DAY" --tenant "$TENANT"
api-gateway admin accounting export-inputs \
  --tenant "$TENANT" --principal "$PRINCIPAL" --run "$RUN_ID"
api-gateway admin audit prune-ledger --tenant "$TENANT"
api-gateway admin audit verify --anchors "$LEDGER_MANIFEST_PATH" \
  --tenant "$TENANT" --principal "$PRINCIPAL" --run "$RUN_ID"
```

A matching checkpoint and invoice export must cover the same current head. A refusal
leaves that run in Postgres. Look at `refused_invoice` and `refused_anchor` in the prune
report, or the corresponding timer warnings. A completed prune verifies as `pruned` and
reports the policy used. The file contains a `pruned` intent followed by a signed
`prune_committed` referring to it. If the last call landed after an earlier checkpoint for
that same day, rerunning the checkpoint preserves the earlier head. A later day with new
calls can cover the extension. An expired run whose final head remains uncovered stays
retained.

## Investigate an alarm

| Outcome | Meaning |
|---|---|
| `ok` | The retained chain verifies and matches the checkpoint through its signed sequence. |
| `anchor_missing` | Retained ledger rows exist without a signed checkpoint. |
| `run_missing` | A signed run has no surviving rows and no confirmed prune. |
| `pruned` | The run is absent and a signed prune intent and commit match its last checkpoint. |
| `rewritten` | The retained chain is internally valid, with a signed row hash that differs at `seq`. |
| `truncated` | Fewer rows survive than the checkpoint records. `seq` locates the first missing sequence. |
| `manifest_broken` | The file, a line signature or link, or the required tip could not be verified. |
| `chain_broken` | The database chain, counters, or tool membership failed the ordinary walk. |
| `run_reappeared` | Rows exist under a run key that already has a confirmed prune. Check for a restore or ID reuse. |

The anchored command exits nonzero for alarms. Plain `admin audit verify` still checks the
control-plane audit chain. Plain `admin ledger verify` still checks the database's own
call-ledger chain.

For `run_missing`, suspend retention, preserve a database snapshot and a read-only copy of
the manifest, and record the tenant, principal, run ID, and signed head from the report.
Verify a trusted manifest copy against the saved tip. Compare the signed head with a backup
restored into an isolated database and check maintenance logs and `ledger.prune` audit
intents. A crash after the delete committed can leave a pre-delete tombstone without its
confirmation. Treat that as an investigation until independent evidence accounts for the
missing run. Preserve the original file and the signed records during recovery. A fresh
anchor cannot recover evidence for an already missing run.

The repository's Postgres tests exercise the complete file-backed path, including a new
connection after anchoring, a recomputed suffix, a whole-run deletion, retention, and
manifest tampering. Run them on the development database with `just test-db`.
