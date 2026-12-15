# Backend campus · BE

**Responsibility:** local Tauri commands, persisted state, service orchestration, provider/native adapters, background tasks, and local helpers.

## Sections

- [Safe instance lifecycle](BE-S01-safe-instance-lifecycle/README.md) — reviewed slice for single-rental destroy reservation, provider acknowledgement, and targeted cleanup.
- [Rental approval and provisioning](BE-S02-rental-approval-and-provisioning/README.md) — KVM offer selection, Docker quote authorization, paid-create recovery, and resumable KVM/Docker setup slices.
- [Onboarding credential persistence](BE-S03-onboarding-credential-persistence/README.md) — native credential validation, managed SSH-key enrollment, protected state storage, and restart hydration.
- [Network transport management](BE-S04-network-transport-management/README.md) — KVM route admission, direct/TURN profile transitions, automatic path evaluation, and repair/reconciliation slices.

Moonlight pairing/session startup, stream/audio/microphone reconnect, storage restore, spend, quit-all, MCP, updates, and remaining backend behaviors are still under discovery (GAP-001). KVM selection freshness, command/orchestration harnesses, transport transition seams, automatic-selection time control, TURN service fixtures, terminal transition policy, and onboarding keychain/normalization/privacy boundaries remain open in GAP-007 through GAP-018.
