import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync, cpSync, chmodSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { REMOTE_AGENT_FILES, verifyRemoteAgentArtifacts, prepareRemoteAgentResources, verifyPackagedRemoteAgents } from './remote-agent-artifacts.mjs';

function fixture(t, wrongArchitecture = false) {
  const source = mkdtempSync(join(tmpdir(), 'noland-agent-test-'));
  t.after(() => rmSync(source, { recursive: true }));
  for (const [arch, machine] of [['x86_64', 62], ['aarch64', 183]]) {
    const dir = join(source, 'prebuilt', arch);
    mkdirSync(dir, { recursive: true });
    const sums = [];
    for (const name of REMOTE_AGENT_FILES) {
      const bytes = Buffer.alloc(64);
      bytes.writeUInt32BE(0x7f454c46, 0);
      bytes[4] = 2;
      bytes[5] = 1;
      bytes.writeUInt16LE(wrongArchitecture ? 62 : machine, 18);
      writeFileSync(join(dir, name), bytes);
      sums.push(`${createHash('sha256').update(bytes).digest('hex')}  ${name}`);
    }
    writeFileSync(join(dir, 'SHA256SUMS'), `${sums.join('\n')}\n`);
  }
  return source;
}

test('requires complete, checksummed bundles for both remote architectures', (t) => {
  verifyRemoteAgentArtifacts(fixture(t));
});
test('rejects a corrupt remote executable', (t) => {
  const source = fixture(t);
  writeFileSync(join(source, 'prebuilt/aarch64/noland-state-agent'), 'corrupt');
  assert.throws(() => verifyRemoteAgentArtifacts(source), /checksum mismatch/);
});
test('rejects x86 executables in an ARM bundle even with valid checksums', (t) => {
  assert.throws(() => verifyRemoteAgentArtifacts(fixture(t, true)), /CPU architecture/);
});
test('rejects missing ARM artifacts', (t) => {
  const source = fixture(t);
  rmSync(join(source, 'prebuilt/aarch64/noland-mic-receiver'));
  assert.throws(() => verifyRemoteAgentArtifacts(source), /ENOENT/);
});

test('packaged archives preserve checksums when only opaque resources are shipped', (t) => {
  const source = fixture(t);
  prepareRemoteAgentResources(source);
  const packaged = mkdtempSync(join(tmpdir(), 'noland-packaged-agent-test-'));
  t.after(() => rmSync(packaged, { recursive: true }));
  for (const arch of ['x86_64', 'aarch64']) {
    const dest = join(packaged, 'prebuilt', arch);
    mkdirSync(dest, { recursive: true });
    for (const name of ['agents.tar.gz', 'SHA256SUMS']) {
      cpSync(join(source, 'prebuilt', arch, name), join(dest, name));
    }
    // Simulate a client's ELF rewrite. It cannot affect the archived resource.
    writeFileSync(join(source, 'prebuilt', arch, 'noland-state-agent'), 'rewritten-rpath');
  }
  verifyPackagedRemoteAgents(packaged);
});

test('does not accept corrupted executable bytes inside a well-formed archive', (t) => {
  const source = fixture(t);
  prepareRemoteAgentResources(source);
  const dir = join(source, 'prebuilt', 'x86_64');
  writeFileSync(join(dir, 'noland-state-agent'), 'corrupt');
  execFileSync('tar', ['-czf', 'agents.tar.gz', ...REMOTE_AGENT_FILES, 'SHA256SUMS'], { cwd: dir });
  assert.throws(() => verifyPackagedRemoteAgents(source), /checksum mismatch/);
});

test('rejects a missing packaged archive or mismatched external manifest', (t) => {
  const source = fixture(t);
  prepareRemoteAgentResources(source);
  const manifest = join(source, 'prebuilt', 'aarch64', 'SHA256SUMS');
  writeFileSync(manifest, `${readFileSync(manifest, 'utf8')}\n`);
  assert.throws(() => verifyPackagedRemoteAgents(source), /manifest mismatch/);
  rmSync(join(source, 'prebuilt', 'x86_64', 'agents.tar.gz'));
  assert.throws(() => verifyPackagedRemoteAgents(source));
});

test('rejects unexpected archive entries before extracting them', (t) => {
  const source = fixture(t);
  prepareRemoteAgentResources(source);
  const dir = join(source, 'prebuilt', 'x86_64');
  writeFileSync(join(dir, 'unexpected'), 'not an agent');
  execFileSync('tar', ['-czf', 'agents.tar.gz', ...REMOTE_AGENT_FILES, 'SHA256SUMS', 'unexpected'], { cwd: dir });
  assert.throws(() => verifyPackagedRemoteAgents(source), /archive contents/);
});

test('all desktop configuration overlays ship archives and manifests, not raw ELF resources', () => {
  for (const name of ['tauri.conf.json', 'tauri.windows.x64.conf.json', 'tauri.windows.arm64.conf.json']) {
    const config = JSON.parse(readFileSync(new URL(`../src-tauri/${name}`, import.meta.url), 'utf8'));
    const resources = config.bundle.resources;
    assert.ok(resources.includes('../state-agent/prebuilt/*/agents.tar.gz'), name);
    assert.ok(resources.includes('../state-agent/prebuilt/*/SHA256SUMS'), name);
    assert.ok(!resources.includes('../state-agent/prebuilt/**/*'), name);
    assert.ok(resources.includes('../vm-cloud-mic-agent/Cargo.lock'), name);
  }
});

test('remote bootstrap expands resources before checking or installing agents', () => {
  const script = readFileSync(new URL('../state-agent/scripts/bootstrap-remote.sh', import.meta.url), 'utf8');
  const unpack = script.indexOf('tar --no-same-owner --no-same-permissions -xzf "$PREBUILT/agents.tar.gz"');
  const verify = script.indexOf('sha256sum -c SHA256SUMS');
  const compatibility = script.indexOf('check_prebuilt_compatibility "$ARCH"');
  const install = script.indexOf('install -m 0755 "$agent_binary"');
  assert.ok(unpack >= 0 && verify > unpack && compatibility > verify && install > compatibility);
  assert.ok(script.indexOf('fcntl.flock(') > compatibility && script.indexOf('fcntl.flock(') < install);
});

test('desktop binding accepts custom homes and rejects unsafe or mismatched accounts', (t) => {
  const home = fixture(t);
  const binding = readFileSync(new URL('../state-agent/scripts/desktop-binding.sh', import.meta.url), 'utf8');
  const run = (overrides = {}) => execFileSync('bash', ['-c', `
set -eu
getent() { echo "$ACCOUNT:x:$UID_FIELD:1000::$ACCOUNT_HOME:/bin/bash"; }
id() { echo "$GROUP_FIELD"; }
realpath() { echo "$RESOLVED"; }
stat() { echo "$OWNER"; }
${binding}
resolve_desktop_binding
printf '%s:%s:%s' "$TARGET_UID" "$TARGET_GROUP" "$TARGET_HOME"
`], { encoding: 'utf8', env: { ...process.env, TARGET_USER: 'player_2', ACCOUNT: 'player_2',
    ACCOUNT_HOME: home, RESOLVED: home, OWNER: '1001', UID_FIELD: '1001', GROUP_FIELD: 'players', ...overrides } });
  assert.equal(run(), `1001:players:${home}`);
  for (const bad of [{ ACCOUNT: 'player' }, { UID_FIELD: '0', OWNER: '0' },
    { OWNER: '1002' }, { RESOLVED: '/elsewhere' }, { GROUP_FIELD: 'bad&group' },
    { TARGET_USER: 'bad%user', ACCOUNT: 'bad%user' }]) assert.throws(() => run(bad));
});

test('reuse requires the running user, group, effective UID, state and socket owners and home', (t) => {
  const root = fixture(t);
  // Keep the Unix socket name relative on hosts with long temp paths.
  execFileSync('python3', ['-I', '-c', 'import socket; s=socket.socket(socket.AF_UNIX); s.bind("state-agent.sock")'], { cwd: root });
  const binding = readFileSync(new URL('../state-agent/scripts/desktop-binding.sh', import.meta.url), 'utf8');
  const run = (overrides = {}) => execFileSync('bash', ['-c', `
set -eu
TARGET_USER=player_2 TARGET_UID=1001 TARGET_GROUP=players TARGET_HOME=/data/player
NOLAND_STATE_ROOT=state NOLAND_RUN_ROOT=.
systemctl() {
  case "$3" in MainPID) echo 123;; User) echo "$SERVICE_USER";; Group) echo "$SERVICE_GROUP";; esac
}
awk() { echo "$EFFECTIVE"; }
stat() { if [[ "$3" == state ]]; then echo "$STATE_OWNER"; else echo "$SOCKET_OWNER"; fi; }
grep() { [[ "$3" == "NOLAND_HOME=$LIVE_HOME" && "$4" == /proc/123/environ ]]; }
${binding}
desktop_binding_matches
`], { cwd: root, env: { ...process.env, SERVICE_USER: 'player_2', SERVICE_GROUP: 'players',
    EFFECTIVE: '1001', STATE_OWNER: '1001', SOCKET_OWNER: '1001', LIVE_HOME: '/data/player', ...overrides } });
  run();
  for (const key of ['SERVICE_USER', 'SERVICE_GROUP', 'EFFECTIVE', 'STATE_OWNER', 'SOCKET_OWNER', 'LIVE_HOME']) {
    assert.throws(() => run({ [key]: 'wrong' }), key);
  }
});

test('bootstrap refuses an active preview, active transfer or ambiguous health before stop', () => {
  const script = readFileSync(new URL('../state-agent/scripts/bootstrap-remote.sh', import.meta.url), 'utf8');
  const guard = script.match(/<<'PY'\n([\s\S]*?)\nPY\n/u)?.[1];
  assert.ok(guard);
  execFileSync('python3', ['-I', '-c', `
from unittest.mock import patch
import fcntl, json, os, socket, subprocess, sys, tempfile
guard = ${JSON.stringify(guard)}
with tempfile.TemporaryDirectory() as root, patch.object(subprocess, "run") as stop, patch.object(socket, "socket") as sock:
    sys.argv = ["guard", root, root]
    client = sock.return_value.__enter__.return_value
    def attempt(health, success=False, rows=None):
        def response(limit):
            msg = json.loads(client.sendall.call_args[0][0])
            result = health if msg["method"] == "GetHealth" else {"operations": rows}
            return (json.dumps({"id": msg["id"], "result": result}) + "\\n").encode()
        client.makefile.return_value.readline.side_effect = response
        ns = {}
        try:
            exec(guard, ns)
            assert success
        except SystemExit:
            assert not success
        finally:
            if "fd" in ns: os.close(ns["fd"])
    with open(root + "/repository-admission.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        attempt({"active_operations": 0})
        client.sendall.assert_not_called()
    for health in [{}, {"active_operations": False}, {"active_operations": 1}, {"unfinished_operations": 2}]:
        attempt(health)
    stop.assert_not_called()
    attempt({"active_operations": 0}, True)
    stop.assert_called_once_with(["systemctl", "stop", "noland-state-agent.service"], check=True)
    stop.reset_mock()
    attempt({"unfinished_operations": 1}, rows=[{"running": True}])
    attempt({"unfinished_operations": 1}, rows=[{"running": False}] * 1000)
    stop.assert_not_called()
    attempt({"unfinished_operations": 1}, True, [{"running": False}])
    stop.assert_called_once()
`]);
});

test('VM bootstrap rejects a correctly checksummed bundle that requires newer glibc', (t) => {
  const dir = join(fixture(t), 'prebuilt', 'x86_64');
  const bootstrap = readFileSync(new URL('../state-agent/scripts/bootstrap-remote.sh', import.meta.url), 'utf8');
  const compatibility = bootstrap.match(/^check_prebuilt_compatibility\(\) \{[\s\S]*?^\}/mu)?.[0];
  assert.ok(compatibility);
  const loader = join(dir, 'fixture-loader');
  writeFileSync(loader, `#!/bin/sh
[ "$1" = --list ] || exit 2
if [ "$2" = "$PREBUILT/$REJECT_BINARY" ]; then
  echo "version GLIBC_2.39 not found" >&2
  exit 1
fi
`, { mode: 0o700 });
  const script = `getconf() { printf '%s\\n' 'glibc 2.35'; }\n${compatibility.replace(/loader=\/[^ ;]+/gu, 'loader="$FAKE_LOADER"')}\ncheck_prebuilt_compatibility "$1"`;
  for (const arch of ['x86_64', 'aarch64']) {
    const env = { ...process.env, PREBUILT: dir, FAKE_LOADER: loader };
    execFileSync('bash', ['-c', script, 'compatibility', arch], { env });
    assert.throws(() => execFileSync('bash', ['-c', script, 'compatibility', arch], {
      env: { ...env, REJECT_BINARY: 'noland-state-agent' },
    }), /noland-state-agent is incompatible[\s\S]*glibc 2\.35[\s\S]*GLIBC_2\.39 not found/u);
  }
});

test('remote archive extraction strips writable build-machine permissions', (t) => {
  const source = fixture(t);
  const dir = join(source, 'prebuilt', 'x86_64');
  chmodSync(join(dir, 'noland-lifecycle-agent'), 0o777);
  execFileSync('tar', ['-czf', 'agents.tar.gz', ...REMOTE_AGENT_FILES, 'SHA256SUMS'], { cwd: dir });
  const dest = join(source, 'extracted');
  mkdirSync(dest);
  cpSync(join(dir, 'agents.tar.gz'), join(dest, 'agents.tar.gz'));
  const bootstrap = readFileSync(new URL('../state-agent/scripts/bootstrap-remote.sh', import.meta.url), 'utf8');
  const umask = bootstrap.match(/^umask \d+$/m)?.[0];
  const unpack = bootstrap.match(/^  tar .*agents\.tar\.gz.*$/m)?.[0];
  assert.ok(umask && unpack);
  assert.ok(unpack.includes('--no-same-owner'));
  execFileSync('bash', ['-c', `${umask}\n${unpack}`], { env: { ...process.env, PREBUILT: dest } });
  const metadata = statSync(join(dest, 'noland-lifecycle-agent'));
  assert.equal(metadata.mode & 0o022, 0);
  assert.equal(metadata.mode & 0o111, 0o111);
  if (process.getuid) assert.equal(metadata.uid, process.getuid());
});

test('cached deployment reuse rejects untrusted ownership and writable content', (t) => {
  const runtime = readFileSync(new URL('../src-tauri/src/services/shared_storage/agent_runtime.rs', import.meta.url), 'utf8');
  const probe = runtime.match(/const TRUSTED_WORKSPACE_PROBE: &str = r#"([\s\S]*?)"#;/)?.[1];
  assert.ok(probe);
  const root = mkdtempSync(join(tmpdir(), 'noland-workspace-probe-'));
  t.after(() => rmSync(root, { recursive: true }));
  const link = join(root, 'state-agent');
  execFileSync('ln', ['-s', join(root, 'state-agent-123'), link]);
  // Stub Linux-specific metadata commands so the actual probe's control flow
  // can be exercised on macOS too. The symlink check uses the real filesystem.
  const script = `
stat() { printf '%s\\n' "\${PROBE_OWNER:-0}"; }
readlink() { printf '%s\\n' /opt/noland/state-agent-123; }
find() {
  case "$*" in
    *-maxdepth*) printf '%s' "\${PROBE_WRITABLE_PARENT:-}" ;;
    *) printf '%s' "\${PROBE_UNTRUSTED:-}" ;;
  esac
}
${probe.replace('link=/opt/noland/state-agent', `link="${link}"`)}
`;
  const run = (extra = {}) => execFileSync('sh', ['-c', script], { env: { ...process.env, ...extra } });
  run();
  assert.throws(() => run({ PROBE_OWNER: '501' }));
  assert.throws(() => run({ PROBE_UNTRUSTED: '/opt/noland/state-agent-123/prebuilt/x86_64/noland-lifecycle-agent' }));
  assert.throws(() => run({ PROBE_WRITABLE_PARENT: '/opt/noland' }));
  assert.match(runtime, /format!\("\{TRUSTED_WORKSPACE_PROBE\}\\ntest .*\.noland-source-fingerprint.*\\n\{manifest_probe\}"/u);
  assert.match(runtime, /resolve_desktop_binding\\ndesktop_binding_matches\\n[\s\S]+if !active \{\s+probe\.push_str\(&prebuilt_deployment_probe\(\)\?\);\s+\}[\s\S]+shell_escape\(&probe\)/u);
  assert.match(runtime, /shell_escape\(&fingerprint\)/u);
});
