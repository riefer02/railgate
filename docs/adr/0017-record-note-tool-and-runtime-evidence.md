# ADR 0017 — Record-note dispatch and signed runtime evidence

## Context

The runtime already owns action-bound approval and consumption. Its shipped read
connector cannot establish a durable write or prove the outcome of an uncertain
external request. The Postgres runtime journal can be replayed after a restore,
but the gateway's signed call-ledger anchors cover a different evidence stream.

## Decision

Ship one typed operation, `records.note.create`, through PostgREST and a separate
Postgres target. Require the caller's explicit note scope and customer grant, and
bind the target origin, scope, record, note ID, and text to the approved action.
Only the worker's approved path can mint the short-lived target JWT. The JWT
scopes the dispatch to the approved job and action, including the exact text
hash. Its dedicated key and audience are separate from ingress authentication.
The target checks its current record-specific grant before committing. This
specialized credential needs no stored bearer token or generic refresh flow.

The target note is its own durable receipt. Its business ID protects the effect
across restore and re-admission. A confirmed runtime outcome and reference to
that receipt commit together in the runtime journal. For an uncertain dispatch,
require reconciliation rather than replay. The operator reads the target receipt
independently and submits it to the existing approver endpoint. The runtime
checks its coordinates against the consumed action, and the offline verifier
can compare the archived receipt with the target directly.

Seal runtime journal windows as canonical JSON with HMAC-SHA-256 under a separate
operator key. Sign one complete snapshot per file, using stable event IDs and
excluding database cursors that change during logical restore. Retain the seal
and its digest independently. The verifier can use the seal offline, compare
with the retained runtime journal, or check note receipts against the target.

## Consequences

- Runtime credentials cover one action at one target. The target-side grant can
  expire or be revoked before a previously approved job runs.
- This trust model relies on the runtime worker and its approval database for
  authorization to mint an action grant. The target owns the record and subject
  entitlement. A compromised signer can impersonate a subject whose target grant
  permits the action. The authority does not refresh ingress tokens or detect
  IdP-side revocation after admission on its own. Revoke the target grant to
  stop additional note writes.
- A consumed action with a lost reply remains uncertain until an operator verifies
  the effect. A database recovery point before consumption can remove the attempt
  from the runtime's reconciliation queue. The independent target and seal then
  supply the surviving evidence.
- Archive coverage begins when a seal is retained. A writer who can change
  evidence before sealing can influence the recorded snapshot. Anyone with the
  archive key can sign another snapshot, so keep the key and digest inventory
  separate from runtime database administration.

## Alternatives

- A static write token gives every job the same target authority.
- Generic OAuth exchange and refresh can support more tools and delegated IdP
  revocation, but require an issuer that can express the target and action
  ceiling. This first operation uses an explicit target-owned grant.
- Automatic retries after a missing target reply would depend on the continuing
  availability of the target's idempotency records. This operation keeps that
  safeguard and hands uncertain results to the reconciliation queue.

## Revisit when

- More actions need interoperable delegated grants or automatic grant refresh.
- An auditor needs public-key verification of the runtime journal or proof of
  an uninterrupted archive inventory.
- Target receipts need to survive a restore of both databases or need signatures
  verifiable without access to the target's receipt reader.
