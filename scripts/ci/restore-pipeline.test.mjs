import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import assert from 'node:assert/strict';
import test from 'node:test';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');
// Out-of-line #[cfg(test)] modules appear before production code. Only strip
// the inline test body, and include the production verification/stream modules.
const production = path => read(path).split(/\n#\[cfg\(test\)\]\s*\nmod tests\s*\{/u)[0];
const assembly = production('state-agent/crates/noland-restore/src/pipeline/assembly.rs');
const restore = [
  production('state-agent/crates/noland-restore/src/pipeline.rs'),
  production('state-agent/crates/noland-restore/src/pipeline/ranges.rs'),
  assembly,
  production('state-agent/crates/noland-restore/src/pipeline/verification.rs'),
].join('\n');
const journal = read('state-agent/crates/noland-restore/src/journal.rs');
const agent = read('state-agent/crates/noland-state-agent/src/restore.rs');
const rclone = production('state-agent/crates/noland-storage/src/rclone.rs');
const storage = `${rclone}\n${production('state-agent/crates/noland-storage/src/stream.rs')}`;
const pack = production('state-agent/crates/noland-pack/src/lib.rs');

test('Steam manifest repair uses the destination home before and after Steam initialization', { skip: process.platform === 'win32' }, () => {
  const source = read('src-tauri/src/services/shared_storage/shared_storage_manager.rs');
  const script = source.split('const STEAM_SYNC_MANIFEST_SCRIPT: &str = r#"')[1].split('"#;')[0];
  const dir = mkdtempSync(join(tmpdir(), 'steam-restore-'));
  try {
    const payload = join(dir, 'payload.b64');
    writeFileSync(payload, Buffer.from(JSON.stringify({ app_id: 553850, display_name: 'HELLDIVERS™ 2' })).toString('base64'));
    for (const initialized of [false, true]) {
      const home = join(dir, initialized ? 'desktop' : 'fresh');
      const library = join(home, initialized ? '.var/app/com.valvesoftware.Steam/data/Steam' : '.local/share/Steam', 'steamapps');
      if (initialized) mkdirSync(join(library, 'common', 'HELLDIVERS 2'), { recursive: true });
      const run = () => execFileSync('python3', ['-I', '-B', '-', payload], { input: script, env: { ...process.env, HOME: home } });
      run();
      const manifest = join(library, 'appmanifest_553850.acf');
      assert.match(readFileSync(manifest, 'utf8'), /"appid"\s+"553850"/);
      writeFileSync(manifest, 'existing Steam metadata');
      run();
      assert.equal(readFileSync(manifest, 'utf8'), 'existing Steam metadata');
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('production agent uses one bounded restore pipeline, not tier-wide barriers', () => {
  assert.match(agent, /restore_pipelined\(/);
  assert.doesNotMatch(agent, /download_and_verify_to\(|\.publish_to\(/);
  assert.match(agent, /sample\.completed_entries/);
  assert.match(agent, /sample\.published_bytes/);
});

test('authenticated records go directly to destination partials without a decrypted CAS', () => {
  assert.match(restore, /ranges::fetch\(/);
  assert.match(restore, /download_stream_observed/);
  assert.match(assembly, /place\(file, handle, placement\.offset, payload, &self\.retention\)/);
  assert.match(assembly, /let bytes = input\.bytes\(\);/);
  assert.match(assembly, /offset: placement\.offset,/);
  assert.match(assembly, /write_at\(&handle, bytes, offset\)\?;\s*file\.last_write = Some\(written_identity\(&handle\)\?\)/);
  assert.match(assembly, /file\.write_all_at\(bytes, offset\)/);
  assert.match(restore, /O_NOFOLLOW/);
  assert.doesNotMatch(restore, /materialized\/\.chunks|extract_missing\(/);
  assert.match(pack, /\.decrypt_in_place\(&nonce, entry\.chunk_hash\.as_bytes\(\), stored\)\?/u);
  assert.match(pack, /\.decode_payload\(entry, &mut self\.record\)\?;\s*consume\(entry, plain\)\?/u);
  assert.match(pack, /consume\(entry, &plain\)/);
});

test('journaling is checksummed, incremental, and durable before filesystem mutations', () => {
  assert.match(journal, /file\.sync_all\(\)/);
  assert.match(journal, /checksum mismatch/);
  assert.match(restore, /journal::append/);
  assert.match(restore, /PUBLICATION_BATCH/);
  assert.match(restore, /output\.sync_all\(\)/);
});

test('streaming network reads are ordered, bounded, and cancellable', () => {
  assert.match(storage, /"cat"\.into\(\),\s*"--files-from-raw"\.into\(\),\s*"-"\.into\(\),\s*"--no-traverse"\.into\(\)/);
  assert.match(rclone, /download_stream_args\(self\.root_remote\(\)\)/);
  assert.match(rclone, /send_exact_read_key\(stdin, key\)/);
  assert.match(storage, /consumer\.restart\(\)/);
  assert.match(storage, /consumer\.write\(/);
  assert.match(rclone, /stream::read_attempt\(/);
  assert.match(storage, /kill_on_drop\(true\)/);
  assert.match(restore, /limit == 0 \|\| budget == 0 \|\| max_weight > budget/);
  assert.match(restore, /select\(budget - used\)/);
  assert.match(restore, /size > max_weight \|\| size > budget - used/);
  assert.match(restore, /scheduler\.next\(\)\.map\(\|job\| \(job, pack_weight\)\)/);
  // Removing the completed future must preserve the polling order of its peers.
  assert.match(restore, /let \(size, _\) = active\.remove\(index\);\s*used -= size;/);
  assert.doesNotMatch(restore, /active\.swap_remove\(/);
});

test('all clients show published bytes even outside an isolated transfer phase', () => {
  const handoff = read('src-tauri/src/services/shared_storage/agent_handoff.rs');
  const store = read('src/store/appStore.ts');
  assert.match(handoff, /get\("published_bytes"\)/);
  assert.match(handoff, /get\("pipeline"\)/);
  assert.match(store, /event\.kind === "restore"/);
  assert.match(store, /\[event\.message, units, bytes,/);
});
