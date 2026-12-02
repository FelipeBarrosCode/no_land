import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import vm from 'node:vm';
import ts from 'typescript';
import { Window as TauriWindow } from '@tauri-apps/api/window';

const require = createRequire(import.meta.url);
const read = (file) => readFileSync(new URL(`../${file}`, import.meta.url), 'utf8');
function compile(source, mocks = {}, globals = {}) {
  const exports = {};
  const code = ts.transpileModule(source, { compilerOptions: {
    module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.ReactJSX,
  } }).outputText;
  vm.runInNewContext(code, { exports, require: (name) => mocks[name] ?? require(name), ...globals });
  return exports;
}

test('shared dropdown keyboard navigation skips disabled options and Escape does not commit', () => {
  let active = null;
  const changes = [];
  const { Dropdown, DropdownOption } = compile(read('src/components/ui/Dropdown.tsx'), {
    clsx: { default: require('clsx') },
    react: {
      ...require('react'),
      useEffect() {}, useLayoutEffect() {}, useRef: (current) => ({ current }), useId: () => 'choices',
      useState: (initial) => initial === null ? [active, (next) => { active = next; }] : [initial, () => {}],
    },
  });
  const props = {
    value: 'one', onValueChange: (value) => changes.push(value),
    children: ['one', 'two', 'three'].map((value) => require('react').createElement(DropdownOption,
      { key: value, value, disabled: value === 'two' }, value)),
  };
  const trigger = () => Dropdown(props).props.children[0].props;
  const press = (key) => trigger().onKeyDown({ key, preventDefault() {}, stopPropagation() {} });
  press('Enter');
  assert.equal(trigger()['aria-expanded'], true);
  press('ArrowDown');
  assert.equal(trigger()['aria-activedescendant'], 'choices-2');
  press('Escape');
  assert.equal(trigger()['aria-expanded'], false);
  assert.deepEqual(changes, []);
  press('End');
  press('Enter');
  assert.deepEqual(changes, ['three']);
});

test('busy provisioning offers destruction only for a native-confirmed rental ID', async () => {
  const calls = [];
  let consent = false;
  const { BlockingLoaderOverlay } = compile(read('src/components/ui/BlockingLoaderOverlay.tsx'), {
    react: {
      useState: (value) => [typeof value === 'function' ? value() : value, () => {}],
      useRef: (current) => ({ current }), useEffect: () => {},
    },
    '@tauri-apps/plugin-dialog': { ask: async (message) => { calls.push(message); return consent; } },
    clsx: { default: (...values) => values.filter(Boolean).join(' ') },
    './ModalFrame': { ModalFrame: 'ModalFrame' },
    '../../lib/i18n': { translate: (key, params) => `${key} ${params?.instanceId ?? ''}`, translateSource: (text) => text, useLocalization: () => ({ t: (key) => key }) },
    '../../lib/provisioningEstimates': { getProvisioningModalEstimate: () => null },
  });
  function button(instanceId) {
    const tree = BlockingLoaderOverlay({ action: { key: 'provisioning.flow', label: 'Working', startedAt: 0, mode: 'indeterminate', instanceId },
      onDestroyWithoutBackup: async (id) => { calls.push(id); } });
    function find(node) {
      if (Array.isArray(node)) return node.map(find).find(Boolean);
      if (node?.type === 'button' && node.props.children === 'Destroy without backup') return node;
      return node?.props ? find(node.props.children) : undefined;
    }
    return find(tree);
  }
  assert.equal(button(undefined), undefined);
  assert.equal(button(0), undefined);
  button(42).props.onClick();
  await new Promise(setImmediate);
  assert.deepEqual(calls.filter(Number.isInteger), []);
  assert.match(calls[0], /42/);
  consent = true;
  button(42).props.onClick();
  await new Promise(setImmediate);
  assert.deepEqual(calls.filter(Number.isInteger), [42]);
});

const storage = compile(read('src/lib/storageAllocation.ts'));
test('storage allocation uses the selected card capacity without rounding above it', () => {
  assert.equal(storage.storageAllocationLimit(80.9), 80);
  assert.equal(storage.storageAllocationLimit(20000), 10000);
  for (const value of [NaN, Infinity, -1]) assert.equal(storage.storageAllocationLimit(value), 0);
  for (const input of ['', ' ', 'NaN', 'Infinity', '-1', '0', '29', '80.5', '81']) {
    assert.equal(storage.isValidStorageAllocation(input, 80), false, input);
  }
  for (const input of ['30', '50', '80']) assert.equal(storage.isValidStorageAllocation(input, 80), true);
  assert.equal(storage.isValidStorageAllocation('30', 29), false);
});

test('Docker preview only requests a paid allocation after explicit confirmation, once', async () => {
  const calls = [];
  const hooks = [];
  const renderedRentals = [];
  const quotes = {
    quoteId: 'quote', templateHash: 'template', launchMode: 'jupyter', storageGb: 100,
    coverage: { partitions: [] }, offers: [{ hourlyMicrousd: 185_000, offer: { candidateKey: 'vast:docker:42:on-demand', gpuName: 'GPU 42' } }],
  };
  let cursor = 0;
  let resolveRental;
  function useState(initial) {
    const i = cursor++;
    if (!(i in hooks)) hooks[i] = initial;
    return [hooks[i], (next) => { hooks[i] = typeof next === 'function' ? next(hooks[i]) : next; }];
  }
  const { DockerOfferPreview } = compile(read('src/features/servers/DockerOfferPreview.tsx'), {
    react: { useState, useRef: (current) => useState({ current })[0], useEffect: (run) => {
      if (!hooks[cursor++]) { hooks[cursor - 1] = true; run(); }
    } },
    '../../components/ui/Button': { Button: 'button' }, '../../components/ui/Card': { Card: 'section' },
    '../../lib/i18n': { translate: (key) => key },
    '../../lib/tauri': { invokeSafe: (command, payload) => {
      calls.push({ command, payload });
      return command === 'search_docker_test_offers' ? Promise.resolve(quotes) : new Promise((resolve) => { resolveRental = resolve; });
    } },
  }, { window: { location: { protocol: 'http:', hostname: '127.0.0.1' }, setTimeout: (run) => run(), clearTimeout() {} } });
  const render = () => {
    cursor = 0;
    return DockerOfferPreview({ preferences: { dockerTemplateHash: 'template' }, busy: false,
      onRented: (id) => renderedRentals.push(id), onRefreshRentals: async () => {} });
  };
  function action(node, label) {
    if (Array.isArray(node)) return node.map((child) => action(child, label)).find(Boolean);
    if (node?.type === 'button' && node.props.children === label) return node.props.onClick;
    return node?.props && action(node.props.children, label);
  }
  render();
  await new Promise(setImmediate);
  action(render(), 'offers.docker.rent')();
  assert.equal(calls.length, 1);
  const confirm = action(render(), 'offers.docker.confirm');
  assert.equal(typeof confirm, 'function');
  confirm();
  confirm();
  assert.equal(calls.length, 2);
  assert.equal(calls[1].command, 'rent_docker_test_offer');
  assert.equal(calls[1].payload.quoteId, 'quote');
  assert.equal(calls[1].payload.candidateKey, 'vast:docker:42:on-demand');
  resolveRental('81');
  await new Promise(setImmediate);
  assert.deepEqual(renderedRentals, ['81']);
});

function terminalHarness(open) {
  const slots = [];
  let cursor = 0;
  let pending = [];
  const hooks = {
    useState(initial) {
      const index = cursor++;
      if (!(index in slots)) slots[index] = initial;
      return [slots[index], (next) => { slots[index] = typeof next === 'function' ? next(slots[index]) : next; }];
    },
    useRef(initial) { return hooks.useState({ current: initial })[0]; },
    useEffect(effect, dependencies) {
      const index = cursor++;
      const previous = slots[index];
      if (!previous || dependencies.some((value, i) => !Object.is(value, previous.dependencies[i]))) {
        pending.push(() => {
          previous?.cleanup?.();
          slots[index] = { dependencies, cleanup: effect() };
        });
      }
    },
  };
  const listeners = new Map();
  const closed = [];
  const output = [];
  let opens = 0;
  class Terminal {
    rows = 32; cols = 120;
    loadAddon() {} open() {} focus() {} dispose() {}
    onData() { return { dispose() {} }; }
    write(data) { output.push(data); }
    writeln(data) { output.push(data); }
  }
  const emit = (name, payload) => listeners.get(name)?.({ payload });
  const { InstanceTerminalModal } = compile(read('src/features/dashboard/InstanceTerminalModal.tsx'), {
    react: hooks,
    '@tauri-apps/api/event': { listen: async (name, callback) => {
      listeners.set(name, callback);
      return () => listeners.delete(name);
    } },
    '@xterm/xterm': { Terminal },
    '@xterm/addon-fit': { FitAddon: class { fit() {} } },
    '@xterm/xterm/css/xterm.css': {},
    '../../components/ui/Button': { Button: 'button' },
    '../../components/ui/ModalFrame': { ModalBody: 'div', ModalFrame: 'div' },
    '../../lib/i18n': { useLocalization: () => ({ t: (key) => key }), translate: (key) => key },
    '../../lib/backend': {
      openRemoteTerminal: async (id) => { opens++; return open ? open(id, emit) : { sessionId: 'session' }; },
      closeRemoteTerminal: async (id) => { closed.push(id); },
      resizeRemoteTerminal: async () => {}, writeRemoteTerminal: async () => {},
    },
  }, { ResizeObserver: class { observe() {} disconnect() {} } });
  let instance = { instanceId: 7, sshHost: 'host', sshPort: 22, label: 'Server' };
  function render() {
    cursor = 0;
    InstanceTerminalModal({ instance, onClose() {} });
    // Attach the terminal host ref before running effects, as React does.
    slots[0].current = {};
    for (const effect of pending.splice(0)) effect();
  }
  render();
  return {
    emit, closed, output, listeners,
    get opens() { return opens; },
    get status() { return slots[1]; },
    refresh(overrides = {}) { instance = { ...instance, ...overrides }; render(); },
    async flush() { for (let i = 0; i < 15; i++) await Promise.resolve(); },
    dispose() { for (const slot of slots) slot?.cleanup?.(); },
  };
}

test('instance polling does not reopen SSH, but an endpoint change does', async () => {
  const terminal = terminalHarness();
  await terminal.flush();
  terminal.emit('remote-terminal-output', { sessionId: 'session', data: 'ready' });
  assert.equal(terminal.status, 'connected');
  terminal.refresh({ label: 'Updated server label' });
  await terminal.flush();
  assert.equal(terminal.opens, 1);
  assert.deepEqual(terminal.closed, []);
  terminal.refresh({ sshPort: 2222 });
  await terminal.flush();
  assert.equal(terminal.opens, 2);
  assert.deepEqual(terminal.closed, ['session']);
  terminal.dispose();
});

test('early SSH output and failure are captured before the invoke response', async () => {
  const terminal = terminalHarness(async (_id, emit) => {
    emit('remote-terminal-output', { sessionId: 'session', data: 'Permission denied' });
    emit('remote-terminal-closed', { sessionId: 'session', exitCode: 255 });
    return { sessionId: 'session' };
  });
  await terminal.flush();
  assert.equal(terminal.status, 'error');
  assert.ok(terminal.output.includes('Permission denied'));
  terminal.refresh();
  await terminal.flush();
  assert.equal(terminal.opens, 1);
  assert.equal(terminal.status, 'error');
  terminal.dispose();
  assert.equal(terminal.listeners.size, 0);
});

test('closing while SSH is opening closes the late session and removes listeners', async () => {
  let resolve;
  const terminal = terminalHarness(() => new Promise((done) => { resolve = done; }));
  await terminal.flush();
  terminal.dispose();
  resolve({ sessionId: 'late-session' });
  await terminal.flush();
  assert.deepEqual(terminal.closed, ['late-session']);
  assert.equal(terminal.listeners.size, 0);
});

test('rental inventory maps every Vast row without a readiness filter', () => {
  const native = read('src-tauri/src/commands/mod.rs');
  const command = native.match(/pub async fn get_rented_instances\([\s\S]*?(?=\n#\[tauri::command\])/)[0];
  assert.match(command, /instances_source\s*\.into_iter\(\)\s*\.map\(\|instance\|/);
  assert.doesNotMatch(command, /\binstances\.(?:retain|remove|pop|truncate)\(/);
});

test('stopped and unqualified rentals keep safe management actions but cannot launch', () => {
  const { InstanceCardActions } = compile(read('src/features/shared-storage-manager/InstanceCardActions.tsx'), {
    react: { useState: (initial) => [initial, () => {}] },
    '../../lib/i18n': { useLocalization: () => ({ t: (key) => key }), translate: (key) => key },
    '../../components/ui/Button': { Button: 'button' },
    '../../components/ui/SpriteIcon': { SpriteIcon: 'icon' },
    '../../store/appStore': { useAppStore: (select) => select({ destroyingInstanceId: null }) },
    '../feedback/DestroyFeedbackConfirmation': { DestroyFeedbackConfirmation: 'confirm' },
  });
  for (const status of ['stopped', 'exited', 'running']) {
    const row = InstanceCardActions({ instance: { instanceId: 1, status } });
    const buttons = row.props.children.slice(0, 3).flatMap((group) => group.props.children);
    assert.equal(buttons.length, 7);
    for (const button of buttons.slice(0, -1)) {
      assert.equal(button.props.disabled, status !== 'running', status);
    }
    assert.equal(buttons.at(-1).props.disabled, false, 'Destroy remains available for the rental');
  }
  const docker = InstanceCardActions({ instance: { instanceId: 2, status: 'running', executionBackend: 'docker' } });
  const dockerActions = docker.props.children.slice(0, 3).flatMap((group) => group.props.children);
  assert.deepEqual(Array.from(dockerActions, (action) => action.props.disabled), [true, true, false, false, true, true, false]);
});

const appSource = ts.createSourceFile('App.tsx', read('src/app/App.tsx'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);

test('dashboard entry and re-entry refresh rentals immediately in the background', async () => {
  const root = appSource.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === 'RootRoute');
  const effect = root.body.statements.find((node) => ts.isExpressionStatement(node)
    && ts.isCallExpression(node.expression) && node.expression.expression.getText(appSource) === 'useEffect'
    && node.getText(appSource).includes('loadRentedInstances({ background: true })'));
  const callback = effect.expression.arguments[0].getText(appSource);
  const calls = [];
  const timers = new Map();
  const listeners = new Map();
  let nextTimer = 0;
  const document = {
    visibilityState: 'visible',
    addEventListener: (event, listener) => listeners.set(event, listener),
    removeEventListener: (event) => listeners.delete(event),
  };
  const { register } = compile(`exports.register = ${callback};`, {}, {
    appState: { onboardingCompleted: true, credentials: { vastApiKey: 'fixture-key' } },
    loadRentedInstances: async (options) => { calls.push(options.background); },
    document,
    window: {
      setInterval: (handler, delay) => { assert.equal(delay, 60_000); timers.set(++nextTimer, handler); return nextTimer; },
      clearInterval: (id) => timers.delete(id),
      addEventListener: (event, listener) => listeners.set(event, listener),
      removeEventListener: (event) => listeners.delete(event),
    },
  });
  const leaveFirstVisit = register();
  assert.deepEqual(calls, [true], 'entry must not wait for a focus event or interval');
  leaveFirstVisit();
  assert.equal(timers.size, 0);
  assert.equal(listeners.size, 0);

  const leaveSecondVisit = register();
  assert.deepEqual(calls, [true, true], 'returning from another route also refreshes');
  await new Promise((resolve) => setImmediate(resolve));
  document.visibilityState = 'hidden';
  await listeners.get('focus')();
  assert.deepEqual(calls, [true, true], 'hidden dashboard does not refresh');
  document.visibilityState = 'visible';
  listeners.get('visibilitychange')();
  assert.deepEqual(calls, [true, true, true]);
  leaveSecondVisit();
  assert.equal(timers.size, 0);
  assert.equal(listeners.size, 0);
});

// Execute the actual close handlers without loading the entire app/native runtime.
const app = appSource.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === 'App');
const closeFunctions = app.body.statements.filter((node) => ts.isFunctionDeclaration(node)
  && ['requestQuit', 'quitWindow', 'cancelQuit', 'manageInstancesFromCloseGuard'].includes(node.name?.text)).map((node) => node.getText(appSource)).join('\n');

test('native close requests use one replayable UI dialog even with empty or unknown rentals', async () => {
  const effect = app.body.statements.find((node) => ts.isExpressionStatement(node)
    && ts.isCallExpression(node.expression) && node.expression.expression.getText(appSource) === 'useEffect'
    && node.getText(appSource).includes('"app:quit-requested"'));
  const callback = effect.expression.arguments[0].getText(appSource);
  const listeners = new Map();
  let opened = false; let removed = 0; let exits = 0; let pending = false;
  const { register } = compile(`${closeFunctions}\nexports.register = ${callback};`, {}, {
    windowLabelResolved: true, windowLabel: 'main', isRunningInTauri: () => true,
    getCurrentWindow: () => ({ listen: async (event, handler) => {
      listeners.set(event, handler); return () => { removed++; };
    } }),
    closeActionRunningRef: { current: false },
    setCloseGuardError() {}, setCloseGuardOpen: (value) => { opened = value; },
    setDeletingBeforeClose() {}, exitApp: async () => { exits++; },
    takeAppQuitRequest: async () => { const value = pending; pending = false; return value; },
  });
  const flush = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };
  const cleanup = register();
  await flush();
  assert.equal(opened, false);
  pending = true;
  listeners.get('app:quit-requested')();
  await flush();
  assert.equal(opened, true);
  listeners.get('app:quit-dismissed')();
  assert.equal(opened, false);
  listeners.get('app:quit-requested')();
  await flush();
  assert.equal(opened, false, 'already consumed requests cannot create a second dialog');
  pending = true;
  listeners.get('app:quit-requested')();
  await flush();
  assert.equal(opened, true);
  assert.equal(exits, 0, 'no empty-rentals shortcut can silently quit');
  cleanup();
  await flush();
  assert.equal(removed, 2);
});

test('native main-window close and global Quit are intercepted before React', () => {
  const native = read('src-tauri/src/main.rs');
  const coordinator = read('src-tauri/src/services/app_exit.rs');
  assert.match(native, /window\.label\(\) == "main"[\s\S]*?api\.prevent_close\(\);[\s\S]*?request_app_quit\(window\.app_handle\(\)\)/);
  assert.match(native, /RunEvent::ExitRequested[\s\S]*?api\.prevent_exit\(\);[\s\S]*?request_app_quit\(app\)/);
  assert.match(coordinator, /claim_fallback/);
  assert.match(coordinator, /app_quit_dialog_ready/);
  assert.doesNotMatch(closeFunctions, /destroyInstance|deleteAllAndQuit|rentedInstances\.length/);
});

test('real Tauri close listener can destroy only the authorized main window', async () => {
  const capability = JSON.parse(read('src-tauri/capabilities/main-close.json'));
  assert.deepEqual(capability.windows, ['main']);
  assert.ok(capability.permissions.includes('core:window:allow-destroy'));
  let callback; let destroyed = 0; let guard = false;
  const window = {
    listen: async (_event, listener) => { callback = listener; return () => {}; },
    destroy: async () => {
      assert.ok(capability.permissions.includes('core:window:allow-destroy'));
      destroyed++;
    },
  };
  // Execute the installed SDK wrapper, including its implicit destroy() call.
  await TauriWindow.prototype.onCloseRequested.call(window, (event) => {
    if (guard) event.preventDefault();
  });
  await callback({ event: 'tauri://close-requested', id: 1, payload: null });
  assert.equal(destroyed, 1);
  guard = true;
  await callback({ event: 'tauri://close-requested', id: 2, payload: null });
  assert.equal(destroyed, 1, 'pending confirmation must keep the window open');
});

test('loading screen still renders the quit confirmation', () => {
  const guard = app.body.statements.find((node) => ts.isVariableStatement(node)
    && node.declarationList.declarations.some((item) => item.name.getText(appSource) === 'closeGuard'));
  const loadingBranch = app.body.statements.find((node) => ts.isIfStatement(node)
    && node.expression.getText(appSource) === 'loading');
  const { render } = compile(`exports.render = () => { ${guard.getText(appSource)} ${loadingBranch.getText(appSource)} return closeGuard; };`, {}, {
    closeGuardOpen: true, loading: true, instancesStatus: 'loading', quitActiveJobs: 2, rentedInstances: [], deletingBeforeClose: false, closeGuardError: null,
    CloseWithInstancesModal: 'quit-dialog', BootScreen: 'boot-screen',
    setCloseGuardOpen() {}, quitWindow() {}, manageInstancesFromCloseGuard() {},
  });
  const children = render().props.children;
  assert.equal(children[0].type, 'boot-screen');
  assert.equal(children[1].type, 'quit-dialog');
  assert.equal(children[1].props.instancesLoading, true);
});

test('quit shows cleanup progress, rejects duplicate clicks, and stays open on partial deletion', async () => {
  let deleting = false; let opened = true; let error = null; let attempts = 0;
  const running = { current: false };
  let rejectCleanup;
  const handlers = compile(`${closeFunctions}\nexports.quit = quitWindow;`, {}, {
    closeActionRunningRef: running,
    exitApp: () => { attempts++; return new Promise((_, reject) => { rejectCleanup = reject; }); },
    setDeletingBeforeClose: (value) => { deleting = value; },
    setCloseGuardOpen: (value) => { opened = value; },
    setCloseGuardError: (value) => { error = value; },
  });
  const first = handlers.quit();
  assert.equal(deleting, true);
  assert.equal(opened, true);
  await handlers.quit();
  assert.equal(attempts, 1);
  rejectCleanup(new Error('Instance 42 remains on Vast.ai'));
  await first;
  assert.equal(deleting, false);
  assert.equal(opened, true);
  assert.equal(running.current, false);
  assert.match(error, /Instance 42 remains/);
});

test('both quit paths use one native batch with a post-delete inventory check', () => {
  const coordinator = read('src-tauri/src/services/app_exit.rs');
  assert.match(coordinator, /destroy_rentals_and_quit\(&handle, Some\(generation\)\)\.await/);
  assert.match(coordinator, /destroy_rentals_and_quit\(&app, None\)\.await/);
  assert.match(coordinator, /let rentals = list_for_quit\(&api\)\.await\?;[\s\S]*?for id in rentals[\s\S]*?reserve_destroy\(context\.inner\(\), id, true\)[\s\S]*?let remaining = list_for_quit\(&api\)\.await\?;[\s\S]*?if !remaining\.is_empty\(\)[\s\S]*?exit_state\.approve\(\)/);
});

test('Manage cloud PCs cancels the pending native quit and navigates without exiting', async () => {
  let opened = true; let cancelled = 0;
  const window = { location: { hash: '' } };
  const handlers = compile(`${closeFunctions}\nexports.manage = manageInstancesFromCloseGuard;`, {}, {
    window,
    cancelAppQuit: async () => { cancelled++; },
    setCloseGuardOpen: (value) => { opened = value; },
  });
  await handlers.manage();
  assert.equal(cancelled, 1);
  assert.equal(opened, false);
  assert.equal(window.location.hash, '#/');
});
