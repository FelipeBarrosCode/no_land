# BE-S04 · Network transport management

**Campus:** [Backend](../README.md)
**Status:** connection status/preference routing, KVM transport transaction, probe evaluation, and repair paths traced from source. Native command-to-host/tunnel orchestration is not integration-tested.

## Features

- [BE-S04-F001 · Admit status, repair, and per-rental preference operations](BE-S04-F001-admit-status-repair-and-route-preference.md)
- [BE-S04-F002 · Apply a KVM transport profile transactionally](BE-S04-F002-apply-a-KVM-transport-profile-transactionally.md)
- [BE-S04-F003 · Evaluate independent paths and apply automatic selection](BE-S04-F003-evaluate-paths-and-apply-automatic-selection.md)

## Boundaries

- Docker QUIC has a distinct relay/session lifecycle and does not use the KVM host connection-profile schema.
- This section stops before Moonlight pairing, streaming, audio/microphone, and runtime reconnect.
- A deterministic local Cloudflare TURN service fixture and a multi-endpoint KVM switch harness are not present (GAP-015, GAP-017).
