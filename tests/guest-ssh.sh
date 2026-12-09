#!/usr/bin/env bash
set -euo pipefail

mkdir -p /run/sshd
install -d -m 1777 /tmp/.X11-unix
ssh-keygen -q -t ed25519 -N '' -f /tmp/client
ssh-keygen -q -t ed25519 -N '' -f /tmp/host
{ printf '[127.0.0.1]:2222 '; cat /tmp/host.pub; } > /tmp/known_hosts
display=99
cat >/opt/fixture-key <<'KEY'
#!/bin/sh
stty -icanon -echo min 1 time 0
dd bs=1 count=1 of="$HOME/received-key" status=none
sleep 60
KEY
chmod 0755 /opt/fixture-key

for user in launchpad guesttwo; do
    useradd -m -s /bin/sh "$user"
    # An unlocked account with no usable password. sshd only accepts public keys.
    usermod -p '*' "$user"
    home="/home/$user"
    install -d -o "$user" -g "$user" -m 0700 "$home/.local" "$home/.local/share" "$home/.ssh" \
        "$home/.local/bin" "$home/.local/share/applications" "$home/bin"
    install -o "$user" -g "$user" -m 0600 /tmp/client.pub "$home/.ssh/authorized_keys"
    install -o "$user" -g "$user" /opt/bridge/bin/x11-bridge-agent "$home/.local/bin/x11-bridge-agent.real"
    install -o "$user" -g "$user" /work/tests/bridge-gate.py "$home/.local/bin/x11-bridge-agent"
    install -o "$user" -g "$user" /work/target/debug/launchpad-server "$home/bin/launchpad-server-v1"
    install -o "$user" -g "$user" /work/target/debug/launchpad-server "$home/bin/launchpad-server-v2"
    cat > "$home/.local/share/applications/fixture.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=Launchpad fixture
Exec=/usr/bin/xterm -title Launchpad-Fixture -e /opt/fixture-key
StartupWMClass=XTerm
DESKTOP
    chown "$user:$user" "$home/.local/share/applications/fixture.desktop"
    touch "$home/.Xauthority"
    chown "$user:$user" "$home/.Xauthority"
    chmod 0600 "$home/.Xauthority"
    runuser -u "$user" -- xauth -f "$home/.Xauthority" add ":$display" MIT-MAGIC-COOKIE-1 "$(mcookie)"
    runuser -u "$user" -- Xvfb ":$display" -screen 0 800x600x24 -nolisten tcp -auth "$home/.Xauthority" &
    timeout 5s sh -c 'until test -S "$1"; do sleep 0.1; done' sh "/tmp/.X11-unix/X$display"
    runuser -u "$user" -- env DISPLAY=":$display" XAUTHORITY="$home/.Xauthority" openbox >/tmp/"$user"-wm.log 2>&1 &
    display=$((display - 1))
done

/usr/sbin/sshd -f /dev/null -h /tmp/host -p 2222 -o ListenAddress=127.0.0.1 \
    -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no \
    -o PubkeyAuthentication=yes -o PermitRootLogin=no -o UsePAM=no
python3 tests/guest_ssh.py
