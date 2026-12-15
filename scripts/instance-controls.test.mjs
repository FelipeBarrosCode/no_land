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
  const code = ts.transpileModule(source.replaceAll('import.meta.env.DEV', 'Boolean(globalThis.__DEV__)').replaceAll('import.meta.env.NOLAND_FASTSTORE_ENABLED', 'Boolean(globalThis.__DEV__)'), { compilerOptions: {
    module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.ReactJSX,
  } }).outputText;
  vm.runInNewContext(code, { exports, require: (name) => mocks[name] ?? require(name), ...globals });
  return exports;
}

test('the Play picker restores cloud software on the first click and only launches a verified app', () => {
  const calls = [];
  const store = {
    libraryRestores: {},
    startLibraryRestore: (id, item) => { calls.push(['restore', id, item.appId]); },
  };
  const { LaunchLibraryModal } = compile(read('src/features/launch-library/LaunchLibraryModal.tsx'), {
    react: {
      useEffect() {},
      useMemo: (compute) => compute(),
      useState: (initial) => [initial === false ? true : initial, () => {}],
    },
    'react-router-dom': { useNavigate: () => () => {} },
    '../../components/ui/Button': { Button: 'Button' },
    '../../components/ui/ModalFrame': { ModalBody: 'ModalBody', ModalFrame: 'ModalFrame' },
    '../../lib/i18n': { translate: (key) => key, useLocalization: () => ({ t: (key) => key }) },
    '../../store/appStore': { useAppStore: (selector) => selector(store) },
    './LaunchLibraryCard': { LaunchPcCard: 'LaunchPcCard', SoftwareLaunchCard: 'SoftwareLaunchCard' },
  });
  const item = {
    appId: 'desktop:game', displayName: 'Cloud Game', artworkKey: 'game', aliases: [],
    inSharedStorage: true, launchable: false, restoreRequired: true, latestBundleId: 'bundle',
  };
  const render = (software) => LaunchLibraryModal({
    instanceId: 42, instanceLabel: 'Rental', profileId: 'cloud', launchPcAvailable: true,
    library: { instanceId: 42, launchPcAvailable: true, items: [software] },
    job: null, launchingAppId: null, artwork: {}, artworkLoading: {},
    onLaunchSoftware: (id, appId) => { calls.push(['launch', id, appId]); },
  });
  function find(node, type) {
    if (Array.isArray(node)) return node.map((child) => find(child, type)).find(Boolean);
    if (node?.type === type) return node.props;
    const children = node?.props?.children;
    return children == null ? undefined : find(children, type);
  }
  const cloudCard = find(render(item), 'SoftwareLaunchCard');
  assert.equal(cloudCard.canRestore, true);
  assert.equal(cloudCard.disabled, false);
  cloudCard.onLaunch();
  assert.deepEqual(calls, [['restore', 42, 'desktop:game']]);

  store.libraryRestores = {
    game: { instanceId: 42, appId: item.appId, profileId: 'cloud', bundleId: 'bundle', job: null },
  };
  assert.equal(find(render(item), 'SoftwareLaunchCard').disabled, true);
  assert.equal(find(render(item), 'LaunchPcCard').disabled, false);
  assert.equal(calls.length, 1);

  store.libraryRestores.game.job = { status: 'completed', finishedAt: 'now' };
  const installedCard = find(render({ ...item, launchable: true, restoreRequired: false }), 'SoftwareLaunchCard');
  assert.equal(installedCard.canRestore, false);
  installedCard.onLaunch();
  assert.deepEqual(calls, [['restore', 42, 'desktop:game'], ['launch', 42, 'desktop:game']]);
});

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
    '../../lib/storageDeletionProgress': compile(read('src/lib/storageDeletionProgress.ts'), {
      './i18n': { translate: (key) => key },
    }),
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
  assert.equal(storage.isValidStorageAllocation('31', 80, 32), false);
  assert.equal(storage.isValidStorageAllocation('32', 80, 32), true);

  // FE-S01-F001-T001 — retain the nearest inclusive bounds and degenerate intervals.
  for (const [id, input, max, min, expected] of [
    ['V01', '31', 80, 32, false],
    ['V02', '32', 80, 32, true],
    ['V03', '33', 80, 32, true],
    ['V04', '79', 80, 32, true],
    ['V05', '80', 80, 32, true],
    ['V06', '81', 80, 32, false],
    ['V07', '32', 32, 32, true],
    ['V08', '31', 31, 32, false],
    ['V09', '30', 29, 30, false],
  ]) {
    assert.equal(
      storage.isValidStorageAllocation(input, max, min),
      expected,
      `FE-S01-F001-T001-${id}: ${input} GB in [${min}, ${max}]`,
    );
  }

  // FE-S01-F001-T002 — finite flooring/clamping and non-finite fallback.
  for (const [id, input, expected] of [
    ['V01', -Infinity, 0],
    ['V02', -1, 0],
    ['V03', 0, 0],
    ['V04', 1, 1],
    ['V05', 80.9, 80],
    ['V06', 9999.9, 9999],
    ['V07', 10000, 10000],
    ['V08', 10000.1, 10000],
    ['V09', 20000, 10000],
    ['V10', NaN, 0],
    ['V11', Infinity, 0],
  ]) {
    assert.equal(
      storage.storageAllocationLimit(input),
      expected,
      `FE-S01-F001-T002-${id}: capacity ${input}`,
    );
  }
});

test('Docker and KVM share the card and confirmation but only submit to their own backend', async () => {
  const calls = [];
  const hooks = [];
  const renderedRentals = [];
  let openedProvisioning = false;
  const candidate = (executionBackend, id = 42) => ({ executionBackend, candidateKey: `vast:${executionBackend}:${id}:on-demand`,
    gpuName: `GPU ${id}`, hourlyPrice: 0.185, gpuRamMb: 8192, reliability: 0.98, availableStorageGb: 200 });
  const market = { marketId: 'market', storageGb: 100, minimumStorageGb: 32, totalOffers: 25, coverage: { partitions: [] },
    availableCountries: [{ code: 'BR', offerCount: 3 }, { code: 'US', offerCount: 0 }] };
  const quote = (storageGb) => ({ quoteId: `quote-${storageGb}`, storageGb, hourlyMicrousd: 185_000 + storageGb,
    templateHash: 'template', launchMode: 'jupyter' });
  const selectedCountries = [];
  let cursor = 0;
  let resolveRental;
  let enrollment = 'required';
  let dockerPage = 1;
  let searchingDocker = false;
  let provisioningAvailable = true;
  let pricedStorage = 100;
  let quoteRequest;
  let preferredCountry = 'GLOBAL';
  function useState(initial) {
    const i = cursor++;
    if (!(i in hooks)) hooks[i] = initial;
    return [hooks[i], (next) => { hooks[i] = typeof next === 'function' ? next(hooks[i]) : next; }];
  }
  const { ServerPickerModal } = compile(read('src/features/servers/ServerPickerModal.tsx'), {
    react: { useState, useRef: (current) => useState({ current })[0], useMemo: (run) => run(), useEffect(run, deps) {
      const i = cursor++;
      if (!hooks[i] || deps.some((value, j) => !Object.is(value, hooks[i].deps[j]))) {
        hooks[i]?.cleanup?.();
        hooks[i] = { deps, cleanup: run() };
      }
    } },
    '../../components/ui/Button': { Button: 'button' }, '../../components/ui/Card': { Card: 'article' },
    '../../components/ui/ModalFrame': { ModalFrame: 'div', ModalBody: 'div' },
    '../../components/ui/AIPromptHelper': { AIPromptHelper: 'span' },
    '../../components/ui/Dropdown': { Dropdown: 'dropdown', DropdownOption: 'country-option' },
    '../../prompts/appPrompts': { APP_PROMPTS: {} },
    '../../lib/i18n': { translate: (key) => key, translateSource: (text) => text },
    '../../lib/feedbackModel': { feedbackMachineId: () => null },
    '../../lib/storageAllocation': storage,
    '../feedback/MachineFeedback': { MachineFeedback: 'span' },
    '../feedback/MachineReviewsModal': { MachineReviewsModal: 'div' },
    '../feedback/FeedbackProgramModal': { FeedbackProgramModal: 'feedback-dialog' },
    '../feedback/feedbackStore': { useFeedbackStore: (select) => select({ status: { rentalEnrollment: enrollment } }) },
    '../feedback/useFeedbackSummaries': { useFeedbackSummaries: () => ({ summaries: {} }) },
    './useDockerTestOffers': {
      useDockerTestOffers: () => ({ available: true, loading: searchingDocker, page: dockerPage, setPage: (next) => { dockerPage = next; }, refresh() {},
        market: { ...market, provisioningAvailable, page: dockerPage, hasNextPage: dockerPage === 1,
          offers: [{ hourlyMicrousd: 185_000, offer: candidate('docker', 41 + dockerPage) }] } }),
      useDockerStorageQuote: (request) => {
        quoteRequest = request;
        const matched = request?.storageGb === pricedStorage;
        return { quote: matched ? quote(pricedStorage) : null, loading: !!request && !matched };
      },
    },
    '../../lib/tauri': { invokeSafe: (command, payload) => {
      if (command === 'list_market_country_codes') return Promise.resolve(['GB', 'IS', 'US']);
      calls.push({ command, payload });
      return new Promise((resolve) => { resolveRental = resolve; });
    } },
  }, { window: { addEventListener() {}, removeEventListener() {} } });
  const render = (searchingOffers = false) => {
    cursor = 0;
    return ServerPickerModal({ open: true, searchingOffers, offers: [candidate('kvm')],
      availableCountries: [{ code: 'IS', offerCount: 2 }, { code: 'US', offerCount: 0 }], offersPage: 1,
      serverPreferences: { dockerTemplateHash: 'template', storageGb: 100, geolocationCountryCode: preferredCountry }, busy: false,
      onManualLocationSave: async () => {}, onUpdateServerPreferences: async ({ geolocationCountryCode }) => { preferredCountry = geolocationCountryCode; selectedCountries.push(geolocationCountryCode); },
      onSearchOffers: async (page) => { assert.equal(page, 1); }, onSelectOffer: async (key, disk) => { calls.push({ key, disk }); },
      onDockerTestRent: (request) => {
        openedProvisioning = true;
        void request.then((id) => renderedRentals.push(id));
      } });
  };
  function find(node, predicate) {
    if (Array.isArray(node)) return node.map((child) => find(child, predicate)).find(Boolean);
    return predicate(node) ? node : node?.props && find(node.props.children, predicate);
  }
  const button = (tree, label) => find(tree, (node) => node?.type === 'button' && node.props.children === label).props;
  const badge = (tree, label) => find(tree, (node) => node?.type === 'article' &&
    find(node.props.children, (child) => child?.type === 'span' && child.props.children === label));
  const review = 'generated.8187bebd12c29bf6';
  const approve = 'offers.rental.confirm';
  const spinner = (tree) => find(tree, (node) => node?.type === 'span' &&
    (node.props.className ?? '').includes('motion-safe:animate-spin'));
  assert.ok(spinner(render(true)));
  assert.equal(spinner(render()), undefined);
  assert.ok(badge(render(), 'runtime.kvm'));
  await new Promise(setImmediate);
  const dropdown = (tree) => find(tree, (node) => node?.type === 'dropdown');
  assert.ok(find(dropdown(render()), (node) => node?.type === 'country-option' && node.props.value === 'IS'));
  assert.equal(find(dropdown(render()), (node) => node?.type === 'country-option' && node.props.value === 'US'), undefined);
  dropdown(render()).props.onValueChange('IS');
  await new Promise(setImmediate);
  assert.deepEqual(selectedCountries, ['IS']);
  button(render(), review).onClick();
  for (const status of ['required', 'pending', 'unavailable']) {
    enrollment = status;
    assert.equal(button(render(), approve).disabled, false, `KVM does not require feedback enrollment: ${status}`);
  }
  button(render(), approve).onClick();
  await new Promise(setImmediate);
  assert.deepEqual(calls, [{ key: 'vast:kvm:42:on-demand', disk: 100 }]);

  button(render(), 'runtime.docker').onClick();
  searchingDocker = true;
  assert.ok(spinner(render()));
  searchingDocker = false;
  assert.equal(spinner(render()), undefined);
  assert.ok(badge(render(), 'runtime.docker'));
  assert.ok(find(dropdown(render()), (node) => node?.type === 'country-option' && node.props.value === 'BR'));
  assert.equal(dropdown(render()).props.value, 'IS', 'keep the saved country selected even with no Docker offers there');
  dropdown(render()).props.onValueChange('GLOBAL');
  await new Promise(setImmediate);
  assert.deepEqual(selectedCountries, ['IS', 'GLOBAL']);
  assert.equal(dropdown(render()).props.value, 'GLOBAL');
  const next = 'generated.6ead5dfdc11ef7da';
  const previous = 'generated.8af9987aebfb5adf';
  assert.equal(button(render(), next).disabled, false);
  button(render(), next).onClick();
  assert.equal(dockerPage, 2);
  assert.equal(button(render(), next).disabled, true);
  assert.equal(button(render(), previous).disabled, false);
  button(render(), review).onClick();
  assert.equal(calls.length, 1);
  const volume = (tree) => find(tree, (node) => node?.type === 'input' && node.props['aria-describedby'] === 'storage-allocation-range').props;
  assert.equal(volume(render()).min, 32);
  assert.notEqual(volume(render()).readOnly, true);
  volume(render()).onChange({ target: { value: '31' } });
  assert.equal(button(render(), approve).disabled, true);
  assert.equal(quoteRequest, null);
  volume(render()).onChange({ target: { value: '150' } });
  assert.equal(button(render(), approve).disabled, true);
  assert.equal(quoteRequest.storageGb, 150);
  assert.equal(quoteRequest.candidateKey, 'vast:docker:43:on-demand');
  pricedStorage = 150;
  for (const status of ['required', 'pending', 'unavailable']) {
    enrollment = status;
    assert.equal(button(render(), approve).disabled, false, `Docker does not require feedback enrollment: ${status}`);
    assert.equal(find(render(), (node) => node?.type === 'button' && node.props.children === 'feedback.program.review'), undefined);
  }
  const confirm = button(render(), approve);
  assert.equal(confirm.disabled, false);
  confirm.onClick();
  confirm.onClick();
  assert.equal(calls.length, 2);
  assert.equal(calls[1].command, 'rent_docker_test_offer');
  assert.equal(calls[1].payload.quoteId, 'quote-150');
  assert.equal(calls[1].payload.candidateKey, 'vast:docker:43:on-demand');
  assert.equal(calls[1].payload.storageGb, undefined); // Native approval, not a client-supplied paid override.
  assert.equal(openedProvisioning, true, 'open provisioning before the paid request settles');
  assert.deepEqual(renderedRentals, []);
  resolveRental('81');
  await new Promise(setImmediate);
  assert.deepEqual(renderedRentals, ['81']);

  provisioningAvailable = false;
  openedProvisioning = false;
  pricedStorage = 100;
  button(render(), review).onClick();
  button(render(), approve).onClick();
  assert.equal(calls.at(-1).command, 'rent_docker_test_offer');
  assert.equal(openedProvisioning, false, 'packaged test rentals stay in the picker');
  resolveRental('82');
  await new Promise(setImmediate);
  assert.ok(find(render(), (node) => node?.props?.children === 'offers.docker.created'));
});

// FE-S01-F002-T001 — stale 150 GB quote cannot rent after the input changes to 151 GB.
test('FE-S01-F002-T001 blocks a stale Docker quote while the replacement quote is pending', async () => {
  const slots = [];
  let cursor = 0;
  let quoteResult = { quote: { quoteId: 'quote-150', storageGb: 150, hourlyMicrousd: 185_000,
    templateHash: 'template', launchMode: 'jupyter' }, loading: false };
  const quoteRequests = [];
  const rentCalls = [];
  const acceptedRentals = [];
  const offer = {
    executionBackend: 'docker',
    candidateKey: 'vast:docker:43:on-demand',
    gpuName: 'GPU 43',
    hourlyPrice: 0.185,
    gpuRamMb: 8192,
    reliability: 0.98,
    availableStorageGb: 200,
    hostLabel: 'Synthetic host',
    locationLabel: 'Synthetic location',
    gpuCount: 1,
    cpuName: 'Synthetic CPU',
    cpuCores: 8,
    internetDownMbps: 100,
    internetUpMbps: 50,
  };
  const market = {
    marketId: 'market',
    storageGb: 150,
    minimumStorageGb: 32,
    totalOffers: 1,
    coverage: { partitions: [] },
    offers: [{ offer, hourlyMicrousd: 185_000 }],
    page: 1,
    hasNextPage: false,
    availableCountries: [],
    provisioningAvailable: true,
  };
  function useState(initial) {
    const index = cursor++;
    if (!(index in slots)) slots[index] = typeof initial === 'function' ? initial() : initial;
    return [slots[index], (next) => {
      slots[index] = typeof next === 'function' ? next(slots[index]) : next;
    }];
  }
  function useRef(initial) {
    const index = cursor++;
    if (!(index in slots)) slots[index] = { current: initial };
    return slots[index];
  }
  const { ServerPickerModal } = compile(read('src/features/servers/ServerPickerModal.tsx'), {
    react: { useState, useRef, useMemo: (run) => run(), useEffect() {} },
    '../../components/ui/Button': { Button: 'button' },
    '../../components/ui/Card': { Card: 'article' },
    '../../components/ui/ModalFrame': { ModalFrame: 'div', ModalBody: 'div' },
    '../../components/ui/AIPromptHelper': { AIPromptHelper: 'span' },
    '../../components/ui/Dropdown': { Dropdown: 'dropdown', DropdownOption: 'country-option' },
    '../../prompts/appPrompts': { APP_PROMPTS: {} },
    '../../lib/i18n': { translate: (key) => key, translateSource: (text) => text },
    '../../lib/feedbackModel': { feedbackMachineId: () => null },
    '../../lib/storageAllocation': storage,
    '../feedback/MachineFeedback': { MachineFeedback: 'span' },
    '../feedback/MachineReviewsModal': { MachineReviewsModal: 'div' },
    '../feedback/FeedbackProgramModal': { FeedbackProgramModal: 'feedback-dialog' },
    '../feedback/feedbackStore': { useFeedbackStore: (select) => select({ retryReads() {} }) },
    '../feedback/useFeedbackSummaries': { useFeedbackSummaries: () => ({ summaries: {} }) },
    './useDockerTestOffers': {
      useDockerTestOffers: () => ({
        available: true,
        loading: false,
        page: 1,
        setPage() {},
        refresh() {},
        market,
      }),
      useDockerStorageQuote: (request) => {
        quoteRequests.push(request);
        return request?.storageGb === 150 ? {
          quote: { quoteId: 'quote-150', storageGb: 150, hourlyMicrousd: 185_000,
            templateHash: 'template', launchMode: 'jupyter' },
          loading: false,
        } : quoteResult;
      },
      dockerRentalError: () => 'synthetic error',
    },
    '../../lib/tauri': {
      invokeSafe: (command, payload) => {
        if (command === 'list_market_country_codes') return Promise.resolve([]);
        rentCalls.push({ command, payload });
        return Promise.resolve('rental-81');
      },
    },
  }, { window: { addEventListener() {}, removeEventListener() {} } });
  const render = () => {
    cursor = 0;
    return ServerPickerModal({
      open: true,
      onClose() {},
      offers: [],
      offersCoverage: null,
      selectedOfferKey: null,
      serverPreferences: { dockerTemplateHash: 'template', storageGb: 150, geolocationCountryCode: 'GLOBAL' },
      storageGb: 150,
      availableCountries: [],
      searchingOffers: false,
      offersPage: 1,
      offersHasNextPage: false,
      busy: false,
      onSearchOffers: async () => {},
      onNextPage: async () => {},
      onPreviousPage: async () => {},
      onManualLocationSave: async () => {},
      onSelectOffer: async () => {},
      onDockerTestRent: (request) => {
        void request.then((id) => acceptedRentals.push(id));
      },
      onUpdateServerPreferences: async () => {},
    });
  };
  function find(node, predicate) {
    if (Array.isArray(node)) return node.map((child) => find(child, predicate)).find(Boolean);
    return predicate(node) ? node : node?.props && find(node.props.children, predicate);
  }
  const button = (tree, label) => find(
    tree,
    (node) => node?.type === 'button' && node.props.children === label,
  ).props;
  const storageInput = (tree) => find(
    tree,
    (node) => node?.type === 'input' && node.props['aria-describedby'] === 'storage-allocation-range',
  ).props;

  button(render(), 'runtime.docker').onClick();
  button(render(), 'generated.8187bebd12c29bf6').onClick();
  const quote150Tree = render();
  const staleConfirm = button(quote150Tree, 'offers.rental.confirm');
  assert.equal(staleConfirm.disabled, false);
  assert.deepEqual(JSON.parse(JSON.stringify(quoteRequests.at(-1))), {
    marketId: 'market',
    candidateKey: offer.candidateKey,
    storageGb: 150,
  });

  storageInput(quote150Tree).onChange({ target: { value: '151' } });
  quoteResult = { quote: null, loading: true };
  const pending151Tree = render();
  const pendingConfirm = button(pending151Tree, 'offers.rental.confirm');
  assert.equal(pendingConfirm.disabled, true, 'the changed capacity waits for its replacement quote');
  assert.deepEqual(JSON.parse(JSON.stringify(quoteRequests.at(-1))), {
    marketId: 'market',
    candidateKey: offer.candidateKey,
    storageGb: 151,
  });

  staleConfirm.onClick();
  assert.deepEqual(rentCalls, [], 'the old handler must re-read the input ref before rent');

  quoteResult = {
    quote: { quoteId: 'quote-151', storageGb: 151, hourlyMicrousd: 186_000,
      templateHash: 'template', launchMode: 'jupyter' },
    loading: false,
  };
  const currentConfirm = button(render(), 'offers.rental.confirm');
  assert.equal(currentConfirm.disabled, false);
  currentConfirm.onClick();
  assert.equal(rentCalls.length, 1);
  assert.equal(rentCalls[0].command, 'rent_docker_test_offer');
  assert.deepEqual(JSON.parse(JSON.stringify(rentCalls[0].payload)), {
    quoteId: 'quote-151',
    candidateKey: offer.candidateKey,
  });
  await Promise.resolve();
  assert.deepEqual(acceptedRentals, ['rental-81']);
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
    '../../lib/i18n': { useLocalization: () => ({ t: (key) => key }), translate: (key) => key, translateSource: (text) => text },
    '../../components/ui/Button': { Button: 'button' },
    '../../components/ui/SpriteIcon': { SpriteIcon: 'icon' },
    '../../store/appStore': { useAppStore: (select) => select({ destroyingInstanceId: null }) },
    '../feedback/DestroyFeedbackConfirmation': { DestroyFeedbackConfirmation: 'confirm' },
  });
  for (const status of ['stopped', 'exited', 'running']) {
    const row = InstanceCardActions({ instance: { instanceId: 1, status, executionBackend: 'kvm' } });
    const buttons = row.props.children.filter((group) => group?.type === 'div').flatMap((group) => group.props.children);
    assert.equal(buttons.length, 7);
    for (const button of buttons.slice(0, -1)) {
      assert.equal(button.props.disabled, status !== 'running', status);
    }
    assert.equal(buttons.at(-1).props.disabled, false, 'Destroy remains available for the rental');
  }
  const resumed = [];
  const synced = [];
  const docker = InstanceCardActions({ instance: { instanceId: 2, status: 'running', executionBackend: 'docker' },
    onProvisioning: (id) => resumed.push(id), onSyncStorage: (id) => synced.push(id) });
  const dockerActions = docker.props.children.filter((group) => group?.type === 'div').flatMap((group) => group.props.children);
  assert.deepEqual(Array.from(dockerActions, (action) => !!action.props.disabled), [false, true, false, false, false, false, false]);
  dockerActions[0].props.onClick();
  dockerActions[3].props.onClick();
  assert.deepEqual(resumed, [2]);
  assert.deepEqual(synced, [2]);
});

test('Docker startup waits for the owned container and provider SSH metadata', () => {
  const { dockerStartupState } = compile(read('src/features/provisioning/DockerProvisioningStatus.tsx'), {
    '../../components/ui/Card': {}, '../../lib/backend': {}, '../../lib/i18n': {}, '../../lib/tauri': {}, './dockerProvisioning': {},
    '../../components/ui/Button': {}, '../../components/ui/BlockingLoaderOverlay': {},
    '../../components/ui/ModalFrame': {}, '../../store/appStore': {},
  });
  const rental = { executionBackend: 'docker', status: 'running', sshHost: 'provider-host', sshPort: 2222 };
  assert.equal(dockerStartupState(undefined), 'waiting');
  assert.equal(dockerStartupState({ ...rental, status: 'loading' }), 'waiting');
  assert.equal(dockerStartupState({ ...rental, sshPort: 0 }), 'waiting');
  assert.equal(dockerStartupState({ ...rental, executionBackend: null }), 'waiting');
  assert.equal(dockerStartupState({ ...rental, executionBackend: 'kvm' }), 'unconfirmed');
  assert.equal(dockerStartupState({ ...rental, status: 'exited' }), 'stopped');
  assert.equal(dockerStartupState(rental), 'available');
});

test('Docker export shows unmapped apps and submits only available apps through fresh browsing', async () => {
  const entries = [
    { path: '/apps/desktop:game', parentPath: '/', name: 'Game', isDir: false },
    { path: '/apps/desktop:firefox', parentPath: '/', name: 'Firefox', isDir: false,
      uploadUnavailableReason: 'Installation paths need mapping' },
  ];
  let index = 0;
  const states = [false, ['/apps/desktop:game'], false, {}, null];
  const { SharedStorageExportModal } = compile(read('src/features/shared-storage-manager/SharedStorageExportModal.tsx'), {
    react: {
      useState: () => [states[index++], () => {}],
      useEffect() {},
      useMemo: (fn) => fn(),
    },
    '../../lib/i18n': { translate: (key) => key, translateSource: (text) => text },
    '../../components/ui/Button': { Button: 'button' },
    '../../components/ui/ModalFrame': { ModalFrame: 'modal', ModalBody: 'body' },
    '../../components/ui/BlockingLoaderOverlay': { BlockingLoaderOverlay: 'loader' },
    './StorageDeleteAction': { StorageDeleteAction: 'delete-action' },
    './StorageBrowseStatus': { StorageBrowseStatus: 'browse-status' },
    './StorageTransferProviderSelect': { StorageTransferProviderSelect: 'provider-select' },
    './StorageAnalyticsOption': { StorageAnalyticsOption: 'analytics-option' },
    './useStorageBrowse': { useStorageBrowse: () => ({
      entries, snapshot: { scope: 'docker', freshness: 'fresh' },
      refreshing: false, preparingHelper: false, error: null, reload() {}, prepareHelper() {},
    }) },
  });
  const calls = [];
  const tree = SharedStorageExportModal({
    open: true, busy: false, instanceId: 1, syncBeforeUpload: true,
    onConfirmExport: async (...args) => calls.push(args),
    onLoadObjects: async () => entries, onClose() {},
  });
  const nodes = [];
  function visit(node) {
    if (Array.isArray(node)) { node.forEach(visit); return; }
    if (!node?.props) return;
    nodes.push(node);
    visit(node.props.children);
  }
  visit(tree);
  const checkboxes = nodes.filter((node) => node.type === 'input');
  assert.equal(checkboxes.length, 2);
  assert.equal(checkboxes.find((node) => node.props['aria-label'] === 'Game').props.disabled, false);
  assert.equal(checkboxes.find((node) => node.props['aria-label'] === 'Firefox').props.disabled, true);
  assert.equal(nodes.some((node) => node.type === 'select'), false);
  const submit = nodes.find((node) => node.type === 'button' &&
    node.props.loadingText === 'storage.games.upload…');
  assert.equal(submit.props.disabled, false);
  await submit.props.onClick();
  assert.equal(calls[0].length, 2);
  assert.equal(calls[0][1], false);
  assert.deepEqual(Array.from(calls[0][0]), ['/apps/desktop:game']);
});

for (const [component, direction, target] of [
  ['SharedStorageExportModal', 'upload', 'remote_pc'],
  ['SharedStorageSyncModal', 'download', 'cloud'],
]) {
  test(`Game ${direction} uses normal repository browsing with the shared provider selector`, () => {
    const browseCalls = [];
    const { [component]: render } = compile(read(`src/features/shared-storage-manager/${component}.tsx`), {
      react: {
        useState: (initial) => [initial, () => {}],
        useEffect() {},
        useMemo: (fn) => fn(),
      },
      '../../lib/i18n': { translate: (key) => key, translateSource: (text) => text },
      '../../components/ui/Button': { Button: 'button' },
      '../../components/ui/ModalFrame': { ModalFrame: 'modal', ModalBody: 'body' },
      '../../components/ui/BlockingLoaderOverlay': { BlockingLoaderOverlay: 'loader' },
      './StorageDeleteAction': { StorageDeleteAction: 'delete-action' },
      './StorageBrowseStatus': { StorageBrowseStatus: 'browse-status' },
      './StorageTransferProviderSelect': { StorageTransferProviderSelect: 'provider-select' },
      './StorageAnalyticsOption': { StorageAnalyticsOption: 'analytics-option' },
      './useStorageBrowse': { useStorageBrowse: (...args) => {
        browseCalls.push(args);
        return { entries: [] };
      } },
    });
    const props = { open: true, busy: false, instanceId: 42, onClose() {} };
    const gameModal = render(props);
    const body = gameModal.props.children.find((node) => node.type === 'body');
    const picker = body.props.children.find((node) => node.type === 'provider-select');
    assert.equal(picker.props.disabled, undefined);
    assert.equal(gameModal.type, 'modal');
    assert.deepEqual(browseCalls, [[true, 42, target]]);
  });
}

test('database analytics option is available only in development', () => {
  const source = read('src/features/shared-storage-manager/StorageAnalyticsOption.tsx');
  const mocks = { '../../lib/i18n': { translateSource: text => text } };
  for (const dev of [false, true]) {
    const { StorageAnalyticsOption } = compile(source, mocks, { __DEV__: dev });
    const selected = [];
    const tree = StorageAnalyticsOption({ checked: false, disabled: false, onChange: value => selected.push(value) });
    if (!dev) {
      assert.equal(tree, null);
    } else {
      const checkbox = tree.props.children.find(node => node?.type === 'input');
      assert.equal(checkbox.props.checked, false);
      checkbox.props.onChange({ target: { checked: true } });
      assert.deepEqual(selected, [true]);
    }
  }
});

test('Transfer provider selection activates the actual FastStore repository profile', async () => {
  const profiles = [
    { id: 'drive', displayName: 'Drive', providerLabel: 'Google Drive', active: true },
    { id: 'managed', displayName: 'Games', providerLabel: 'FastStore', active: false },
  ];
  const activated = [];
  const { StorageTransferProviderSelect } = compile(
    read('src/features/shared-storage-manager/StorageTransferProviderSelect.tsx'), {
      '../../components/ui/Dropdown': { Dropdown: 'Dropdown', DropdownOption: 'DropdownOption' },
      '../../lib/i18n': { translateSource: text => text },
      '../../store/appStore': { useAppStore: select => select({
        sharedStorageProfiles: profiles,
        setActiveStorageProfile: async id => activated.push(id),
      }) },
    },
  );
  const tree = StorageTransferProviderSelect({ disabled: false });
  const select = tree.props.children.find(node => node?.type === 'Dropdown');
  assert.equal(select.props.value, 'drive');
  select.props.onValueChange('managed');
  assert.deepEqual(activated, ['managed']);
});

test('Docker provisioning shows allocation and job progress in a dismissible spinner modal', () => {
  const source = read('src/features/provisioning/DockerProvisioningStatus.tsx');
  const names = ['verifyRental', 'waitForSsh', 'selectRentalArtifacts', 'prepareContainer', 'installCompatibilityRuntime', 'prepareNvidia', 'uploadSunshine', 'installSunshine', 'uploadRelay', 'installRelay',
    'configureDesktop', 'installSharedStorage', 'startSunshine', 'installAppRuntime', 'installDefaultApps', 'startRelay', 'pairMoonlight', 'complete'];
  function render({ allocation = null, job, error, dismissed = false } = {}) {
    let stateIndex = 0;
    const { DockerProvisioningStatus } = compile(source, {
      react: { useEffect() {}, useState: (initial) => [stateIndex++ === 0 ? dismissed : typeof initial === 'function' ? initial() : initial, () => {}] },
      '../../components/ui/Card': { Card: 'card' }, '../../components/ui/Button': { Button: 'button' },
      '../../components/ui/ModalFrame': { ModalFrame: 'modal', ModalBody: 'body' },
      '../../components/ui/BlockingLoaderOverlay': { BlockingLoaderOverlay: 'loader' },
      '../../store/appStore': { useAppStore: (select) => select({ rentedInstances: [], appState: { credentials: {} } }) },
      '../../lib/i18n': { translate: (key) => key, translateSource: (text) => text },
      './dockerProvisioning': {
        dockerJobActive: (value) => ['running', 'stopRequested'].includes(value?.status),
        useDockerProvisioning: (select) => select({ allocation, jobs: job ? { 42: job } : {}, errors: { 42: error }, inventoryErrors: {}, requesting: {} }),
      },
    });
    const nodes = [];
    function visit(node) {
      if (Array.isArray(node)) return node.forEach(visit);
      if (node?.props) { nodes.push(node); visit(node.props.children); }
    }
    visit(DockerProvisioningStatus({ ownedInstanceId: allocation ? undefined : '42', checkViaSsh: true }));
    return nodes;
  }
  for (const [index, name] of names.entries()) {
    for (const failed of [false, true]) {
      const nodes = render({ job: { status: failed ? 'failed' : 'running', stage: name,
        completedStages: names.slice(0, index), operationId: 'op', updatedAt: new Date().toISOString() } });
      const rows = nodes.filter((node) => node.type === 'li');
      assert.deepEqual(rows.map((row) => row.props['data-stage']), names);
      assert.deepEqual(rows.map((row) => row.props['data-status']), names.map((_, i) =>
        i < index ? 'completed' : i === index ? (failed ? 'failed' : 'current') : 'pending'));
      assert.equal(nodes.some((node) => node.props.children === 'provisioning.docker.installComplete'), false);
      assert.equal(nodes.some((node) => node.type === 'modal'), !failed);
      const loader = nodes.find((node) => node.type === 'loader');
      if (!failed) assert.equal(loader.props.action.stage, name);
    }
  }
  const success = render({ job: { status: 'succeeded', stage: 'complete', completedStages: names, rentalArchitecture: 'x86_64', updatedAt: new Date().toISOString() } });
  assert.ok(success.filter((node) => node.type === 'li').every((row) => row.props['data-status'] === 'completed'));
  assert.ok(success.some((node) => node.props.children === 'provisioning.docker.installComplete'));
  assert.equal(success.some((node) => node.type === 'modal'), false);
  const armStages = names.filter((stage) => !['installAppRuntime', 'installDefaultApps'].includes(stage));
  const arm = render({ job: { status: 'succeeded', stage: 'complete', completedStages: armStages, rentalArchitecture: 'aarch64', updatedAt: new Date().toISOString() } });
  assert.deepEqual(arm.filter((node) => node.type === 'li').map((node) => node.props['data-stage']), armStages);
  assert.equal(arm.find((node) => node.props.role === 'progressbar').props['aria-valuenow'], 100);
  const allocation = render({ allocation: { phase: 'allocating' } });
  assert.equal(allocation.find((node) => node.type === 'loader').props.action.mode, 'indeterminate');
  assert.equal(render({ allocation: { phase: 'allocating' }, dismissed: true }).some((node) => node.type === 'modal'), false);
  assert.equal(render({ error: 'read failed' }).some((node) => node.type === 'modal'), false);
  assert.doesNotMatch(source, /runtime\.docker\.unqualified/);
  const keys = [...source.matchAll(/"(provisioning\.docker\.[^"]+)"/g)].map((match) => match[1]);
  for (const locale of ['en-US', 'pt-BR', 'es', 'fr', 'de', 'it', 'ja', 'ko', 'zh-CN']) {
    const labels = JSON.parse(read(`src/locales/${locale}.json`));
    for (const key of keys) assert.ok(labels[key], `${locale}: ${key}`);
    assert.doesNotMatch(labels['provisioning.docker.installComplete'], /video|stream|stopped|not wired|test/i);
    assert.match(labels['provisioning.docker.installComplete'], /QUIC.*authenticated.*pairing completed.*app list/);
  }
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
  assert.match(coordinator, /let rentals = list_for_quit\(&api\)\.await\?;[\s\S]*?for id in rentals[\s\S]*?reserve_destroy\(context\.inner\(\), id\)[\s\S]*?let remaining = list_for_quit\(&api\)\.await\?;[\s\S]*?if !remaining\.is_empty\(\)[\s\S]*?exit_state\.approve\(\)/);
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
