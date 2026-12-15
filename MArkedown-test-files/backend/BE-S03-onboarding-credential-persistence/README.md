# BE-S03 · Onboarding credential persistence

- **Goal:** validate onboarding input, enroll the managed SSH public key, commit the setup state, and restore protected credentials after restart.
- **Entrypoints:** registered `complete_onboarding`; `SshKeyService`; `KeychainBackedStateStore` and `secure_store`; Tauri startup state load.
- **Shared fixtures:** temporary app-data and state paths; local fake executable for `ssh-keygen`; loopback-only Vast-compatible HTTP server; in-memory secret backend.
- **Dependencies:** `platform_credentials`, `VastApiClient`, app-state model, atomic JSON state writer, and platform credential vault.
- **Features:** [BE-S03-F001](BE-S03-F001-enroll-credentials-and-managed-ssh-key.md), [BE-S03-F002](BE-S03-F002-protect-and-restore-onboarding-state.md).
- **Priority:** P0 for preventing plaintext credential exposure or loss; P1 for completing onboarding and retrying setup.
- **Discovery:** partial. Command ordering, SSH enrollment, secure-state wrapper, and startup rehydration were inspected. The Tauri command harness, raw API-key whitespace policy, and real OS credential-vault integration remain open (GAP-008, GAP-011, GAP-012).
