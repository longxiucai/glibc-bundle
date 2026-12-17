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
image="${GLIBC_BUNDLE_BUILD_IMAGE}-arm64"
mkdir -p target/release target/aarch64/release "$GLIBC_BUNDLE_HOME"

if ! docker image inspect multiarch/qemu-user-static >/dev/null 2>&1; then
  docker pull multiarch/qemu-user-static
fi
docker run --rm --privileged multiarch/qemu-user-static --reset -p yes >/dev/null 2>&1 || true

if ! docker image inspect "$image" >/dev/null 2>&1; then
  build_args=()
  [ -n "${HTTPS_PROXY:-${https_proxy:-}}" ] && build_args+=(--build-arg "HTTPS_PROXY=${HTTPS_PROXY:-$https_proxy}" --build-arg "https_proxy=${HTTPS_PROXY:-$https_proxy}")
  [ -n "${HTTP_PROXY:-${http_proxy:-}}" ] && build_args+=(--build-arg "HTTP_PROXY=${HTTP_PROXY:-$http_proxy}" --build-arg "http_proxy=${HTTP_PROXY:-$http_proxy}")
  docker build --platform linux/arm64 --network host "${build_args[@]}" --target builder -t "$image" env/build
fi

docker run --rm --platform linux/arm64 --network none \
  -v "$root:/workspace" \
  -v "$root/$GLIBC_BUNDLE_HOME/cargo-home-arm64:/usr/local/cargo" \
  -w /workspace --entrypoint bash "$image" -lc '
    set -euo pipefail
    CARGO_TARGET_DIR=target/static-arm64 RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --bin glibc-bundle-launcher --no-default-features
    install -m 755 target/static-arm64/release/glibc-bundle-launcher target/aarch64/release/glibc-bundle-launcher
  '

install -m 755 target/aarch64/release/glibc-bundle-launcher target/release/glibc-bundle-launcher-aarch64
echo "built aarch64 glibc-bundle-launcher"
