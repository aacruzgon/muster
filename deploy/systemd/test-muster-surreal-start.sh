#!/bin/sh
# Tests muster-surreal-start's password rule against musterd's (docs/security.md, "Password
# file format"), with a stand-in for SurrealDB that prints what it was given. Run it with
# any POSIX shell, on Linux (dash) and macOS:
#
#   sh deploy/systemd/test-muster-surreal-start.sh [SHELL...]
#
# Each SHELL (default: sh) runs the wrapper. It needs no SurrealDB and no root.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
wrapper="$here/muster-surreal-start"
shells="${*:-sh}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -m 700 "$work/creds"
# The stand-in: SURREAL_USER, then SURREAL_PASS as octal bytes, so control characters show.
cat >"$work/fake-surreal" <<'EOF'
#!/bin/sh
printf '%s ' "$SURREAL_USER"
printf '%s' "$SURREAL_PASS" | od -An -c | tr -s ' \n' ' '
printf 'args:%s\n' "$*"
EOF
chmod +x "$work/fake-surreal"

failures=0
# check NAME PRINTF_FORMAT WANT: WANT is "ok <od -c of the password>" or "exit <status>".
check() {
  name="$1" content="$2" want="$3"
  # The content is a printf format on purpose: its escapes write the bytes under test.
  # shellcheck disable=SC2059
  printf "$content" >"$work/creds/root.pass"
  got="$(CREDENTIALS_DIRECTORY="$work/creds" "$shell" "$wrapper" "$work/fake-surreal" start x 2>/dev/null)" &&
    status=0 || status=$?
  if [ "$status" -eq 0 ]; then
    got="ok ${got#root }"
    got="${got% args:start x}"
  else
    got="exit $status"
  fi
  # od's spacing differs between systems: compare without spaces.
  if [ "$(printf '%s' "$got" | tr -d ' ')" = "$(printf '%s' "$want" | tr -d ' ')" ]; then
    echo "ok    [$shell] $name"
  else
    echo "FAIL  [$shell] $name: got '$got', want '$want'"
    failures=$((failures + 1))
  fi
}

for shell in $shells; do
  check "plain" 'hunter2' 'ok h u n t e r 2'
  check "one trailing \\n" 'hunter2\n' 'ok h u n t e r 2'
  check "one trailing \\r\\n" 'hunter2\r\n' 'ok h u n t e r 2'
  check "UTF-8 letters" 'h\303\251' 'ok h 303 251'
  check "a space inside" 'a b' 'ok a b'
  check "two trailing \\n" 'hunter2\n\n' 'exit 78'
  check "a second line" 'hunter2\nmore' 'exit 78'
  check "a bare \\r" 'hunter2\r' 'exit 78'
  check "\\r\\r\\n" 'hunter2\r\r\n' 'exit 78'
  check "a tab" 'hun\tter2' 'exit 78'
  check "a NUL" 'hun\000ter2' 'exit 78'
  check "DEL" 'hun\177ter2' 'exit 78'
  check "C1 control U+0085" 'hun\302\205ter2' 'exit 78'
  check "C1 control U+009F" 'hun\302\237ter2' 'exit 78'
  check "U+00A0 is not a control" 'hun\302\240ter2' 'ok h u n 302 240 t e r 2'
  check "not UTF-8" 'hun\377ter2' 'exit 78'
  check "empty" '' 'exit 78'
  check "only \\n" '\n' 'exit 78'
  check "only \\r\\n" '\r\n' 'exit 78'

  rm -f "$work/creds/root.pass"
  if CREDENTIALS_DIRECTORY="$work/creds" "$shell" "$wrapper" "$work/fake-surreal" 2>/dev/null; then
    status=0
  else
    status=$?
  fi
  if [ "$status" -eq 78 ]; then echo "ok    [$shell] a missing file"; else
    echo "FAIL  [$shell] a missing file: exit $status, want 78"
    failures=$((failures + 1))
  fi
  if env -u CREDENTIALS_DIRECTORY "$shell" "$wrapper" "$work/fake-surreal" 2>/dev/null; then
    status=0
  else
    status=$?
  fi
  if [ "$status" -eq 78 ]; then echo "ok    [$shell] no CREDENTIALS_DIRECTORY"; else
    echo "FAIL  [$shell] no CREDENTIALS_DIRECTORY: exit $status, want 78"
    failures=$((failures + 1))
  fi
  # The arguments pass through as given, the data path's & and ? included.
  printf 'pw' >"$work/creds/root.pass"
  got="$(CREDENTIALS_DIRECTORY="$work/creds" "$shell" "$wrapper" "$work/fake-surreal" start \
    --deny-http=mcp,api 'surrealkv:///d?a=1&b=2')"
  case "$got" in
    *"args:start --deny-http=mcp,api surrealkv:///d?a=1&b=2") echo "ok    [$shell] arguments" ;;
    *)
      echo "FAIL  [$shell] arguments: got '$got'"
      failures=$((failures + 1))
      ;;
  esac
done

if [ "$failures" -ne 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "all passed"
