#!/usr/bin/env bash
# P0.7, the proposed musterd unit: ProtectSystem=strict + ProtectHome=read-only + ReadWritePaths=,
# with LoadCredential= and RuntimeDirectory=. Then four ways to get the state directory.
# Same rules as run.sh: a throwaway user unit, no sudo, exact-name cleanup, nothing else touched.
set -u
S=$(mktemp -d)
U=muster-audit-p0-7.service
UD=$HOME/.config/systemd/user
CFG=$HOME/.config/muster-audit-p0-7
ST=$HOME/.local/state
: "${S:?}" "${HOME:?}"
mkdir -p "$UD" "$CFG" "$ST/muster-audit-p0-7rw"
echo -n hunter2-audit > "${CFG:?}/pass"; chmod 600 "$CFG/pass"
cat > "$S/probe-a.sh" <<'P'
echo "cred: $(cat "$CREDENTIALS_DIRECTORY/pass" 2>&1)"
python3 -c "
import os,socket
d=os.environ['RUNTIME_DIRECTORY']; print('runtime dir mode', oct(os.stat(d).st_mode&0o777))
s=socket.socket(socket.AF_UNIX); s.bind(d+'/admin.sock'); print('bound', d+'/admin.sock')"
echo "write ReadWritePaths dir: $(touch "$HOME/.local/state/muster-audit-p0-7rw/zz" 2>&1 && echo ok)"
echo "write elsewhere in ~/.local/state: $(touch "$HOME/.local/state/zz-audit" 2>&1 | sed 's/.*: //')"
echo "write ~/.config: $(touch "$HOME/.config/zz-audit" 2>&1 | sed 's/.*: //')"
P
cat > "$S/probe-b.sh" <<'P'
echo "mkdir ~/.local/state/muster-audit-p0-7new: $(mkdir -p "$HOME/.local/state/muster-audit-p0-7new" 2>&1 | sed 's/.*: //')"
echo "StateDirectory dir: $(ls -ld "$HOME/.local/state/muster-audit-p0-7sd" 2>&1)"
echo "write in it: $(touch "$HOME/.local/state/muster-audit-p0-7sd/f" 2>&1 | sed 's/.*: //')"
P
mk() { # $1 = probe, then extra directives
  local probe=$1; shift
  cat > "${UD:?}/${U:?}" <<UNIT
[Service]
Type=oneshot
ProtectSystem=strict
ProtectHome=read-only
StandardInput=file:$S/$probe
StandardOutput=append:$S/out.txt
StandardError=append:$S/out.txt
ExecStart=/usr/bin/bash -s
$(printf '%s\n' "$@")
UNIT
  systemctl --user daemon-reload; : > "$S/out.txt"
  systemctl --user start $U 2>&1 | tail -1 | cut -c1-80; cat "$S/out.txt"
  journalctl --user -u $U -n4 --no-pager | grep -o -E 'status=[0-9]+/[A-Z]+|Failed at step [A-Z]+' | sort -u
  systemctl --user reset-failed $U 2>/dev/null
}
echo "== A. the proposed unit: all four options, the credential, the runtime directory, one writable state directory"
mk probe-a.sh NoNewPrivileges=yes PrivateTmp=yes "LoadCredential=pass:%h/.config/muster-audit-p0-7/pass" \
   RuntimeDirectory=musterd-audit RuntimeDirectoryMode=0700 "ReadWritePaths=%h/.local/state/muster-audit-p0-7rw"
rm -f "${ST:?}/muster-audit-p0-7rw/zz"; rmdir "$ST/muster-audit-p0-7rw"   # later cases start without the directory
echo "== B1. ReadWritePaths= names a directory that does not exist"
mk probe-b.sh "ReadWritePaths=%h/.local/state/muster-audit-p0-7new"
echo "== B2. same with the - prefix; the service itself tries mkdir -p"
mk probe-b.sh "ReadWritePaths=-%h/.local/state/muster-audit-p0-7new"
echo "== B3. ExecStartPre=mkdir -p, with ReadWritePaths= on the new directory"
mk probe-b.sh "ReadWritePaths=%h/.local/state/muster-audit-p0-7new" "ExecStartPre=/usr/bin/mkdir -p %h/.local/state/muster-audit-p0-7new"
echo "== B4. StateDirectory= with a name that has no namesake in ~/.config"
mk probe-b.sh StateDirectory=muster-audit-p0-7sd
echo "== cleanup"
for n in muster-audit-p0-7sd muster-audit-p0-7new muster-audit-p0-7rw; do
  p="${ST:?}/$n"; if [ -d "$p" ] && [ ! -L "$p" ]; then rm -f "$p/f" "$p/zz"; rmdir "$p"; fi
done
rm -f "${CFG:?}/pass"; rmdir "$CFG"
rm -f "${UD:?}/${U:?}"; rmdir "$UD" "$HOME/.config/systemd" 2>/dev/null
rmdir /run/user/1000/credentials 2>/dev/null
systemctl --user daemon-reload
rm -f "${S:?}/probe-a.sh" "${S:?}/probe-b.sh" "${S:?}/out.txt"; rmdir "$S"
