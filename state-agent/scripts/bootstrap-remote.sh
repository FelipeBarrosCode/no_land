#!/usr/bin/env bash
# Build, enable, and start noland-state-agent on a disposable Linux instance.
set -euo pipefail
umask 022

SRC="${1:-/opt/noland/state-agent}"
BIN="${2:-/usr/local/bin/noland-state-agent}"
TARGET_USER="${3:-}"

export NOLAND_STATE_ROOT="${NOLAND_STATE_ROOT:-/var/lib/noland/state}"
export NOLAND_RUN_ROOT="${NOLAND_RUN_ROOT:-/run/noland}"
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"

install_build_dependencies() {
  if command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    export NEEDRESTART_MODE=l
    export NEEDRESTART_SUSPEND=1
    apt_update_ok=0
    for attempt in 1 2 3; do
      if apt-get -o DPkg::Lock::Timeout=600 update -qq; then
        apt_update_ok=1
        break
      fi
      echo "APT index refresh attempt $attempt failed; retrying because third-party mirrors can be temporarily inconsistent" >&2
      sleep 10
    done
    if [[ "$apt_update_ok" != "1" ]]; then
      echo "APT index refresh remained partially unavailable; continuing with verified cached indexes" >&2
    fi
    apt-get -o DPkg::Lock::Timeout=600 install -y -qq --no-install-recommends \
      build-essential ca-certificates clang curl libelf-dev llvm pkg-config zlib1g-dev
  elif command -v dnf >/dev/null 2>&1; then
    dnf install -y clang elfutils-libelf-devel gcc llvm make pkgconf-pkg-config zlib-devel curl ca-certificates
  elif command -v yum >/dev/null 2>&1; then
    yum install -y clang elfutils-libelf-devel gcc llvm make pkgconfig zlib-devel curl ca-certificates
  elif command -v zypper >/dev/null 2>&1; then
    zypper --non-interactive install clang gcc libelf-devel llvm make pkg-config zlib-devel curl ca-certificates
  elif command -v pacman >/dev/null 2>&1; then
    pacman -Syu --noconfirm --needed base-devel clang curl libelf llvm pkgconf zlib ca-certificates
  else
    echo "cannot install state-agent build dependencies: unsupported Linux package manager" >&2
    return 1
  fi
}

require_bpf_compiler() {
  local probe_object
  probe_object="$(mktemp /tmp/noland-bpf-probe.XXXXXX.o)"
  if ! printf 'int x;\n' | clang -target bpf -O2 -x c -c -o "$probe_object" - >/dev/null 2>&1; then
    rm -f "$probe_object"
    echo "installed clang does not provide the BPF backend required by noland-observer" >&2
    return 1
  fi
  rm -f "$probe_object"
}

require_ebpf_unit_support() {
  local cap_last systemd_version
  cap_last="$(cat /proc/sys/kernel/cap_last_cap 2>/dev/null || echo 0)"
  systemd_version="$(systemctl --version | awk 'NR == 1 { print $2 }')"
  if (( cap_last < 39 )); then
    echo "cannot install least-privilege eBPF unit: Linux 5.8+ with CAP_BPF/CAP_PERFMON is required" >&2
    return 1
  fi
  if (( systemd_version < 246 )); then
    echo "cannot install least-privilege eBPF unit: systemd 246+ is required for CAP_BPF" >&2
    return 1
  fi
}

find_bpf_object() {
  if [[ -n "${NOLAND_BPF_OBJECT:-}" && -f "$NOLAND_BPF_OBJECT" ]]; then
    printf '%s\n' "$NOLAND_BPF_OBJECT"
    return
  fi
  find "$SRC/target/release/build" -path '*/out/noland_observer.bpf.o' -type f -print -quit 2>/dev/null
}

check_prebuilt_compatibility() {
  local loader distro libc binary report
  case "$1" in
    x86_64) loader=/lib64/ld-linux-x86-64.so.2 ;;
    aarch64) loader=/lib/ld-linux-aarch64.so.1 ;;
    *) echo "Unsupported state-agent architecture: $1" >&2; return 1 ;;
  esac
  distro="$(sed -n 's/^PRETTY_NAME=//p' /etc/os-release 2>/dev/null | tr -d '"' || true)"
  libc="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
  if [[ ! -x "$loader" || "$libc" != glibc\ * ]]; then
    echo "Cannot load the bundled Linux $1 agents on ${distro:-this rental}: GNU glibc and its dynamic loader are required." >&2
    return 1
  fi

  # Resolve dependencies and required symbol versions without running any agent.
  # Check the whole bundle before replacing the running state agent.
  for binary in noland-state-agent noland-lifecycle-agent noland-network-agent noland-mic-receiver noland-runtime; do
    # Older development bundles can omit the optional companion binaries.
    [[ "$binary" == noland-state-agent || -f "$PREBUILT/$binary" ]] || continue
    if ! report="$("$loader" --list "$PREBUILT/$binary" 2>&1)"; then
      echo "Bundled $binary is incompatible with ${distro:-this rental} ($1, $libc)." >&2
      printf '%s\n' "$report" >&2
      echo "Use the CI remote-agent bundle built on Ubuntu 22.04 for $1." >&2
      return 1
    fi
  done
}

mkdir -p "$NOLAND_STATE_ROOT" "$NOLAND_RUN_ROOT"

ARCH="$(uname -m)"
PREBUILT="$SRC/prebuilt/$ARCH"
if [[ -f "$PREBUILT/agents.tar.gz" ]]; then
  # Client packages carry opaque archives to protect ELF bytes from linuxdeploy.
  # Expand only on the remote machine, then verify before installing anything.
  # Never restore the build machine's uid/gid or group/world write bits: the
  # lifecycle installer requires this shared workspace to remain root-trusted.
  tar --no-same-owner --no-same-permissions -xzf "$PREBUILT/agents.tar.gz" -C "$PREBUILT"
fi
if [[ -f "$PREBUILT/SHA256SUMS" ]]; then
  (cd "$PREBUILT" && sha256sum -c SHA256SUMS)
  check_prebuilt_compatibility "$ARCH"
  install -m 0755 "$PREBUILT/noland-state-agent" "$BIN"
  export NOLAND_BPF_OBJECT="$PREBUILT/noland_observer.bpf.o"
elif [[ ${NOLAND_REQUIRE_PREBUILT:-0} = 1 ]]; then
  echo "Bundled state agent and eBPF object missing for $(uname -m)." >&2
  exit 1
else
if ! command -v clang >/dev/null 2>&1 \
  || ! command -v cc >/dev/null 2>&1 \
  || ! command -v make >/dev/null 2>&1 \
  || ! command -v pkg-config >/dev/null 2>&1 \
  || ! pkg-config --exists libelf; then
  install_build_dependencies
fi
require_bpf_compiler

if ! command -v cargo >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
fi
cd "$SRC"
rustc --version
cargo --version
cargo build --locked --release -p noland-state-agent
install -m 0755 "$SRC/target/release/noland-state-agent" "$BIN"
fi

BPF_OBJECT="$(find_bpf_object)"
if [[ ! -f "$BPF_OBJECT" ]]; then
  echo "noland_observer.bpf.o not found; build on Linux with clang's BPF backend or set NOLAND_BPF_OBJECT" >&2
  exit 1
fi
install -d /usr/local/lib/noland
install -m 0644 "$BPF_OBJECT" /usr/local/lib/noland/noland_observer.bpf.o

if ! command -v systemctl >/dev/null 2>&1; then
  echo "systemd is required to grant CAP_BPF and CAP_PERFMON without CAP_SYS_ADMIN" >&2
  exit 1
fi
if [[ -f "$SRC/systemd/noland-state-agent.service" ]]; then
    require_ebpf_unit_support
    if [[ -n "$TARGET_USER" ]]; then
      TARGET_GROUP="$(id -gn "$TARGET_USER")"
      # The agent applies restores directly into the interactive user's home.
      # Running as uid 0 without CAP_DAC_OVERRIDE cannot access mode-0700 user
      # directories, and granting that capability would unnecessarily broaden
      # the agent's filesystem access. Migrate its private state instead and
      # run it as the target user with only the eBPF capabilities below.
      systemctl stop noland-state-agent.service >/dev/null 2>&1 || true
      mkdir -p "$NOLAND_STATE_ROOT" "$NOLAND_RUN_ROOT"
      chown -R "$TARGET_USER:$TARGET_GROUP" "$NOLAND_STATE_ROOT" "$NOLAND_RUN_ROOT"
      sed \
        -e "s|^ExecStart=|User=$TARGET_USER\nGroup=$TARGET_GROUP\nExecStart=|" \
        -e "s|Environment=NOLAND_HOME=/home/user|Environment=NOLAND_HOME=/home/$TARGET_USER|" \
        "$SRC/systemd/noland-state-agent.service" > /etc/systemd/system/noland-state-agent.service
    else
      cp "$SRC/systemd/noland-state-agent.service" /etc/systemd/system/noland-state-agent.service
    fi
    systemctl daemon-reload
    systemctl enable noland-state-agent.service >/dev/null 2>&1 || true
    systemctl restart noland-state-agent.service >/dev/null 2>&1 || systemctl start noland-state-agent.service
else
  echo "missing systemd unit at $SRC/systemd/noland-state-agent.service" >&2
  exit 1
fi

if ! systemctl is-active --quiet noland-state-agent.service; then
  systemctl --no-pager --full status noland-state-agent.service >&2
  exit 1
fi

install -d -o root -g root -m 0755 /opt/noland
ln -sfn "$SRC" /opt/noland/state-agent
chown -h root:root /opt/noland/state-agent

SOCKET_PATH="$NOLAND_RUN_ROOT/state-agent.sock"
for _ in $(seq 1 30); do
  if [[ -S "$SOCKET_PATH" ]]; then
    echo "STATE_AGENT_READY"
    exit 0
  fi
  sleep 1
  if ! systemctl is-active --quiet noland-state-agent.service; then
    echo "state-agent service stopped before RPC socket became ready" >&2
    systemctl --no-pager --full status noland-state-agent.service >&2 || true
    exit 1
  fi
done

echo "state-agent service is active but RPC socket did not appear at $SOCKET_PATH within 30 seconds" >&2
systemctl --no-pager --full status noland-state-agent.service >&2 || true
exit 1
