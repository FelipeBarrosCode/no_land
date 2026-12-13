# RA-S02 · Network agent control

**Campus:** [Remote agent](../README.md)
**Status:** shared control protocol, host profile transactions, and probe-session admission reviewed. TURN service interoperability is not proven with an offline fixture.

## Features

- [RA-S02-F001 · Authenticate privileged control and constrain requests](RA-S02-F001-authenticate-control-and-constrain-rpc.md)
- [RA-S02-F002 · Journal and recover host connection profiles](RA-S02-F002-journal-and-recover-connection-profiles.md)
- [RA-S02-F003 · Admit probe sessions and prepare TURN allocations](RA-S02-F003-admit-probes-and-turn-allocations.md)

## Boundaries

- Host control is separate from the telemetry WebSocket session and uses a privileged per-instance secret.
- Tests must use synthetic secrets, loopback sockets, temporary host state, and an injected in-memory link controller.
- Do not connect to public TURN servers or run tests on rented hosts; the service fixture gap is GAP-017.
