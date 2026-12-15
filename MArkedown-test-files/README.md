# No Land behavior and test map

**Snapshot:** working tree at `dev`, `77575c3fbfb03614612c352a80ec6d4a0e4f56b5` (2026-12-13). The working files, including pre-existing edits, are the source snapshot. Pre-existing modified paths: `.gitignore`, `runtime-images/ubuntu24/packages.txt`, `scripts/provisioning-packages.test.mjs`, and `src-tauri/scripts/bootstrap_provisioning_packages.sh`. No untracked paths were present before this map was created. There are no Git submodule entries; `src-tauri/native/moonlight-common-c/.gitmodules` is tracked content declaring nested upstream modules.

**Status: PARTIAL.** The tracked-path inventory is complete for the snapshot, but most paths remain explicitly pending review. The selected-offer route is traced through KVM/Docker authorization, paid create, initial provisioning, and recovery; onboarding is traced through SSH-key enrollment, protected state, and restart hydration. KVM/Docker connection settings, host profile transactions, control RPC and automatic path evaluation now have source-traced slices. Single-instance destruction and backup-commit slices are also mapped. No app, suite, build, or live service was run. No dependency was installed. This is a planning document, not a test result or coverage report.

**Scope/exclusions:** all tracked paths and relevant untracked paths are in scope; no tracked source path was excluded. Only this output folder is excluded from the tracked denominator. Unknown sample/archive contents such as `sample-state.json` and `agent.tar.gz` were not opened and remain pending. No credentials or private data were copied into the map.

## Scope and counts

| Measure | Snapshot result |
| --- | --- |
| Tracked paths in inventory | 1,339 / 1,339 |
| Relevant untracked first-party paths at start | 0 |
| Tracked paths with a reviewed feature mapping | 77 / 1,339; only the mapped behavior on each path is reviewed |
| Confirmed behavior-bearing paths mapped | 77; total behavior-bearing denominator is unknown while discovery is pending |
| Reviewed surface rows | 107; repository-wide surface denominator is not yet known |
| Reviewed sections | 9 |
| Specified features | 20 |
| Test families | 79 |
| Concrete cases / parameter rows | 242 |
| Planned disposition | 178 new or extended, 13 reuse, 51 blocked |
| Tests executed | 0 |

See [INVENTORY](INVENTORY.md), [SURFACES](SURFACES.md), [BASELINE](BASELINE.md), [FLOWS](FLOWS.md), [GAPS](GAPS.md), [PROGRESS](PROGRESS.md), and [HANDOFF](HANDOFF.md).

## Campuses

- [Frontend](frontend/README.md) — selected offer storage, Docker quote freshness, rental confirmation, first-run onboarding, and connection settings.
- [Backend](backend/README.md) — safe destruction; KVM/Docker rental approval, paid-create recovery, onboarding credentials, protected state, and network transport management.
- [Remote agent](remote-agent/README.md) — durable backup publication, restart recovery, authenticated network control, host profiles, and probes.

## Highest risks found so far

1. **Destroying the wrong or still-changing rental can lose user data or incur unintended cost.** The local code gates same-target provisioning behind cancellation and a 180-second safe-stop wait; the provider delete must follow that wait. The UI/static checks and small reservation/provider predicates do not currently prove the full asynchronous path. The timeout lacks verified virtual-time support; see [GAP-002](GAPS.md).
2. **A stale Docker quote must never authorize a different storage amount.** The modal rechecks the current storage reference and quote amount before submitting, while the quote hook keys results by market, candidate, and capacity. Existing tests cover a matched quote and double-click suppression, but do not orchestrate the 150 GB → 151 GB pending-quote race; see [FE-S01-F002](frontend/FE-S01-select-and-rent/FE-S01-F002-confirm-only-a-current-docker-quote.md).
3. **Backup visibility must follow durable payload and metadata.** The storage contract writes the `COMMITTED` visibility marker last, and existing interruption tests cover local capture receipts and retry. Failure at the metadata publication boundary and actual process-restart replay need more direct assertions; power-loss durability is not established by source inspection; see [RA-S01-F001](remote-agent/RA-S01-durable-backup/RA-S01-F001-publish-and-resume-a-durable-backup.md) and [GAP-003](GAPS.md).
4. **Ambiguous paid-create outcomes must never trigger a second rental.** The service persists a pending attempt and uses confirmed IDs/labels for recovery, but integrated retry/restart tests are missing; see [BE-S02-F003](backend/BE-S02-rental-approval-and-provisioning/BE-S02-F003-preserve-and-recover-paid-creation.md) and [GAP-005](GAPS.md).
5. **KVM offer freshness after preference changes is an unresolved contract.** Current selection uses a page cache and KVM create approval does not compare all search preferences; do not encode stale-offer success/rejection as desired behavior until [GAP-007](GAPS.md) is decided.
6. **Onboarding has security and partial-success boundaries.** Credential persistence is protected by an OS-vault wrapper, but tests use memory backends; after native commit a rental-list failure can leave the UI stale, and direct native API-key whitespace is unresolved. See [BE-S03](backend/BE-S03-onboarding-credential-persistence/README.md) and [GAP-010–GAP-012](GAPS.md).
7. **Credential values are returned to renderer state.** Both `get_app_state` and onboarding return the full credential-bearing state over Tauri IPC; whether the webview needs these values is undecided (GAP-013).
8. **Connection route timing differs by backend.** Docker stores a preference for its next Play, while KVM Direct/TURN paths enter a live tunnel transition; shared settings copy describes both as next-connection behavior. The intended promise and impact on an active stream remain unresolved, and the desktop transition has no offline multi-endpoint harness (GAP-014–GAP-018).

## Navigation

Each campus index lists only the sections started in this partial pass. Within a section, feature files are the canonical test-case definitions. Cross-campus journeys link back to those IDs; the baseline records current assertions, including source-text checks that do not prove runtime safety. Resume at the exact point in [PROGRESS](PROGRESS.md).
