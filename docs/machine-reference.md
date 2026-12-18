# Custom Setup · Machine reference

## When scripts run
No Land snapshots the enabled steps when you rent. After built-in pairing, it runs matching steps in order, one non-interactive process per script. Files persist between steps; shell variables and working directories do not. A reconnect does not reinstall tools. Test runs change the selected PC; Validate only checks syntax using its interpreter.

## Desktop and paths
The working directory and HOME belong to the execution account. NOLAND_DESKTOP_USER and NOLAND_DESKTOP_HOME always identify the desktop, even for root. NOLAND_WORKSPACE defaults to that desktop home. NOLAND_BACKEND is kvm or docker. NOLAND_INSTANCE_ID, NOLAND_SETUP_RUN_ID and NOLAND_SETUP_STEP_ID identify the execution. Use the live machine probe to check actual paths, OS, architecture and programs. Avoid hardcoded /home/user. Run personal installers as the desktop user so files have the correct owner.

## KVM
The virtual machine has its own kernel, NVIDIA headless display and system services. Check /run/systemd/system before using systemctl. No Land manages the streaming display, Sunshine, Moonlight pairing, audio, microphone and networking. An SSH process is not a graphical login: do not assume DISPLAY, DBUS_SESSION_BUS_ADDRESS, XAUTHORITY or a PipeWire session. Use nvidia-smi to inspect the GPU; a driver does not imply the CUDA toolkit is installed.

## Docker
The container shares the host kernel. Root is container root. Do not install kernel drivers or assume systemd, sudo, device mounts or arbitrary inbound ports. No Land manages X11, Sunshine, the relay and compatibility runtime under /opt/noland. Use the detected account home, not a guessed username path. A system interpreter may differ from the one in a compatibility runtime. The temporary provisioning relay closes after pairing.

## Storage and connectivity
KVM can use a secure WireGuard path; Docker uses its mapped relay. Do not replace SSH keys, network configuration, managed display or runtime files. Machine files disappear when a rental is destroyed. Shared Storage backup and restore cover selected paths only. Check that required data is present; setup does not guarantee a user-initiated restore has completed. Use the encrypted queue export to transfer scripts between computers.

## Example · both backends · desktop user · Bash
```bash
set -euo pipefail
mkdir -p "$NOLAND_DESKTOP_HOME/Projects"
printf 'Prepared %s on %s\n' "$NOLAND_DESKTOP_USER" "$NOLAND_BACKEND"
```

## Example · administrator · Debian or Ubuntu
```sh
set -eu
command -v apt-get
apt-get update
apt-get install -y git curl
```

## Recovery
Exit code 0 means success. Use set -e in shell scripts and print useful progress. Inspect stderr and any interpreter line numbers in History. Retries may repeat partial changes: make installs idempotent. Resume reads the original remote receipt after an interruption. Cancellation targets the running process group, not independently detached services. Output is limited to 1 MiB per attempt. Scripts are not sandboxed. Avoid embedding secrets or printing tokens. Only import scripts you trust.
