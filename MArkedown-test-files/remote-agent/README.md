# Remote-agent campus · RA

**Responsibility:** behavior executed on the rented machine, remote state/backup services, agent protocols, runtime images, and remote shell payloads. Ownership of shared contracts must be verified at both sender and receiver.

## Sections

- [Durable backup](RA-S01-durable-backup/README.md) — reviewed local state-agent capture, storage publication marker, and recovery slice.
- [Network agent control](RA-S02-network-agent-control/README.md) — authenticated control RPC, host connection-profile journaling, and short-lived probe-session rules.

The network-agent TURN bridge's real service interoperability, runtime agent, state discovery/classification, restore/delete/lock/migration, image setup, and microphone sidecars remain in the pending discovery queue (GAP-001, GAP-017).
