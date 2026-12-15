# FE-S02-F002 Navigate the onboarding tutorial

## Evidence

- Section: [FE-S02 · Onboarding and credentials](README.md).
- `src/features/onboarding/OnboardingScreen.tsx:31-33,94-110,254-262`: tutorial initially opens at index 0; Help reopens at index 0; final Next marks completion and closes.
- `src/features/onboarding/TutorialModal.tsx:19-109`: step rendering, close affordance, back/next buttons, and last-step label.
- `src/features/onboarding/tutorialSteps.ts:16-79`: nine ordered steps and optional account links.
- `src/lib/constants.ts:4-7`: external provider links are sourced centrally; literal referral values are intentionally not copied into this map.
- No tutorial progression assertion was found in the inspected test files; see [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** the tutorial opens automatically at step 0; Back is disabled at index 0; Next advances by one until the final step.
- **Observed R02:** only the final Next sets `tutorialCompleted=true` and closes the modal. Before that, `closable=false` hides the Close button.
- **Observed R03:** Help resets the index to 0 and reopens the tutorial. After it has once completed, the local `tutorialCompleted` flag remains true, so the reopened tutorial is closable.
- **Observed R04:** tutorial completion is in component state only; it is not written to persisted app state.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | State transitions / boundaries | Initial, first, middle, final, close, and reopen behavior | T001 |
| B02 | Structural / content integrity | Nine steps render in declared order and do not index past either end | T001 |
| B03 | Persistence | Completion is local to the mounted component, not a persisted onboarding gate | T001 |

Not applicable: provider authorization, credential validation, remote work, destructive actions, or OS-specific behavior.

## Tests

### FE-S02-F002-T001 Traverse all tutorial steps and reopen from the beginning

- **Plan** P2 / component / state-transition and boundary / new
- **Basis** R01-R04 and B01-B03. Observed in `OnboardingScreen` and `TutorialModal`; progression and remount behavior are exercised in `scripts/onboarding.test.mjs`.
- **Given** A fresh onboarding render with nine tutorial steps.
- **When** Verify Back is disabled at step 1; click Next through all nine steps; observe the final action close the modal; click Help; verify the first step; then close using the now-visible Close button.
- **Then** Titles and counters progress exactly `1/9` through `9/9` in order; Back never decrements below 1; first-run Close is absent; final Next closes; reopening starts at `1/9` and exposes Close because completion is retained in component state. Unmount/remount starts a fresh tutorial at step 1.
- **Cleanup** Unmount the component; no persistence or browser navigation is required.
- **Execution** Passed in `scripts/onboarding.test.mjs`; actual tutorial components render with a prompt helper stub and no browser/external links are opened. All nine title/counter boundaries, Back/Close behavior, Help reopen, and fresh-mount reset are asserted. `node --test scripts/onboarding.test.mjs scripts/platform-credentials.test.mjs`.

## Open questions

None identified for the observed component-local navigation. Whether tutorial completion should persist across restart is not specified; this feature does not treat it as a persisted gate.
