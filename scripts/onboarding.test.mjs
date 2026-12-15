import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';
import test from 'node:test';
import ts from 'typescript';

const read = file => readFileSync(new URL(`../${file}`, import.meta.url), 'utf8');
const english = JSON.parse(read('src/locales/en-US.json'));
const text = node => {
  if (node == null || typeof node === 'boolean') return '';
  if (Array.isArray(node)) return node.map(text).join('');
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (typeof node === 'object' && 'type' in node) return text(node.props?.children);
  return '';
};

function jsx(type, props = {}, key) {
  return { type, props: props ?? {}, key };
}

function createModuleLoader({ storeBackend, storeState }) {
  let currentFiber = null;
  let hookIndex = 0;
  const jsxRuntime = { jsx, jsxs: jsx, Fragment: Symbol.for('fragment') };
  const react = {
    useState(initial) {
      const fiber = currentFiber;
      const index = hookIndex++;
      if (!(index in fiber.hooks)) {
        fiber.hooks[index] = typeof initial === 'function' ? initial() : initial;
      }
      return [
        fiber.hooks[index],
        next => {
          fiber.hooks[index] = typeof next === 'function'
            ? next(fiber.hooks[index])
            : next;
        },
      ];
    },
    useMemo(factory, dependencies) {
      const fiber = currentFiber;
      const index = hookIndex++;
      const previous = fiber.hooks[index];
      if (previous && dependencies?.length === previous.dependencies?.length
        && dependencies.every((value, position) => Object.is(value, previous.dependencies[position]))) {
        return previous.value;
      }
      const value = factory();
      fiber.hooks[index] = { value, dependencies };
      return value;
    },
  };
  const fibers = new Map();
  const moduleCache = new Map();
  const renderer = {
    render(element) {
      return resolve(element, 'root');
    },
    unmount() {
      fibers.clear();
    },
  };

  function resolve(node, id) {
    if (node == null || typeof node === 'boolean') return null;
    if (Array.isArray(node)) return node.map((child, index) => resolve(child, `${id}.${index}`));
    if (typeof node !== 'object' || !('type' in node)) return node;
    if (typeof node.type === 'function') {
      let fiber = fibers.get(id);
      if (!fiber) {
        fiber = { hooks: [] };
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
      props: {
        ...props,
        children: resolve(props.children, `${id}.children`),
      },
    };
  }

  function resolveImport(specifier, fromFile) {
    if (specifier === 'react') return react;
    if (specifier === 'react/jsx-runtime') return jsxRuntime;
    if (specifier === 'zustand') {
      return {
        create(factory) {
          let state;
          const get = () => state;
          const set = update => {
            const patch = typeof update === 'function' ? update(state) : update;
            if (patch && patch !== state) state = { ...state, ...patch };
          };
          state = factory(set, get);
          if (storeState) state = { ...state, ...storeState };
          return { getState: get, setState: set };
        },
      };
    }
    if (specifier.startsWith('@tauri-apps/')) {
      return { openUrl: async () => undefined, sendNotification: async () => undefined };
    }
    if (specifier.endsWith('/i18n')) {
      const translate = (key, values = {}) =>
        (english[key] ?? key).replace(/\{(\w+)\}/g, (_, name) => String(values[name] ?? `{${name}}`));
      return {
        translate,
        translateSource: value => value,
        useLocalization: () => ({ t: translate }),
      };
    }
    if (specifier.endsWith('/Button')) {
      return {
        Button: ({ loading = false, disabled = false, ...props }) =>
          jsx('button', { ...props, disabled: disabled || loading }),
      };
    }
    if (specifier.endsWith('/InputField')) {
      return {
        InputField: ({ label, error, ...props }) =>
          jsx('input', { ...props, label, error }),
      };
    }
    if (specifier.endsWith('/Card')) {
      return { Card: props => jsx('section', props) };
    }
    if (specifier.endsWith('/VastReferralDisclosure')) {
      return { VastReferralDisclosure: () => null };
    }
    if (specifier.endsWith('/ModalFrame')) {
      return {
        ModalFrame: props => jsx('section', props),
        ModalBody: props => jsx('div', props),
      };
    }
    if (specifier.endsWith('/AIPromptHelper')) {
      return { AIPromptHelper: () => null };
    }
    if (specifier.endsWith('/appPrompts')) return { APP_PROMPTS: {} };
    if (specifier.endsWith('/arcadeAudio')) {
      return { playArcadeClick: () => undefined, playArcadeSuccess: () => undefined };
    }
    if (specifier === '../lib/backend') return storeBackend ?? {};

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
    }).outputText
      .replaceAll('import.meta.env.DEV', 'false')
      .replaceAll('import.meta.env.NOLAND_FASTSTORE_ENABLED', 'false');
    runInNewContext(code, {
      module,
      exports: module.exports,
      require: specifier => resolveImport(specifier, absolute),
      crypto: { randomUUID: () => 'fixture-request-id' },
      console,
    }, { filename: absolute });
    return module.exports;
  }

  return { loadModule, renderer };
}

function componentFixture(onSubmit = async () => undefined) {
  const loader = createModuleLoader({});
  const { OnboardingScreen } = loader.loadModule(
    fileURLToPath(new URL('../src/features/onboarding/OnboardingScreen.tsx', import.meta.url)),
  );
  const render = (busy = false) => loader.renderer.render(jsx(OnboardingScreen, { busy, onSubmit }));
  return { ...loader, render, unmount: () => loader.renderer.unmount() };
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

function button(tree, label) {
  const match = findAll(tree, node => node.type === 'button' && text(node) === label)[0];
  assert.ok(match, `expected rendered button "${label}"`);
  return match;
}

function click(control) {
  if (control.props.disabled) return undefined;
  return control.props.onClick?.({ preventDefault() {} });
}

function fieldInputs(tree) {
  const inputs = findAll(tree, node => node.type === 'input');
  assert.equal(inputs.length, 3, 'onboarding form keeps all three inputs rendered');
  return inputs;
}

function tutorialTitle(tree) {
  return findAll(tree, node => node.type === 'h2')[0] ?? null;
}

function tutorialCounter(tree, expected) {
  assert.ok(findAll(tree, node =>
    node.type === 'p' && text(node).trim() === `${expected} / 9`).length > 0,
  `expected tutorial counter ${expected} / 9`);
}

function completeTutorial(fixture) {
  let tree = fixture.render();
  const back = button(tree, 'Back');
  assert.equal(back.props.disabled, true, 'Back is disabled on the first tutorial step');
  click(back);
  tree = fixture.render();
  assert.equal(text(tutorialTitle(tree)), english['tutorial.step1.title'],
    'disabled Back cannot move before the first step');
  tutorialCounter(tree, 1);
  for (let step = 1; step <= 9; step += 1) {
    assert.equal(text(tutorialTitle(tree)), english[`tutorial.step${step}.title`]);
    tutorialCounter(tree, step);
    const next = button(tree, step === 9 ? 'Start Setup' : 'Next');
    if (step === 1) {
      assert.equal(findAll(tree, node => node.type === 'button' && text(node) === 'Close').length, 0,
        'first-run tutorial cannot be dismissed');
    }
    click(next);
    tree = fixture.render();
  }
  assert.equal(tutorialTitle(tree), null, 'final Next closes the tutorial');
  return tree;
}

function fillForm(fixture, values) {
  let tree = fixture.render();
  fieldInputs(tree).forEach((input, index) => {
    input.props.onChange({ target: { value: values[index] } });
  });
  tree = fixture.render();
  return tree;
}

const validValues = [
  'Player_1.test-name',
  'Ab9._~!@#%^*+=,:?/-',
  ' 1234567890123456 ',
];
const expectedPayload = {
  appUsername: 'Player_1.test-name',
  appPassword: 'Ab9._~!@#%^*+=,:?/-',
  vastApiKey: '1234567890123456',
};

test('FE-S02-F001-T001 rejects each invalid field independently without submitting', async t => {
  const rows = [
    ['V01', 0, ''],
    ['V02', 0, 'ab'],
    ['V03', 0, '-user'],
    ['V04', 0, 'us er'],
    ['V05', 1, 'short'],
    ['V06', 1, '-secret'],
    ['V07', 1, 'sec ret'],
    ['V08', 2, '123456789012345'],
    ['V09', 2, ' 123456789012345 '],
  ];
  for (const [id, invalidField, value] of rows) {
    await t.test(id, async () => {
      const submitted = [];
      const fixture = componentFixture(payload => submitted.push(payload));
      completeTutorial(fixture);
      const values = [...validValues];
      values[invalidField] = value;
      const tree = fillForm(fixture, values);
      await click(button(tree, 'Continue'));
      const fields = fieldInputs(fixture.render());
      assert.ok(fields[invalidField].props.error, `${id} exposes an error on the invalid field`);
      assert.equal(
        fields.filter((_, index) => index !== invalidField)
          .filter(field => Boolean(field.props.error)).length,
        0,
        `${id} keeps the other valid fields error-free`,
      );
      assert.deepEqual(submitted, [], `${id} never submits credentials`);
      fixture.unmount();
    });
  }
});

test('FE-S02-F001-T002 submits the exact valid payload once and blocks a second busy click', async () => {
  let resolveSubmission;
  const pending = new Promise(resolve => { resolveSubmission = resolve; });
  const submitted = [];
  const fixture = componentFixture(payload => {
    submitted.push(JSON.parse(JSON.stringify(payload)));
    return pending;
  });
  completeTutorial(fixture);
  const tree = fillForm(fixture, validValues);
  const firstSubmission = click(button(tree, 'Continue'));
  assert.deepEqual(submitted, [expectedPayload]);

  const busyTree = fixture.render(true);
  const continueButton = button(busyTree, 'Continue');
  assert.equal(continueButton.props.disabled, true);
  assert.equal(fieldInputs(busyTree).length, 3, 'the form remains rendered while busy');
  click(continueButton);
  assert.deepEqual(submitted, [expectedPayload], 'a disabled busy button cannot submit again');

  resolveSubmission();
  await firstSubmission;
  fixture.unmount();
});

test('FE-S02-F001-T003 preserves values and permits retry after native rejection', async () => {
  const calls = [];
  let rentalReads = 0;
  const completedState = {
    onboardingCompleted: true,
    credentials: { appUsername: expectedPayload.appUsername, vastApiKey: expectedPayload.vastApiKey },
  };
  const backend = {
    completeOnboarding: async payload => {
      calls.push(JSON.parse(JSON.stringify(payload)));
      if (calls.length === 1) throw new Error('synthetic onboarding rejection');
      return completedState;
    },
    getRentedInstances: async () => {
      rentalReads += 1;
      return [];
    },
    exportDiagnosticReport: async () => null,
    cancelInstanceLaunchLibraryRead: async () => undefined,
  };
  const storeLoader = createModuleLoader({
    storeBackend: backend,
    storeState: {
      appState: { onboardingCompleted: false, credentials: { vastApiKey: '', appUsername: '', appPassword: '' } },
    },
  });
  const { useAppStore } = storeLoader.loadModule(
    fileURLToPath(new URL('../src/store/appStore.ts', import.meta.url)),
  );
  const store = useAppStore;
  const fixture = componentFixture(payload => store.getState().runOnboarding(payload));
  completeTutorial(fixture);
  const filled = fillForm(fixture, validValues);

  await click(button(filled, 'Continue'));
  assert.equal(store.getState().error, 'synthetic onboarding rejection');
  assert.equal(store.getState().appState.onboardingCompleted, false);
  assert.equal(store.getState().busy, false);
  assert.equal(rentalReads, 0, 'rental inventory is not read after onboarding rejects');
  assert.deepEqual(fieldInputs(fixture.render()).map(field => field.props.value), validValues);
  assert.deepEqual(calls, [expectedPayload]);

  const retryTree = fixture.render();
  await click(button(retryTree, 'Continue'));
  assert.deepEqual(calls, [expectedPayload, expectedPayload], 'retry submits the same normalized payload');
  assert.equal(store.getState().appState.onboardingCompleted, true);
  assert.equal(store.getState().busy, false, 'retry is not blocked by stale busy state');
  assert.equal(rentalReads, 1);
  fixture.unmount();
});

test('FE-S02-F002-T001 traverses boundaries, closes, reopens, and resets on remount', () => {
  const fixture = componentFixture();
  let tree = completeTutorial(fixture);
  assert.equal(fieldInputs(tree).length, 3);

  click(button(tree, 'Help'));
  tree = fixture.render();
  assert.equal(text(tutorialTitle(tree)), english['tutorial.step1.title']);
  tutorialCounter(tree, 1);
  click(button(tree, 'Close'));
  tree = fixture.render();
  assert.equal(tutorialTitle(tree), null);

  fixture.unmount();
  const remounted = componentFixture();
  tree = remounted.render();
  assert.equal(text(tutorialTitle(tree)), english['tutorial.step1.title']);
  tutorialCounter(tree, 1);
  assert.equal(findAll(tree, node => node.type === 'button' && text(node) === 'Close').length, 0,
    'a fresh mount does not persist tutorial completion');
  remounted.unmount();
});
