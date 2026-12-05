# Native Apple Silicon desktop relay

`noland-docker-relay` is the local macOS arm64 QUIC client. It is **not** uploaded
to Linux rentals; those continue to use the separately pinned Linux x86-64 relay.

Built from this repository's `network-agent` using its locked dependencies:

```sh
cargo build --locked --release --manifest-path network-agent/Cargo.toml \
  --features docker-relay --bin noland-docker-relay --target aarch64-apple-darwin
```

SHA-256: `c2f6fb490e53399584f9c05862c4252e29a48ababe9c77c14c0720b6f2d6f08f`

The application checks this compiled pin and native executable header, then
executes a private copy. `SHA256SUMS` is for manual verification, not an automatic
trust source. No environment variables are required for the included artifact.
Optional native overrides use `NOLAND_DESKTOP_RELAY_ARTIFACT` together with
`NOLAND_DESKTOP_RELAY_SHA256`, independently of Linux rental-upload overrides.

Build/CLI validation is not proof of a successful live QUIC/GPU streaming session.
