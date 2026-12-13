# Progress checkpoint

**Status: PARTIAL**
**Snapshot:** `dev` / `77575c3fbfb03614612c352a80ec6d4a0e4f56b5`, working tree read on 2026-12-13. Pre-existing modified paths are `.gitignore`, `runtime-images/ubuntu24/packages.txt`, `scripts/provisioning-packages.test.mjs`, and `src-tauri/scripts/bootstrap_provisioning_packages.sh`. No untracked first-party paths at start; no Git submodule entries. The inventory excludes this output folder from its denominator.

## Completed

- Read the requested planning file and applicable workspace instructions.
- Captured branch, HEAD, dirty paths, tracked/untracked counts, and submodule-entry status.
- Created a one-row-per-tracked-path inventory for all 1,339 paths. Paths not inspected are explicitly `pending`; they are not treated as excluded.
- Began frontend, backend, and remote-agent campus indexes and one section per reviewed feature area.
- Traced KVM offer selection and Docker quote/rent through Tauri registration, native authorization, provider create, KVM orchestration, Docker job journal, cancellation, and recovery.
- Traced onboarding from first-run UI and credential validation through SSH-key enrollment, protected local state, and startup hydration.
- Also traced storage allocation/quote submission, safe single-instance destruction, and backup capture/commit/recovery at the cited code paths.
- Traced connection settings and KVM/Docker route differences through the Tauri commands, KVM transition manager, authenticated network-agent control, host profile journal, probes, and shared evaluator; added FLOW-005 and explicit seams for UI copy, native orchestration, clocks, TURN fixtures, and transition terminal-state policy.
- Recorded exact inspected existing assertions and test-discovery/CI rules without running them.
- Specified 79 feature test families with 242 concrete cases/parameter rows; status remains partial because repository-wide discovery/design and several contracts are unfinished.

## Reconciled counts so far

| Count | Result |
| --- | ---: |
| Tracked paths represented in inventory | 1,339 / 1,339 |
| Assigned inventory dispositions | product: 53; contract: 15; tooling: 3; test: 6; pending: 1,262; other reviewed kinds: 0 |
| Tracked paths explicitly excluded | 0; only the output folder is excluded from the denominator |
| Pending inventory paths | 1,262 / 1,339 |
| Paths with a reviewed feature mapping | 77 / 1,339 (other behaviors in these files can still be pending) |
| Confirmed behavior-bearing paths mapped | 77; overall denominator unknown |
| Reviewed surface rows | 107 / unknown |
| Reviewed sections / features | 9 / 20 |
| Test families / cases or parameter rows | 79 / 242 |
| Priority rows | P0: 51 / 242; P1: 156 / 242; P2: 35 / 242; P3: 0 / 242 |
| Disposition rows | new/extend: 178 / 242; reuse: 13 / 242; blocked: 51 / 242 |
| Test/build/app executions | 0 |

“Represented” means a tracked path has an inventory row, not that it was reviewed. The total behavior-bearing-path and total-surface denominators remain unknown. Counts exclude output files because the output folder was absent at snapshot.

## Outstanding work

- **Inventory:** inspect/classify the 1,262 pending paths; distinguish vendor/generated/assets/reference/tooling/product/test; inspect wrappers, patches, runtime consumers, manifests and contracts.
- **Surfaces:** complete each command/handler/route/event/worker/provider call and reconcile forward/backward; include disabled, legacy, platform-gated and failure paths. The Docker job status UI and later KVM remote stages remain unreviewed.
- **Baseline:** inspect assertions/discovery/platform skips for every relevant test file, embedded test, script, fixture, and CI-only procedure.
- **Feature design:** expand all remaining feature sections; review each against every applicable checklist model and add concrete tests or a gap.
- **Flows:** complete all eight required journey families and cross-campus contracts; onboarding and connection-route journeys are now traced with gaps. Moonlight pairing/stream/audio/microphone/reconnect, remote-app launch, storage restore/deletion, spend, quit-all, and update/packaging journeys remain queued.
- **Privacy contract:** decide whether secret credential values should be returned in webview app state (GAP-013); do not treat protected-at-rest state as an answer to the IPC exposure question.
- **Audit:** verify ID uniqueness, parents, links, case references, pending/excluded reasons, counts, and inventory/surface reconciliation.

## Exact resume point

Re-open `README.md`, `INVENTORY.md`, `SURFACES.md`, `BASELINE.md`, `FLOWS.md`, `GAPS.md`, `HANDOFF.md`, and this file. Compare `git status --short --branch`, HEAD, and tracked/untracked path sets to the recorded snapshot. Preserve the four pre-existing edits. Rental/provisioning is mapped in `FLOW-001`, onboarding in `FLOW-004`, and connection-route management in `FLOW-005`; do not repeat those slices. Next trace Moonlight pairing, stream/audio/microphone, and reconnect, then remote-app discovery/launch/cleanup, shared-storage restore/deletion, spend/automatic stop, quit-all, and update/packaging. Resolve GAP-007 through GAP-018 only with source/product evidence; keep disputed tests blocked. Replace pending inventory rows only when supported by inspected code. Do not run tests/builds/app/live services. Do not mark the map complete until the bidirectional audit in the planning brief reconciles.
