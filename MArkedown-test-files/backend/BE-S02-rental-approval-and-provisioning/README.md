# BE-S02 · Rental approval and provisioning

- **Goal:** bind KVM selections and Docker quotes to an approved provider request, recover ambiguous paid creates without issuing a replacement, and resume provisioning without losing target identity.
- **Entrypoints:** `select_offer`, `start_play_flow`, Docker quote/rent commands, `stop_provisioning_after_current_stage`, Docker job actions, startup recovery, and rented-instance reconciliation.
- **Shared fixtures:** `AppContext` plus a temporary `JsonStateStore`; loopback-only provider HTTP fixtures; deterministic deferred stage work for cancellation. The Tauri `AppHandle`/`State` harness is not yet confirmed.
- **Dependencies:** provider API adapter, persisted `ProviderCreationAttempt`, offer/quote caches, orchestration locks and checkpoints, Docker account-scoped job journal, SSH-key service.
- **Features:** [BE-S02-F001](BE-S02-F001-select-only-a-current-kvm-offer.md), [BE-S02-F002](BE-S02-F002-authorize-a-docker-rental-from-a-current-quote.md), [BE-S02-F003](BE-S02-F003-preserve-and-recover-paid-creation.md), [BE-S02-F004](BE-S02-F004-stop-and-resume-kvm-provisioning.md), [BE-S02-F005](BE-S02-F005-run-and-resume-docker-provisioning.md).
- **Priority:** P0 for preventing unauthorized/duplicate paid requests and recovering accepted allocations; P1 for target-safe cancellation and resumable setup; P2 for ordinary storage boundaries.
- **Discovery:** partial. The main selection-to-provider paths and Docker journal were followed, but full KVM remote provisioning, Docker stage effects, stream qualification, and all failure interleavings remain outside this slice (GAP-001, GAP-008).
