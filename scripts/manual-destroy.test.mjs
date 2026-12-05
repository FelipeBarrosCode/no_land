import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import test from 'node:test';

const read = (file) => readFileSync(new URL(`../${file}`, import.meta.url), 'utf8');
const lifecycle = read('src-tauri/src/services/instance_lifecycle.rs');
const destroyStart = lifecycle.indexOf('pub(crate) async fn destroy_instance(');
const backupStart = lifecycle.indexOf('async fn maybe_run_backup_first(', destroyStart);
const destroy = lifecycle.slice(destroyStart, backupStart);
const pause = lifecycle.slice(lifecycle.indexOf('pub async fn pause_instance('), destroyStart);

test('manual destruction defaults to skipping backup while retaining the guarded optional backup route', () => {
  assert.ok(destroyStart > 0 && backupStart > destroyStart);
  assert.match(destroy, /vast\.destroy_instance\(instance_id\)\.await\?/);
  assert.match(destroy, /if !action\.skip_backup \{\s*Self::maybe_run_backup_first\(context, instance_id\)\.await\?;/);
  assert.doesNotMatch(destroy, /SharedStorageManager::|start_agent_(?:backup|seal)\(|seal_before_stop\(/);
  assert.doesNotMatch(destroy, /shared_storage\.settings|shared_storage_profiles/);
  assert.match(destroy, /action: DestroyActionGuard/);
  assert.match(read('src-tauri/src/commands/mod.rs'), /skip_backup\.unwrap_or\(true\)/);
  assert.match(read('src/store/appStore.ts'), /destroyInstance: async \(instanceId, skipBackup = true\)/);
  assert.match(destroy, /api_key\.trim\(\)\.is_empty\(\)/);
  assert.match(destroy, /provisioned_servers\.retain\(\|record\| record\.instance_id != instance_id\)/);
  assert.match(destroy, /if state\.credentials\.vast_api_key\.trim\(\) != api_key\.trim\(\) \{ return; \}/);
  assert.match(destroy, /remove_local_wireguard_config/);
});

test('pause and automatic stop routes still wait for a successful seal before the provider pause', () => {
  const backup = pause.indexOf('Self::maybe_run_backup_first(context, instance_id).await?');
  const provider = pause.indexOf('vast.pause_instance(instance_id).await?');
  assert.ok(backup >= 0 && provider > backup);
  assert.match(lifecycle.slice(backupStart), /SharedStorageManager::seal_before_stop\(context, &remote, instance_id, &target_user\)\.await\?/);
});

test('manual destroy confirmation warns about no backup without replacing active progress', () => {
  const component = (() => {
    try { return read('src/features/feedback/DestroyFeedbackConfirmation.tsx'); }
    catch { return read('src/features/feedback/DestroyInstanceConfirmation.tsx'); }
  })();
  assert.match(component, /translate\("instance\.destroy\.noBackup"\)/);
  assert.doesNotMatch(component, /translate\("(?:feedback\.destroy\.description|feedback\.2ade73bb98ac1b84|feedback\.4e7ebcf61c4fd052|feedback\.a12a8072e8160996)"\)/);
  const store = read('src/store/appStore.ts');
  const action = store.slice(store.indexOf('destroyInstance: async'), store.indexOf('loadMicConfig: async', store.indexOf('destroyInstance: async')));
  assert.match(action, /destroyingInstanceId: instanceId/);
  assert.doesNotMatch(action, /blockingAction:|backgroundStorageAction:/);
  assert.doesNotMatch(action, /generated\.9bb868b4f3f40791/);
  for (const file of readdirSync(new URL('../src/locales/', import.meta.url)).filter((file) => file.endsWith('.json'))) {
    const locale = JSON.parse(read(`src/locales/${file}`));
    assert.ok(locale['instance.destroy.noBackup']?.length > 30, `${file}: missing data-loss warning`);
  }
  assert.match(JSON.parse(read('src/locales/en-US.json'))['instance.destroy.noBackup'], /without an automatic Cloud Storage backup.*even if Cloud Storage is enabled.*unsynced data will be lost/);
});
