#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
# classic builder 会**静默忽略** docker build --platform，直接复用本地同名基础镜像的
# 缓存层；一旦 ubuntu:24.04 这个 tag 被交叉构建换成 arm64，导出的“x86_64”运行时里
# 就会全是 aarch64 的库。BuildKit 才真正按 --platform 拉取，所以这里强制启用。
export DOCKER_BUILDKIT=1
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
runtime=$GLIBC_BUNDLE_RUNTIME_AARCH64
image=glibc-bundle-runtime:24.04-arm64
mkdir -p "$runtime/lib"

if ! docker image inspect multiarch/qemu-user-static >/dev/null 2>&1; then
  docker pull multiarch/qemu-user-static
fi
docker run --rm --privileged multiarch/qemu-user-static --reset -p yes >/dev/null 2>&1 || true

if ! docker image inspect "$image" >/dev/null 2>&1; then
  build_args=()
  [ -n "${HTTPS_PROXY:-${https_proxy:-}}" ] && build_args+=(--build-arg "HTTPS_PROXY=${HTTPS_PROXY:-$https_proxy}" --build-arg "https_proxy=${HTTPS_PROXY:-$https_proxy}")
  [ -n "${HTTP_PROXY:-${http_proxy:-}}" ] && build_args+=(--build-arg "HTTP_PROXY=${HTTP_PROXY:-$http_proxy}" --build-arg "http_proxy=${HTTP_PROXY:-$http_proxy}")
  docker build --platform linux/arm64 --network host "${build_args[@]}" --target runtime -t "$image" env/build
fi

docker run --rm --platform linux/arm64 --network none \
  -v "$root/$runtime:/runtime" \
  -v "$root/env/build/exec-shim.c:/shim.c:ro" \
  "$image" bash -lc '
    set -euo pipefail
    mkdir -p /runtime/lib
    queue=(/bin/true /lib/ld-linux-aarch64.so.1)
    index=0
    while [ "$index" -lt "${#queue[@]}" ]; do
      target=${queue[$index]}; index=$((index+1))
      while read -r library; do
        [ -f "$library" ] || continue
        name=$(basename "$library")
        [ -e "/runtime/lib/$name" ] && continue
        cp -L "$library" "/runtime/lib/$name"
        case "$library" in *.so|*.so.*) queue+=("$library");; esac
      done < <(ldd "$target" | awk "/=> \// {print \$3} /^[[:space:]]*\// {print \$1}")
    done
    cp -L /lib/ld-linux-aarch64.so.1 /runtime/lib/ld-linux-aarch64.so.1
    cp -L /lib/aarch64-linux-gnu/libm.so.6 /lib/aarch64-linux-gnu/libpthread.so.0 /lib/aarch64-linux-gnu/libdl.so.2 /lib/aarch64-linux-gnu/librt.so.1 /runtime/lib/
    cp -L /lib/aarch64-linux-gnu/libnss_*.so.2 /lib/aarch64-linux-gnu/libresolv.so.2 /lib/aarch64-linux-gnu/libgcc_s.so.1 /lib/aarch64-linux-gnu/libstdc++.so.6 /runtime/lib/
    gcc -shared -fPIC -O2 /shim.c -o /runtime/lib/libgb_exec.so -ldl
    loader=$(ldd --version | sed -n "1p" | grep -oE "[0-9.]+$")
    cat > /runtime/manifest.txt <<EOF
FORMAT=1
LOADER=lib/ld-linux-aarch64.so.1
LIBRARY_PATH=lib
GLIBC_VERSION=$loader
ARCH=aarch64
EOF
    echo "exported aarch64 runtime glibc $loader"
  '
