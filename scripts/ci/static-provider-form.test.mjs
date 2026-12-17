import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { test } from 'node:test';
import vm from 'node:vm';
import ts from 'typescript';

const require = createRequire(import.meta.url);
const source = readFileSync(new URL('../../src/features/shared-storage/SharedStorageSettingsV2.tsx', import.meta.url), 'utf8');
const code = ts.transpileModule(source.replaceAll('import.meta.env.DEV', 'true').replaceAll('import.meta.env.NOLAND_FASTSTORE_ENABLED', 'true'), { compilerOptions: {
  module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.ReactJSX,
} }).outputText;

function harness(provider, { profile, approved = false, check = async () => null, saveSucceeds = true } = {}) {
  let cursor;
  let activeProfile = profile;
  const slots = [];
  const effects = [];
  const callbacks = [];
  const timers = new Map();
  let timerId = 0;
  const calls = [];
  const tests = [];
  const checks = [];
  const noop = () => {};
  const hooks = {
    useState(initial) {
      const index = cursor++;
      if (!(index in slots)) slots[index] = initial;
      return [slots[index], (next) => { slots[index] = typeof next === 'function' ? next(slots[index]) : next; }];
    },
    useRef(initial) { return hooks.useState({ current: initial })[0]; },
    useEffect(callback, deps) {
      const index = cursor++;
      const prev = effects[index];
      if (!prev || deps.some((dep, i) => !Object.is(dep, prev.deps[i]))) {
        callbacks.push(() => {
          prev?.cleanup?.();
          effects[index] = { deps, cleanup: callback() };
        });
      }
    },
  };
  const mocks = {
    './QuickSaveAccountCard': { QuickSaveAccountCard: 'QuickSaveAccountCard' },
    './ConnectionTransfer': { ConnectionTransfer: 'ConnectionTransfer' },
    react: hooks,
    '@tauri-apps/plugin-dialog': { ask: async () => approved },
    '../../lib/i18n': { translate: (value) => value, translateSource: (value) => value },
    '../../lib/backend': { checkSharedStorageBucketAccess: (id) => { checks.push(id); return check(id); } },
    '../../store/appStore': { useAppStore: (select) => select({ error: null, clearError: noop }) },
    '../../components/ui/Button': { Button: 'Button' },
    '../../components/ui/Card': { Card: 'Card' },
    '../../components/ui/InputField': { InputField: 'InputField' },
    '../../components/ui/Dropdown': { Dropdown: 'Dropdown', DropdownOption: 'DropdownOption' },
    '../../components/ui/AIPromptHelper': { AIPromptHelper: 'AIPromptHelper' },
  };
  const exports = {};
  vm.runInNewContext(code, {
    exports, require: (id) => mocks[id] ?? require(id),
    setTimeout: (callback) => { timers.set(++timerId, callback); return timerId; },
    clearTimeout: (id) => { timers.delete(id); },
  });
  function render() {
    cursor = 0;
    const tree = exports.SharedStorageSettingsV2({
      busy: false, providers: provider ? [provider] : [], profiles: activeProfile ? [activeProfile] : [], testResult: null, oauthSessionId: null,
      onLoadProviders: noop,
      onLoadProfiles: noop,
      onConnectProvider: async (...args) => { calls.push(args); return saveSucceeds; },
      onTestConnection: async (...args) => tests.push(args),
    });
    const nodes = [];
    function visit(node) {
      if (Array.isArray(node)) node.forEach(visit);
      else if (node?.props) { nodes.push(node); visit(node.props.children); }
    }
    visit(tree);
    callbacks.splice(0).forEach((callback) => callback());
    return nodes;
  }
  const button = (nodes, type, key) => nodes.find((node) => node.type === type && node.props.children?.includes?.(key));
  if (provider && !profile) {
    const picker = render().find((node) => node.type === 'Button' && node.props.onClick);
    picker.props.onClick();
    render().find((node) => node.type === 'Dropdown' && node.props['aria-label'] === 'Storage provider')
      .props.onValueChange(provider.provider);
  }
  return {
    calls, tests, checks, render,
    action: (label) => button(render(), 'Button', label),
    connect: () => button(render(), 'Button', provider.label),
    fields: (label) => render().filter((node) => node.type === 'InputField' && node.props.label === label),
    status: () => render().find((node) => node.props.role === 'status')?.props.children,
    setProfile: (next) => { activeProfile = next; },
    async runTimers() {
      const pending = Array.from(timers.values());
      timers.clear();
      pending.forEach((callback) => callback());
      await Promise.resolve();
    },
  };
}

test('FastStore uses the Add provider flow and never the static credential form', () => {
  const form = harness({ provider: 'fast_store', label: 'FastStore', isOauth: false, fields: [] });
  const nodes = form.render();
  const account = nodes.find(node => node.type === 'QuickSaveAccountCard');
  assert.ok(account);
  assert.equal(nodes.some(node => node.type === 'InputField'), false);
  account.props.onConnected();
  assert.equal(form.render().some(node => node.type === 'QuickSaveAccountCard'), false);
  assert.equal(form.calls.length, 0);
});

test('FastStore account form is absent until selected from Add provider', () => {
  const form = harness(null);
  assert.equal(form.render().some(node => node.type === 'QuickSaveAccountCard'), false);
  assert.ok(form.action('Add provider'));
});

for (const [provider, key, label] of [
  ['backblaze_b2', 'bucket', 'Bucket'], ['amazon_s3', 'bucket', 'Bucket'],
  ['cloudflare_r2', 'bucket', 'Bucket'], ['wasabi', 'bucket', 'Bucket'],
  ['generic_s3', 'bucket', 'Bucket'], ['google_cloud_storage', 'bucket', 'Bucket'],
  ['digital_ocean_spaces', 'space_name', 'Space Name'], ['azure_blob', 'container', 'Container'],
]) {
  test(`${provider} renders one required destination and sends it and the optional prefix`, async () => {
    const form = harness({ provider, label: provider, isOauth: false, fields: [
      { key, label, required: true, fieldType: 'text' },
      { key: 'prefix', label: 'Prefix', required: false, fieldType: 'text' },
      { key: 'region', label: 'Region', required: true, fieldType: { options: [{ value: 'first', label: 'First' }] } },
    ] });
    assert.equal(form.fields(label).length, 1);
    if (key !== 'bucket') assert.equal(form.fields('Bucket').length, 0);
    assert.equal(form.fields('Prefix').length, 1);
    assert.equal(form.connect().props.disabled, true);
    await form.connect().props.onClick();
    assert.equal(form.calls.length, 0);
    form.fields(label)[0].props.onChange({ currentTarget: { value: '  sample-bucket  ' } });
    form.fields('Prefix')[0].props.onChange({ currentTarget: { value: '  sample/prefix  ' } });
    assert.equal(form.connect().props.disabled, false);
    await form.connect().props.onClick();
    const [[selected, fields, bucket, prefix]] = form.calls;
    assert.equal(selected, provider);
    assert.equal(fields[key], 'sample-bucket');
    assert.equal(fields.region, 'first');
    assert.equal(bucket, 'sample-bucket');
    assert.equal(fields.prefix, 'sample/prefix');
    assert.equal(prefix, 'sample/prefix');
  });
}

test('new and legacy profiles request creation only after native confirmation', async () => {
  const profile = { id: 'profile-a', displayName: 'Test', providerLabel: 'B2', active: true };
  const label = 'Create or verify storage destination';
  for (const ready of [false, undefined]) {
    for (const approved of [false, true]) {
      const form = harness(null, { profile: { ...profile, destinationReady: ready }, approved });
      await form.action(label).props.onClick();
      await Promise.resolve();
      assert.deepEqual(form.tests, approved ? [['profile-a', true]] : []);
    }
  }
  for (const approved of [false, true]) {
    const ready = harness(null, { profile: { ...profile, destinationReady: true }, approved });
    await ready.action('Verify backup access again').props.onClick();
    assert.deepEqual(ready.tests, approved ? [['profile-a', false]] : []);
  }
});

test('typing validates required fields and destination syntax without probing unsaved credentials', async () => {
  const form = harness({ provider: 'backblaze_b2', label: 'B2', isOauth: false, fields: [
    { key: 'key_id', label: 'Key ID', required: true, fieldType: 'text' },
    { key: 'application_key', label: 'Application Key', required: true, fieldType: 'password' },
    { key: 'bucket', label: 'Bucket', required: true, fieldType: 'text' },
    { key: 'prefix', label: 'Prefix', required: false, fieldType: 'text' },
  ] });
  const set = (label, value) => form.fields(label)[0].props.onChange({ currentTarget: { value } });
  set('Bucket', 'valid-bucket');
  assert.equal(form.connect().props.disabled, true);
  set('Key ID', 'fixture-key');
  set('Application Key', 'fixture-secret');
  set('Bucket', 'valid-bucket/prefix');
  assert.equal(form.connect().props.disabled, true);
  assert.ok(form.fields('Bucket')[0].props.error);
  set('Bucket', 'b2-reserved');
  assert.equal(form.connect().props.disabled, true);
  assert.match(form.fields('Bucket')[0].props.error, /Backblaze bucket name/);
  set('Bucket', 'Valid.Bucket');
  set('Prefix', 'repo/../other');
  assert.equal(form.connect().props.disabled, true);
  assert.ok(form.fields('Prefix')[0].props.error);
  set('Prefix', 'repo/');
  assert.equal(form.connect().props.disabled, false);
  await form.runTimers();
  assert.deepEqual(form.checks, []);
  assert.deepEqual(form.calls, []);
  await form.connect().props.onClick();
  const saved = { id: 'saved', provider: 'backblaze_b2', bucket: 'valid-bucket', prefix: 'repo/', destinationReady: false };
  form.setProfile(saved);
  assert.match(form.status(), /Checking list access/);
  await form.runTimers();
  assert.match(form.status(), /List access confirmed.*does not verify backup access/);
  assert.ok(form.action('Create or verify storage destination'));
  assert.equal(saved.destinationReady, false);
  assert.deepEqual(form.checks, ['saved']);
  assert.deepEqual(form.tests, []);
});

test('profile changes discard earlier results and do not rerun checks on routine renders', async () => {
  const a = { id: 'profile-a', provider: 'backblaze_b2', bucket: 'first-bucket' };
  let resolveFirst;
  const form = harness(null, { profile: a, check: (id) => id === a.id
    ? new Promise((resolve) => { resolveFirst = resolve; })
    : Promise.resolve('Access was denied.') });
  assert.match(form.status(), /Checking list access/);
  await form.runTimers();
  form.setProfile({ ...a, id: 'profile-b', bucket: 'next-bucket' });
  assert.match(form.status(), /Checking list access/);
  await form.runTimers();
  assert.equal(form.status(), 'Access was denied.');
  resolveFirst(null);
  await Promise.resolve();
  assert.equal(form.status(), 'Access was denied.');
  await form.runTimers();
  assert.deepEqual(form.checks, ['profile-a', 'profile-b']);
  assert.deepEqual(form.tests, []);
});

test('an older native binary cannot fall back to the write-capable check', async () => {
  const profile = { id: 'profile', provider: 'backblaze_b2', bucket: 'sample-bucket' };
  const form = harness(null, { profile, check: async () => { throw new Error('command not found'); } });
  form.status();
  await form.runTimers();
  assert.match(form.status(), /unavailable in this app session/);
  assert.deepEqual(form.tests, []);
});

test('SFTP renders its remote path without an unrelated bucket or prefix', async () => {
  const form = harness({ provider: 'sftp', label: 'SFTP', isOauth: false, fields: [
    { key: 'remote_path', label: 'Remote Path', required: true, fieldType: 'text' },
  ] });
  assert.equal(form.fields('Bucket').length, 0);
  assert.equal(form.fields('Prefix').length, 0);
  form.fields('Remote Path')[0].props.onChange({ currentTarget: { value: '/sample' } });
  await form.connect().props.onClick();
  const [[, fields, bucket, prefix]] = form.calls;
  assert.equal(fields.remote_path, '/sample');
  assert.equal(bucket, null);
  assert.equal(prefix, null);
});
