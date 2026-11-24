echo "== id"; id
echo "== CREDENTIALS_DIRECTORY=$CREDENTIALS_DIRECTORY"
echo "== stat dir"; stat -c '%A %U:%G %n' "$CREDENTIALS_DIRECTORY"
echo "== stat file"; stat -c '%A %U:%G size=%s %n' "$CREDENTIALS_DIRECTORY/pass"
echo "== cat"; cat "$CREDENTIALS_DIRECTORY/pass"; echo
echo "== write attempt"; echo x > "$CREDENTIALS_DIRECTORY/pass" 2>&1 || true
echo "== env matching"; env | grep -i -E 'pass|cred|secret'
echo "== environ mentions"; grep -c "hunter2-audit" /proc/self/environ
echo "== NoNewPrivs"; grep NoNewPrivs /proc/self/status
echo "== marker /tmp"; ls /tmp/p0-7-audit-marker 2>&1
for d in "$HOME/.config/muster-audit-p0-7" /tmp /etc /var/tmp /var/lib /run/user/1000; do
  if touch "$d/.probe-w" 2>/dev/null; then echo "write $d: ok"; rm -f "$d/.probe-w"; else echo "write $d: $(touch $d/.probe-w 2>&1 | sed 's/.*: //')"; fi
done
echo "== runtime dir"; echo "RUNTIME_DIRECTORY=${RUNTIME_DIRECTORY:-}"
if [ -n "${RUNTIME_DIRECTORY:-}" ]; then stat -c '%A %U:%G %n' "$RUNTIME_DIRECTORY" 2>&1; fi
echo "== end"
