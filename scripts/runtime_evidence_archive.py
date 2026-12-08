#!/usr/bin/env python3
"""Seal and verify a time window of the runtime journal outside Postgres."""

import argparse
from datetime import timezone
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import subprocess
import uuid

from reconcile_services import load_rows, timestamp


VERSION = 'railgate/runtime-evidence/v1'
MAX_EVENTS = 10_000
MAX_BYTES = 64 * 1024 * 1024
EVIDENCE_SQL = """
    SELECT jsonb_build_object('event_id', event_id, 'tenant_id', tenant_id,
        'job_id', job_id, 'approval_id', approval_id, 'kind', kind,
        'occurred_at', to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
        'detail_json', CASE WHEN octet_length(detail::text) <= 4096 THEN detail::text END)
    FROM runtime_evidence
    WHERE tenant_id = :'tenant' AND occurred_at >= :'lower' AND occurred_at < :'upper'
    ORDER BY event_id COLLATE "C" LIMIT :'limit'::integer;
"""
RECEIPTS_SQL = """
    SELECT to_jsonb(r) FROM note_data.receipts r
    JOIN jsonb_to_recordset(:'coordinates'::jsonb) AS k(customer_id text, note_id uuid)
      ON (r.customer_id, r.note_id) = (k.customer_id, k.note_id)
    WHERE r.tenant_id = :'tenant';
"""


class InvalidArchive(ValueError):
    pass


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False,
                      allow_nan=False).encode('utf-8')


def utc(value):
    return timestamp(value).astimezone(timezone.utc).isoformat(timespec='microseconds').replace('+00:00', 'Z')


def signing_key():
    raw = os.environ.get('RUNTIME_EVIDENCE_ARCHIVE_KEY', '')
    if re.fullmatch(r'[0-9a-fA-F]{64}', raw) is None:
        raise InvalidArchive('RUNTIME_EVIDENCE_ARCHIVE_KEY needs 64 hexadecimal characters')
    return bytes.fromhex(raw)


def signature(payload, key):
    return hmac.digest(key, VERSION.encode() + b'\0' + canonical(payload), 'sha256').hex()


def database_events(tenant, start, end):
    events = load_rows(os.environ['RUNTIME_DATABASE_URL'], EVIDENCE_SQL, {
        'tenant': tenant, 'lower': start, 'upper': end, 'limit': MAX_EVENTS + 1,
    })
    if len(events) > MAX_EVENTS:
        raise InvalidArchive('window exceeds the evidence event limit; seal a shorter window')
    if any(event['detail_json'] is None for event in events):
        raise InvalidArchive('an evidence event exceeds the detail size limit')
    return events


def seal(args):
    start, end = utc(args.start), utc(args.end)
    if start >= end or not args.tenant.strip():
        raise InvalidArchive('select a tenant and a nonempty window')
    key = signing_key()
    events = database_events(args.tenant, start, end)
    payload = {'version': VERSION, 'tenant': args.tenant, 'from': start, 'until': end, 'events': events}
    data = canonical({'payload': payload, 'signature': signature(payload, key)}) + b'\n'
    if len(data) > MAX_BYTES:
        raise InvalidArchive('window exceeds the archive size limit; seal a shorter window')
    # Exclusive creation ensures a repeated command cannot replace evidence.
    with os.fdopen(os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'wb') as file:
        file.write(data)
        file.flush()
        os.fsync(file.fileno())
    parent = os.open(Path(args.output).resolve().parent, os.O_RDONLY)
    try:
        os.fsync(parent)
    finally:
        os.close(parent)
    return {'outcome': 'sealed', 'events': len(events), 'sha256': hashlib.sha256(data).hexdigest()}


def read_archive(path, key, pin):
    with open(path, 'rb') as file:
        data = file.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES:
        raise InvalidArchive('archive exceeds the size limit')
    digest = hashlib.sha256(data).hexdigest()
    if pin is not None and pin != digest:
        raise InvalidArchive('archive digest differs from the retained pin')
    try:
        signed = json.loads(data)
        payload = signed['payload']
        if data != canonical(signed) + b'\n' or set(signed) != {'payload', 'signature'}:
            raise InvalidArchive('invalid archive encoding')
        if payload['version'] != VERSION or not hmac.compare_digest(signed['signature'], signature(payload, key)):
            raise InvalidArchive('archive signature or version differs')
        events = by_id(payload['events'])
        if len(events) != len(payload['events']) or any(event['tenant_id'] != payload['tenant'] for event in events.values()):
            raise InvalidArchive('archive events do not match its tenant or identifiers')
        return payload, digest
    except InvalidArchive:
        raise
    except (KeyError, AttributeError, TypeError, ValueError) as error:
        raise InvalidArchive('invalid archive encoding') from error


def by_id(events):
    return {event['event_id']: event for event in events}


def compare_events(sealed, current):
    old, new = by_id(sealed), by_id(current)
    return {
        'missing': sorted(old.keys() - new.keys()),
        'rewritten': sorted(key for key in old.keys() & new.keys() if canonical(old[key]) != canonical(new[key])),
        'unsealed': sorted(new.keys() - old.keys()),
    }


def target_receipts(tenant, coordinates):
    return load_rows(os.environ['RECORD_NOTES_DATABASE_URL'], RECEIPTS_SQL, {
        'tenant': tenant, 'coordinates': json.dumps(coordinates, separators=(',', ':')),
    })


def receipt_key(receipt):
    return receipt['customer_id'], receipt['note_id']


def comparable_receipt(receipt):
    return {**receipt, 'committed_at': utc(receipt['committed_at'])}


def compare_target(payload, origin):
    receipts = [(event['event_id'], json.loads(event['detail_json']))
                for event in payload['events'] if event['kind'] == 'target_receipt']
    expected = [(event_id, detail['receipt']) for event_id, detail in receipts if detail['target'] == origin]
    current = {}
    # Bound the psql argument size while avoiding one query per receipt.
    for first in range(0, len(expected), 100):
        keys = [receipt_key(receipt) for _, receipt in expected[first:first + 100]]
        coordinates = [{'customer_id': customer, 'note_id': note} for customer, note in sorted(set(keys))]
        current.update({receipt_key(row): comparable_receipt(row) for row in target_receipts(payload['tenant'], coordinates)})
    missing, differing = [], []
    for event_id, receipt in expected:
        receipt = comparable_receipt(receipt)
        found = current.get(receipt_key(receipt))
        if found is None:
            missing.append(event_id)
        elif found != receipt:
            differing.append(event_id)
    return {'matched': len(expected) - len(missing) - len(differing), 'other_origins': len(receipts) - len(expected),
            'missing': missing, 'different': differing}


def verify(args):
    payload, digest = read_archive(args.archive, signing_key(), args.sha256)
    result = {'outcome': 'ok', 'tenant': payload['tenant'], 'events': len(payload['events']), 'sha256': digest}
    if args.against_runtime:
        runtime = compare_events(payload['events'], database_events(payload['tenant'], payload['from'], payload['until']))
        result['runtime'] = runtime
        if runtime['missing'] or runtime['rewritten']:
            result['outcome'] = 'evidence_differs'
    if args.target_origin:
        target = compare_target(payload, args.target_origin)
        result['target'] = target
        if target['missing'] or target['different'] or (target['other_origins'] and not target['matched']):
            result['outcome'] = 'evidence_differs'
    return result


def read_receipt(args):
    rows = target_receipts(args.tenant, [{'customer_id': args.customer, 'note_id': str(args.note)}])
    if len(rows) != 1:
        return {'outcome': 'receipt_missing'}
    return {'outcome': 'ok', 'target_receipt': comparable_receipt(rows[0])}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True)
    writer = commands.add_parser('seal')
    writer.add_argument('--tenant', required=True)
    writer.add_argument('--from', dest='start', required=True)
    writer.add_argument('--until', dest='end', required=True)
    writer.add_argument('--output', required=True)
    writer.set_defaults(run=seal)
    reader = commands.add_parser('verify')
    reader.add_argument('archive')
    reader.add_argument('--sha256')
    reader.add_argument('--against-runtime', action='store_true')
    reader.add_argument('--target-origin')
    reader.set_defaults(run=verify)
    target = commands.add_parser('receipt')
    target.add_argument('--tenant', required=True)
    target.add_argument('--customer', required=True)
    target.add_argument('--note', required=True, type=uuid.UUID)
    target.set_defaults(run=read_receipt)
    args = parser.parse_args()
    try:
        result = args.run(args)
    except InvalidArchive as error:
        parser.exit(2, f'runtime evidence: {error}\n')
    except (KeyError, TypeError, ValueError, OSError, RuntimeError, subprocess.TimeoutExpired) as error:
        parser.exit(2, f'runtime evidence operation failed ({type(error).__name__})\n')
    print(json.dumps(result, sort_keys=True))
    return 0 if result['outcome'] in ('ok', 'sealed') else 1


if __name__ == '__main__':
    raise SystemExit(main())
