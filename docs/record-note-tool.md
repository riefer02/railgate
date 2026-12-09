# Operate the record-note tool

`records.note.create` adds a single review note to a record in a separate
Postgres target served by PostgREST. It accepts a `record_id`, a caller-generated
`note_id`, and `text` of at most 2,048 UTF-8 bytes. Keep `note_id` stable for the
same intended effect, including after resubmitting a job lost in a restore.
The note target rejects an existing ID belonging to a different action.

## Set up the target and runtime

1. Apply [`deploy/record-notes/install.sql`](../deploy/record-notes/install.sql)
   to the target database. Use a dedicated PostgREST authenticator with membership
   in `railgate_note_writer` and access to the `note_api` schema through that role.
   Keep that database login private to PostgREST. Give a separate reconciliation
   reader membership in `railgate_note_auditor`. The role can read receipt coordinates
   across the target's tenants while the body stays private. Reserve it for target
   operators. The runtime needs no target database login.
2. Create a dedicated RSA key pair and inject the private PEM as
   `RUNTIME_NOTE_TOOL_SIGNING_KEY_PEM` on the runtime. Configure PostgREST with
   the public JWK, `PGRST_DB_SCHEMAS=note_api`, and
   `PGRST_JWT_AUD=railgate-record-notes`. Leave anonymous access disabled. Serve the
   configured origin over HTTPS outside development. [PostgREST key configuration](https://docs.postgrest.org/en/v13/references/auth.html#asymmetric-keys)
3. Set `RUNTIME_NOTE_TOOL_URL` to that origin. Include `records.note.create` in
   `RUNTIME_APPROVAL_TYPES` and `records.note.create=records:note:write` in
   `RUNTIME_ACTION_SCOPES`. Preserve other entries you use. The type also requires
   a customer claim and the caller's explicit `records:note:write` scope.
4. Add the target record to `note_data.records` and an expiring grant for the
   requester and record to `note_data.grants`. Revoke authorization by setting
   `revoked_at`. The target checks the grant in the transaction that writes the
   note. Manage grants with the target's administrative account. Use the admitted
   tenant and the caller's `customer_id` for the record and grant.
   [Tenant setup and onboarding](runbook.md#runtime-tenant-boundary)

For a new RSA key, the following commands write the PEM and matching public JWK
locally. Provision the paths before running them and keep the PEM with the runtime
operator's secrets.

```sh
umask 077
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
  -pkeyopt rsa_keygen_pubexp:65537 -out "$NOTE_PRIVATE_PEM"
openssl rsa -in "$NOTE_PRIVATE_PEM" -noout -modulus | python3 -c '
import base64, json, sys
n = bytes.fromhex(sys.stdin.read().strip().split("=", 1)[1])
print(json.dumps({"kty": "RSA", "alg": "RS256", "key_ops": ["verify"],
                  "n": base64.urlsafe_b64encode(n).decode().rstrip("="), "e": "AQAB"}))
' > "$NOTE_PUBLIC_JWK"
```

Submit `POST /jobs` with the caller's runtime bearer token and a stable
`Idempotency-Key`. The target origin, input, and write scope are part of the
approval intent.

```json
{
  "type": "records.note.create",
  "input": {
    "record_id": "94cfdacd-5dd8-4bfa-a787-0ed773249c2e",
    "note_id": "0bf4ef8f-a141-4feb-a179-25a6572b890b",
    "text": "The record was reviewed."
  }
}
```

An approver other than the requester releases the job. The worker checks the
original grant ceiling, consumes the approval, and mints a 30-second JWT for the
exact action. The target verifies its audience and signature and checks the
record, grant, and payload. The note and target receipt commit as one row. A
confirmed result adds `target_receipt` to `/approvals/events` in the transaction
that records the successful attempt. The bearer and note text stay out of the
receipt and evidence archive.

## Reconcile a lost confirmation

1. Look up the attempt in `GET /approvals/reconciliation`. An in-flight job may
   first need an expired lease to be swept. When a worker dies after consuming
   an approval, the note tool can leave `approval_outcome_unknown`. A restored
   runtime can reach the same state when its backup contains consumption and
   predates the receipt.
2. Read the independent target receipt using the reconciliation reader's
   `RECORD_NOTES_DATABASE_URL`.

   ```sh
   python3 scripts/runtime_evidence_archive.py receipt \
     --tenant "$TENANT" --customer "$CUSTOMER" --note "$NOTE_ID"
   ```

3. Compare `job_id`, `action_id`, and `payload_hash` with the pending attempt.
   Call `POST /approvals/{approvalId}/items/{actionId}/reconcile` with an approver
   token, the pending attempt number, `outcome: "executed"`, an operator reason,
   and the full `target_receipt` object. This appends the reconciliation and
   target receipt together, while the job remains terminal. Use `not_executed`
   only when independent target evidence establishes absence and no attempt
   can still commit.

If the backup predates admission or consumption, the runtime can lack the
attempt needed to record reconciliation. Preserve the target receipt and any
sealed source evidence and investigate the missing history before resubmitting.
The business note ID still protects the existing effect. The runtime does not
reconstruct an approval from a target receipt or automatically dispatch an
uncertain write.

## Seal and verify runtime evidence

Run the archive command under a separate operator account with read access to
`runtime_evidence`. Inject a separate `RUNTIME_EVIDENCE_ARCHIVE_KEY` containing
32 random bytes encoded as 64 hex characters. Seal a UTC interval before its
rows age out of retention, and retain the file and its reported SHA-256 outside
both databases.

```sh
python3 scripts/runtime_evidence_archive.py seal --tenant "$TENANT" \
  --from "$START_UTC" --until "$END_UTC" --output "$ARCHIVE"
python3 scripts/runtime_evidence_archive.py verify "$ARCHIVE" --sha256 "$SAVED_SHA256"
python3 scripts/runtime_evidence_archive.py verify "$ARCHIVE" \
  --against-runtime --target-origin "$RUNTIME_NOTE_TOOL_URL"
```

The interval includes its start and excludes its end. If a seal reaches the
size limit, use smaller intervals. A new output path is required for each seal.
Offline verification needs only the file and the archive key. `--against-runtime`
compares sealed event IDs and contents with the same interval in the current
runtime database. `--target-origin` compares archived receipts for that origin
with the independent target reader. Missing or changed sealed evidence fails
verification. New events are reported as `unsealed`. After a restore, establish
which missing events fell after the recovery point before accepting replacements.

A seal attests to the rows visible when the operator reads them. It covers
neither events lost before sealing nor removal of whole archive files absent a
retained inventory of seals. Compare against the database before it prunes the
rows. HMAC verification grants the same authority as signing, so reserve the
archive key for trusted operators. This archive is independent of the gateway
call-ledger manifest.

Run `just test-record-note-recovery` to exercise approval, real PostgREST writes,
target grant refusal, worker kill, database restore, reconciliation, and archive
verification on disposable databases. The drill uses Docker, OpenSSL, Python 3,
and a local `psql` client.
