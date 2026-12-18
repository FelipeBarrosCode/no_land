#!/usr/bin/env bash
# Provision the application companion on an existing managed Docker rental.
# Builds a separate image; no host packages or desktop services change.
set -euo pipefail
umask 022
instance=${1:?Expected rental ID required}
source_sha=${2:?Source archive digest required}
[[ "$instance" =~ ^[0-9]+$ && "$source_sha" =~ ^[a-f0-9]{64}$ ]]
[[ $(id -u) = 0 && $(uname -m) = x86_64 && -f /.dockerenv ]]
source_root=$(cd "$(dirname "$0")/../.." && pwd)
runtime=/opt/noland/runtime
proot=/opt/noland/tools/proot-next/proot
proot_audit=/opt/noland/tools/proot-next/proot-audit

python3 - "$instance" "$runtime" <<'PY'
import json,os,pwd,re,stat,sys
from pathlib import Path
instance,root=sys.argv[1],Path(sys.argv[2])
for path in [Path('/opt'),Path('/opt/noland'),root,root/'control']:
 m=path.lstat()
 assert stat.S_ISDIR(m.st_mode) and m.st_uid==0 and not m.st_mode&0o022
m=json.loads((root/'manifest.json').read_text())
assert str(m['instance_id'])==instance and m['display'].startswith(':')
name=m.get('user','noland-stream')
assert isinstance(name,str) and re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}',name)
u=pwd.getpwnam(name)
assert u.pw_uid==m['uid'] and u.pw_gid==m['gid'] and u.pw_dir==str(root/'session')
fd=os.open(root/'control/runtime-install.log',os.O_WRONLY|os.O_CREAT|os.O_APPEND|os.O_NOFOLLOW|os.O_NONBLOCK,0o600)
try:
 s=os.fstat(fd)
 assert stat.S_ISREG(s.st_mode) and s.st_uid==0 and s.st_nlink==1 and not s.st_mode&0o022
 os.fchmod(fd,0o600)
finally: os.close(fd)
print('Verified managed rental',instance,'display',m['display'],flush=True)
PY
exec >> "$runtime/control/runtime-install.log" 2>&1
exec 9>"$runtime/container-install.lock"
flock -n 9 || { echo 'Another runtime installation is active.' >&2; exit 1; }
work=$(mktemp -d "$runtime/.container-install-XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
build_root=/opt/noland/runtime-build
python3 - "$build_root" <<'PY'
import os,stat,sys
from pathlib import Path
p=Path(sys.argv[1]);p.mkdir(mode=0o700,exist_ok=True)
s=p.lstat()
assert stat.S_ISDIR(s.st_mode) and s.st_uid==0 and not s.st_mode&0o077
PY
export CARGO_HOME="$build_root/cargo" RUSTUP_HOME="$build_root/rustup"
export CARGO_TARGET_DIR="$build_root/target"
build_companion=true
if [[ -f /usr/local/bin/noland-runtime && ! -L /usr/local/bin/noland-runtime &&
      -f "$proot_audit" && ! -L "$proot_audit" &&
      $(stat -c '%u' /usr/local/bin/noland-runtime) = 0 &&
      $(stat -c '%u' "$proot_audit") = 0 &&
      -z $(find /usr/local/bin/noland-runtime -maxdepth 0 -perm /022 -print) &&
      -z $(find "$proot_audit" -maxdepth 0 -perm /022 -print) &&
      $(cat "$runtime/companion-source.sha256" 2>/dev/null || true) = "$source_sha" &&
      $(sha256sum "$proot_audit" | cut -d' ' -f1) = "$(cat "$runtime/companion-proot-audit.sha256" 2>/dev/null || true)" &&
      $(sha256sum /usr/local/bin/noland-runtime | cut -d' ' -f1) = "$(cat "$runtime/companion-binary.sha256" 2>/dev/null || true)" ]]; then
  build_companion=false
fi

companion_binary="$source_root/prebuilt/noland-runtime"
audit_binary="$source_root/prebuilt/proot-audit"
# Source-only development checkouts use the pinned compiler in private staging.
if [[ "$build_companion" = true && ! -d "$source_root/prebuilt" ]]; then
rust_version=1.94.1
rust_archive="rust-$rust_version-x86_64-unknown-linux-gnu.tar.xz"
toolchain="$build_root/toolchain-$rust_version"
if [[ ! -f "$toolchain/source.sha256" ]]; then
  [[ ! -e "$toolchain" ]]
  curl --fail --location --proto '=https' --proto-redir '=https' --max-time 600 \
    "https://static.rust-lang.org/dist/$rust_archive" -o "$work/$rust_archive"
  curl --fail --location --proto '=https' --proto-redir '=https' --max-time 60 \
    "https://static.rust-lang.org/dist/$rust_archive.sha256" -o "$work/rust.sha256"
  (cd "$work" && sha256sum --check rust.sha256)
  tar -xJf "$work/$rust_archive" -C "$work"
  "$work/${rust_archive%.tar.xz}/install.sh" --prefix="$toolchain" \
    --components=rustc,cargo,rust-std-x86_64-unknown-linux-gnu --disable-ldconfig
  cp "$work/rust.sha256" "$toolchain/source.sha256"
fi
export PATH="$toolchain/bin:$PATH"
[[ $(rustc --version) == "rustc $rust_version "* ]]
# The desktop emits deterministic archive timestamps. Cargo's cached dep-info
# uses mtimes, so refresh the reviewed inputs before sharing the build cache.
find "$source_root/runtime-agent" "$source_root/runtime-contracts" \
  "$source_root/runtime-images" -type f -exec touch -- {} +
nice -n 10 cargo build --locked --release --jobs 2 --manifest-path "$source_root/runtime-agent/Cargo.toml"
proot_commit=1a771365622d8596bc74406b793572ee8eeaee88
proot_src_sha=dfee23197c6e3a110a85ffe114d8b6a7e694241b282cfddf0a9ea460fa5bc99e
curl --fail --location --proto '=https' --proto-redir '=https' --max-time 120 \
  "https://codeload.github.com/selkies-project/proot-next/tar.gz/$proot_commit" -o "$work/proot-src.tar.gz"
printf '%s  %s\n' "$proot_src_sha" "$work/proot-src.tar.gz" | sha256sum --check --status
tar -xzf "$work/proot-src.tar.gz" --no-same-owner -C "$work"
proot_source="$work/proot-next-$proot_commit"
patch --batch --fuzz=0 -d "$proot_source" -p1 < "$source_root/scripts/runtime/proot-storage-journal.patch"
 nice -n 10 cargo build --locked --release --jobs 2 --manifest-path "$proot_source/Cargo.toml"
 companion_binary="$CARGO_TARGET_DIR/release/noland-runtime"
 audit_binary="$CARGO_TARGET_DIR/release/proot"
fi

# Development image built on this rental. Inventory records the resolved package
# versions; it is not advertised as a reproducible published release.
base=ubuntu-base-24.04.3-base-amd64.tar.gz
base_sha=6bc2cde3930ad088b3bb46fa45279e96d25bc3810f209850ecbe4722711874f9
recipe_sha=$({ printf '%s' "$base_sha"; cat "$source_root/runtime-images/ubuntu24/packages.txt" \
  "$source_root/runtime-images/ubuntu24/glibc-probe.c"; printf 'container-image-v2'; } | sha256sum | cut -d' ' -f1)
image_id="ubuntu24-container-${recipe_sha:0:16}"
image="$runtime/images/$image_id"
[[ ! -L "$runtime/images" ]]
install -d -m 755 "$runtime/images"
if [[ ! -d "$image" ]]; then
  curl --fail --location --proto '=https' --proto-redir '=https' --max-time 900 \
    "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/$base" -o "$work/base.tar.gz"
  printf '%s  %s\n' "$base_sha" "$work/base.tar.gz" | sha256sum --check --status
  stage="$work/image"
  mkdir "$stage"
  tar --extract --gzip --no-same-owner --file "$work/base.tar.gz" --directory "$stage"
  mkdir -p "$stage/etc/ssl/certs" "$stage/usr/local/bin" "$stage/dev" "$stage/proc" "$stage/tmp"
  chmod 1777 "$stage/tmp"
  cp /etc/ssl/certs/ca-certificates.crt "$stage/etc/ssl/certs/"
  cp -L /etc/resolv.conf "$stage/etc/resolv.conf.noland-new"
  mv "$stage/etc/resolv.conf.noland-new" "$stage/etc/resolv.conf"
  printf '#!/bin/sh\nexit 101\n' > "$stage/usr/sbin/policy-rc.d"
  chmod 755 "$stage/usr/sbin/policy-rc.d"
  # Probe capabilities instead of assuming that container root can build images.
  # Native chroot avoids PRoot syscall emulation during dpkg file replacement.
  # These are private image devices, never host mounts or driver changes.
  if mknod "$stage/dev/null" c 1 3 && chroot "$stage" /usr/bin/true; then
    chmod 666 "$stage/dev/null"
    for spec in 'zero 1 5' 'random 1 8' 'urandom 1 9'; do
      read -r name major minor <<< "$spec"
      mknod -m 666 "$stage/dev/$name" c "$major" "$minor"
    done
    guest=(chroot "$stage" /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin
      HOME=/root LANG=C.UTF-8 DEBIAN_FRONTEND=noninteractive)
  else
    guest=(env PROOT_THREADS=1 "$proot" -0 -r "$stage" -b /proc:/proc -b /dev:/dev
      -b /etc/resolv.conf:/etc/resolv.conf -w / /usr/bin/env -i
      PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root LANG=C.UTF-8 DEBIAN_FRONTEND=noninteractive)
  fi
  "${guest[@]}" apt-get update
  mapfile -t packages < <(grep -vE '^\s*(#|$)' "$source_root/runtime-images/ubuntu24/packages.txt")
  "${guest[@]}" apt-get install -y --no-install-recommends "${packages[@]}" gcc libc6-dev
  cp "$source_root/runtime-images/ubuntu24/glibc-probe.c" "$stage/tmp/noland-glibc-probe.c"
  "${guest[@]}" gcc -O0 -fno-builtin -Wall -Werror /tmp/noland-glibc-probe.c -o /usr/local/bin/noland-glibc-probe
  "${guest[@]}" /usr/local/bin/noland-glibc-probe
  "${guest[@]}" dpkg-query -W '-f=${binary:Package}\t${Version}\t${Architecture}\n' > "$stage/noland-packages.tsv"
  "${guest[@]}" apt-get clean
  rm -f "$stage/tmp/noland-glibc-probe.c"
  mkdir -p "$stage/app" "$stage/home/runtime" "$stage/opt/noland-driver" \
    "$stage/run/noland" "$stage/tmp/.X11-unix" "$stage/dev/shm"
  for name in hosts resolv.conf localtime; do
    if [[ -f "/etc/$name" ]]; then
      cp -L "/etc/$name" "$stage/etc/$name.noland-new"
      mv -f "$stage/etc/$name.noland-new" "$stage/etc/$name"
    fi
  done
  printf '%s\n' "$recipe_sha" > "$stage/etc/noland-runtime-complete"
  chmod 755 "$stage"
  mv "$stage" "$image"
fi
[[ $(cat "$image/etc/noland-runtime-complete") = "$recipe_sha" ]]

# Publish the companion and metadata only after its image and tests succeed.
install -d -m 755 /etc/noland-runtime
[[ ! -L /etc/noland-runtime ]]
printf '{"id":"%s","profile":"ubuntu24-x86_64","baseSha256":"%s","recipeSha256":"%s","developmentImage":true}\n' \
  "$image_id" "$base_sha" "$recipe_sha" > "$work/image.json"
install -o root -g root -m 644 "$work/image.json" /etc/noland-runtime/image.json.new
mv /etc/noland-runtime/image.json.new /etc/noland-runtime/image.json
python3 - "$source_root" <<'PY'
import importlib.util,json,pwd,sys
from pathlib import Path
p=Path(sys.argv[1])/'streaming-images/vast-docker/startup-sunshine-x11.py'
spec=importlib.util.spec_from_file_location('startup',p)
m=importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
meta=json.loads(m.read_private(m.ROOT/'manifest.json'))
m.ensure_runtime_session_descriptor(pwd.getpwnam(meta.get('user','noland-stream')),meta)
PY
if [[ "$build_companion" = true ]]; then
for dir in /opt/noland/tools /opt/noland/tools/proot-next; do
  [[ -d "$dir" && ! -L "$dir" && $(stat -c '%u' "$dir") = 0 &&
        -z $(find "$dir" -maxdepth 0 -perm /022 -print) ]]
done
audit_stage=$(mktemp "${proot_audit}.XXXXXXXX")
install -o root -g root -m 555 "$audit_binary" "$audit_stage"
mv -fT "$audit_stage" "$proot_audit"
sha256sum "$proot_audit" | cut -d' ' -f1 > "$runtime/companion-proot-audit.sha256"
if [[ -e /usr/local/bin/noland-runtime ]]; then
  [[ -f /usr/local/bin/noland-runtime && ! -L /usr/local/bin/noland-runtime ]]
  [[ $(stat -c '%u' /usr/local/bin/noland-runtime) = 0 ]]
  [[ -z $(find /usr/local/bin/noland-runtime -maxdepth 0 -perm /022 -print) ]]
  cp -p /usr/local/bin/noland-runtime "$runtime/noland-runtime.previous"
fi
install -o root -g root -m 755 "$companion_binary" /usr/local/bin/noland-runtime.new
mv /usr/local/bin/noland-runtime.new /usr/local/bin/noland-runtime
printf '%s\n' "$source_sha" > "$runtime/companion-source.sha256"
sha256sum /usr/local/bin/noland-runtime | cut -d' ' -f1 > "$runtime/companion-binary.sha256"
fi
desktop_user=$(python3 -c "import json; print(json.load(open('$runtime/manifest.json')).get('user','noland-stream'))")
runuser -u "$desktop_user" -- env -i \
  PATH=/usr/local/bin:/usr/bin:/bin HOME="$runtime/session" \
  XDG_CONFIG_HOME="$runtime/session/config" XDG_DATA_HOME="$runtime/session/data" \
  /usr/local/bin/noland-runtime create-shortcut
runuser -u "$desktop_user" -- env -i \
  PATH=/usr/local/bin:/usr/bin:/bin HOME="$runtime/session" \
  XDG_CONFIG_HOME="$runtime/session/config" XDG_DATA_HOME="$runtime/session/data" \
  /usr/local/bin/noland-runtime doctor --json > "$work/doctor.json"
python3 - "$work/doctor.json" <<'PY'
import json,sys
value=json.load(open(sys.argv[1]))
print(json.dumps(value),flush=True)
if value.get('compatibility')!='validated-session' or not value.get('checks') or not all(c['ok'] for c in value['checks']):
 raise SystemExit('Runtime installed, but session qualification failed; inspect the checks above.')
PY
