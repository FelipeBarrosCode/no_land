# Vast Docker streaming host — preflight only

This directory is **not** a buildable or launchable streaming image. It contains one local environment preflight and host fixtures. There is no Dockerfile, supervisor, adapter integration, template edit, publishing or admission logic. See the [current-dev KVM inventory](../../docs/plans/docker-full-pipeline-baseline-inventory.md) for effective policy, operation-by-operation recovery, and the probe design.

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
