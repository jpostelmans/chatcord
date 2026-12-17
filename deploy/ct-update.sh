#!/bin/bash
# Runs inside the container: rebuild from /root/chatcord-src.tar.gz, keep/create the invite code, restart.
export HOME=/root
export PATH="$HOME/.cargo/bin:$PATH"
set -euo pipefail
tar --no-same-owner -xzf /root/chatcord-src.tar.gz -C /opt/chatcord
command -v ffmpeg >/dev/null || DEBIAN_FRONTEND=noninteractive apt-get install -y ffmpeg # converts uploaded videos browsers cannot play
(cd /opt/chatcord && cargo build --release)
install -m755 /opt/chatcord/target/release/chatcord /usr/local/bin/chatcord
if [ ! -f /etc/chatcord.env ]; then # sign-up needs this code; edit the file and restart chatcord to change it
  (umask 077; echo "CHATCORD_INVITE=$(head -c 48 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 12)" > /etc/chatcord.env)
fi
grep -q '^EnvironmentFile=' /etc/systemd/system/chatcord.service || sed -i '/^\[Service\]/a EnvironmentFile=/etc/chatcord.env' /etc/systemd/system/chatcord.service
systemctl daemon-reload
systemctl restart chatcord
sleep 2
systemctl is-active chatcord
echo "UPDATE DONE. Invite code: $(grep -o 'CHATCORD_INVITE=.*' /etc/chatcord.env | cut -d= -f2)"
