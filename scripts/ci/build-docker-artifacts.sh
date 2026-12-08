#!/usr/bin/env bash
# Build on native Ubuntu 24.04 x86-64 or ARM64 with Docker and Rust installed.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
arch=$(uname -m)
case "$arch" in
  x86_64) deb_arch=amd64; proot_sha=e3885742b77e3ebe6cf7fa8919d925fc3d33433b3b7d495a4ba4f0ec7ab6e93f ;;
  aarch64) deb_arch=arm64; proot_sha=dc87e02bbd233bb1739b5698bda0afe02f5f467df368486ae2af2c72a8d8823f ;;
  *) echo "Unsupported build architecture: $arch" >&2; exit 1 ;;
esac
dest="$root/streaming-images/vast-docker/bundled/linux-$arch"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$dest" "$work/sunshine"

# Sunshine needs nvcc at build time, but no GPU or driver on the builder.
docker run --rm -i -e DEBIAN_FRONTEND=noninteractive \
  -v "$root:/source:ro" -v "$work:/work" \
  nvidia/cuda:12.8.1-devel-ubuntu24.04@sha256:520292dbb4f755fd360766059e62956e9379485d9e073bbd2f6e3c20c270ed66 bash -se <<'BUILD'
apt-get update
apt-get install -y ca-certificates curl git dpkg-dev patchelf
mkdir /work/upstream
git -C /work/upstream init
git -C /work/upstream fetch --depth 1 https://github.com/LizardByte/Sunshine.git 14ffa6fdaa53f7b51512be2b3d24f3939695403c
git -C /work/upstream checkout --detach FETCH_HEAD
cd /work/upstream
bash scripts/linux_build.sh --step=deps --sudo-off --skip-cuda
sh /source/streaming-images/vast-docker/build-sunshine-x11.sh \
  /work/sunshine /work/noland-sunshine-x11-fixed.deb -DCMAKE_CUDA_ARCHITECTURES=75-virtual
chmod 644 /work/noland-sunshine-x11-fixed.deb
chown -R --reference=/work /work/sunshine /work/upstream /work/noland-sunshine-x11-fixed.deb
BUILD
test "$(dpkg-deb -f "$work/noland-sunshine-x11-fixed.deb" Architecture)" = "$deb_arch"
cp "$work/noland-sunshine-x11-fixed.deb" "$dest/"

# The relay also runs on Linux desktops. Build against an older glibc so
# packaging it does not raise the desktop's Ubuntu 22.04 baseline.
docker run --rm --user "$(id -u):$(id -g)" \
  -e HOME=/work -e CARGO_HOME=/work/cargo -e CARGO_TARGET_DIR=/work/relay \
  -v "$root:/source:ro" -v "$work:/work" \
  rust:1.94.1-bullseye@sha256:f4f82b80e5f2945fed4ba17af177c6d6be85d98cde38ff318fc7666ce4505617 \
  cargo build --locked --release --manifest-path /source/network-agent/Cargo.toml \
    --features docker-relay --bin noland-docker-relay
install -m 755 "$work/relay/release/noland-docker-relay" "$dest/noland-docker-relay-diagnostics"
cargo build --locked --release --manifest-path "$root/runtime-agent/Cargo.toml" --bin noland-runtime
install -m 755 "$root/runtime-agent/target/release/noland-runtime" "$dest/"

proot_commit=1a771365622d8596bc74406b793572ee8eeaee88
curl --fail --location --proto '=https' --proto-redir '=https' --max-time 120 \
  "https://codeload.github.com/selkies-project/proot-next/tar.gz/$proot_commit" -o "$work/proot.tar.gz"
printf '%s  %s\n' dfee23197c6e3a110a85ffe114d8b6a7e694241b282cfddf0a9ea460fa5bc99e "$work/proot.tar.gz" | sha256sum -c -
tar -xzf "$work/proot.tar.gz" -C "$work"
patch --batch --fuzz=0 -d "$work/proot-next-$proot_commit" -p1 < "$root/scripts/runtime/proot-storage-journal.patch"
cargo build --locked --release --manifest-path "$work/proot-next-$proot_commit/Cargo.toml" --bin proot
install -m 755 "$work/proot-next-$proot_commit/target/release/proot" "$dest/proot-audit"
curl --fail --location --proto '=https' --proto-redir '=https' --max-time 120 \
  "https://github.com/selkies-project/proot-next/releases/download/0.3.11/proot-$arch" -o "$dest/proot"
printf '%s  %s\n' "$proot_sha" "$dest/proot" | sha256sum -c -

case "$arch" in x86_64) machine='Advanced Micro Devices X86-64' ;; aarch64) machine='AArch64' ;; esac
for file in noland-docker-relay-diagnostics noland-runtime proot-audit proot; do
  LC_ALL=C readelf -h "$dest/$file" | grep -Eq "Machine:[[:space:]]+$machine$"
done
(cd "$dest" && sha256sum noland-sunshine-x11-fixed.deb noland-docker-relay-diagnostics proot noland-runtime proot-audit > SHA256SUMS)
