# FE-S02 · Onboarding and credentials

- **Goal:** guide a first-run user through setup, validate the three credential fields, submit the agreed payload, and keep the onboarding screen recoverable on failure.
- **Entrypoints:** `RootRoute` in `src/app/App.tsx`; `OnboardingScreen` and `TutorialModal`.
- **Shared fixtures:** deterministic component harness and fake `invokeSafe` recorder; deferred IPC promise for failure/race rows.
- **Dependencies:** `src/lib/platformCredentials.ts`, `complete_onboarding` adapter, Zustand `runOnboarding`, and app-state initialization.
- **Features:** [FE-S02-F001](FE-S02-F001-submit-valid-onboarding-credentials.md), [FE-S02-F002](FE-S02-F002-navigate-the-onboarding-tutorial.md).
- **Priority:** P1 for credential submission and retry; P2 for tutorial navigation.
- **Discovery:** partial. Form, tutorial, store and route slices are traced. Post-commit rental-list failure leaves a stale in-memory onboarding screen until retry/reload (GAP-010).
