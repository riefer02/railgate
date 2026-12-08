#!/usr/bin/env python3
"""Prove an approved note against PostgREST across a worker kill and runtime restore."""

import argparse
import base64
from contextlib import ExitStack
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen
import uuid

ROOT = Path(__file__).resolve().parents[1]
ARCHIVE = ROOT / 'scripts/runtime_evidence_archive.py'
TENANT = 'notes-proof'
CUSTOMER = 'customer-a'
SCOPE = 'records:note:write'
PASSWORD = 'isolated-notes-proof'


def command(*args, data=None, env=None, expected=0):
    process = subprocess.run(args, input=data, env=env, capture_output=True, timeout=60)
    if process.returncode != expected:
        # Database and container diagnostics never include a bearer token or a
        # private key. Do not print an arbitrary HTTP request or response here.
        raise AssertionError(f'{args[:2]} exited {process.returncode}: {process.stderr.decode()}')
    return process.stdout


def reached(check, deadline=30):
    end = time.monotonic() + deadline
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.1)
    raise AssertionError('timed out waiting for the proof stack or job state')


def call(url, *, token=None, body=None, form=None, method=None):
    headers = {} if token is None else {'Authorization': 'Bearer ' + token}
    data = None
    if form is not None:
        headers['Content-Type'] = 'application/x-www-form-urlencoded'
        data = urlencode(form).encode()
    elif body is not None:
        headers['Content-Type'] = 'application/json'
        data = json.dumps(body).encode()
    try:
        response = urlopen(Request(url, data=data, headers=headers, method=method), timeout=3)
    except HTTPError as error:
        return error.code, error.read()
    except (URLError, OSError):
        return 0, b''
    with response:
        return response.status, response.read()


def port():
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        return listener.getsockname()[1]


def docker_port(container, internal):
    return int(command('docker', 'port', container, f'{internal}/tcp').decode().splitlines()[0].rsplit(':', 1)[1])


def database(stack, name, network):
    command('docker', 'run', '-d', '--rm', '--name', name, '--network', network,
            '-p', '127.0.0.1::5432', '-e', f'POSTGRES_PASSWORD={PASSWORD}', 'postgres:18')
    stack.callback(command, 'docker', 'rm', '-f', '-v', name)
    reached(lambda: subprocess.run(['docker', 'exec', name, 'pg_isready', '-q', '-h', '127.0.0.1', '-U', 'postgres'],
                                   capture_output=True).returncode == 0)
    return f'postgresql://postgres:{PASSWORD}@127.0.0.1:{docker_port(name, 5432)}/postgres'


def sql(container, statement):
    return command('docker', 'exec', '-i', container, 'psql', '-XqAt', '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', data=statement.encode()).decode().strip()


def runtime_archive_reader(container, uri):
    sql(container, f"CREATE ROLE evidence_reader LOGIN PASSWORD '{PASSWORD}'; GRANT SELECT ON runtime_evidence TO evidence_reader;")
    return uri.replace('postgresql://postgres:', 'postgresql://evidence_reader:')


def keys(path):
    pem = command('openssl', 'genpkey', '-algorithm', 'RSA', '-pkeyopt', 'rsa_keygen_bits:2048',
                  '-pkeyopt', 'rsa_keygen_pubexp:65537')
    modulus = command('openssl', 'rsa', '-noout', '-modulus', data=pem).decode().strip().split('=', 1)[1]
    n = base64.urlsafe_b64encode(bytes.fromhex(modulus)).decode().rstrip('=')
    path.write_text(json.dumps({'kty': 'RSA', 'alg': 'RS256', 'n': n, 'e': 'AQAB', 'key_ops': ['verify']}))
    return pem.decode()


def postgrest(stack, name, network, db, jwk):
    command('docker', 'run', '-d', '--rm', '--name', name, '--network', network, '-p', '127.0.0.1::3000',
            '-e', f'PGRST_DB_URI=postgres://note_proof:{PASSWORD}@{db}:5432/postgres',
            '-e', 'PGRST_DB_SCHEMAS=note_api', '-e', 'PGRST_JWT_SECRET=@/public.jwk',
            '-e', 'PGRST_JWT_AUD=railgate-record-notes', '-v', f'{jwk}:/public.jwk:ro', 'postgrest/postgrest:v13.0.7')
    stack.callback(command, 'docker', 'rm', '-f', '-v', name)
    origin = f'http://127.0.0.1:{docker_port(name, 3000)}'
    try:
        reached(lambda: call(origin)[0] in (200, 401))
    except AssertionError as error:
        raise AssertionError(command('docker', 'logs', name).decode()) from error
    return origin


class FaultProxy:
    def __init__(self, stack, target):
        self.hold_note = None
        self.committed = threading.Event()
        self.release = threading.Event()
        self.last_grant = None
        self.calls = 0
        proxy = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                token = self.headers['Authorization'].removeprefix('Bearer ')
                proxy.last_grant = token
                proxy.calls += 1
                status, response = call(target + self.path, token=token, body=body)
                if body.get('note_id') == proxy.hold_note and status == 200:
                    proxy.committed.set()
                    proxy.release.wait(25)
                self.send_response(status or 502)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(response)))
                self.end_headers()
                try:
                    self.wfile.write(response)
                except (BrokenPipeError, ConnectionResetError):
                    pass

        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.origin = f'http://127.0.0.1:{server.server_port}'
        stack.callback(server.server_close)
        stack.callback(server.shutdown)
        stack.callback(self.release.set)
        threading.Thread(target=server.serve_forever, daemon=True).start()


def launch(stack, binary, env, directory):
    log = stack.enter_context(tempfile.TemporaryFile())
    process = subprocess.Popen([binary], env=env, cwd=directory, stdout=log, stderr=log)

    def stop():
        if process.poll() is None:
            process.kill()
            process.wait(timeout=5)

    stack.callback(stop)
    return process


def runtime(stack, binaries, directory, database_url, issuer, proxy, pem):
    address = f'127.0.0.1:{port()}'
    environment = {**os.environ, 'APP_ENV': 'development', 'RUST_LOG': 'off',
                   'RUNTIME_DATABASE_URL': database_url, 'RUNTIME_BIND': address,
                   'RUNTIME_ISSUER': issuer, 'RUNTIME_JWKS_URL': issuer + '/jwks', 'RUNTIME_AUDIENCE': 'notes-proof-api',
                   'RUNTIME_NOTE_TOOL_URL': proxy.origin, 'RUNTIME_NOTE_TOOL_SIGNING_KEY_PEM': pem,
                   'RUNTIME_APPROVAL_TYPES': 'records.note.create', 'RUNTIME_ACTION_SCOPES': 'records.note.create=' + SCOPE,
                   'RUNTIME_WORKER_CONCURRENCY': '1', 'RUNTIME_WORKER_IDLE_MS': '50', 'RUNTIME_JOB_LEASE_MS': '1500',
                   'RUNTIME_LEASE_SWEEP_MS': '150', 'RUNTIME_JOB_TIMEOUT_MS': '30000'}
    environment.pop('RUNTIME_OPS_BIND', None)
    process = launch(stack, binaries / 'api-runtime', environment, directory)
    origin = 'http://' + address
    reached(lambda: call(origin + '/ready')[0] == 200)
    return process, origin


def api(origin, resource, token, *, body=None, expected=200):
    status, data = call(origin + resource, token=token, body=body)
    if status != expected:
        raise AssertionError(f'{resource} returned {status}, expected {expected}: {data.decode()}')
    return json.loads(data)


def admit(origin, author, note, *, expected=202):
    return api(origin, '/jobs', author, body={'type': 'records.note.create', 'input': note}, expected=expected)


def approve(origin, approver, job_id):
    record = api(origin, f'/jobs/{job_id}/approvals', approver)[0]
    approval_id = record['request']['id']
    action_id = record['items'][0]['action']['id']
    api(origin, f'/approvals/{approval_id}/decision', approver, body={'decision': 'allow'}, expected=202)
    return approval_id, action_id


def terminal(origin, author, job_id):
    def fetch():
        result = api(origin, f'/jobs/{job_id}', author)
        return result if result['state'] in ('succeeded', 'failed', 'cancelled', 'expired') else None
    return reached(fetch)


def archive(environment, *args, expected=0):
    output = command(sys.executable, str(ARCHIVE), *args, env=environment, expected=expected)
    return json.loads(output) if output else None


def reconcile(origin, approver, approval_id, job_id, action_id, target):
    queue = api(origin, '/approvals/reconciliation?' + urlencode({'job_id': job_id}), approver)
    assert len(queue) == 1 and queue[0]['action_id'] == action_id, queue
    path = f'/approvals/{approval_id}/items/{action_id}/reconcile'
    request = {'attempt': queue[0]['attempt'], 'outcome': 'executed', 'reason': 'verified target receipt'}
    api(origin, path, approver, body=request, expected=400)
    result = api(origin, path, approver, body={**request, 'target_receipt': target})
    assert result['kind'] == 'reconciled_executed', result


def proof(binaries, stack, path):
    tag = 'railgate-notes-' + uuid.uuid4().hex[:10]
    command('docker', 'network', 'create', tag)
    stack.callback(command, 'docker', 'network', 'rm', tag)
    target, source, restored = (tag + suffix for suffix in ('-target', '-source', '-restored'))
    target_url = database(stack, target, tag)
    source_url = database(stack, source, tag)
    record = str(uuid.uuid4())
    sql(target, (ROOT / 'deploy/record-notes/install.sql').read_text() + f"""
        CREATE ROLE note_proof LOGIN NOINHERIT PASSWORD '{PASSWORD}';
        CREATE ROLE note_proof_audit LOGIN PASSWORD '{PASSWORD}';
        GRANT railgate_note_writer TO note_proof;
        GRANT railgate_note_auditor TO note_proof_audit;
        INSERT INTO note_data.records VALUES ('{TENANT}', '{CUSTOMER}', '{record}');
        INSERT INTO note_data.grants VALUES ('{TENANT}', '{CUSTOMER}', '{record}', 'author', now() + interval '1 hour');
    """)
    pem = keys(path / 'public.jwk')
    target_http = postgrest(stack, tag + '-http', tag, target, path / 'public.jwk')
    proxy = FaultProxy(stack, target_http)
    address = f'127.0.0.1:{port()}'
    issuer = 'http://' + address
    launch(stack, binaries / 'mock-idp', {**os.environ, 'APP_ENV': 'development', 'MOCK_IDP_BIND': address,
          'MOCK_IDP_RUNTIME_AUDIENCE': 'notes-proof-api', 'MOCK_IDP_TENANT': TENANT,
          'MOCK_IDP_CUSTOMER': CUSTOMER, 'MOCK_IDP_SCOPE': SCOPE}, path)
    reached(lambda: call(issuer + '/jwks')[0] == 200)

    def token(user, scope=SCOPE):
        status, response = call(issuer + '/token', form={'grant_type': 'password', 'username': user,
                               'audience': 'notes-proof-api', 'scope': scope})
        assert status == 200
        return json.loads(response)['access_token']

    author, approver = token('author'), token('reviewer')
    start = (datetime.now(timezone.utc) - timedelta(minutes=2)).isoformat()
    process, run = runtime(stack, binaries, path, source_url, issuer, proxy, pem)
    env = {**os.environ,
           'RUNTIME_DATABASE_URL': runtime_archive_reader(source, source_url),
           'RECORD_NOTES_DATABASE_URL': target_url.replace('postgresql://postgres:', 'postgresql://note_proof_audit:'),
           'RUNTIME_EVIDENCE_ARCHIVE_KEY': secrets.token_hex(32)}

    def note(text):
        return {'record_id': record, 'note_id': str(uuid.uuid4()), 'text': text}

    normal = note('authorized note')
    admit(run, token('author', 'data:read'), normal, expected=403)
    job = admit(run, author, normal)
    assert job['state'] == 'awaiting_approval' and proxy.calls == 0
    approve(run, approver, job['id'])
    assert terminal(run, author, job['id'])['state'] == 'succeeded'
    status, result = call(target_http + '/rpc/create_review_note', token=proxy.last_grant, body=normal)
    assert status == 200 and json.loads(result)['note_id'] == normal['note_id']
    assert call(target_http + '/rpc/create_review_note', token=proxy.last_grant, body={**normal, 'text': 'changed'})[0] == 403
    assert call(target_http + '/rpc/create_review_note', token=proxy.last_grant, body={**normal, 'note_id': str(uuid.uuid4())})[0] == 403
    assert call(target_http + '/rpc/create_review_note', token=author, body=normal)[0] == 401
    print('Approved write committed once and payload, note ID and audience mismatches were refused.', flush=True)

    revoked = admit(run, author, note('must never commit'))
    sql(target, 'UPDATE note_data.grants SET revoked_at = clock_timestamp();')
    approve(run, approver, revoked['id'])
    assert terminal(run, author, revoked['id'])['state'] == 'failed'
    assert sql(target, 'SELECT count(*) FROM note_data.review_notes;') == '1'
    sql(target, "UPDATE note_data.grants SET revoked_at = NULL, expires_at = clock_timestamp() - interval '1 minute';")
    expired = admit(run, author, note('expired grant must never commit'))
    approve(run, approver, expired['id'])
    assert terminal(run, author, expired['id'])['state'] == 'failed'
    assert sql(target, 'SELECT count(*) FROM note_data.review_notes;') == '1'
    sql(target, "UPDATE note_data.grants SET expires_at = clock_timestamp() + interval '1 hour';")

    crashed = note('target committed before the worker heard back')
    proxy.hold_note = crashed['note_id']
    job = admit(run, author, crashed)
    approval, action = approve(run, approver, job['id'])
    assert proxy.committed.wait(15), 'the real target did not commit'
    assert api(run, f'/jobs/{job["id"]}', author)['state'] == 'running'
    dump = command('docker', 'exec', source, 'pg_dump', '-U', 'postgres', '--no-owner', '--no-privileges', 'postgres')
    process.kill()
    process.wait(timeout=5)
    proxy.release.set()
    _, run = runtime(stack, binaries, path, source_url, issuer, proxy, pem)
    assert terminal(run, author, job['id'])['state'] == 'failed'
    receipt = archive(env, 'receipt', '--tenant', TENANT, '--customer', CUSTOMER, '--note', crashed['note_id'])['target_receipt']
    reconcile(run, approver, approval, job['id'], action, receipt)

    evidence = str(path / 'runtime.json')
    end = (datetime.now(timezone.utc) + timedelta(minutes=2)).isoformat()
    sealed = archive(env, 'seal', '--tenant', TENANT, '--from', start, '--until', end, '--output', evidence)
    check = archive(env, 'verify', evidence, '--against-runtime', '--target-origin', proxy.origin, '--sha256', sealed['sha256'])
    assert check['target']['matched'] == 2, check
    # Key-only verification is independent of both databases.
    assert archive({'PATH': os.environ['PATH'], 'RUNTIME_EVIDENCE_ARCHIVE_KEY': env['RUNTIME_EVIDENCE_ARCHIVE_KEY']}, 'verify', evidence)['outcome'] == 'ok'

    restored_url = database(stack, restored, tag)
    command('docker', 'exec', '-i', restored, 'psql', '-Xq', '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', data=dump)
    sql(restored, (ROOT / 'scripts/rebase-runtime-approval-feed.sql').read_text())
    recovery_env = {**env, 'RUNTIME_DATABASE_URL': runtime_archive_reader(restored, restored_url)}
    prior = archive(recovery_env, 'verify', evidence, '--against-runtime', '--target-origin', proxy.origin, expected=1)
    assert prior['runtime']['missing'] and prior['target']['matched'] == 2, prior
    _, run = runtime(stack, binaries, path, restored_url, issuer, proxy, pem)
    assert terminal(run, author, job['id'])['state'] == 'failed'
    reconcile(run, approver, approval, job['id'], action, receipt)
    assert sql(target, 'SELECT count(*) FROM note_data.review_notes;') == '2'
    assert proxy.calls == 4, 'recovery re-dispatched an uncertain action'
    restored_archive = str(path / 'restored.json')
    archive(recovery_env, 'seal', '--tenant', TENANT, '--from', start, '--until', end, '--output', restored_archive)
    assert archive(recovery_env, 'verify', restored_archive, '--against-runtime', '--target-origin', proxy.origin)['target']['matched'] == 2
    duplicate = admit(run, author, crashed)
    approve(run, approver, duplicate['id'])
    assert terminal(run, author, duplicate['id'])['state'] == 'failed'
    assert sql(target, 'SELECT count(*) FROM note_data.review_notes;') == '2'

    # A trusted test fixture changes one existing row in the isolated restored
    # database. The same stable event ID must still compare as rewritten.
    sql(restored, """
        BEGIN;
        ALTER TABLE runtime_evidence DISABLE TRIGGER approval_feed_append_only;
        UPDATE runtime_evidence SET detail = detail || '{"state":"changed"}'::jsonb
        WHERE id = (SELECT min(id) FROM runtime_evidence WHERE kind = 'job_admitted');
        ALTER TABLE runtime_evidence ENABLE TRIGGER approval_feed_append_only;
        COMMIT;
    """)
    changed = archive(recovery_env, 'verify', restored_archive, '--against-runtime', expected=1)
    assert len(changed['runtime']['rewritten']) == 1, changed
    tampered = path / 'tampered.json'
    tampered.write_bytes(Path(evidence).read_bytes().replace(b'job_admitted', b'job_modified', 1))
    archive(env, 'verify', str(tampered), expected=2)
    print('Worker kill and runtime restore both reconciled the same target receipt without redispatch. The archive caught missing, rewritten, and tampered evidence.')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path, default=ROOT / 'runtime/target/debug')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='record-notes-proof-') as directory, ExitStack() as stack:
        proof(args.bin_dir.resolve(), stack, Path(directory))


if __name__ == '__main__':
    main()
