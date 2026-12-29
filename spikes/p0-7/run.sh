#!/usr/bin/env bash
# P0.7 reproduction: LoadCredential=, RuntimeDirectory= and hardening options in a throwaway
# systemd USER unit of the person running it. No sudo; lingering and every other unit are
# untouched. It creates ~/.config/muster-audit-p0-7/, ~/.config/systemd/user/ (if absent) and
# one unit, runs the probes, removes exactly what it created by name (no recursive deletes),
# and finally diffs `systemctl --user status|list-units|list-unit-files` before and after.
# Output: stdout. Takes about a minute (the missing-source test waits 36 s).
set -u
P=$(dirname "$(readlink -f "$0")")   # where probe.sh lives
S=$(mktemp -d)                            # scratch for outputs
U=muster-audit-p0-7.service
UD=$HOME/.config/systemd/user
CFG=$HOME/.config/muster-audit-p0-7
ST=$HOME/.local/state
: "${S:?}" "${HOME:?}"
snap() { systemctl --user status > "$S/$1.status" 2>&1; systemctl --user list-units --all --no-pager > "$S/$1.units" 2>&1; systemctl --user list-unit-files --no-pager > "$S/$1.files" 2>&1; }
mkunit() {
  cat > "$UD/$U" <<EOF
[Unit]
Description=muster P0.7 audit throwaway
[Service]
Type=oneshot
LoadCredential=pass:%h/.config/muster-audit-p0-7/pass
StandardInput=file:$P/probe.sh
StandardOutput=append:$S/out.txt
StandardError=append:$S/out.txt
ExecStart=/usr/bin/bash -s
$(printf '%s\n' "$@")
EOF
  systemctl --user daemon-reload
}
run() { : > "$S/out.txt"; systemctl --user start $U 2>&1 | tail -2; cat "$S/out.txt"; }
# removes only what this script created, by exact name; a symlink is removed as a link, a directory with rmdir
rm_state() { # $1 = name under ~/.local/state
  local p="${ST:?}/${1:?}"
  if [ -L "$p" ]; then rm -f "$p"; elif [ -d "$p" ]; then rmdir "$p"; fi
}
snap before
mkdir -p "$CFG" "$UD"; echo -n hunter2-audit > "${CFG:?}/pass"; chmod 600 "${CFG:?}/pass"
touch /tmp/p0-7-audit-marker
echo "######## 1 base"; mkunit; systemd-analyze --user verify "$UD/$U"; echo verify=$?; run
echo "######## 1b dir after exit"; ls /run/user/1000/credentials/ 2>&1
echo "######## 1c source 644 / 000"; chmod 644 "$CFG/pass"; run | grep -E 'r--|CREDENTIALS_DIR' | head -4; chmod 000 "$CFG/pass"; run | head -3; journalctl --user -u $U -n3 --no-pager | tail -2; chmod 600 "$CFG/pass"
echo "######## 1d change picked up"; echo -n second-value > "$CFG/pass"; run | sed -n '/== cat/,+1p'; echo -n hunter2-audit > "$CFG/pass"
echo "######## 2 missing source"
mv "$CFG/pass" "$CFG/pass.gone"
cat > "$UD/$U" <<EOF
[Unit]
Description=muster P0.7 audit throwaway
[Service]
Type=simple
Restart=always
RestartSec=2
LoadCredential=pass:%h/.config/muster-audit-p0-7/pass
ExecStart=/usr/bin/sleep 1000
EOF
systemctl --user daemon-reload
systemctl --user start $U 2>&1 | tail -2; sleep 3
systemctl --user show $U -p ActiveState -p SubState -p NRestarts -p Result -p ExecMainStatus
journalctl --user -u $U -n6 --no-pager | cut -c1-200
sleep 30
systemctl --user show $U -p ActiveState -p SubState -p NRestarts
mv "$CFG/pass.gone" "$CFG/pass"; sleep 3
systemctl --user show $U -p ActiveState -p SubState -p NRestarts
echo "environ check on long-running"; PID=$(systemctl --user show $U -p MainPID --value); grep -c hunter2-audit /proc/"${PID:?}"/environ; systemctl --user show $U -p LoadCredential -p Environment
systemctl --user stop $U; systemctl --user reset-failed $U 2>/dev/null
echo "######## 3 RuntimeDirectory"
cat > "$UD/$U" <<EOF
[Service]
Type=simple
RuntimeDirectory=muster-audit-p0-7
RuntimeDirectoryMode=0700
ExecStart=/usr/bin/python3 -c "import socket,os,time;p=os.environ['RUNTIME_DIRECTORY']+'/admin.sock';s=socket.socket(socket.AF_UNIX);s.bind(p);s.listen(1);c,_=s.accept();c.send(b'hello');time.sleep(1)"
EOF
systemctl --user daemon-reload; systemctl --user start $U; sleep 1
ls -ld /run/user/1000/muster-audit-p0-7; ls -la /run/user/1000/muster-audit-p0-7/
python3 -c "import socket;s=socket.socket(socket.AF_UNIX);s.connect('/run/user/1000/muster-audit-p0-7/admin.sock');print('host got',s.recv(10))"
sleep 2; systemctl --user stop $U 2>&1; ls /run/user/1000/ | grep muster || echo "(removed)"
echo "######## 4 hardening"
for opt in NoNewPrivileges=yes PrivateTmp=yes ProtectSystem=strict ProtectHome=yes ProtectHome=read-only ProtectHome=tmpfs; do
  echo "---- $opt"; mkunit "$opt"; run
done
echo "---- all four + RuntimeDirectory"; mkunit NoNewPrivileges=yes PrivateTmp=yes ProtectSystem=strict ProtectHome=yes RuntimeDirectory=muster-audit-p0-7; run
echo "---- all four with ProtectHome=read-only + ReadWritePaths"; mkdir -p "$ST/muster-audit-p0-7rw"; mkunit NoNewPrivileges=yes PrivateTmp=yes ProtectSystem=strict ProtectHome=read-only RuntimeDirectory=muster-audit-p0-7 ReadWritePaths=%h/.local/state/muster-audit-p0-7rw; run
rm_state muster-audit-p0-7rw
echo "######## 4b other"
for opt in DynamicUser=yes User=nobody Group=nogroup CapabilityBoundingSet=CAP_NET_BIND_SERVICE; do echo "---- $opt"; mkunit "$opt"; systemctl --user start $U 2>&1 | tail -2; systemctl --user show $U -p Result -p ExecMainStatus; journalctl --user -u $U -n3 --no-pager | grep -i -E 'refus|Failed|status=' | cut -c1-200; systemctl --user reset-failed $U 2>/dev/null; done
echo "######## 5 StateDirectory"
for mode in empty-dir file-in-dir none; do
  X="$HOME/.config/muster-audit-p0-7x"
  case $mode in
    empty-dir) mkdir "$X";;
    file-in-dir) mkdir "$X"; touch "$X/f";;
    none) ;;
  esac
  cat > "$UD/$U" <<EOF
[Service]
Type=oneshot
StateDirectory=muster-audit-p0-7x
ExecStart=/usr/bin/true
EOF
  systemctl --user daemon-reload; systemctl --user start $U; echo "$mode:"; ls -ld "$ST/muster-audit-p0-7x"
  rm_state muster-audit-p0-7x
  [ -e "$X/f" ] && rm -f "${X:?}/f"
  [ -d "$X" ] && rmdir "$X"
done
echo "######## 6 linger"; loginctl show-user "$(id -un)" -p Linger -p State -p Name
echo "######## cleanup"
systemctl --user stop $U 2>/dev/null; systemctl --user disable $U 2>&1 | tail -1; systemctl --user reset-failed $U 2>/dev/null
rm -f "${CFG:?}/pass" "${CFG:?}/pass.gone"; rmdir "$CFG"
rm -f /tmp/p0-7-audit-marker "${UD:?}/${U:?}"
rmdir "$UD" "$HOME/.config/systemd" 2>/dev/null
rmdir /run/user/1000/credentials 2>/dev/null
systemctl --user daemon-reload
snap after
for k in units files; do diff "$S/before.$k" "$S/after.$k" && echo "$k IDENTICAL"; done
diff <(head -8 "$S/before.status") <(head -8 "$S/after.status") && echo "status header IDENTICAL"
diff "$S/before.status" "$S/after.status" && echo "status FULL IDENTICAL"
rm -f "${S:?}"/before.* "${S:?}"/after.* "${S:?}"/out.txt; rmdir "$S"
