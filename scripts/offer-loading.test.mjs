import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import vm from 'node:vm';
import ts from 'typescript';

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), 'utf8');

for (const [desktop, url] of [
  ['development', 'http://localhost:1420'],
  ['macOS and Linux packages', 'tauri://localhost'],
  ['Windows packages', 'http://tauri.localhost'],
  ['Windows packages with HTTPS', 'https://tauri.localhost'],
]) test(`Docker search and quote work in ${desktop}; refresh preserves pagination and approved selections`, async () => {
  const hooks = [];
  const timeouts = new Map();
  const intervals = new Map();
  const listeners = new Map();
  const calls = [];
  let cursor = 0;
  let timerId = 0;
  let marketAvailable = true;
  const document = { visibilityState: 'visible',
    addEventListener: (name, fn) => listeners.set(name, fn),
    removeEventListener: (name) => listeners.delete(name) };
  const window = { location: new URL(url), __TAURI_INTERNALS__: {},
    setTimeout: (fn) => { timeouts.set(++timerId, fn); return timerId; },
    clearTimeout: (id) => timeouts.delete(id),
    setInterval: (fn) => { intervals.set(++timerId, fn); return timerId; },
    clearInterval: (id) => intervals.delete(id),
    addEventListener: (name, fn) => listeners.set(name, fn),
    removeEventListener: (name) => listeners.delete(name) };
  function useState(initial) {
    const index = cursor++;
    if (!(index in hooks)) hooks[index] = typeof initial === 'function' ? initial() : initial;
    return [hooks[index], (next) => { hooks[index] = typeof next === 'function' ? next(hooks[index]) : next; }];
  }
  const modules = {
    react: { useState, useRef: (current) => useState({ current })[0],
      useEffect: (run, deps) => {
        const index = cursor++;
        if (!hooks[index] || deps.some((value, i) => !Object.is(value, hooks[index].deps[i]))) {
          hooks[index]?.cleanup?.();
          hooks[index] = { deps, cleanup: run() };
        }
      } },
    '../../lib/i18n': { translate: (key) => key },
    '@tauri-apps/api/core': { invoke: async (command, payload) => {
      calls.push({ command, payload });
      if (command === 'quote_docker_test_offer') {
        return { quoteId: 'approved', storageGb: payload.storageGb };
      }
      if (!marketAvailable) return null;
      return { page: payload.page, offers: [], availableCountries: [] };
    } },
  };
  const compile = (path) => {
    const exports = {};
    vm.runInNewContext(ts.transpileModule(read(path), {
      compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
    }).outputText, { exports, require: (name) => modules[name], window, document });
    return exports;
  };
  modules['../../lib/tauri'] = compile('src/lib/tauri.ts');
  const exports = compile('src/features/servers/useDockerTestOffers.ts');
  const preferences = { dockerTemplateHash: 'template', geolocationCountryCode: 'GLOBAL' };
  const render = (open = true, paused = false, quoteRequest = null) => {
    cursor = 0;
    const offers = exports.useDockerTestOffers(open, preferences, paused);
    const quote = exports.useDockerStorageQuote(quoteRequest);
    return { ...offers, quote };
  };
  const flush = async () => {
    for (const [id, fn] of [...timeouts]) { timeouts.delete(id); fn(); }
    await Promise.resolve();
    await Promise.resolve();
  };
  assert.equal(render().loading, true);
  assert.equal(render().available, true);
  await flush();
  assert.equal(calls[0].payload.refresh, true);
  assert.equal(calls[0].payload.pageSize, 9);
  assert.equal(render().loading, false);
  render().setPage(2);
  render();
  await flush();
  assert.equal(calls.at(-1).payload.page, 2);
  assert.equal(calls.at(-1).payload.refresh, false);
  [...intervals.values()][0]();
  render();
  await flush();
  assert.equal(calls.at(-1).payload.refresh, true);
  render(true, true);
  assert.equal(intervals.size, 0, 'do not expire a market while reviewing its rental quote');
  assert.equal(listeners.has('focus'), false);
  render();
  document.visibilityState = 'hidden';
  const count = calls.length;
  [...intervals.values()][0]();
  render();
  await flush();
  assert.equal(calls.length, count);
  document.visibilityState = 'visible';
  listeners.get('focus')();
  render();
  await flush();
  assert.equal(calls.at(-1).payload.refresh, true);
  render(false);
  render();
  await flush();
  assert.equal(calls.at(-1).payload.refresh, true, 'reopening must not silently reuse the old snapshot');
  const request = { marketId: 'market', candidateKey: 'candidate', storageGb: 150 };
  assert.equal(render(true, true, request).quote.loading, true);
  await flush();
  assert.deepEqual(JSON.parse(JSON.stringify(calls.at(-1))), { command: 'quote_docker_test_offer', payload: request });
  assert.equal(render(true, true, request).quote.quote?.quoteId, 'approved');
  marketAvailable = false;
  render().refresh();
  render();
  await flush();
  assert.equal(render().market, null);
  assert.equal(render().available, true, 'an empty response must not hide the market switch');
  delete window.__TAURI_INTERNALS__;
  assert.equal(render().available, false, 'an ordinary browser cannot call the native marketplace');
});

// FE-S01-F002-T002 — an obsolete quote resolves after the replacement request starts.
test('FE-S01-F002-T002 does not expose a late quote for the previous request key', async () => {
  const hooks = [];
  const timers = new Map();
  const calls = [];
  const resolvers = new Map();
  let cursor = 0;
  let timerId = 0;
  function useState(initial) {
    const index = cursor++;
    if (!(index in hooks)) hooks[index] = typeof initial === 'function' ? initial() : initial;
    return [hooks[index], (next) => {
      hooks[index] = typeof next === 'function' ? next(hooks[index]) : next;
    }];
  }
  const modules = {
    react: {
      useState,
      useEffect: (run, dependencies) => {
        const index = cursor++;
        const previous = hooks[index];
        if (!previous || dependencies.some((value, i) => !Object.is(value, previous.dependencies[i]))) {
          previous?.cleanup?.();
          hooks[index] = { dependencies, cleanup: run() };
        }
      },
    },
    '../../lib/i18n': { translate: (key) => key },
    '../../lib/tauri': {
      invokeSafe: (command, payload) => {
        calls.push({ command, payload });
        return new Promise((resolve) => resolvers.set(payload.storageGb, resolve));
      },
    },
  };
  const window = {
    setTimeout: (fn) => {
      const id = ++timerId;
      timers.set(id, fn);
      return id;
    },
    clearTimeout: (id) => timers.delete(id),
  };
  const exports = {};
  vm.runInNewContext(ts.transpileModule(read('src/features/servers/useDockerTestOffers.ts'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText, { exports, require: (name) => modules[name], window });
  const render = (request) => {
    cursor = 0;
    return exports.useDockerStorageQuote(request);
  };
  const fireTimers = () => {
    for (const [id, fn] of [...timers]) {
      timers.delete(id);
      fn();
    }
  };
  const flushPromises = async () => {
    await Promise.resolve();
    await Promise.resolve();
  };
  const requestA = { marketId: 'market', candidateKey: 'candidate', storageGb: 150 };
  const requestB = { marketId: 'market', candidateKey: 'candidate', storageGb: 151 };
  const quoteA = { quoteId: 'quote-150', storageGb: 150 };
  const quoteB = { quoteId: 'quote-151', storageGb: 151 };

  assert.deepEqual(JSON.parse(JSON.stringify(render(requestA))), { quote: null, loading: true, error: null });
  fireTimers();
  assert.deepEqual(JSON.parse(JSON.stringify(calls[0])), {
    command: 'quote_docker_test_offer',
    payload: requestA,
  });

  assert.deepEqual(JSON.parse(JSON.stringify(render(requestB))), { quote: null, loading: true, error: null });
  fireTimers();
  assert.deepEqual(JSON.parse(JSON.stringify(calls[1])), {
    command: 'quote_docker_test_offer',
    payload: requestB,
  });
  assert.equal(timers.size, 0);

  resolvers.get(150)(quoteA);
  await flushPromises();
  assert.deepEqual(
    JSON.parse(JSON.stringify(render(requestB))),
    { quote: null, loading: true, error: null },
    'the previous quote stays hidden while the current request is unresolved',
  );

  resolvers.get(151)(quoteB);
  await flushPromises();
  assert.deepEqual(
    JSON.parse(JSON.stringify(render(requestB))),
    { quote: quoteB, loading: false, error: null },
    'only the quote matching the current market/candidate/storage key is exposed',
  );
  assert.equal(calls.some(({ command }) => command === 'rent_docker_test_offer'), false);

  assert.deepEqual(JSON.parse(JSON.stringify(render(null))), { quote: null, loading: false, error: null });
  assert.equal(timers.size, 0, 'effect cleanup leaves no scheduled quote timers');
});

test('Docker verifies precompiled artifacts before remote setup and never calls the Sunshine builder', () => {
  const source = read('src-tauri/src/services/docker_provisioning.rs');
  const readSunshine = source.indexOf('artifacts::read(artifacts::Kind::Sunshine, architecture)');
  assert.ok(readSunshine > 0);
  assert.ok(readSunshine > source.indexOf('ProvisionStage::SelectRentalArtifacts'));
  assert.ok(readSunshine < source.indexOf('job.stage(ProvisionStage::PrepareContainer'));
  assert.match(source, /upload_artifact\(\s*&remote,\s*&known_hosts,\s*instance_id,\s*"sunshine",\s*sunshine,\s*job,?\s*\)/);
  assert.match(source, /install_artifact\(&remote, &known_hosts, instance_id, sunshine\)/);
  assert.doesNotMatch(source, /build-sunshine-x11|cmake --build|package-sunshine-x11/);
});

test('tracked Sunshine and Linux relay match compiled pins and use the development resolver fallback', () => {
  const source = read('src-tauri/src/services/docker_provisioning_artifacts.rs');
  for (const [kind, filename, magic] of [
    ['Sunshine', 'noland-sunshine-x11-fixed.deb', '!<arch>\n'],
    ['Relay', 'noland-docker-relay-diagnostics', '\x7fELF'],
  ]) {
    const pin = source.match(new RegExp(`Self::${kind} => Descriptor \\{[\\s\\S]*?sha256: "([a-f0-9]{64})"`))[1];
    const bytes = readFileSync(new URL(`../streaming-images/vast-docker/artifacts/linux-x86_64/${filename}`, import.meta.url));
    assert.equal(bytes.subarray(0, magic.length).toString(), magic, `${filename} must be a real artifact, not a Git LFS pointer`);
    assert.equal(createHash('sha256').update(bytes).digest('hex'), pin, filename);
    if (kind === 'Relay') {
      assert.equal(bytes[4], 2, 'ELF64');
      assert.equal(bytes[5], 1, 'little-endian');
      assert.equal(bytes.readUInt16LE(18), 62, 'Linux rental target must be x86-64, not the macOS desktop architecture');
    }
  }
  assert.match(source, /#\[cfg\(debug_assertions\)\]\s*candidates\.push[\s\S]*?\.join\("\.\.\/streaming-images\/vast-docker\/artifacts"\)\s*\.join\(descriptor\.directory\)/);
  assert.ok(source.indexOf('match (env::var_os') < source.indexOf('let mut candidates'));
});

test('Apple Silicon uses a fresh CI relay in packages and a pinned native development fallback', () => {
  const source = read('src-tauri/src/services/docker_provisioning_artifacts.rs');
  const bytes = readFileSync(new URL('../streaming-images/vast-docker/artifacts/macos-aarch64/noland-docker-relay', import.meta.url));
  assert.equal(bytes.readUInt32LE(0), 0xfeedfacf);
  assert.equal(bytes.readUInt32LE(4), 0x0100000c);
  const pin = source.match(/descriptor\.sha256 = "([a-f0-9]{64})"/)[1];
  assert.equal(createHash('sha256').update(bytes).digest('hex'), pin);
  const native = source.split('async fn read_desktop_relay()')[1].split('fn validate_native_executable')[0];
  assert.match(native, /NOLAND_DESKTOP_RELAY_ARTIFACT/);
  assert.match(native, /validate_native_executable/);
  const resources = JSON.parse(read('src-tauri/tauri.conf.json')).bundle.resources;
  assert.ok(resources.includes('../streaming-images/vast-docker/bundled/*/*.gz'));
  assert.match(native, /NOLAND_DOCKER_MACOS_AARCH64_RELAY_SHA256/);
  const workflow = read('.github/workflows/_build.yml');
  assert.match(workflow, /name: Build native Apple Silicon Docker relay[\s\S]*?cargo build --locked[\s\S]*?--features docker-relay --bin noland-docker-relay/);
  const relaySigning = workflow.split('name: Sign Apple Silicon Docker relay before packaging')[1]
    .split('name: Build signed/notarized Tauri application')[0];
  assert.match(relaySigning, /apple-codesign-retry\.mjs .*--sign[\s\S]*?--timestamp --options runtime "\$relay"/u);
  assert.match(relaySigning, /codesign --verify --strict "\$relay"/u);
  const provisioning = read('src-tauri/src/services/docker_provisioning.rs');
  assert.ok(provisioning.indexOf('artifacts::read_desktop_relay().await?') <
    provisioning.indexOf('job.stage(ProvisionStage::PrepareContainer'));
});
