import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { gunzipSync } from 'node:zlib';
import { prepareDockerBundleResources, verifyPackagedDockerResources } from './docker-bundle-resources.mjs';

const layout = 'streaming-images/vast-docker/bundled';
const files = ['noland-sunshine-x11-fixed.deb', 'noland-docker-relay-diagnostics', 'proot', 'noland-runtime', 'proot-audit'];
const options = { build: true, required: true, appleSilicon: true };
const appleTarget = 'aarch64-apple-darwin';
const checksum = data => createHash('sha256').update(data).digest('hex');

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'noland-docker-resources-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const source = join(root, layout);
  for (const arch of ['x86_64', 'aarch64']) {
    const directory = join(source, `linux-${arch}`);
    mkdirSync(directory, { recursive: true });
    const sums = files.map(file => {
      const bytes = Buffer.from(`${arch}/${file}: fixture bytes`);
      writeFileSync(join(directory, file), bytes);
      return `${checksum(bytes)}  ${file}`;
    });
    writeFileSync(join(directory, 'SHA256SUMS'), sums.join('\n') + '\n');
  }
  const apple = join(source, 'macos-aarch64');
  mkdirSync(apple);
  writeFileSync(join(apple, 'noland-docker-relay'), Buffer.from('cffaedfe0c000001', 'hex'));
  return { root, source };
}

test('release staging pins the original bytes and preserves them through opaque packaging', t => {
  const { root, source } = fixture(t);
  const pins = prepareDockerBundleResources(root, options);
  for (const arch of ['x86_64', 'aarch64']) {
    for (const file of files) {
      const path = join(source, `linux-${arch}`, file);
      const decoded = gunzipSync(readFileSync(`${path}.gz`));
      assert.deepEqual(decoded, readFileSync(path));
      assert.ok(pins[`NOLAND_DOCKER_${arch.toUpperCase()}_CHECKSUMS`].split(';').includes(`${checksum(decoded)}  ${file}`));
    }
  }
  const macRelay = gunzipSync(readFileSync(join(source, 'macos-aarch64', 'noland-docker-relay.gz')));
  assert.equal(pins.NOLAND_DOCKER_MACOS_AARCH64_RELAY_SHA256, checksum(macRelay));
});

test('packaged verification requires both Linux architectures at their installed paths and the native Mac relay', t => {
  const { root, source } = fixture(t);
  const resourceDir = join(root, 'installed resources');
  const installed = join(resourceDir, '_up_', layout);
  prepareDockerBundleResources(root, options);
  mkdirSync(installed, { recursive: true });
  for (const [platform, names] of [['linux-x86_64', files], ['linux-aarch64', files], ['macos-aarch64', ['noland-docker-relay']]]) {
    mkdirSync(join(installed, platform));
    for (const file of names) cpSync(join(source, platform, `${file}.gz`), join(installed, platform, `${file}.gz`));
  }
  verifyPackagedDockerResources(root, resourceDir, appleTarget, 'installer');

  const armRelay = join(installed, 'linux-aarch64', 'noland-docker-relay-diagnostics.gz');
  cpSync(join(source, 'linux-x86_64', 'noland-docker-relay-diagnostics.gz'), armRelay);
  assert.throws(() => verifyPackagedDockerResources(root, resourceDir, appleTarget, 'installer'),
    /differs from the build: linux-aarch64\/noland-docker-relay-diagnostics/u);
  rmSync(armRelay);
  assert.throws(() => verifyPackagedDockerResources(root, resourceDir, appleTarget, 'installer'),
    /Missing packaged Docker resource linux-aarch64\/noland-docker-relay-diagnostics/u);
  cpSync(join(source, 'linux-aarch64', 'noland-docker-relay-diagnostics.gz'), armRelay);
  rmSync(join(installed, 'macos-aarch64', 'noland-docker-relay.gz'));
  assert.throws(() => verifyPackagedDockerResources(root, resourceDir, appleTarget, 'installer'),
    /Missing packaged Docker resource macos-aarch64\/noland-docker-relay/u);
  verifyPackagedDockerResources(root, resourceDir, 'x86_64-pc-windows-msvc', 'installer');
});

test('bad CI inputs cannot be embedded as official artifact pins', t => {
  const { root, source } = fixture(t);
  writeFileSync(join(source, 'macos-aarch64', 'noland-docker-relay'), 'not a Mach-O executable');
  assert.throws(() => prepareDockerBundleResources(root, options), /Expected a native Apple Silicon relay/u);
  writeFileSync(join(source, 'linux-aarch64', 'proot'), 'mismatched bytes');
  assert.throws(() => prepareDockerBundleResources(root, options), /Docker artifact checksum mismatch: linux-aarch64\/proot/u);
});
