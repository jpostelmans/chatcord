#!/bin/bash
# Run as root in the Proxmox host shell, from the folder holding this file, ct-setup.sh and chatcord-src.tar.gz.
# Optional env: CTID=120  STORAGE=local-lvm  TPL_STORAGE=local  BRIDGE=vmbr0  CF_TOKEN=<named-tunnel token>
set -euo pipefail
cd "$(dirname "$0")"
command -v pct >/dev/null || { echo "Run this on the Proxmox host (pct not found)"; exit 1; }
for f in ct-setup.sh chatcord-src.tar.gz; do [ -f "$f" ] || { echo "Missing $f next to this script"; exit 1; }; done

CTID=${CTID:-$(pvesh get /cluster/nextid)}
STORAGE=${STORAGE:-$(pvesm status --content rootdir | awk 'NR>1{print $1; exit}')}
TPL_STORAGE=${TPL_STORAGE:-$(pvesm status --content vztmpl | awk 'NR>1{print $1; exit}')}
BRIDGE=${BRIDGE:-vmbr0}
echo "Creating container $CTID (disk on $STORAGE, template from $TPL_STORAGE, bridge $BRIDGE)"

pveam update >/dev/null
TPL=$(pveam available --section system | awk '/debian-12-standard/{print $2}' | sort -V | tail -1)
[ -n "$TPL" ] || { echo "No Debian 12 template found"; exit 1; }
pveam list "$TPL_STORAGE" | grep -q "$TPL" || pveam download "$TPL_STORAGE" "$TPL"

# 2 GB while compiling Rust; shrunk to 512 MB afterwards
pct create "$CTID" "$TPL_STORAGE:vztmpl/$TPL" --hostname chatcord --unprivileged 1 \
  --cores 2 --memory 2048 --swap 512 --rootfs "$STORAGE:8" \
  --net0 "name=eth0,bridge=$BRIDGE,ip=dhcp" --onboot 1
pct start "$CTID"

echo -n "Waiting for network"
for _ in $(seq 1 30); do pct exec "$CTID" -- getent hosts deb.debian.org >/dev/null 2>&1 && break; echo -n .; sleep 2; done; echo

pct push "$CTID" ct-setup.sh /root/ct-setup.sh
pct push "$CTID" chatcord-src.tar.gz /root/chatcord-src.tar.gz
pct exec "$CTID" -- env CF_TOKEN="${CF_TOKEN:-}" bash /root/ct-setup.sh

pct set "$CTID" --memory 512 --swap 256
IP=$(pct exec "$CTID" -- hostname -I | awk '{print $1}')
echo
echo "Container $CTID is up. On your LAN: http://$IP:3000"
if [ -z "${CF_TOKEN:-}" ]; then
  echo -n "Public link: "
  for _ in $(seq 1 20); do
    U=$(pct exec "$CTID" -- journalctl -u cloudflared --no-pager 2>/dev/null | grep -o 'https://[a-z0-9-]*\.trycloudflare\.com' | tail -1 || true)
    [ -n "$U" ] && { echo "$U"; break; }; sleep 2
  done
  echo "(a quick-tunnel link changes whenever the tunnel restarts; to see it again:"
  echo "  pct exec $CTID -- journalctl -u cloudflared --no-pager | grep trycloudflare )"
else
  echo "Named tunnel started with your token; your hostname is the one you set in the Cloudflare dashboard."
fi
echo "The first account registered becomes the server owner, so register yours first."
