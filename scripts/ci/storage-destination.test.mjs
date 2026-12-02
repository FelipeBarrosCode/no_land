import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { test } from 'node:test';

const script = new URL('../../src-tauri/scripts/prepare_shared_storage_destination.sh', import.meta.url);
const fixture = `#!/usr/bin/env bash
set -eu
[[ $1 == --config && $(cat "$2") == synthetic-config ]]
shift 4
verb=$1; shift
printf '%s\\t%s\\n' "$verb" "$*" >> "$PROBE_FIXTURE/calls"
case "$verb" in
  lsf)
    if [[ "$*" == *"$PROBE_BASE" ]]; then
      [[ "$ROOT_DENIED" == no ]] || exit 1
    elif [[ "$PREFIX_MISSING" == yes ]]; then
      exit 3
    fi
    [[ -e "$PROBE_FIXTURE/exists" ]] || exit "$LIST_CODE" ;;
  mkdir) [[ "$CAN_CREATE" == yes ]] || exit 1; touch "$PROBE_FIXTURE/exists" ;;
  copyto) for arg; do [[ -f "$arg" ]] && cp -- "$arg" "$PROBE_FIXTURE/object"; done; [[ -f "$PROBE_FIXTURE/object" ]] ;;
  cat) if [[ "$MATCH" == yes ]]; then cat "$PROBE_FIXTURE/object"; else printf wrong; fi ;;
  deletefile) [[ "$CAN_DELETE" == yes ]] || exit 1; rm "$PROBE_FIXTURE/object" ;;
  *) exit 99 ;;
esac
`;

function run({ mode = 'prepare', backend = 's3', base = 'fixture:bucket', destination = 'fixture:bucket/unused-prefix', list = '3', exists = false, create = 'yes', match = 'yes', del = 'yes', rootDenied = 'no', prefixMissing = 'no' } = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'noland-destination-test-'));
  try {
    writeFileSync(join(dir, 'rclone'), fixture, { mode: 0o700 });
    if (exists) writeFileSync(join(dir, 'exists'), '');
    const result = spawnSync('bash', ['-c', readFileSync(script, 'utf8'), 'fixture', mode, backend, base, destination, 'marker'], {
      encoding: 'utf8', input: 'synthetic-config\n', timeout: 5000,
      env: { ...process.env, PATH: `${resolve(dir)}:${process.env.PATH}`, PROBE_FIXTURE: dir,
        LIST_CODE: list, CAN_CREATE: create, CAN_DELETE: del, MATCH: match,
        PROBE_BASE: base, ROOT_DENIED: rootDenied, PREFIX_MISSING: prefixMissing },
    });
    assert.ifError(result.error);
    return { status: result.status, stdout: result.stdout, calls: readFileSync(join(dir, 'calls'), 'utf8').trimEnd().split('\n') };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

for (const [name, flag] of [['s3', '--s3-no-check-bucket'], ['google cloud storage', '--gcs-no-check-bucket'], ['azureblob', '--azureblob-no-check-container']]) {
  test(`setup creates only the ${name} base, then verifies a disposable file at the configured prefix`, () => {
    const r = run({ backend: name });
    assert.equal(r.status, 0);
    assert.equal(r.stdout.trim(), 'NOLAND_STORAGE_DESTINATION_VERIFIED');
    assert.deepEqual(r.calls.slice(0, 3), [
      'lsf\t--max-depth 1 -- fixture:bucket/unused-prefix',
      'lsf\t--max-depth 1 -- fixture:bucket',
      'mkdir\t-- fixture:bucket',
    ]);
    assert.match(r.calls[4], new RegExp(`^copyto\\s+${flag} .*fixture:bucket/unused-prefix/\\.noland-healthcheck/marker.txt$`));
    assert.equal(r.calls[6], 'deletefile\t-- fixture:bucket/unused-prefix/.noland-healthcheck/marker.txt');
  });
}

test('folder backend creates the exact selected folder, not the account root', () => {
  const r = run({ backend: 'drive', base: 'fixture:Backups/Noland storage', destination: 'fixture:Backups/Noland storage' });
  assert.equal(r.status, 0);
  assert.equal(r.calls[1], 'mkdir\t-- fixture:Backups/Noland storage');
});

test('existing destination needs no create permission', () => {
  const r = run({ exists: true, create: 'no' });
  assert.equal(r.status, 0);
  assert.equal(r.calls.some((line) => line.startsWith('mkdir')), false);
});

test('prefix-scoped keys can verify without listing the whole bucket', () => {
  const r = run({ backend: 'b2', exists: true, rootDenied: 'yes', create: 'no' });
  assert.equal(r.status, 0);
  assert.deepEqual(r.calls.filter((line) => line.startsWith('lsf')), ['lsf\t--max-depth 1 -- fixture:bucket/unused-prefix']);
});

test('a missing prefix does not trigger creation when the bucket already exists', () => {
  const r = run({ exists: true, prefixMissing: 'yes', create: 'no' });
  assert.equal(r.status, 0);
  assert.equal(r.calls.some((line) => line.startsWith('mkdir')), false);
});

test('normal test and denied list never attempt creation or write', () => {
  const denied = run({ list: '1' });
  const missing = run({ mode: 'test' });
  const prefixList = 'lsf\t--max-depth 1 -- fixture:bucket/unused-prefix';
  assert.equal(denied.status, 21);
  assert.deepEqual(denied.calls, [prefixList]);
  assert.equal(missing.status, 21);
  assert.deepEqual(missing.calls, [prefixList, 'lsf\t--max-depth 1 -- fixture:bucket']);
});

test('creation, read-back, or delete failure never yields verification', () => {
  assert.equal(run({ create: 'no' }).status, 22);
  const readFailure = run({ match: 'no' });
  assert.equal(readFailure.status, 24);
  assert.match(readFailure.calls.at(-1), /^deletefile/);
  const deleteFailure = run({ del: 'no' });
  assert.equal(deleteFailure.status, 25);
  assert.equal(deleteFailure.stdout, '');
});
