# Docker runtime parity: implementation and remaining adapters

This is a source audit and implementation status report, not an end-to-end qualification certificate. Docker remains development-only. KVM remains a separate supported execution backend; its WireGuard, driver/reboot, systemd and observer steps must not run inside an unprivileged rental container.

## Current session contract

- Same Ubuntu container supplied by Vast; no new OS installation.
- Dedicated non-root `noland-stream` account, home `/opt/noland/runtime/session`.
- KDE Plasma X11, private D-Bus/PulseAudio session, private Supervisor control.
- Assigned NVIDIA GPU; Xorg + saved EDID + NvFBC, NVENC, patched Sunshine XTEST input.
- Pinned SSH for management; mutually authenticated QUIC for fixed GameStream services.
- Original Vast desktop/user remains separate.

## Changes in this implementation pass

### Shared launcher UI

Docker Play now opens the existing Launch PC / library modal. Launch PC uses the paired Docker streaming path. Docker catalog viewing uses the new local read-only metadata adapter, without the KVM agent bootstrap or credential handoff. It automatically loads on open and distinguishes unavailable/not-checked reads from authenticated empty/available catalogs. Cloud metadata does not prove installation or restore readiness: target state stays Unknown and game actions remain disabled. Automatic artwork lookup is suppressed for this metadata-only view. Native game-launch/storage mutation entry points still reject VM bootstrap for Docker, including MCP. Unsupported storage buttons show an inline reason.

Files: `src/features/dashboard/DashboardScreen.tsx`, `src/features/launch-library/LaunchLibraryModal.tsx`, `src-tauri/src/commands/launch_library.rs`, `src-tauri/src/services/launch_library.rs`, `src-tauri/src/models/launch_library.rs`.

### Backend-owned provisioning

The confirmed Docker rental hands off to a detached backend job. The UI observes snapshots instead of starting a long-running pipeline on mount. Navigating away does not stop rental waiting or setup. Repeated Start attaches to the current job rather than queueing another install.

Jobs persist under `app-data/docker-provisioning-v1/<credential-fingerprint>/<instance-id>.json`. Records contain operation IDs, revisions, explicit stage completions, status, timestamps and bounded errors; no provider credentials, pairing PINs or private keys. Stop is operation-scoped and takes effect at a safe stage boundary. Resume revalidates/re-runs stages rather than trusting historic completion as a skip token. An unfinished job after app restart becomes Interrupted, requiring explicit Resume; jobs cannot execute while the app process is absent.

The orchestration mutex is held for reservation/release, not across SSH work. Provider and Sunshine credentials are captured for the authorized job and checked at boundaries/during work. Pairing reuse requires fresh authenticated app-list verification. The provisioning relay is temporary; Play creates a new session.

Limits: one-process admission (no cross-process lock); latest-attempt journal rather than full history; fast credential A→B→A changes need an explicit shared authorization-generation hook for strict revocation. Completed remote mutations are not rolled back on Stop, and the rental is not destroyed. Bounded mutating SSH work is drained; closing SSH is not assumed to stop a remote package manager.

Files: `src-tauri/src/services/docker_provisioning{,_jobs}.rs`, `docker_pairing.rs`, Docker command functions, `src/features/provisioning/{dockerProvisioning.ts,DockerProvisioningStatus.tsx}`.

### Development artifact resolution and Play stack abort (2026-12-03)

The captured Play failure was a fatal `tokio-rt-worker` stack overflow at 15:54:16, not a Sunshine or network error. Disassembly of the running debug build showed selected nested Play poll frames totaling 2,132,464 bytes before additional runtime frames, exceeding the default 2 MiB worker stack. Targeted heap boundaries now separate IPC dispatch, Docker startup work, shared KVM repair branches and reconnect work. Cancellation, serialization and cleanup ordering remain unchanged; worker stacks were not enlarged.

After rebuilding through `npm run tauri:dev`, the corresponding selected-frame subtotal is 552,912 bytes (74.1% smaller). The command future shrank from 86,632 to 360 bytes, and the startup `DockerPlayScope::run` future from 80,720 to 784 bytes. These are compiler/disassembly measurements, not runtime stack high-water marks or proof of live streaming success. Startup succeeded; a new user Play attempt remains required.

Provisioning previously required launcher-supplied artifact paths/pins, and the failed launch supplied a truncated Sunshine pin. The shared resolver now uses explicit override pairs when present, otherwise compiled-in pins with exact development/package resource locations. Both installation and the Linux x86-64 desktop relay use it; invalid explicit overrides fail without fallback. See [artifact preparation and packaging](../streaming-images/vast-docker/provisioning-artifacts.md). The rebuilt running app was verified to have none of the four artifact environment overrides. Release artifact packaging and native relay defaults for other platforms remain outstanding; this does not establish release-wide provisioning support.

Validation: native dev build and `git diff --check` passed; both local artifact SHA-256 values matched the compiled descriptors. No test suites, Docker commands, or automatic remote reprovisioning ran in this fix. Journal capture remains enabled for the next Resume/Play attempt.

### QUIC-aware stream startup and packet sizing

Docker now passes a native-only transport profile tied to a freshly prepared relay generation and loopback address. A profile can authorize only one native start. It forces WAN/remote semantics and bypasses loopback-based MTU inference/adaptive packet-cache reuse. Its conservative GameStream packet ceiling is 1024 bytes; smaller supported user values remain smaller. This is **packet sizing, not interface MTU discovery**. Persisted preferences are not overwritten.

The relay protocol requires 1090 bytes of QUIC application-datagram capacity: 1024 plus a conservative 64-byte framing reserve and two-byte service tag. Both peers check it after authentication and while forwarding. This is not measured path-MTU tuning or a claim that every codec/framing configuration is qualified.

Docker reconnect never reuses the old relay's UDP source pins. The command supervisor permits one automatic retry per explicit Play after an unexpected disconnect/video stall, when reconnect preferences allow it. The retry retains the original account, pairing identity and captured session preferences, revalidates the rental, and creates a fresh authenticated relay and one-use native transport profile. It does not automatically provision, re-pair, or retry initial startup failures. Delay is bounded to 0.5–5 seconds, preparation/start work to 120 seconds, and connection-event waiting to 30 seconds. Stop, window close, account change and replacement invalidate the session. Live dropout/reconnect validation remains outstanding.

A generation-owned Play admission lease lasts through streaming, reconnect and relay cleanup, so provisioning cannot replace a live Play relay. Window-close cleanup captures its owner and serializes teardown; a delayed close for an older session cannot tear down its replacement. These are source/build-validated safeguards, not a claim that concurrency scenarios have been exercised live.

Files: `src-tauri/src/services/docker_{play,stream_transport}.rs`, `src-tauri/src/moonlight/{adaptive_packet_size.rs,runtime/mod.rs}`, `src-tauri/src/commands/mod.rs`, `network-agent/src/docker_relay.rs`, `network-contracts/src/docker_stream.rs`.

The relay executable is pinned independently of the app. Source changes to relay checks require rebuilding and selecting a new artifact/pin; an already deployed artifact does not acquire them automatically.

### Automatic QUIC diagnostics

The desktop relay publishes bounded private-file diagnostics (8 KiB maximum, 250 ms read deadline) rather than exposing a public control listener. Readers check permissions, version, sequence and freshness. Session ownership prevents old diagnostics appearing as the current session's measurements. Reporting failure does not kill an otherwise active media session.

Connection Settings automatically refreshes visible Docker diagnostics every three seconds with no overlapping batches and ignores stale account responses. Fields include Quinn smoothed RTT, outbound QUIC sent/lost packet counters, maximum datagram capacity, cumulative oversize-media drops and state/failure. **Outbound lost packets are not inbound video loss or end-to-end input latency.** Missing/stale telemetry is reported rather than replaced with healthy zeroes. KVM repair/TURN controls are not presented as Docker controls.

Files: `network-agent/src/docker_relay{,_main}.rs`, `network-contracts/src/docker_stream.rs`, `src-tauri/src/services/docker_stream_transport.rs`, `src-tauri/src/commands/connection.rs`, `src/features/settings/SettingsScreen.tsx`, `src/lib/types.ts`.

### Shared video/audio defaults

An explicit Settings save now makes resolution, FPS, bitrate, codec, HDR/4:4:4 requests and host-audio defaults reach embedded Play. Effective precedence is embedded defaults → opted-in shared Settings → host overrides → session overrides. Existing installations keep their embedded defaults until that save; the persisted opt-in prevents an old default Force HEVC setting from silently breaking Windows playback. New shared preferences default to Automatic. Reconnect retains the original session's captured preferences.

Automatic negotiates HEVC then H.264 subject to support. Force requests remain single-codec requests, not silent fallback. Windows currently advertises H.264 only; forced AV1/HDR remain unsupported and 4:4:4 requests still negotiate 4:2:0. The decoder selector is now wired on Linux: Automatic tries hardware then permits software fallback; Software skips hardware candidates; Hardware forbids software fallback at startup and during playback. The merged policy reaches an additive Linux native start API without changing the public start-request layout. Terminal decoder failures reach the runtime actor for cleanup and are excluded from automatic reconnect. macOS/Windows retain their existing selection behavior and the shared selector remains disabled there. Existing saved values are preserved; previously opted-in Linux Settings now apply their saved decoder value. Codec negotiation is not hardware-capability-aware: Automatic codec plus Hardware decoding can choose HEVC and then fail on an H.264-only GPU. Choose H.264 explicitly in that case.

The embedded-default setter validates changes and explicitly rejects conflicting shared-field updates after opt-in, rather than claiming to save values which snapshot() would ignore. Host summary shows requested/effective configuration, not live negotiated statistics. New helper copy is currently English in all locale bundles; translation remains outstanding.

Files: `src-tauri/src/moonlight/application/preferences.rs`, `src-tauri/src/moonlight/infrastructure/persistence/state_repository.rs`, `src-tauri/src/models/app_state.rs`, preference commands, Settings and `src/features/dashboard/EmbeddedStreamPreferencesSummary.tsx`.

### Linux hidden-window decode suspension

GTK mapping/iconified state now drives an attachment-epoch-checked visibility command, independently of input focus. Visible but unfocused streams continue decoding. Hidden/minimized streams transition the pipeline to READY on the renderer pull thread, clear stale compressed state once, and keep draining/freeing incoming compressed units without decoding or acknowledging discarded IDRs. Resume requests a fresh keyframe and discards dependent frames until that IDR, rather than replaying the hidden backlog. Planned visibility transitions do not consume the failure-recovery budget. A dedicated Moonlight pull API permits draining before the initial IDR acknowledgement without weakening the existing playback API assertions.

This does not detect every case of a window fully covered by another application; unknown occlusion is not treated as hidden. The 8 MiB compressed limit and enqueue-based healthy-recovery reset remain unchanged. Intentional hidden-frame discards still share generic drop telemetry. Native dev compilation, TypeScript checking and whitespace checks passed; minimize/resume and forced-decoder success/failure are not live-qualified. No test suites or Docker ran.

### Docker Display and Restart desktop controls

The shared dashboard Display action now routes Docker to a container-specific adapter. Opening the modal performs a read-only inspection of the verified private runtime over the existing pinned SSH connection. It reports the actual output/mode, Xorg/Sunshine health, and separate desired/installed EDID hashes. Apply switches an already available X11 mode as `noland-stream`, verifies it, and saves the selection. It does not install EDID or restart Xorg; a mode absent from the installed X11 profile requires explicit re-provisioning. Saved modes are replayed on managed starts/restarts, not guaranteed after an independent Xorg crash. A valid saved selection bound to an older runtime is retained but ignored after re-provisioning.

Docker's reboot-equivalent is labelled **Restart desktop**, with an unsaved-work confirmation. It restarts the private supervisor's desktop program (KDE/audio/Sunshine), verifies health, and preserves pairing/configuration. If a container restart left the private supervisor absent or its workers stopped, it recovers those services first. The relay, container and provider host are not rebooted.

Play uses the same recovery path before creating its fresh relay. Healthy services remain running. Recovery validates the installed runtime, checks for surviving owned processes and active listeners, and only removes a confirmed stale private supervisor socket/PID file under the startup lock. Play retains lifecycle/orchestration admission through recovery.

Mutations require idle local Play/provisioning and an idle verified Sunshine session. They use lifecycle/admission guards, current-account ownership checks, bounded execution/output and existing runtime integrity checks. Once mutating SSH starts, account cancellation drains its bounded operation before releasing admission, discards its result, and never silently claims rollback. Ambiguous/unhealthy foreign state is not forcibly repaired. KVM keeps its existing behavior.

Files: `src-tauri/src/services/docker_display.rs`, display/reboot commands, `streaming-images/vast-docker/startup-sunshine-x11.py`, `src/features/shared-storage-manager/InstanceCardActions.tsx`, `src/features/dashboard/InstanceDisplayModal.tsx`, `src/store/appStore.ts`.

On 2026-12-05, Restart recovered the missing private supervisor and its workers on rental `64146781`. Display inspection then reported **DP-0, 2940×1848 at 60 Hz, Xorg active, Sunshine active**, with matching desired/installed profile hashes. The deployment also corrected permissions on three root-owned diagnostic logs and explicitly migrated the recognized old PipeWire min-quantum setting. Eleven isolated recovery tests passed locally and on Linux. Live mode switching and end-to-end Play remain separate checks.

### Linux input focus recovery

The SDL bridge and Tauri previously changed capture independently. A delayed SDL blur could undo Tauri's restoration, while SDL focus gain restored only the focus flag; cached capture state also treated unchecked SDL grabs as successful. Linux now pumps SDL in bounded batches on the UI/video owner thread, with at most one scheduled callback and lifecycle-generation checks. Capture intent is separate from applied capture: blur suspends it, verified return restores it, and an explicit release stays released until a focused click or explicit capture request.

Focus reconciliation uses refreshed SDL state and native X11 focus, including child windows. Focus-boundary/backlogged input batches are discarded, grab errors are reported, and restoration retries are bounded. Linux install/capture/teardown share the UI owner; macOS/Windows retain their existing paths. Transition logs omit keys and coordinates.

Follow-up keyboard diagnosis found a missing subscription: SDL 2.30.10 `X11_CreateWindowFrom` wraps the GTK window without selecting keyboard/focus events (unlike `X11_CreateWindow`). The live stream window's event mask lacked key press/release subscriptions. The Linux bridge now explicitly selects nonexclusive keyboard/focus events on SDL's own X11 connection, verifies the applied mask, and restores that connection's prior mask on teardown. GTK's selections are not replaced. A one-time log marks the first captured keyboard event forwarded, without logging the key itself. Live remote typing remains a separate verification step. A further audit added the missing pointer motion/release, enter/leave and structure subscriptions for absolute input and resize tracking. Uncaptured button presses are selected only when not owned by another X11 client; the conflict check and selection share a short server transaction. A conflict is logged rather than disabling keyboard/armed capture or stealing GTK's event selection. Per-client event masks are restored on teardown.

This fixes native admission/capture ordering, not the separate Rust input-worker queue contract. Already queued input is not generation-invalidated by this change, and reliable release/barrier behavior under queue saturation still needs adaptation. Repeated live Alt-Tab/minimize/re-entry, explicit release, window replacement and remote delivery remain validation items. SDL's X11 window-grab implementation can itself retry for up to five seconds; the application-level retry count does not bound that UI stall. Late duplicate focus notifications can also cause an extra release/discard cycle. Neither issue should be described as live-qualified merely because the build passes.

Read-only session verification after the input reports confirmed that the managed Xorg process, Sunshine and KDE all use display `:190`; Sunshine/KDE share UID 996, `/opt/noland/runtime/Xauthority`, the managed home/runtime directory and private Pulse endpoint. `xdpyinfo` succeeded as the Sunshine user with XTEST, NV-CONTROL and NV-GLX present. The local client uses its own X11/XWayland display; that does not need to have the same display number as the rental. At that inspection the rebuilt local app had no active stream window, so no new focus-return behavior was observed. The latest native build and whitespace checks passed; no test suite ran.

A further local-input audit identified two remaining paths: SDL starts text input by default, allowing its local IBus/Fcitx integration to consume physical keys whose text commits this bridge does not forward; and X11 LeaveNotify can clear SDL mouse focus while relative mode stays enabled, causing XI2 motion to carry a zero window ID. The Linux bridge now stops SDL text input while installed (restoring the prior enabled state on teardown when sharing SDL video), and treats missing mouse focus during focused relative capture as a release/reconcile boundary. It does not admit zero-window events or take a keyboard grab. Five-second aggregate diagnostics count key/motion ingress before filtering, wrong-window events, discarded boundary batches and mouse-focus losses, alongside Rust callback/send totals and send errors. No keys, text or coordinates are logged. These changes still require live remote typing and window-switch recovery validation; they are not evidence of successful remote delivery.

Follow-up live counters after disabling text input still showed zero SDL keyboard ingress, while 1,629 relative-mouse send attempts completed without reported send errors. Mouse forwarding also resumed after roughly 35 seconds unfocused; this does not rule out intermittent recovery failures. The journal separately recorded compressed-video backlog/reset, so apparent input delay cannot yet be attributed entirely to input acquisition. Controller startup reported zero detected joysticks; controller polling is separate from the SDL keyboard event bridge.

Linux keyboard acquisition now uses GTK press/release signals on the owning stream window, not SDL's separate X11 connection. UI-thread-local signal handlers are disconnected on replacement/uninstall/failure and reject stale installation generations. Standard Xorg/XWayland evdev hardware positions map to protocol virtual keys (including separate left/right modifiers); custom XKB keycode maps remain unqualified. Native admission still requires armed/applied capture, refreshed actual focus and no pending boundary. It suppresses repeated presses, resets physical held-key tracking on capture release, and preserves Ctrl+Alt+Shift+Q/Z release. SDL keyboard forwarding is disabled on Linux to prevent duplicate delivery. Five-second GTK ingress/rejection/unmapped counts contain no key values. The native dev build passed and the app relaunched; remote typing and repeated long window switches remain to be verified. No test suites or remote reprovisioning ran.

Latest live session confirmed GTK keyboard forwarding (132 key callbacks/send attempts before window switching, with no send errors). Focus-return logs also showed redundant release/reapply sequences: delayed GTK notifications and queued SDL focus gains could reset capture that had just been restored. Notifications now ignore already-reconciled/stale focus states; the pump retains loss boundaries but does not reset again for a duplicate gain. Repeated long window-switch recovery remains unverified, and compressed-video backlog remains a separate unresolved issue.

### Native stream sizing and statistics follow-up

The Linux statistics updater previously discarded the asynchronous `set_overlay_text` future, so no text update reached the renderer. Updates and clears are now awaited. The measured stream window already matched the 1920×1080 local display, but the renderer could retain its initial pre-fullscreen rectangle. Resize/scale-factor events now send a dedicated resize command with attachment epoch, surface identity and window-liveness checks at actor consumption. Detach invalidates the lease; resizing cannot reattach a stale surface. Native resizing uses a retained sink reference and coordinates with pipeline replacement. These fixes preserve aspect ratio and preferences; visible overlay/fullscreen behavior still needs user verification.

### Native desktop application launchers

Live investigation found that the provider image's application entries prepend `vglrun`, which tries to use the provider display `:0`. The managed NVIDIA desktop uses authenticated display `:190`. A bounded Konsole launch reproduced `Could not open display :0` with the wrapper and succeeded without it; this was not a home/Xauthority ownership failure.

Provisioning now installs session-local overrides for root-owned regular system desktop files with a simple leading `vglrun` command, preserving arguments/actions and leaving global provider launchers untouched. Existing user overrides and symlinks remain untouched. KDE's menu cache refreshes automatically, including for an already-existing Chrome override. Konsole alone receives `SHELL=/bin/bash` in its launcher because the private account remains `nologin` and the session has no SHELL; only an exact previous generated Konsole entry can be upgraded.

The repair was applied to the running session without restarting the desktop, Sunshine or Xorg: 210 additional launcher overrides were created, then the exact generated Konsole override was upgraded. Native Chrome created an X11 window with a disposable profile; its existing profile also stayed running during a bounded startup diagnostic. Chrome emitted system-bus and DRM allocation warnings, so this is not a claim that its GPU acceleration is fully healthy. The corrected terminal remained running instead of immediately exiting. Actual menu clicks after the cache refresh still need user confirmation.

A bounded live Bubblewrap namespace probe as managed UID 996/GID 989 failed with `No permissions to create new namespace`. This proves the current rental cannot run the required nested namespace setup as the desktop user, but does not identify whether seccomp or another host policy is responsible. No runtime installation or dead shortcut was added, and no unconfined fallback was used. Namespace-capable provider configuration is required before the existing isolated runtime can be qualified here.

The missing **No Land Runtime** shortcut is separate: Docker provisioning does not install the portable-runtime companion, and `/usr/local/bin/noland-runtime` was absent on the inspected rental. Its current KVM installer/launcher assumes `:0`, KVM authority/audio paths, login-shell execution and a qualified nested Bubblewrap environment. Do not create a dead shortcut or remove backend guards. Its shortcut writer also ignores custom `XDG_DATA_HOME`, which must be addressed as part of the container runtime adaptation.

Validation in this increment: in-memory Python syntax compilation (including the extracted repair literal), bounded live application diagnostics, successful user-scoped launcher/cache repair, and whitespace checks. No test suite or local Docker execution. The running desktop was repaired directly; the modified embedded provisioning script takes effect in the next native rebuild.

### Automatic Docker application-runtime provisioning (2026-12-05)

The Docker pipeline now includes `InstallAppRuntime` after the managed desktop
starts and before default applications. It uploads a checksum-verified embedded
source bundle, builds the locked companion with Rust 1.94.1, prepares the separate
Ubuntu 24.04 userspace image, publishes the managed session descriptor, and creates
the **No Land Runtime** shortcut in the managed user's XDG data directory.
The stage succeeds only when the companion's live doctor reports
`validated-session` with every check passing.

The existing container PRoot adapter supplies this runtime; the older
Bubblewrap-only limitation described above is historical. The installer retains
matching companion/image builds for Resume, reruns qualification, and writes
private diagnostics to `/opt/noland/runtime/control/runtime-install.log`.
Provisioning prepares compiler, download and GTK launcher dependencies. A failed
installation blocks completion rather than reporting a ready application runtime.
The exact embedded-source installer succeeded on rental `64267494` after the
Hookshot restore measurement. All eight doctor checks passed: CPU access, glibc,
newer-glibc symbol, X11, OpenGL, Vulkan, audio, and rendered surface. NVIDIA
RTX 4000 Ada rendering produced ~59.8 FPS. GTK launcher dependencies were installed
and the managed-XDG shortcut was created. This validates the installer on an
existing rental; a fresh full provisioning run remains untested.
The frontend build, 20 instance-control tests, nine prerequisite tests, nine
artifact-transport tests (including failed runtime qualification), and embedded
runtime bundle/provisioning Rust tests passed. A broader service run passed
359/361 tests; existing country-filter and SSH-identity fixture expectations
failed in `vast_api` and Shared Storage `browse`, outside this change.

### VM-only operation guards
Connection repair, portable-runtime installation and storage actions cannot install KVM agents into Docker. Docker status does not present stale WireGuard endpoints. Global TURN setting changes do not enable or stop VM agents for Docker.

## Feature matrix

| Feature | Docker status | Required remaining work |
| --- | --- | --- |
| Launch PC prompt | Implemented using shared modal | Live UI/launch validation after this pass |
| Display controls | Read-only status live-verified; available-mode apply and saved selection wired | Live mode-change/restart validation; EDID replacement remains explicit provisioning |
| Restart desktop | Missing private supervisor/workers recovered and health verified live | Active-stream refusal and repeated healthy restart need live qualification |
| Sunshine/Moonlight pairing | Shared protocol, pinned server identity, authenticated app-list check | Reconnect and repair qualification |
| Video/audio preferences | Explicit Settings opt-in, shared/host/session precedence and backward-compatible defaults | Live validation on each supported platform; translate new help copy |
| Video/audio optimizations | Shared native media pipeline | Measure and correct remaining decoder/render backlog; no performance-parity claim |
| Basic packet size safety | Explicit QUIC profile, conservative ceiling and capacity telemetry | Live payload probes and path-specific cache; not measured interface-MTU tuning |
| Automatic reconnect | One bounded fresh-relay retry per Play; generation-scoped teardown/admission | Live disconnect, Stop, close, account-switch and replacement validation |
| Cloudflare TURN | Per-rental Docker route selection and automatic fallback, desktop-side UDP allocation | Live Cloudflare validation, comparison with direct QUIC, and release artifact qualification |
| Shared Storage catalog | Local read-only Unix adapter wired; metadata-only UI and request cancellation; checksum-verified rclone prepared on this development host | Configure an active connection/existing repository key for live read validation; release rclone packaging, Windows/SFTP support, bounded history recovery |
| Shared Storage backup/restore | Not implemented | Container service, session/root mapping, approved credential handoff, observer confinement and transactional restore |
| Automatic game launch | Not implemented | Dynamic session/target verification and single lifecycle reservation |
| Portable runtime | Guarded/unsupported | Dynamic display/auth/audio contract, nested namespace/Bubblewrap validation, non-login execution |
| Remote microphone | Deferred at the user's request; remains guarded/unsupported | Excluded from the current adaptation milestone |
| Network-agent | KVM version deliberately not installed; private QUIC metrics wired | Live telemetry validation and additional bounded probes without wg0/NET_ADMIN |
| State observer | KVM observer deliberately not installed | Allocation-confined observation strategy and honest degraded coverage |
| Lifecycle auto-backup/shutdown | Not implemented | Verified backup plus XTEST-compatible activity and provider stop semantics |
| Feedback | Enrollment/journals separate; Docker frames not enabled | Consent-preserving Docker measurement and qualification evidence |
| Provision independent of UI navigation | Implemented | Live cancellation/restart/account-switch validation; explicit auth-generation hook |

## Shared Storage: full pipeline adaptation requirements

See [the staged adaptation plan and implementation status](plans/docker-shared-storage-adaptation.md). The read-only local catalog increment is implemented; snapshot/restore and credential transfer remain disabled. The container root adapter currently exists only as a compiled pure planning contract, not native filesystem verification or approval.

### Do not reuse the loader unchanged

The KVM launch-library path calls `list_agent_app_records` → `ensure_state_agent` → discovery, then optionally runtime registry and cloud-catalog RPC. `ensure_state_agent` can install/start the agent. Cloud listing can provision rclone and hand provider sessions/repository keys to the rental. Therefore catalog loading is neither a pure read nor a harmless UI operation.

Split discovery, catalog access, installation and credential authorization. Keep `unknown` distinct from `missing`, and `notChecked` distinct from `empty`.

### Session/home/XDG mapping

The state core excludes **all `/opt/noland`** as internal infrastructure, including this desktop's home. Merely passing `NOLAND_HOME` will not fix tracking. Conversely, permitting all `/opt/noland` would include infrastructure and credentials. Introduce narrowly approved application/data roots with explicit exclusions, or plan an authorized home/data migration. Do not move user data silently.

Current logical roots assume `.config`, `.local/share`, `.cache`; this session uses `config`, `data`, `cache`. The bootstrap assumes `/home/<user>` and discovery omits this custom XDG data-home. Cross-backend restoration needs explicit logical-root mapping, not path-string substitutions. Do not assume `/workspace` is persistent, mounted, owned, or safe to scan recursively.

Relevant source: `state-agent/crates/noland-state-core/src/{paths,logical_path}.rs`, `state-agent/crates/noland-discovery/src/desktop.rs`, `state-agent/scripts/bootstrap-remote.sh`.

### Agent and observer

The state daemon starts its observer before discovery/RPC. The current production observer is eBPF/libbpf, requires BPF/PERFMON capability, and assumes process/cgroup identities that need namespace-aware allocation confinement. Fanotify is not an implemented fallback in this checkout. Do not attach a host-wide observer to a shared provider kernel or report coverage merely because RPC is healthy.

A container adapter needs a private supervisor service, explicit owner/home/XDG/read/write roots, pinned SSH/private RPC, approved secret handoff, and bounded observer/reconciliation semantics with honest coverage. API compatibility is not proof of confinement.

### Restore/launch ordering to preserve

Verify target → restore complete application to COMPLETED → apply personal overlay to COMPLETED → reload/reverify target → launch desktop → dispatch application. Never substitute READY_TO_LAUNCH for completed restoration. Unknown is not missing; a personal-only bundle cannot restore an absent game.

The current library launch holds a lifecycle reservation and Docker Play acquires another. Use one reservation owner plus an internal already-reserved path; do not remove exclusion to bypass this conflict. Execute as the dedicated non-login user with validated display, Xauthority, XDG, private D-Bus and Pulse endpoints.

### Portable runtime and lifecycle agents

The runtime contract fixes KVM display/auth paths and conventional Pulse locations; its helper uses privileged KVM assumptions and `sudo -i`. Container support requires a real dynamic session descriptor and validation of nested namespaces/Bubblewrap, not an unconfined fallback.

The lifecycle agent's fallback activity source reads Sunshine Linux input devices. XTEST does not provide those devices: absence must not be interpreted as user inactivity. Automatic shutdown must remain tied to authenticated activity, verified backup and explicit provider-stop behavior.

## Microphone adaptation boundary

Microphone forwarding is not a small UI toggle. Existing local capture/Opus and receiver processing can be reused, but Docker needs an active-stream-owned consent lifecycle, a private PulseAudio pipe source, configurable receiver paths, a pinned receiver artifact, and authenticated QUIC RTP plus an explicit RTCP return route. The sender's transmit and receive ports differ. Mic payloads must also respect the relay budget rather than assuming its current 1200-byte allowance fits. Session teardown and stale-generation rejection must be verified together. Do not expose the desktop monitor as the user's microphone or add unauthenticated UDP ports as a partial implementation.

## Cloudflare TURN adaptation

Official documentation: https://developers.cloudflare.com/realtime/turn/ (reviewed during this pass).

Cloudflare offers UDP, TCP and TLS client transports. Outside use with its SFU, documented pricing is $0.05 per realtime GB outbound to the TURN client. Allocation limits include packet and data rates; packet drops occur at limits. A successful credential API check is not a transport reachability test.

The Docker prototype uses the existing Cloudflare credential generator and creates
a desktop-side UDP allocation in `noland-docker-relay`. QUIC still authenticates
both peers, with the same GameStream service allowlist and mapped rental UDP
port. The TURN adapter uses an exact rental peer tuple and a 1200-byte QUIC UDP
payload budget. Provisioning and pairing continue to use direct QUIC. KVM keeps
its existing WireGuard TURN bridge.

Connection Settings saves **Automatic**, **Direct QUIC**, or **Cloudflare TURN**
per Docker rental. Automatic tries Direct QUIC first and tries TURN if the
direct route cannot connect and TURN is enabled. After an unexpected disconnect,
the automatic reconnect can try the other route first. Changing the preference
preserves the active stream and applies on the next connection. The active route
is displayed separately from the saved preference. Live route migration is not
implemented.

Enable and validate Cloudflare TURN in Connection Settings before selecting it.
The Apple Silicon desktop artifact includes the TURN adapter. Other development
desktops can build the `noland-docker-relay` binary with the `docker-relay`
feature and use the `NOLAND_DESKTOP_RELAY_ARTIFACT` /
`NOLAND_DESKTOP_RELAY_SHA256` override pair. The rental relay does not need an
update. TCP/TLS TURN remains outside this UDP implementation.

## Docker Sunshine settings

Settings → Server reads the selected rental's Sunshine configuration via the
existing pinned SSH control path. Inside the container, it makes an authenticated
loopback `GET /api/config`; no management port is proxied by QUIC. Credentials
travel on stdin and only the NVENC preset and FEC percentage leave the rental.
Save and reset are explicit restart actions and are refused during an active
stream. The managed controller atomically replaces the config, preserves the
digest-verified provisioning settings and pairing state, and verifies the change
after restart, rolling it back on verification failure.

## Validation boundary

Use host tools only. No local Docker and no test suites without renewed user authorization. A successful app build/typecheck establishes compilation, not remote provisioning, storage integrity, TURN reachability or performance parity. Record live validation separately, including cancellation, app restart, account switch, expired allocation, packet-boundary behavior, reconnect, restore integrity and delivered frames/input/audio.

Latest host validation (2026-12-03): TypeScript `tsc --noEmit` passed; tracked-file `git diff --check` passed; the existing `npm run tauri:dev` watcher completed the final native build and launched the rebuilt executable (binary newer than the modified native sources). No test suite or local Docker ran. The diagnostic relay release artifact was built earlier in this pass, but no new remote artifact installation or live stream/dropout qualification was performed. No storage upload, restore, new rental, or cloud deployment was performed.
