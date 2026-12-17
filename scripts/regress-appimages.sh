#!/usr/bin/env bash
# 用本机若干 AppImage 做入口/库路径回归：每个包都走独立缓存目录，跑完即删。
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

timeout_build=${GLIBC_BUNDLE_REGRESS_BUILD_TIMEOUT:-220}
timeout_run=${GLIBC_BUNDLE_REGRESS_RUN_TIMEOUT:-30}

pattern='symbol lookup error|Inconsistency detected|undefined symbol|Cannot find module|invalid ELF header|Failed to load dynamic library|Unable to spawn a new child|version .GLIBC_[0-9.]+. not found|cannot open shared object file'

for appimage in "$@"; do
  name=$(basename "$appimage")
  cache=$(mktemp -d "${TMPDIR:-/tmp}/gb-regress.XXXXXX")
  if ! GLIBC_BUNDLE_HOME="$cache" timeout "$timeout_build" \
    ./target/release/glibc-bundle appimage "$appimage" "$cache/app.bundle" >"$cache/build.log" 2>&1; then
    echo "$name BUILD_FAIL"
    tail -2 "$cache/build.log"
    rm -r "$cache"
    continue
  fi

  GLIBC_BUNDLE_HOME="$cache" DISPLAY="${DISPLAY:-:0}" timeout "$timeout_run" \
    ./target/release/glibc-bundle run "$cache/app.bundle" >"$cache/run.log" 2>&1
  code=$?

  digest=$(ls "$cache" 2>/dev/null | grep -E '^[0-9a-f]{8}$' | head -1)
  manifest="$cache/$digest/manifest.txt"
  program=$(grep -m1 '^PROGRAM=' "$manifest" 2>/dev/null | cut -c9-)
  chdir=$(grep -m1 '^CHDIR=' "$manifest" 2>/dev/null | cut -c7-)
  libraries=$(grep -m1 '^LIBRARY_PATH=' "$manifest" 2>/dev/null | cut -c14-)
  errors=$(grep -ohE "$pattern" "$cache/run.log" 2>/dev/null | sort -u | tr '\n' ';')

  printf '%-46s exit=%-4s entry=%-26s chdir=%-9s\n' "$name" "$code" "${program:-?}" "${chdir:-none}"
  printf '    LIBRARY_PATH=%s\n' "${libraries:-?}"
  printf '    errors=%s\n' "${errors:-none}"

  rm -r "$cache"
done
