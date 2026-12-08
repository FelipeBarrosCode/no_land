# Vast Docker streaming host — preflight only

This directory is **not** a buildable or launchable streaming image. It contains bootstrap checks and host fixtures. There is no Dockerfile, supervisor, adapter integration, template edit, publishing or admission logic. See the [current-dev KVM inventory](../../docs/plans/docker-full-pipeline-baseline-inventory.md) for effective policy, operation-by-operation recovery, and the probe design.

## Native No Land bootstrap prerequisites

For a provider-granted Ubuntu profile that uses kernel WireGuard, include `python3`, `coreutils`, `iproute2`, and `wireguard-tools` in the pinned package install step. These checks are separate from the restricted dev profile. Copy both diagnostic helpers into the same directory (paths below assume the repository root is the build context):

```dockerfile
COPY streaming-images/vast-docker/check-native-bootstrap.sh streaming-images/vast-docker/uinput_preflight.py /opt/noland/bootstrap/
```

Run these as separate supervised checks at provision time, not at image build:

| Invoke | Run as | Runtime must supply |
| --- | --- | --- |
| `sh /opt/noland/bootstrap/check-native-bootstrap.sh input` | Sunshine's non-root user | Host-registered `/dev/uinput` exposed read/write and permission for the streaming user (for example, the device's numeric group); no host udev changes from the image. |
| `sh /opt/noland/bootstrap/check-native-bootstrap.sh kernel-wireguard` | No Land's network setup process | Host kernel WireGuard and effective `CAP_NET_ADMIN` limited to the container's private network namespace. No `/dev/net/tun` required. Map the configured WireGuard UDP port (default internal `51820`) and discover the assigned public endpoint. |
| `sh /opt/noland/bootstrap/check-native-bootstrap.sh tun` | Network agent, only for a userspace TUN transport | `/dev/net/tun` exposed read/write and effective `CAP_NET_ADMIN` for an agent that creates its own interface. Include the chosen userspace tunnel implementation separately. |

For a runtime you control, the relevant launch grants are `--device=/dev/uinput:/dev/uinput:rw`, `--device=/dev/net/tun:/dev/net/tun:rw` (userspace path only), and namespace-scoped `NET_ADMIN` for network setup. Do not use a privileged container or host networking for these checks. Vast's standard rental options do not document these launch grants; a Dockerfile or Vast `onstart` script cannot add them. If the provider cannot supply them, block this native profile or qualify an alternate transport and input path.

These are prerequisites only. The installed No Land services still need to test real Sunshine/Moonlight input, capture/audio and a client handshake before Play. The network check does not create an interface, and no private keys are built into the image.

## `uinput_preflight.py`

KVM assumes a registered `/dev/uinput` and sets guest udev/group/ACL policy; those operations don't prove a container's device access. This preflight attempts one small real operation on Linux x86-64: verify a registered uinput character device, open it with **write access** using the caller's existing rights, then issue the read-only `UI_GET_VERSION` and close it. It refuses root, symlinks and other device numbers; if proc/sysfs visibility prevents safe inspection it doesn't try to repair it. It checks registration before obtaining a writable descriptor rather than trying a stale/static node. There is no device creation, configuration ioctl, event injection, explicit module loading, network access, installation, credential read, or privilege change.

Only on a separately authorized allocation, invoke it as the production Sunshine user in the same UID/group, mount, device-cgroup and security policy (e.g. an equivalent supervised action). A different SSH shell need not have the same rights. No CLI arguments or path overrides are supported. Bound the runner as well as the helper's own 2 s check deadline:

```sh
timeout --kill-after=1s 4s python3 -I -B streaming-images/vast-docker/uinput_preflight.py
```

Output is one local, versioned JSON line with monotonic elapsed time, a generated run ID, fixed status/reason fields and the numeric ABI if returned. No user identifiers, paths, environment or exception text. Exit 0 means **only the open/version query passed**; exit 1 means this check did not pass. No complete line (e.g. cancelled or killed by the outer deadline) is not evidence. The scope is `calling_process_only`; `admissionEvidence` is always `false`. Neither that line nor its check ID is a requirement-manifest receipt or feedback payload. A negative is scoped too: absent exact node, denied open/query, or hidden registration/reference are different reasons, not interchangeable evidence about a provider. A passing ioctl does not prove creation ioctls are allowed, actual keyboard/mouse/gamepad delivery, hotplug, or nested-app visibility.

### Host fixtures (no device opens)

From the repository root:

```sh
python3 -I -B -m unittest discover -s streaming-images/vast-docker -p 'test_*.py' -v
```

Uses Python's standard library on Linux; the fixtures simulate syscalls, identities and device/registration states and exercise the local deadline, descriptor cleanup, and output redaction. They don't query the host's input hardware or run Docker. No run on a rental or against real uinput was performed.

## Restricted Docker candidate (no uinput, TUN or network-admin grant)

This candidate keeps No Land's Sunshine/Moonlight path. It does not fall back to Selkies. Docker Provision installs missing `python3`, `coreutils`, `iproute2` and `x11-utils` over managed SSH using bounded Apt. With explicit artifact paths and SHA-256 pins, it then installs the [patched Sunshine package and the relay](sunshine-x11.md). It does not run an experimental readiness checklist, launch streaming services, or enable Play. New Docker test rental requests add `-p 6240:6240/udp` to the selected template's launch settings; this does not modify the template or an existing rental.

- **Input:** `x11_input_fixture.c` verifies XTEST keyboard, button and relative pointer delivery on a disposable X server. The [opt-in Sunshine source overlay](sunshine-x11.md) targets the same upstream release as KVM and includes disconnect cleanup. It has not been qualified in a full Moonlight session and does not claim raw-input or gamepad support. Never run the fixture on an active desktop.
- **Transport:** The optional `noland-docker-relay` executable carries reliable GameStream/RTSP TCP streams and media/control UDP datagrams over mutual TLS with exact peer certificate pins. Its [loopback allowlist](../../network-contracts/src/docker_stream.rs) excludes Sunshine's `47990` management API and No Land agent control. Build it with `cargo build --locked --manifest-path network-agent/Cargo.toml --features docker-relay --bin noland-docker-relay`; it is not part of the default agent. Both sides require files for their own leaf certificate and private key, the peer's issuer and exact leaf, and a bounded lifetime. Use ephemeral, allocation-scoped identities in private directories. The CLI does not issue or distribute credentials.
- **Standalone artifact test:** `smoke-relay-artifact.sh` accepts a locally verified artifact over SSH stdin and validates its byte count and SHA-256 before running `--check-runtime` on disposable loopback sockets. Use it only for an explicitly approved upload over pinned SSH. It cleans up on normal exit and is not part of Provision.
- **Next integration:** Wire Provision to supervise the installed Sunshine and relay, acquire the explicit Vast UDP mapping, and issue allocation-scoped relay identities through the verified managed SSH path. Connect embedded Moonlight to a fresh desktop loopback relay; terminate both relays on rental switch/disconnect and keep PIN/management on the private SSH or local IPC path. Verify the actual ports and media packet size against the pinned Sunshine build. KVM WireGuard remains unchanged.
- **Play gate:** Validate the actual desktop client through pairing, launch, changing decoded video, audio, keyboard/mouse delivery and reconnect on an allocation without the excluded grants. Verify that peers cannot reach management services. Do not infer gamepad readiness from XTEST.

Local fixture validation, with X11/XTEST headers, `xauth`, and Xvfb installed:

```sh
sh streaming-images/vast-docker/x11_test.sh
cargo test --locked --manifest-path network-agent/Cargo.toml --features docker-relay docker_relay::tests
```

## Dedicated desktop: KDE Plasma 5 X11 (option 1)

`startup-sunshine-x11.py` now launches `startplasma-x11` for **only** the
`noland-stream` account in `/opt/noland/runtime/session`. It retains NVIDIA
Xorg, the assigned GPU/CustomEDID, authenticated private display and NvFBC/NVENC.
Plasma uses the existing private D-Bus session with `systemdBoot=false` in that
account's `startkderc`; no systemd user manager or display manager owns the desktop.
The existing private PulseAudio null sink, Sunshine ports/configuration and
pairing/certificate paths are unchanged. QUIC relay code, identities and service
are not touched. Vast's original user, home, desktop, display and supervisor are
not selected, stopped or reconfigured. XFCE packages are not removed.

### Safe migration of an already provisioned NVIDIA-XFCE rental

Prerequisites (verify within the already authorized rental **container**, not the
provider host):

- Root through the verified/pinned managed SSH connection; verify allocation and
  container identity first. Stage the reviewed `prepare-native-tools.sh` and
  `startup-sunshine-x11.py` as root-owned, non-writable-by-others files under
  `/opt/noland/bootstrap/`. The commands below assume those exact paths.
- Ubuntu with **Plasma 5** packages (the Ubuntu 24.04 candidate): `plasma-desktop`,
  `plasma-workspace`, `kwin-x11`, `libkf5config-bin`, and `dbus-x11`. This is not a
  Plasma 6/Wayland migration. Installing missing packages needs repository access
  and disk space. The bounded helper uses `--no-install-recommends --no-remove
  --no-upgrade`, suppresses service actions with `policy-rc.d`, and refuses a
  permissive existing policy rather than changing it. Do not install SDDM,
  Kubuntu metapackages, a replacement audio server or distro NVIDIA drivers.
- Existing `/opt/noland/runtime/manifest.json` and managed NVIDIA-XFCE files must
  match the previous script exactly, including its recorded digest. The same
  assigned GPU, provider NVIDIA modules/libraries, saved valid `edid.base64`,
  Sunshine executable and private `noland-stream` account must still exist.
  Changed driver/GPU/configuration is a blocker, not an automatic repair.
- End the No Land stream and save applications first: migration stops the private
  **desktop process group**, including Sunshine, PulseAudio and its applications.
  It leaves the managed Xorg server and original Vast desktop running. Allow a
  brief streaming interruption; reconnect afterward using the existing pairing.

After staging, run these commands **inside that container** (not on the host):

```sh
timeout --kill-after=5s 300s sh -c '. /opt/noland/bootstrap/prepare-native-tools.sh; prepare_native_tools'
```

Proceed **only** if the helper prints `pass` (its exit status alone is not proof).
Then the exact migration invocation, retaining the rental's saved configuration,
EDID and recorded GPU selection, is:

```sh
timeout --kill-after=5s 120s python3 -I -B - noland_plasma_migrate_v1 '' migrate-plasma-start < /opt/noland/bootstrap/startup-sunshine-x11.py
```

Expected success: `NOLAND_SUNSHINE_STARTUP_V1 noland_plasma_migrate_v1 started`.
An empty configuration argument in this migration phase means **reuse and validate
saved settings**, not defaults. Omit EDID/GPU arguments to reuse this rental's
saved values. `migrate-plasma-configure` performs the same migration and stops the
old desktop but does not start/check services; it is **not a dry run**. A normal
`configure`/`start` or `replace-start` cannot silently migrate NVIDIA-XFCE.
The separate existing `replace-*` migration still recognizes exact legacy Xvfb
bytes and backups; do not use it for the NVIDIA-XFCE switch.

Before stopping anything, migration validates the old worker/digest and immutable
NVIDIA/configuration files, privileged paths, and absence of conflicting backup
names. It contacts only `/opt/noland/runtime/control/supervisor.sock` via the exact
managed supervisor config and stops only `desktop`, never `xorg` or the system
supervisor. Atomic replacements retain root-owned `worker.py.xfce.bak` and
`manifest.json.xfce.bak`; existing `*.xvfb.bak` files remain untouched. Pairing
state, certificates, private keys, Xauthority, Sunshine configuration, EDID, apps
and PulseAudio configuration are not rewritten. A fresh health token prevents
stale XFCE health from being mistaken for Plasma readiness.

A completed migration is safe to invoke again, including after a readiness
failure. An interrupted file replacement or pre-existing `.xfce.bak` collision
fails closed: **do not delete backups, runtime/session state, X locks or sockets
and retry blindly**. For operator rollback, first stop only the managed desktop,
verify both `.xfce.bak` files against the previous script/digest, restore copies
of the backed-up worker and manifest with their original root/group ownership and
`0640` modes, then start only `desktop` with that private supervisor. Preserve the
backups and use the previous startup script for XFCE; the new script deliberately
requires explicit migration. If only one backup exists, inspect the partial
operation before any restoration. Do not restore/delete credentials or touch the
provider desktop to recover this switch.

`started` checks the existing supervised process/listener health, not end-to-end
Plasma rendering, NVENC, audio or QUIC delivery. Those still need an authorized
client reconnect and real stream validation. No rental application or tests were
run as part of this implementation; syntax checks alone do not qualify a stream.

## Pin evidence and gaps

| Input | Verified provenance / still needed |
| --- | --- |
| **Local helper ABI** | Linux `v6.8` resolves to [`e8f897f4afef0031fe618a8e94127a0934896aba`](https://github.com/torvalds/linux/commit/e8f897f4afef0031fe618a8e94127a0934896aba). [`uinput.h`](https://github.com/torvalds/linux/blob/e8f897f4afef0031fe618a8e94127a0934896aba/include/uapi/linux/uinput.h) defines protocol 5 and `_IOR('U', 45, unsigned int)`; [`major.h`](https://github.com/torvalds/linux/blob/e8f897f4afef0031fe618a8e94127a0934896aba/include/uapi/linux/major.h) / [`miscdevice.h`](https://github.com/torvalds/linux/blob/e8f897f4afef0031fe618a8e94127a0934896aba/include/linux/miscdevice.h) define 10:223. Cross-checked on host `linux-libc-dev` / `linux-headers-6.8.0-151`, package revision `6.8.0-151.151`; x86-64 compiler header expansion gives request `0x8004552D` and version `5`. This pins the probe's ABI interpretation, not a provider kernel or appliance. The helper has no downloaded runtime dependencies. |
| **Sunshine** | [Current-dev installer](../../src-tauri/src/services/sunshine.rs#L454) uses `v2026.516.143833`. [Upstream public release metadata](https://api.github.com/repos/LizardByte/Sunshine/releases/tags/v2026.516.143833) reports `sunshine-ubuntu-24.04-amd64.deb` → `sha256:6df8900f23c9c056252eea51639507b8239a1d1241308ab8923cb402b0ca653b` and `sunshine-ubuntu-26.04-amd64.deb` → `sha256:c7e5452f8cf2609dffbdeda63ca3be7ee45f91505dc496844d65924817cb2517`. Tag is reported mutable; these are expected asset byte digests, not image digests or independently checked package bytes. Choose the actual distro/arch, verify bytes and dependencies at build, and prove runtime NvFBC/NVENC. |
| **Streaming base + supervisor + session** | Missing chosen architecture-specific OCI base digest, signed APT snapshot/package closure (including NVIDIA Xorg userspace/desktop/PipeWire/etc.), pinned supervisor and effective policy. NVIDIA driver/provider libraries are not image-supplied repairs; need compatible and measured allocation facts. [`runtime-images/ubuntu24`](../../runtime-images/ubuntu24/Dockerfile) is an app userspace, not a streaming host; its [workflow](../../.github/workflows/runtime-artifacts.yml) requires a caller-supplied base digest and APT snapshot. The [`ubuntu-base-24.04.3-base-amd64.tar.gz` checksum](../../scripts/runtime/install-cloud-runtime.sh#L65) is for the *nested app* base bytes; don't reuse it as an OCI pin. No image assembled from partial pins. |
| **No Land artifacts** | Source boundary `508e73cf0bf204578e549101f0972197e19a46fa` and existing locked dependencies/revision contracts are known. Need trusted per-architecture binary/object digests for matching state + observer, network, lifecycle, mic receiver and runtime agent, installer split and verification, and matching client version for release comparisons. Config/credentials/game data are per-session, not build inputs. |
| **Vast template and launch** | Supplied `08f28529944b227aeb7e1370be6609f5` is not an image digest; no authenticated template metadata or rental examined. Need sanitized resolved image/digest, architecture, launch mode/onstart, non-VM identity, declared inputs/ports and provider-confirmed effective image/startup contract. [Vast's docs](https://docs.vast.ai/guides/instances/docker-environment) list env/hostname/ports as options and warn SSH/Jupyter replace an entrypoint. They do not establish the required device, network, tracing or nested namespace permissions. |

## Full probes still unimplemented

| Probe group | Minimum missing evidence |
| --- | --- |
| Supervisor and host identity | One real owned service tree from the resolved template, effective accounts/groups/limits/caps/RT policy, dependency readiness, signal/reaping/status/logs, SSH disconnect, bounded restart and rollback. |
| GPU, display, video and client | Assigned GPU/driver/device/library identity, Xorg/CustomEDID hash and authenticated active RandR, real GL/Vulkan, real Sunshine NvFBC/NVENC with negotiated requested settings and changing decoded/presented frames in embedded Moonlight; display change, failed-mode rollback and reconnect. |
| WireGuard, agent and QoS | Real client handshake + stream traffic via fresh mapped UDP, expected private routes/MTU, authorized firewall and actual egress qdisc/DSCP/sysctls with applicable provider-owned knobs read back, network-agent control and enabled transport paths. |
| Audio, input, mic | Real-user 48 kHz playback/timing to client; keyboard/mouse/controller to fixture app and hotplug as supported, including portable app visibility. If enabled, actual mic fixture reaches the target recording source. The open/version preflight covers none of these deliveries. |
| Live state tracking | Allocation-confined observer *before* loading/attaching any collector, own-cgroup handling and namespace-aware process/parent identity. Correctly attributed native and nested fixture lifecycle/file mutations, negative controls and loss reconciliation; degraded `GetHealth` not sufficient. No host-wide BPF probe. |
| Portable applications | Production `noland-runtime doctor --json` plus representative nested Bubblewrap launch using assigned graphics, audio, input, selected affinity and ownership. No PRoot/native substitution. |
| Shared Storage, lifecycle, launcher | Authorized small existing-engine backup/restore/overlay fixture with integrity/ownership/finalization, normal app launch after stream readiness, and cancel/restart/budget/backup-before-destroy regression scenarios. |
| Release performance | Matched pinned KVM/Docker profile, client/GPU/load/route and median/tail timing with agreed acceptance limits; unrelated to a local environment pass. |

Do not enable a Docker profile from this directory. Image/supervisor work needs the pins and boundaries above; qualification needs actual allocation-scoped evidence from the shared pipeline.
