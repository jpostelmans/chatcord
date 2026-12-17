#!/bin/bash
# Run on the Proxmox host:  bash proxmox-update.sh <container id>
# Pushes the current source into the container, rebuilds, and restarts chatcord. Runs detached, so a closed tab can't kill it.
set -euo pipefail
cd "$(dirname "$0")"
CTID=${1:?usage: bash proxmox-update.sh <container id>}
for f in ct-update.sh chatcord-src.tar.gz; do [ -f "$f" ] || { echo "Missing $f"; exit 1; }; done
pct push "$CTID" chatcord-src.tar.gz /root/chatcord-src.tar.gz
pct push "$CTID" ct-update.sh /root/ct-update.sh
systemctl reset-failed chatcord-update 2>/dev/null || true
systemd-run --unit=chatcord-update --collect pct exec "$CTID" -- bash -c 'bash -x /root/ct-update.sh > /root/update.log 2>&1'
echo "Started. Follow it with:   pct exec $CTID -- tail -n 15 /root/update.log"
echo "Done when the last line says: UPDATE DONE. Invite code: ..."
