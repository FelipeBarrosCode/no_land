# RA-S01 · Durable backup

- **Goal:** publish a backup as visible only after its payload/metadata are ready, preserve durable capture work across cancellation, and recover interrupted operations safely.
- **Entrypoints:** state-agent backup pipeline and `noland-storage` metadata commit/read functions. The desktop-to-agent RPC invocation/receiver pair is not yet traced end-to-end.
- **Shared fixtures:** synthetic temporary files and provider doubles in `backup/capture_pipeline.rs`, streaming test support, and `noland-storage/src/commit.rs`; `noland-testkit` supplies local synthetic app/save helpers.
- **Dependencies:** local filesystem, state DB/sync journal, encrypted pack metadata, `SharedStorageProvider`, and provider-specific metadata writer.
- **Features:** [RA-S01-F001](RA-S01-F001-publish-and-resume-a-durable-backup.md).
- **Priority:** P1 for preventing an incomplete or corrupted backup from appearing committed; P2 for diagnostic/recovery metadata details.
- **Discovery:** partial. Durable marker order is observed; power-loss, lost-response semantics and full restart replay remain unresolved (GAP-003).
