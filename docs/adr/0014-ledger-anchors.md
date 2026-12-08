# ADR 0014 — Signed call-ledger anchors and prune tombstones

Status: accepted · 2026-12-08 · supersedes the anchor deferral in ADR 0007.

## Context

The call ledger hashes each row and links it to its predecessor inside Postgres. A writer
who changes a covered field can recompute the suffix and update the database head. A
writer can also remove the tail and adjust the counters, or remove a complete run and its
state. Whole-run retention uses that same deletion shape. A verifier needs evidence held
outside Postgres to distinguish these cases.

## Decision

An operator closes a UTC day with `admin audit anchor-day YYYY-MM-DD`. For each run with a
row on that day, the command reads its current head and verifies the full chain in one
repeatable-read snapshot. It signs the head sequence, head hash, row count, time of
anchoring, and the chain hashes of newly covered rows. The latter identify the first
changed sequence after a recomputation. The day selects runs, and the checkpoint covers
the current head even if that includes rows dated later than the selected day.

The anchor key is `(tenant_id, principal, run_id, day)`. The principal is necessary because
run IDs can collide between principals in one tenant, including on the same day. A retry
preserves existing anchors. Backfill can publish an earlier day while preserving the
already signed prefix. Verification follows publication order to identify the last anchor.

Railgate appends canonical JSON lines to a file on operator-controlled storage. Each line
links to the SHA-256 of the preceding line, including its newline. Its HMAC-SHA-256 covers
the full payload, including that link, with the domain prefix
`railgate/ledger-manifest/v1\0` where `\0` denotes a zero byte. A zero SHA-256 value marks
the first line. The version's compact JSON encoding uses the field order emitted by the
writer. The key is supplied through the environment. Writers and verifiers can read the
same bytes under a filesystem lock. The file is synced before inserting the corresponding
Postgres anchor, so a retry can restore an index row from a published line. Postgres
rejects edits and deletes of the index rows through both privileges and a trigger.

Retention still requires a current invoice input export. It also requires a verified
checkpoint covering the complete current run and an expired window for both run state
and the newest verified call. Under the run lock it syncs a signed `pruned` record with
the last anchor, reason, and effective retention policy. After an acknowledged database
commit it appends a signed `prune_committed` record referring to that intent by line hash.
This gives verification separate evidence that retention was authorized and that the
maintenance transaction completed.

## Consequences

- Verification compares the manifest with one repeatable-read Postgres snapshot. An
  ordinary append after the checkpoint leaves its covered prefix intact. A valid run
  with a different hash in that prefix reports `rewritten` and the first differing
  sequence. Fewer retained rows report `truncated` or `run_missing`.
- Losing only terminal manifest lines can leave a valid prefix. A verifier holding an
  independently retained `manifest_tip` can require that line to appear in the file and
  detect a rollback past it. Removing a tombstone and its completion leaves an unexplained
  missing run when the anchor remains.
- A missing run with a prune intent and no completion alarms as `run_missing`. A process
  can stop after the database commits and before the completion reaches the file. The
  operator investigates that gap using independent evidence. Railgate does not complete
  an intent based on the absence of database rows.
- The manifest stores one hash per covered row plus daily checkpoints and prune records.
  It grows independently of ledger retention. Verification and maintenance read it from
  the beginning. A single storage location with working file locks coordinates all writers.
- The guarantee starts with the first signed checkpoint. The signer observes the state and
  policy presented by Postgres when it signs. A rewrite before a row is signed, a run erased
  before its first anchor, and a change to database-stored retention policy before execution
  have no independent evidence from this manifest.
- An operator holding both the signing key and a database writer can still forge history because the guarantee covers database-only compromise.

## Alternatives

| Alternative | Trade-off |
|---|---|
| Keep the chain entirely in Postgres | A database writer can replace the evidence along with the rows. |
| Sign only the head | Detects a rewrite through that head but cannot identify the first changed sequence after a recomputation. |
| Treat a pre-delete tombstone as sufficient | Can certify a deletion even when the prune transaction failed and another writer later removed the run. |
| Add an object-store client | Couples write ordering and retries to a specific provider. A locked, durable filesystem path is enough for this version. |

## Revisit when

- A verifier requires a public verification key, or operators need key rotation across a
  single manifest.
- Manifest size makes a full verification or checkpoint scan impractical.
- The operator needs recoverable prune completion across an uncertain database commit,
  backed by independent commit evidence.
