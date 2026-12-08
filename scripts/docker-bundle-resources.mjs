import { createHash } from 'node:crypto';
import { existsSync, lstatSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { gzipSync } from 'node:zlib';

export const dockerResourceGlob = '../streaming-images/vast-docker/bundled/*/*.gz';
const sourcePath = 'streaming-images/vast-docker/bundled';
const linuxFiles = ['noland-sunshine-x11-fixed.deb', 'noland-docker-relay-diagnostics', 'proot', 'noland-runtime', 'proot-audit'];
const macRelay = 'noland-docker-relay';
const checksum = (bytes) => createHash('sha256').update(bytes).digest('hex');

export function prepareDockerBundleResources(root, { build, required, appleSilicon }) {
  const pins = {};
  for (const arch of ['x86_64', 'aarch64']) {
    const directory = join(root, sourcePath, `linux-${arch}`);
    const manifest = join(directory, 'SHA256SUMS');
    if (!required && !existsSync(manifest)) continue;

    const lines = readFileSync(manifest, 'utf8').trim().split(/\r?\n/u);
    const expected = new Map(lines.map((line) => {
      const match = /^([a-f0-9]{64})  ([a-zA-Z0-9_.-]+)$/u.exec(line);
      if (!match) throw new Error(`Invalid Docker artifact checksum: ${manifest}`);
      return [match[2], match[1]];
    }));
    if (lines.length !== linuxFiles.length || !linuxFiles.every(file => expected.has(file))) {
      throw new Error(`Incomplete Docker artifact manifest: ${manifest}`);
    }

    for (const file of linuxFiles) {
      const bytes = readFileSync(join(directory, file));
      if (!bytes.length || checksum(bytes) !== expected.get(file)) {
        throw new Error(`Docker artifact checksum mismatch: linux-${arch}/${file}`);
      }
      // linuxdeploy scans raw ELF resources and may rewrite them. Transport
      // opaque bytes so packaging can't change the pin or import another ABI.
      if (build) writeFileSync(join(directory, `${file}.gz`), gzipSync(bytes));
    }
    pins[`NOLAND_DOCKER_${arch.toUpperCase()}_CHECKSUMS`] = lines.join(';');
  }
  if (build && appleSilicon) {
    const directory = join(root, sourcePath, 'macos-aarch64');
    const path = join(directory, macRelay);
    if (required || existsSync(path)) {
      const bytes = readFileSync(path);
      if (bytes.length < 8 || bytes.readUInt32LE(0) !== 0xfeedfacf || bytes.readUInt32LE(4) !== 0x0100000c) {
        throw new Error(`Expected a native Apple Silicon relay: ${path}`);
      }
      writeFileSync(`${path}.gz`, gzipSync(bytes));
      pins.NOLAND_DOCKER_MACOS_AARCH64_RELAY_SHA256 = checksum(bytes);
    }
  }
  return pins;
}

export function verifyPackagedDockerResources(root, resourceDir, target, label) {
  const groups = [['linux-x86_64', linuxFiles], ['linux-aarch64', linuxFiles]];
  if (target === 'aarch64-apple-darwin') groups.push(['macos-aarch64', [macRelay]]);
  for (const [platform, files] of groups) {
    for (const file of files) {
      const path = join(resourceDir, '_up_', sourcePath, platform, `${file}.gz`);
      if (!existsSync(path) || !lstatSync(path).isFile()) {
        throw new Error(`Missing packaged Docker resource ${platform}/${file} in ${label}: ${path}`);
      }
      const expected = readFileSync(join(root, sourcePath, platform, `${file}.gz`));
      if (!expected.equals(readFileSync(path))) {
        throw new Error(`Packaged Docker resource differs from the build: ${platform}/${file} in ${label}`);
      }
    }
  }
}
