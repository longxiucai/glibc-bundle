#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
# .env 是可选的：没有就退回 .env.example，再没有就用脚本里的默认值，
# 这样 clone 完直接跑脚本不会以“没有那个文件或目录”劝退。
for envfile in "$root/.env" "$root/.env.example"; do
  if [ -f "$envfile" ]; then
    set -a
    . "$envfile"
    set +a
    break
  fi
done

echo "[1/3] binary is static"
if ldd target/release/glibc-bundle 2>&1 | grep -qE "not a dynamic executable|statically linked"; then
  echo "static launcher: OK"
else
  echo "launcher is not static" >&2
  exit 1
fi

echo "[2/3] original program fails on host glibc"
if tests/build/version-test > /tmp/glibc-bundle-host.log 2>&1; then
  echo "unexpected: test binary already runs on host" >&2
  exit 1
fi
cat /tmp/glibc-bundle-host.log

echo "[3/3] bundled program runs on host glibc"
./target/release/glibc-bundle build tests/build/version-test tests/build/version-test.bundle
./target/release/glibc-bundle run tests/build/version-test.bundle
tests/build/version-test.bundle

echo "[4/6] private dependency closure"
./target/release/glibc-bundle build tests/build/private-test tests/build/private-test.bundle
./target/release/glibc-bundle run tests/build/private-test.bundle | grep -q private-lib-ok

echo "[5/6] child re-exec inherits runtime"
./target/release/glibc-bundle build tests/build/exec-test tests/build/exec-test.bundle
./target/release/glibc-bundle run tests/build/exec-test.bundle | grep -q exec-child-ok

echo "[6/6] dlopen redirect"
GLIBC_BUNDLE_EXTRA_LIBS=tests/build/libdlplugin.so GLIBC_BUNDLE_DLOPEN_REDIRECT='/opt/glibc-bundle-plugin/libdlplugin.so={ROOT}/program-libs/libdlplugin.so' \
  ./target/release/glibc-bundle build tests/build/dlopen-test tests/build/dlopen-test.bundle
./target/release/glibc-bundle run tests/build/dlopen-test.bundle | grep -q dlopen-ok

echo "[7/7] unified entry auto-detects and runs"
./target/release/glibc-bundle tests/build/version-test | grep -q 'glibc 2.34+ test: OK'

echo "corruption is rejected"
cp tests/build/version-test.bundle tests/build/version-test-corrupt.bundle
python3 - <<'PY'
import struct
path = 'tests/build/version-test-corrupt.bundle'
with open(path, 'rb') as file:
    file.seek(-40, 2)
    trailer = file.read(40)
offset = struct.unpack('<Q', trailer[24:32])[0] + 64
with open(path, 'r+b') as file:
    file.seek(offset)
    byte = file.read(1)[0]
    file.seek(offset)
    file.write(bytes([byte ^ 0xff]))
PY
if ./target/release/glibc-bundle run tests/build/version-test-corrupt.bundle >/dev/null 2>&1; then
  echo "corrupted bundle was accepted" >&2
  exit 1
fi
if tests/build/version-test-corrupt.bundle >/dev/null 2>&1; then
  echo "corrupted bundle was accepted by launcher" >&2
  exit 1
fi
echo "all tests passed"
