# Native Apple Silicon desktop relay

This pinned development snapshot is the local macOS arm64 QUIC client with Cloudflare TURN support.
Signed desktop packages build the relay from the current locked dependencies on the Apple Silicon runner.
Linux rentals use their own architecture-specific relay.

Built from this repository's `network-agent` using its locked dependencies:

```sh
cargo build --locked --release --manifest-path network-agent/Cargo.toml \
  --features docker-relay --bin noland-docker-relay --target aarch64-apple-darwin
```

SHA-256: `07a0115b928ec67883f9f9cf3d9d3f2ae53e1bd747059323edd6322a8189dd75`

The application checks this compiled pin and native executable header, then
executes a private copy. `SHA256SUMS` is for manual verification, not an automatic
trust source. No environment variables are required for the included artifact.
Optional native overrides use `NOLAND_DESKTOP_RELAY_ARTIFACT` together with
`NOLAND_DESKTOP_RELAY_SHA256`, independently of Linux rental-upload overrides.

Build/CLI validation is not proof of a successful live QUIC/GPU streaming session.
