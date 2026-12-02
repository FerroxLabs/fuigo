#!/usr/bin/env bash
# Self-test for check-no-short-names.py on throwaway fixtures. Needs bash and python (PYTHON overrides python3).
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
G=("${PYTHON:-python3}" -I "$HERE/check-no-short-names.py")
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
pass=0; fail=0
expect() { # <name> <want-rc> <command...>
  local name=$1 want=$2 rc=0; shift 2
  "$@" >"$W/out" 2>&1 || rc=$?
  if [ "$rc" = "$want" ]; then pass=$((pass+1)); echo "  ok   $name"; else fail=$((fail+1)); echo "  FAIL $name (rc=$rc want $want)"; cat "$W/out"; fi
}
mk() { printf 'MZ\0\0%s\0\377\376tail' "$2" > "$W/$1"; }  # the string sits between binary bytes, as in an exe
mk runner.exe 'C:\Users\RUNNER~1\CARGO~1\registry\src\x.c'
expect "RUNNER~1 dir is flagged" 1 "${G[@]}" "$W/runner.exe"
mk awslc.exe 'src\INDEXC~1.IO-\AWS-LC~1.0\aws-lc\crypto\mem.c'
expect "AWS-LC~1.0 (8.3 with extension) is flagged" 1 "${G[@]}" "$W/awslc.exe"
mk fwd.exe 'D:\a\PROGRA~2/Microsoft\x.h'
expect "short name before a forward slash is flagged" 1 "${G[@]}" "$W/fwd.exe"
mk help.exe 'usage: --token-file C:\Users\you\token.txt'
expect "help text C:\\Users\\you\\token.txt is clean" 0 "${G[@]}" "$W/help.exe"
mk long.exe 'D:\a\cargo-home\registry\src\index.crates.io-1949cf8c6b5b557f\aws-lc-sys-0.47.0\aws-lc\x.c'
expect "long cargo-home path is clean" 0 "${G[@]}" "$W/long.exe"
mk tilde.exe 'C:\Users\verylongname~1\a\b~12345\c~1'
expect "tilde outside an 8.3 component is clean" 0 "${G[@]}" "$W/tilde.exe"
mk end.exe 'C:\Users\RUNNER~1'
expect "short name with no trailing separator is not a component" 0 "${G[@]}" "$W/end.exe"
expect "missing file is a usage error" 2 "${G[@]}" "$W/nope.exe"
echo "check-no-short-names: $pass passed, $fail failed"
[ "$fail" = 0 ]
