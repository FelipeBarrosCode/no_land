import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';
import test from 'node:test';
import ts from 'typescript';

const read = file => readFileSync(new URL(`../${file}`, import.meta.url), 'utf8');
const english = JSON.parse(read('src/locales/en-US.json'));
const plain = value => JSON.parse(JSON.stringify(value));

function jsx(type, props = {}, key) {
  return { type, props: props ?? {}, key };
}

function createModuleLoader({ appState, invoke, now, document, window }) {
  let currentFiber = null;
  let hookIndex = 0;
  const fibers = new Map();
  const moduleCache = new Map();
  const pendingEffects = [];
  const jsxRuntime = { jsx, jsxs: jsx, Fragment: Symbol.for('fragment') };

  const translate = (key, values = {}) =>
    (english[key] ?? key).replace(/\{(\w+)\}/g, (_, name) => String(values[name] ?? `{${name}}`));
  const i18n = {
    LOCALE_OPTIONS: [{ value: 'system', label: 'System' }],
    translate,
    translateOptional: () => null,
    translateSource: value => value,
    getActiveLocale: () => 'en-US',
    useLocalization: () => ({ preference: 'system', setLocale() {}, t: translate }),
  };

  const react = {
    useState(initial) {
      const fiber = currentFiber;
      const index = hookIndex++;
      if (!fiber.hooks[index] || fiber.hooks[index].kind !== 'state') {
        fiber.hooks[index] = {
          kind: 'state',
          value: typeof initial === 'function' ? initial() : initial,
        };
      }
      return [
        fiber.hooks[index].value,
        next => {
          const current = fiber.hooks[index].value;
          fiber.hooks[index].value = typeof next === 'function' ? next(current) : next;
        },
      ];
    },
    useEffect(effect, dependencies) {
      const fiber = currentFiber;
      const index = hookIndex++;
      const previous = fiber.hooks[index];
      const same = previous?.kind === 'effect'
        && dependencies?.length === previous.dependencies?.length
        && dependencies.every((value, position) => Object.is(value, previous.dependencies[position]));
      fiber.hooks[index] = {
        kind: 'effect',
        dependencies: dependencies ? [...dependencies] : undefined,
      };
      if (!same) pendingEffects.push({ fiber, index, effect });
    },
  };

  const renderer = {
    unmounted: false,
    render(element) {
      assert.equal(this.unmounted, false, 'cannot render an unmounted fixture');
      const output = resolve(element, 'root');
      flushEffects();
      return output;
    },
    unmount() {
      if (this.unmounted) return;
      for (const fiber of fibers.values()) {
        for (const cleanup of fiber.cleanups.values()) cleanup?.();
        fiber.cleanups.clear();
      }
      this.unmounted = true;
    },
    stateSnapshot() {
      const root = fibers.get('root');
      return plain(root?.hooks
        .filter(hook => hook?.kind === 'state')
        .map(hook => hook.value) ?? []);
    },
  };

  function flushEffects() {
    const effects = pendingEffects.splice(0);
    for (const { fiber, index, effect } of effects) {
      fiber.cleanups.get(index)?.();
      const cleanup = effect();
      if (typeof cleanup === 'function') fiber.cleanups.set(index, cleanup);
      else fiber.cleanups.delete(index);
    }
  }

  function resolve(node, id) {
    if (node == null || typeof node === 'boolean') return null;
    if (Array.isArray(node)) return node.map((child, index) => resolve(child, `${id}.${index}`));
    if (typeof node !== 'object' || !('type' in node)) return node;
    if (typeof node.type === 'function') {
      let fiber = fibers.get(id);
      if (!fiber) {
        fiber = { hooks: [], cleanups: new Map() };
        fibers.set(id, fiber);
      }
      const priorFiber = currentFiber;
      const priorHookIndex = hookIndex;
      currentFiber = fiber;
      hookIndex = 0;
      let output;
      try {
        output = node.type(node.props ?? {});
      } finally {
        currentFiber = priorFiber;
        hookIndex = priorHookIndex;
      }
      return resolve(output, `${id}.render`);
    }
    const props = node.props ?? {};
    return {
      type: node.type,
      props: { ...props, children: resolve(props.children, `${id}.children`) },
    };
  }

  function nullComponent() {
    return null;
  }

  function resolveImport(specifier, fromFile) {
    if (specifier === 'react') return react;
    if (specifier === 'react/jsx-runtime') return jsxRuntime;
    if (specifier === 'react-router-dom') {
      return {
        Link: ({ children, ...props }) => jsx('a', { ...props, children }),
        useSearchParams: () => [new URLSearchParams()],
      };
    }
    if (specifier === '@tauri-apps/api/core') return { invoke };
    if (specifier === '@tauri-apps/api/event') {
      return { listen: async () => () => undefined };
    }
    if (specifier === '@tauri-apps/plugin-opener') return { openUrl: async () => undefined };
    if (specifier.startsWith('@tauri-apps/')) {
      return { openUrl: async () => undefined, sendNotification: async () => undefined };
    }
    if (specifier.endsWith('/i18n') || specifier === './i18n') return i18n;
    if (specifier.endsWith('/Button')) {
      return {
        Button: ({ loading = false, disabled = false, ...props }) =>
          jsx('button', { ...props, disabled: disabled || loading }),
      };
    }
    if (specifier.endsWith('/Card')) return { Card: props => jsx('section', props) };
    if (specifier.endsWith('/Dropdown')) {
      return {
        Dropdown: props => jsx('select', props),
        DropdownOption: props => jsx('option', props),
      };
    }
    if (specifier.endsWith('/InputField')) {
      return {
        InputField: ({ label, error, ...props }) => jsx('input', { ...props, label, error }),
      };
    }
    if (specifier.endsWith('/AIPromptHelper')
      || specifier.endsWith('/ArcadeSoundToggle')
      || specifier.endsWith('/VastReferralDisclosure')
      || specifier.endsWith('/SharedStorageSettingsV2')
      || specifier.endsWith('/AutoShutdownSettings')
      || specifier.endsWith('/NotificationSettings')
      || specifier.endsWith('/McpSettings')
      || specifier.endsWith('/CustomSetup')
      || specifier.endsWith('/RemoteDesktopPasswordSettings')
      || specifier.endsWith('/DockerSunshineSettings')
      || specifier.endsWith('/BudgetSettings')) {
      const name = specifier.split('/').at(-1);
      return { [name]: nullComponent };
    }
    if (specifier.endsWith('/appPrompts')) return { APP_PROMPTS: { settingsPage: '' } };
    if (specifier.endsWith('/constants')) {
      return {
        VAST_API_KEY_URL: 'https://example.invalid/key',
        VAST_BILLING_URL: 'https://example.invalid/billing',
        VAST_LOGIN_URL: 'https://example.invalid/login',
      };
    }

    const candidate = path.resolve(path.dirname(fromFile), specifier);
    const filename = [candidate, `${candidate}.tsx`, `${candidate}.ts`, `${candidate}.json`]
      .find(file => {
        try {
          return readFileSync(file, 'utf8') != null;
        } catch {
          return false;
        }
      });
    if (!filename) return {};
    if (filename.endsWith('.json')) return JSON.parse(readFileSync(filename, 'utf8'));
    return loadModule(filename);
  }

  function loadModule(filename) {
    const absolute = path.resolve(filename);
    if (moduleCache.has(absolute)) return moduleCache.get(absolute).exports;
    const module = { exports: {} };
    moduleCache.set(absolute, module);
    const code = ts.transpileModule(readFileSync(absolute, 'utf8'), {
      fileName: absolute,
      compilerOptions: {
        module: ts.ModuleKind.CommonJS,
        target: ts.ScriptTarget.ES2022,
        jsx: ts.JsxEmit.ReactJSX,
      },
    }).outputText;
    runInNewContext(code, {
      module,
      exports: module.exports,
      require: specifier => resolveImport(specifier, absolute),
      console,
      document,
      window,
      performance: { now },
      URLSearchParams,
      crypto: { randomUUID: () => 'fixture-request-id' },
      appState,
    }, { filename: absolute });
    return module.exports;
  }

  return { loadModule, renderer };
}

function networkState(preference) {
  return {
    preference,
    activeTransport: preference === 'cloudflare_turn' ? 'cloudflare_turn' : 'direct',
    fallbackReason: null,
    direct: { availability: 'ready' },
    cloudflareTurn: { enabled: true },
    lastEvaluation: null,
    lastTransition: null,
    connectionProfile: null,
  };
}

function server(instanceId, executionBackend) {
  return {
    instanceId,
    executionBackend,
    network: networkState(executionBackend === 'docker' ? 'auto' : 'direct'),
    dockerConnectionPreference: 'auto',
  };
}

function relayDiagnostics({
  running = true,
  sampleAge = 0,
  issue = null,
  state = 'active',
} = {}) {
  return {
    generation: 'synthetic-relay-generation',
    running,
    sample_age_ms: sampleAge,
    issue,
    snapshot: {
      version: 1,
      sequence: 10,
      elapsed_ms: 1000,
      state,
      failure: null,
      route: 'direct',
      rtt_us: 12000,
      sampled_rtt_change_us: 0,
      max_datagram_bytes: 1400,
      max_media_payload_bytes: 1300,
      required_datagram_bytes: 1200,
      gamestream_packet_ceiling: 1200,
      quic_path_udp_payload_mtu: 1400,
      quic_path_sent_packets: 20,
      quic_path_lost_packets: 1,
      quic_path_lost_bytes: 1200,
      quic_path_congestion_events: 0,
      quic_path_sent_pmtud_probes: 0,
      quic_path_lost_pmtud_probes: 0,
      media: {
        local_udp_received: 10,
        quic_datagrams_queued: 10,
        quic_datagrams_received: 10,
        local_udp_sent: 10,
        oversize_drops: 0,
        invalid_media_drops: 0,
        unowned_peer_drops: 0,
        no_local_peer_drops: 0,
        local_send_timeout_drops: 0,
        local_send_error_drops: 0,
        local_receive_refused: 0,
        quic_too_large_drops: 0,
        quic_send_errors: 0,
        send_queue_pressure_events: 0,
      },
    },
  };
}

function statusResponse(instanceId, overrides = {}) {
  const backend = instanceId === 81 ? 'docker' : 'kvm';
  const preference = overrides.preference
    ?? (backend === 'docker' ? overrides.dockerPreference ?? 'auto' : 'direct');
  const network = {
    ...networkState(preference),
    ...(overrides.network ?? {}),
  };
  return {
    instanceId,
    network,
    manualTurnSwitchingEnabled: true,
    automaticSelectionEnabled: true,
    dockerPreference: backend === 'docker' ? preference : null,
    dockerRelay: backend === 'docker' ? relayDiagnostics() : null,
    ...overrides,
    network,
  };
}

function appStateFor(servers) {
  return {
    feedbackProgram: {},
    version: 1,
    onboardingCompleted: true,
    hasCompletedGuidedSetup: true,
    credentials: {
      appUsername: 'synthetic-player',
      appPassword: 'synthetic-password',
      vastApiKey: 'synthetic-vast-key',
      twitchClientId: '',
      twitchClientSecret: '',
    },
    ssh: {
      keyName: 'synthetic',
      privateKeyPath: '',
      publicKeyPath: '',
      uploadedToVast: false,
      sshUsername: 'synthetic-player',
      sshPassword: '',
    },
    location: {},
    serverPreferences: {
      minReliability: 0,
      storageGb: 50,
      templateHash: 'synthetic-template',
      dockerTemplateHash: '',
    },
    selectedOffer: null,
    instance: {},
    wireguard: {},
    sunshine: {
      edidMode: 'auto_detect',
      edidRefreshRateHz: 60,
      edidSourceLabel: 'synthetic display',
    },
    moonlight: {},
    moonlightPreferences: {
      bitrate: 20000,
      fps: 60,
      refreshRateMode: 'auto',
      width: 1920,
      height: 1080,
      displayOutput: '',
      aspectRatio: '',
      hostaudio: 0,
      showperfoverlay: 0,
      keepawake: 0,
      framepacing: 0,
      vsync: 0,
      hdr: 0,
      videocfg: 0,
      videodec: 0,
      yuv444: 0,
      gameopts: 0,
      gamepadmouse: 0,
      detectnetblocking: 0,
      showInputDebugHud: 0,
    },
    sharedStorage: {},
    sharedStorageProfiles: [],
    autoShutdown: {},
    cloudflareTurn: { enabled: true },
    provisionedServers: servers,
    postWireguardSetup: {},
    orchestrationState: 'idle',
    connectionProvider: 'vast',
    lastError: null,
  };
}

function createFixture({
  servers = [server(42, 'kvm'), server(43, 'kvm'), server(81, 'docker')],
  initialNow = 10_000,
  appStateResponse,
} = {}) {
  const appState = appStateFor(servers);
  const calls = [];
  const statusQueues = new Map();
  const preferenceResults = [];
  const repairResults = [];
  const intervals = new Map();
  const listeners = new Map();
  let now = initialNow;
  let nextIntervalId = 1;
  const document = {
    hidden: false,
    addEventListener(name, callback) {
      const values = listeners.get(name) ?? new Set();
      values.add(callback);
      listeners.set(name, values);
    },
    removeEventListener(name, callback) {
      listeners.get(name)?.delete(callback);
    },
  };
  const window = {
    setInterval(callback, delay) {
      const id = nextIntervalId++;
      intervals.set(id, { callback, delay });
      return id;
    },
    clearInterval(id) {
      intervals.delete(id);
    },
    open() {},
  };
  const invoke = (command, args) => {
    calls.push({ command, args });
    if (command === 'get_app_state') {
      return Promise.resolve(
        typeof appStateResponse === 'function'
          ? appStateResponse(appState)
          : appStateResponse ?? appState,
      );
    }
    if (command === 'moonlight_get_decoder_selection_support') {
      return Promise.resolve({ decoderSelectionSupported: true });
    }
    if (command === 'get_instance_connection_status') {
      const queue = statusQueues.get(args.instanceId);
      return queue?.length ? queue.shift() : Promise.resolve(statusResponse(args.instanceId));
    }
    if (command === 'set_instance_connection_preference') {
      const reply = preferenceResults.length
        ? preferenceResults.shift()
        : statusResponse(args.payload.instanceId, {
          preference: args.payload.preference,
          dockerPreference: args.payload.preference,
          network: { preference: args.payload.preference },
        });
      return reply;
    }
    if (command === 'repair_instance_connection') {
      return repairResults.length
        ? repairResults.shift()
        : Promise.resolve(statusResponse(args.instanceId));
    }
    return Promise.resolve(null);
  };
  const loader = createModuleLoader({
    appState,
    invoke,
    now: () => now,
    document,
    window,
  });
  const { SettingsScreen } = loader.loadModule(
    fileURLToPath(new URL('../src/features/settings/SettingsScreen.tsx', import.meta.url)),
  );
  const props = {
    appState,
    busy: false,
    storageProviders: [],
    sharedStorageProfiles: [],
    sharedStorageTestResult: null,
    onLoadStorageProviders: async () => undefined,
    onConnectStorageProvider: async () => true,
    onTestStorageConnection: async () => undefined,
    onLoadSharedStorageProfiles: async () => undefined,
    onSetActiveStorageProfile: async () => undefined,
    onDisconnectStorageProfile: async () => undefined,
    oauthSessionId: null,
    onBeginOauthFlow: async () => null,
    onCompleteOauthFlow: async () => undefined,
    onCancelOauthFlow: async () => undefined,
    onSaveApiKey: async () => undefined,
    onSavePlatformCredentials: async () => undefined,
    onSaveIgdbCredentials: async () => undefined,
    onSaveAutoShutdownSettings: async () => undefined,
    onSaveServerPreferences: async () => undefined,
    onSaveMoonlightPreferences: async () => undefined,
    onSaveSshCredentials: async () => undefined,
    cloudflareTurnSettings: {
      enabled: true,
      status: 'valid',
      keyIdHint: 'synthetic-key',
      tokenSet: true,
      credentialRef: 'synthetic-ref',
      lastValidatedAt: null,
      lastError: null,
    },
    cloudflareTurnTestResult: null,
    onLoadCloudflareTurnSettings: async () => undefined,
    onTestCloudflareTurnSettings: async () => null,
    onSaveCloudflareTurnSettings: async () => undefined,
    onClearCloudflareTurnSettings: async () => undefined,
    onRegenerateEdid: async () => undefined,
  };
  const screen = jsx(SettingsScreen, props);
  const render = () => loader.renderer.render(screen);

  return {
    appState,
    calls,
    document,
    intervals,
    listeners,
    renderer: loader.renderer,
    render,
    openConnection() {
      const tree = render();
      findButton(tree, 'Connection').props.onClick();
      return render();
    },
    queueStatus(instanceId, result) {
      const queue = statusQueues.get(instanceId) ?? [];
      queue.push(result);
      statusQueues.set(instanceId, queue);
    },
    queuePreferenceResult(result) {
      preferenceResults.push(result);
    },
    queueRepairResult(result) {
      repairResults.push(result);
    },
    tick() {
      for (const timer of [...intervals.values()]) timer.callback();
    },
    setNow(value) {
      now = value;
    },
    async settle() {
      for (let index = 0; index < 12; index++) await Promise.resolve();
    },
    statusCalls() {
      return calls.filter(call => call.command === 'get_instance_connection_status');
    },
    unmount() {
      loader.renderer.unmount();
    },
  };
}

function findAll(node, predicate, result = []) {
  if (Array.isArray(node)) {
    for (const child of node) findAll(child, predicate, result);
  } else if (node && typeof node === 'object') {
    if (predicate(node)) result.push(node);
    findAll(node.props?.children, predicate, result);
  }
  return result;
}

function text(node) {
  if (node == null || typeof node === 'boolean') return '';
  if (Array.isArray(node)) return node.map(text).join('');
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (typeof node === 'object' && 'type' in node) return text(node.props?.children);
  return '';
}

function findButton(tree, label) {
  const match = findAll(tree, node => node.type === 'button' && text(node) === label)[0];
  assert.ok(match, `expected rendered button "${label}"`);
  return match;
}

function kvmRoutes(tree) {
  return findAll(
    tree,
    node => node.type === 'select' && node.props['aria-label'] === 'Per-instance transport',
  );
}

function dockerRoute(tree, instanceId = 81) {
  const label = `Streaming route for Docker rental ${instanceId}`;
  const match = findAll(
    tree,
    node => node.type === 'select' && node.props['aria-label'] === label,
  )[0];
  assert.ok(match, `expected rendered selector "${label}"`);
  return match;
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, resolve, reject };
}

test('FE-S03-F001-T001 loads matching rentals and limits status refreshes', async t => {
  await t.test('V01 loads every visible rental; V04/V05 skip in-flight and hidden polling; V06 polls Docker only', async () => {
    const fixture = createFixture();
    let tree = fixture.openConnection();
    await fixture.settle();
    tree = fixture.render();

    assert.deepEqual(
      fixture.statusCalls().map(call => call.args.instanceId),
      [42, 43, 81],
      'first load requests KVM and Docker rental IDs',
    );
    assert.deepEqual(kvmRoutes(tree).map(route => route.props.value), ['direct', 'direct']);
    assert.equal(dockerRoute(tree).props.value, 'auto');
    assert.deepEqual(
      [...fixture.intervals.values()].map(timer => timer.delay),
      [3000],
      'Docker inventory starts the expected three-second refresh',
    );

    const pendingPoll = deferred();
    fixture.queueStatus(81, pendingPoll.promise);
    fixture.setNow(13_000);
    fixture.tick();
    assert.equal(fixture.statusCalls().length, 4);
    assert.equal(fixture.statusCalls()[3].args.instanceId, 81);

    fixture.setNow(13_500);
    fixture.tick();
    fixture.document.hidden = true;
    fixture.setNow(14_000);
    fixture.tick();
    fixture.document.hidden = false;
    assert.equal(
      fixture.statusCalls().length,
      4,
      'V04 overlapping request and V05 hidden document issue no additional IPC',
    );

    pendingPoll.resolve(statusResponse(81));
    await fixture.settle();
    tree = fixture.render();
    fixture.setNow(16_500);
    fixture.tick();
    await fixture.settle();
    tree = fixture.render();
    assert.equal(fixture.statusCalls().length, 5);
    assert.equal(fixture.statusCalls()[4].args.instanceId, 81, 'V06 polls Docker only');
    assert.deepEqual(kvmRoutes(tree).map(route => route.props.value), ['direct', 'direct']);

    const pendingUnmount = deferred();
    fixture.queueStatus(81, pendingUnmount.promise);
    fixture.setNow(19_500);
    fixture.tick();
    assert.equal(fixture.statusCalls().length, 6);
    await fixture.settle();
    tree = fixture.render();
    const beforeUnmount = fixture.renderer.stateSnapshot();
    assert.equal(fixture.intervals.size, 1);
    assert.equal(fixture.listeners.get('visibilitychange')?.size, 1);

    fixture.unmount();
    assert.equal(fixture.intervals.size, 0, 'unmount clears the polling timer');
    assert.equal(fixture.listeners.get('visibilitychange')?.size, 0, 'unmount removes visibility listener');
    pendingUnmount.resolve(statusResponse(81, { preference: 'direct', dockerPreference: 'direct' }));
    await fixture.settle();
    assert.deepEqual(
      fixture.renderer.stateSnapshot(),
      beforeUnmount,
      'late status completion after unmount does not publish state',
    );
  });

  await t.test('V02 mismatched IDs become unavailable without discarding matching neighbors', async () => {
    const fixture = createFixture({
      servers: [server(42, 'kvm'), server(43, 'kvm')],
    });
    fixture.queueStatus(43, Promise.resolve(statusResponse(999)));
    let tree = fixture.openConnection();
    await fixture.settle();
    tree = fixture.render();

    assert.deepEqual(
      fixture.statusCalls().map(call => call.args.instanceId),
      [42, 43],
    );
    const routes = kvmRoutes(tree);
    assert.equal(routes.length, 2);
    assert.equal(routes[0].props.disabled, false, 'matching rental 42 remains available');
    assert.equal(routes[1].props.disabled, true, 'mismatched rental 43 is unavailable');
    fixture.unmount();
  });

  await t.test('V03 rejected refresh removes only the failed Docker status and marks it unavailable', async () => {
    const fixture = createFixture({ servers: [server(42, 'kvm'), server(81, 'docker')] });
    let tree = fixture.openConnection();
    await fixture.settle();
    tree = fixture.render();
    assert.equal(dockerRoute(tree).props.disabled, false, 'Docker status is initially available');

    fixture.queueStatus(81, Promise.reject('synthetic relay status failure'));
    fixture.tick();
    await fixture.settle();
    tree = fixture.render();
    assert.equal(dockerRoute(tree).props.disabled, true);
    assert.match(text(tree), /Unable to read relay status\. Retrying automatically\./);
    assert.equal(kvmRoutes(tree)[0].props.disabled, false, 'successful KVM neighbor is retained');
    fixture.unmount();
  });
});

test('FE-S03-F001-T002 route preferences and repair wait for IPC results', async () => {
  const fixture = createFixture({ servers: [server(42, 'kvm'), server(81, 'docker')] });
  let tree = fixture.openConnection();
  await fixture.settle();
  tree = fixture.render();
  const preferenceCalls = [];

  const kvm = kvmRoutes(tree)[0];
  const autoResponse = deferred();
  fixture.queuePreferenceResult(autoResponse.promise);
  kvm.props.onValueChange('auto');
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'direct', 'V01 is not optimistic');
  assert.equal(kvmRoutes(tree)[0].props.disabled, true, 'V01 marks the request busy');
  autoResponse.resolve(statusResponse(42, { preference: 'auto', network: { preference: 'auto' } }));
  await fixture.settle();
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'auto');
  preferenceCalls.push({ instanceId: 42, preference: 'auto' });

  const dockerReject = deferred();
  fixture.queuePreferenceResult(dockerReject.promise);
  dockerRoute(tree).props.onValueChange('direct');
  tree = fixture.render();
  assert.equal(dockerRoute(tree).props.value, 'auto', 'V02 keeps the prior Docker choice while pending');
  assert.equal(dockerRoute(tree).props.disabled, true);
  dockerReject.reject('synthetic preference rejection');
  await fixture.settle();
  tree = fixture.render();
  assert.equal(dockerRoute(tree).props.value, 'auto', 'V02 preserves the old preference on rejection');
  assert.equal(dockerRoute(tree).props.disabled, false, 'V02 clears the switching marker');
  assert.match(text(tree), /synthetic preference rejection/);
  preferenceCalls.push({ instanceId: 81, preference: 'direct' });

  const turnResponse = deferred();
  fixture.queuePreferenceResult(turnResponse.promise);
  kvmRoutes(tree)[0].props.onValueChange('cloudflare_turn');
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'auto', 'V03 is not optimistic');
  turnResponse.resolve(statusResponse(42, {
    preference: 'cloudflare_turn',
    network: { preference: 'cloudflare_turn' },
  }));
  await fixture.settle();
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'cloudflare_turn', 'V03 stores the returned status');
  preferenceCalls.push({ instanceId: 42, preference: 'cloudflare_turn' });

  const repairSuccess = deferred();
  fixture.queueRepairResult(repairSuccess.promise);
  findButton(tree, 'Repair connection').props.onClick();
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'cloudflare_turn', 'V04 keeps the old status while pending');
  assert.equal(kvmRoutes(tree)[0].props.disabled, true);
  repairSuccess.resolve(statusResponse(42, {
    preference: 'direct',
    network: { preference: 'direct' },
  }));
  await fixture.settle();
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'direct', 'V04 stores the repair response');

  const repairReject = deferred();
  fixture.queueRepairResult(repairReject.promise);
  findButton(tree, 'Repair connection').props.onClick();
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'direct', 'V05 retains prior status while pending');
  repairReject.reject('synthetic repair rejection');
  await fixture.settle();
  tree = fixture.render();
  assert.equal(kvmRoutes(tree)[0].props.value, 'direct', 'V05 preserves status after rejection');
  assert.equal(kvmRoutes(tree)[0].props.disabled, false, 'V05 clears the switching marker');
  assert.match(text(tree), /synthetic repair rejection/);

  const actualPreferenceCalls = fixture.calls
    .filter(call => call.command === 'set_instance_connection_preference')
    .map(call => plain(call.args));
  assert.deepEqual(actualPreferenceCalls, preferenceCalls.map(({ instanceId, preference }) => ({
    payload: { instanceId, preference },
  })), 'preference IPC uses only the exact nested payload');
  assert.deepEqual(
    fixture.calls.filter(call => call.command === 'repair_instance_connection').map(call => plain(call.args)),
    [{ instanceId: 42 }, { instanceId: 42 }],
    'repair IPC uses only instanceId',
  );
  fixture.unmount();
});

test('FE-S03-F001-T003 marks Docker samples live only while every freshness predicate holds', async () => {
  const rows = [
    ['V01-live-under-five-seconds', relayDiagnostics({ sampleAge: 4_999 }), 'Live'],
    ['V02-exactly-five-seconds', relayDiagnostics({ sampleAge: 5_000 }), 'Stale'],
    ['V03-supervisor-stopped', relayDiagnostics({ running: false }), 'Not live'],
    ['V04-non-active-snapshot', relayDiagnostics({ state: 'starting' }), 'Not live'],
    ['V05-issue-bearing-snapshot', relayDiagnostics({ issue: 'helper_exited' }), 'Not live'],
  ];

  for (const [caseId, diagnostics, expectedState] of rows) {
    const fixture = createFixture({
      servers: [server(81, 'docker')],
      initialNow: 50_000,
    });
    fixture.queueStatus(81, Promise.resolve(statusResponse(81, { dockerRelay: diagnostics })));
    fixture.openConnection();
    await fixture.settle();
    const tree = fixture.render();
    const rendered = text(tree);
    assert.match(rendered, new RegExp(`· ${expectedState}`), caseId);
    if (expectedState === 'Live') {
      assert.doesNotMatch(rendered, /Last reported values below are not live measurements\./, caseId);
    } else {
      assert.match(rendered, /Last reported values below are not live measurements\./, caseId);
    }
    assert.match(rendered, /Outbound QUIC packets declared lost/, caseId);
    assert.match(rendered, /QUIC loss is outbound only/, caseId);
    assert.doesNotMatch(rendered, /Inbound video loss:/i, caseId);
    fixture.unmount();
  }
});
