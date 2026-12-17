#!/bin/bash
# Runs inside the container (pushed and started by proxmox-install.sh).
export HOME=/root
export PATH="$HOME/.cargo/bin:$PATH"
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

apt-get update -qq
apt-get install -y -qq curl ca-certificates build-essential pkg-config

# --- build chatcord
if ! command -v cargo >/dev/null; then curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal; fi
. "$HOME/.cargo/env"
mkdir -p /opt/chatcord
tar --no-same-owner -xzf /root/chatcord-src.tar.gz -C /opt/chatcord
(cd /opt/chatcord && cargo build --release)
install -m755 /opt/chatcord/target/release/chatcord /usr/local/bin/chatcord

useradd --system --home /var/lib/chatcord --create-home --shell /usr/sbin/nologin chatcord 2>/dev/null || true
cat >/etc/systemd/system/chatcord.service <<'EOF'
[Unit]
Description=Chatcord
After=network-online.target

[Service]
EnvironmentFile=/etc/chatcord.env
User=chatcord
WorkingDirectory=/var/lib/chatcord
ExecStart=/usr/local/bin/chatcord
Restart=always
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/chatcord
ProtectHome=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF

# --- cloudflared (+ a tunnel service: named tunnel if CF_TOKEN is set, else a throwaway quick tunnel)
ARCH=$(dpkg --print-architecture)
curl -fsSL -o /tmp/cloudflared.deb "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-$ARCH.deb"
dpkg -i /tmp/cloudflared.deb >/dev/null
if [ -n "${CF_TOKEN:-}" ]; then
  (umask 077; printf 'TUNNEL_TOKEN=%s\n' "$CF_TOKEN" >/etc/cloudflared.env)
  EXEC="/usr/bin/cloudflared tunnel --no-autoupdate run"
else
  : >/etc/cloudflared.env
  EXEC="/usr/bin/cloudflared tunnel --no-autoupdate --url http://localhost:3000"
fi
cat >/etc/systemd/system/cloudflared.service <<EOF
[Unit]
Description=Cloudflare Tunnel
After=network-online.target chatcord.service

[Service]
EnvironmentFile=/etc/cloudflared.env
ExecStart=$EXEC
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

# sign-up invite code (edit /etc/chatcord.env and restart chatcord to change it)
[ -f /etc/chatcord.env ] || (umask 077; echo "CHATCORD_INVITE=$(head -c 48 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 12)" > /etc/chatcord.env)
systemctl daemon-reload
systemctl enable --now chatcord cloudflared
sleep 3
systemctl is-active chatcord cloudflared
echo "Invite code: $(grep -o 'CHATCORD_INVITE=.*' /etc/chatcord.env | cut -d= -f2)"
