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
    gcc -shared -fPIC -O2 /shim.c -o /runtime/lib/libgb_exec.so -Wl,--no-as-needed -l:libdl.so.2
    # libgb_exec.so 是被**宿主** loader 预加载的（AppRun 是 #!/bin/sh 这类脚本时尤其），
    # 所以它自己绝不能要求比老宿主更新的 glibc 版本：否则打包机上一路绿灯，
    # 只有到了目标机上才表现为 version GLIBC_2.34 not found。
    # 真机回归就是这么抓到的：aarch64 少了 .symver 固定，shim 绑到 dlsym@GLIBC_2.34，
    # 在 glibc 2.28 的 Kylin V10 aarch64 上任何脚本式 AppImage 都起不来。
    # 只校验版本号不够：真机上炸的形态是“版本合法(2.17)但归属文件写成 libc.so.6”。
    # glibc < 2.34 的宿主只在 libdl.so.2 里导出 dlsym（Kylin 2.28 的 libc.so.6 里是 0 个），
    # 归属错文件时懒加载能靠 ld.so 跨库回退侥幸活，full-RELRO 子进程一启动就
    # relocation error → 127（bundle 里的 appstream-util 就是这么死的）。所以两条都查：
    # 版本上限 + libdl.so.2 必须在 DT_NEEDED 里。
    shim_max=$(LC_ALL=C objdump -T /runtime/lib/libgb_exec.so | grep -oE "GLIBC_[0-9.]+" | sort -uV | tail -1)
    if [ -z "$shim_max" ]; then echo "cannot read GLIBC versions from /runtime/lib/libgb_exec.so" >&2; exit 1; fi
    if [ "$(printf "%s\n%s\n" "$shim_max" GLIBC_2.17 | sort -uV | tail -1)" != "GLIBC_2.17" ]; then
      echo "libgb_exec.so requires $shim_max but is preloaded by the host loader: it must" >&2
      echo "stay within GLIBC_2.17 or old hosts will refuse to start every bundle" >&2
      exit 1
    fi
    if ! LC_ALL=C readelf -dW /runtime/lib/libgb_exec.so | grep -q "Shared library: \[libdl.so.2\]"; then
      echo "libgb_exec.so does not require libdl.so.2: on hosts older than glibc 2.34 dlsym" >&2
      echo "only exists there, so the shim would fail to load under eager binding" >&2
      exit 1
    fi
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
