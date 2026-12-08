#!/bin/sh
# Link the NVENC compatibility shim only into the packaged Sunshine executable.
set -eu
[ "$#" -eq 2 ] || { echo 'Usage: link-sunshine-nvenc-filter.sh SUNSHINE_PREFIX WORK_DIR' >&2; exit 2; }
prefix=$1
work=$2
library=noland-nvenc-gpu-filter.so
commit=a2747442f7441114ba3cbb23969af898448d34b3
upstream=https://raw.githubusercontent.com/Avi130805/webgl2video/$commit
mkdir -p "$work" "$prefix/lib" "$prefix/share/licenses/noland-nvenc-gpu-filter"
curl -qfsSL --max-time 60 --proto '=https' --proto-redir '=https' \
    "$upstream/nvenc-gpu-filter/nvenc-gpu-filter.c" -o "$work/filter.c"
curl -qfsSL --max-time 60 --proto '=https' --proto-redir '=https' \
    "$upstream/LICENSE" -o "$work/LICENSE"
(cd "$work" && sha256sum -c - <<'PINS'
1bbdbcdd629d1a8a86da4361ff8479d6ed4e889bfcb2788696b83eba9575e289  filter.c
9c5e1121ab363a6592412eced758259888378199bd8f0a399027394aa2eb75f3  LICENSE
PINS
)
cc -O2 -shared -fPIC -o "$prefix/lib/$library" "$work/filter.c" -ldl -pthread
install -m 0644 "$work/LICENSE" "$prefix/share/licenses/noland-nvenc-gpu-filter/LICENSE"

# Search the package's own directory. In particular, do not set LD_PRELOAD
# for the desktop, child applications, or other users of NVIDIA libraries.
needed='$ORIGIN/../lib/'$library
patchelf --add-needed "$needed" "$prefix/bin/sunshine"
# The filter's ioctl must precede libc in the loader's lookup order.
[ "$(patchelf --print-needed "$prefix/bin/sunshine" | head -n 1)" = "$needed" ]
