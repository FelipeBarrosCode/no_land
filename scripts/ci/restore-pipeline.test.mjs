import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import test from 'node:test';

const read = (path) => readFileSync(new URL(`../../${path}`, import.meta.url), 'utf8');
// Out-of-line #[cfg(test)] modules appear before production code. Only strip
// the inline test body, and include the production verification/stream modules.
const production = path => read(path).split(/\n#\[cfg\(test\)\]\s*\nmod tests\s*\{/u)[0];
const restore = ['pipeline.rs', 'pipeline/verification.rs'].map(path =>
  production(`state-agent/crates/noland-restore/src/${path}`)).join('\n');
const journal = read('state-agent/crates/noland-restore/src/journal.rs');
const agent = read('state-agent/crates/noland-state-agent/src/restore.rs');
const rclone = production('state-agent/crates/noland-storage/src/rclone.rs');
const storage = `${rclone}\n${production('state-agent/crates/noland-storage/src/stream.rs')}`;
const pack = production('state-agent/crates/noland-pack/src/lib.rs');

test('production agent uses one bounded restore pipeline, not tier-wide barriers', () => {
  assert.match(agent, /restore_pipelined\(/);
  assert.doesNotMatch(agent, /download_and_verify_to\(|\.publish_to\(/);
  assert.match(agent, /sample\.completed_entries/);
  assert.match(agent, /sample\.published_bytes/);
});

test('authenticated records go directly to destination partials without a decrypted CAS', () => {
  assert.match(restore, /download_stream_observed/);
  assert.match(restore, /SeekFrom::Start\(placement\.offset\)/);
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
  assert.match(restore, /active\.swap_remove/);
});

test('all clients show published bytes even outside an isolated transfer phase', () => {
  const handoff = read('src-tauri/src/services/shared_storage/agent_handoff.rs');
  const store = read('src/store/appStore.ts');
  assert.match(handoff, /get\("published_bytes"\)/);
  assert.match(handoff, /get\("pipeline"\)/);
  assert.match(store, /event\.kind === "restore"/);
  assert.match(store, /\[event\.message, units, bytes,/);
});
