# FE-S03 · Connection settings

**Campus:** [Frontend](../README.md)
**Status:** source-traced settings status and route controls; no component or browser assertions found. This section does not cover Moonlight pairing, stream startup, audio/microphone, or reconnect.

## Features

- [FE-S03-F001 · Load per-rental connection status and change a route preference](FE-S03-F001-load-status-and-change-route-preference.md)

## Boundaries

- The settings section reads status through Tauri IPC. KVM route changes invoke the native transition path; Docker changes only save the route for its next Play. Shared explanatory copy does not distinguish the timing (GAP-014).
- Docker diagnostics are local relay-supervisor data, not server-side or inbound-video-loss measurements.
- No Tauri process, browser, live relay, or provider was used during this inspection.
