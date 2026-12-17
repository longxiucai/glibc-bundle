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
base_runtime=$GLIBC_BUNDLE_RUNTIME
runtime=$GLIBC_BUNDLE_APPIMAGE_RUNTIME
mkdir -p "$runtime"
# 可选参数限定只导某一档：build.sh 必须先导 x86_64，再导 arm64 的“最小运行时”，
# 然后才能导 arm64 的 GUI 运行时（GUI = 最小运行时 + 一堆库），否则两档会互相抢前置。
only=${1:-all}
case "$only" in
  all | x86_64 | aarch64) ;;
  *) echo "usage: $0 [all|x86_64|aarch64]" >&2; exit 2 ;;
esac

enable_qemu() {
  [ "${GLIBC_BUNDLE_QEMU_READY:-0}" = 1 ] && return 0
  if ! docker run --rm --platform linux/arm64 "$GLIBC_BUNDLE_DOCKER_IMAGE" uname -m 2>/dev/null | grep -qx aarch64; then
    docker image inspect multiarch/qemu-user-static >/dev/null 2>&1 || docker pull multiarch/qemu-user-static
    docker run --rm --privileged multiarch/qemu-user-static --reset -p yes >/dev/null 2>&1 || true
  fi
  GLIBC_BUNDLE_QEMU_READY=1
}

export_one() {
  local arch="$1" runtime_dir="$2" base_dir="$3" image="$4"
  local triplet loader
  case "$arch" in
    x86_64)  triplet=x86_64-linux-gnu;  loader=ld-linux-x86-64.so.2 ;;
    aarch64) triplet=aarch64-linux-gnu; loader=ld-linux-aarch64.so.1 ;;
    *) echo "unsupported arch: $arch" >&2; return 1 ;;
  esac

  # GUI 运行时是“已导出的最小运行时 + 一堆库”。base 目录不存在时 docker 会把挂载点
  # 悄悄做成空目录，最后只剩一句看不懂的 missing library，所以这里先把话说清楚。
  if [ ! -f "$base_dir/manifest.txt" ]; then
    local base_script=export-runtime.sh
    [ "$arch" = aarch64 ] && base_script=export-runtime-aarch64.sh
    echo "base runtime missing: $base_dir (no manifest.txt); run scripts/$base_script first" >&2
    return 1
  fi

  # 已经导出过就跳过（qemu 下 arm64 那一轮很慢）；GLIBC_BUNDLE_RUNTIME_FORCE=1 强制重做。
  if [ "${GLIBC_BUNDLE_RUNTIME_FORCE:-0}" != "1" ] &&
     [ -f "$runtime_dir/manifest.txt" ] && [ -x "$runtime_dir/bin/unsquashfs" ] &&
     grep -qx "ARCH=$arch" "$runtime_dir/manifest.txt"; then
    echo "appimage runtime ($arch) already exported: $runtime_dir"
    du -sh "$runtime_dir"
    return 0
  fi

  mkdir -p "$runtime_dir"
  if [ "$arch" = "aarch64" ]; then
    # 交叉档位要在 x86_64 宿主上跑 arm64 容器，必须有 binfmt/qemu 注册；
    # 内核重启或换机器后注册会丢，这里自动补一次，否则报 "exec format error"。
    enable_qemu
  fi
  if ! docker image inspect "$image" >/dev/null 2>&1; then
    local build_args=()
    [ -n "${HTTPS_PROXY:-${https_proxy:-}}" ] && build_args+=(--build-arg "HTTPS_PROXY=${HTTPS_PROXY:-$https_proxy}" --build-arg "https_proxy=${HTTPS_PROXY:-$https_proxy}")
    [ -n "${HTTP_PROXY:-${http_proxy:-}}" ] && build_args+=(--build-arg "HTTP_PROXY=${HTTP_PROXY:-$http_proxy}" --build-arg "http_proxy=${HTTP_PROXY:-$http_proxy}")
    # 两个架构都显式给 --platform：留空时 docker 会用“本地同名基础镜像的架构”，
    # 而 ubuntu:24.04 这个 tag 很可能已经被交叉构建换成 arm64，那样导出的
    # “x86_64” 运行时里全是 aarch64 的库。
    local platform_args=(--platform linux/amd64)
    [ "$arch" = "aarch64" ] && platform_args=(--platform linux/arm64)
    docker build "${platform_args[@]}" --network host "${build_args[@]}" --target runtime-appimage -t "$image" env/build
  fi

  local platform_args=(--platform linux/amd64)
  [ "$arch" = "aarch64" ] && platform_args=(--platform linux/arm64)
  docker run --rm "${platform_args[@]}" --network none \
    -v "$root/$base_dir:/minimal:ro" \
    -v "$root/$runtime_dir:/runtime" \
    -v "$root/env/build/exec-shim.c:/shim.c:ro" \
    -e "MULTIARCH=$triplet" -e "LOADER_NAME=$loader" -e "ARCH_NAME=$arch" \
    "$image" bash -lc '
      set -euo pipefail
      rm -rf /runtime/lib /runtime/bin /runtime/manifest.txt
      mkdir -p /runtime/lib
      cp -a /minimal/. /runtime/
      for library in \
        libglib-2.0.so.0 libgobject-2.0.so.0 libgio-2.0.so.0 libgmodule-2.0.so.0 \
        libX11.so.6 libxcb.so.1 libXau.so.6 libXdmcp.so.6 \
        libfontconfig.so.1 libfreetype.so.6 libharfbuzz.so.0 libfribidi.so.0 \
        libxkbcommon.so.0 libwayland-client.so.0 libexpat.so.1 \
        libxkbcommon-x11.so.0 libxcb-xkb.so.1 libwayland-egl.so.1 \
        libgbm.so.1 libdrm.so.2 \
        libgpg-error.so.0 libuuid.so.1 libz.so.1 \
        libblkid.so.1 libbrotlicommon.so.1 libbrotlidec.so.1 libbsd.so.0 \
        libbz2.so.1.0 libffi.so.8 libgraphite2.so.3 libmd.so.0 libmount.so.1 \
        libpcre2-8.so.0 libpng16.so.16 libselinux.so.1
      do
        [ -e "/lib/$MULTIARCH/$library" ] || { echo "missing library $library ($MULTIARCH)" >&2; exit 1; }
        cp -L "/lib/$MULTIARCH/$library" "/runtime/lib/$library"
      done
      # 自带 unsquashfs：宿主没装 squashfs-tools、或版本太老不认 zstd 时，
      # 解 AppImage 仍然只依赖内嵌运行时，不需要宿主任何东西。
      mkdir -p /runtime/bin
      cp -L /usr/bin/unsquashfs /runtime/bin/unsquashfs
      chmod 755 /runtime/bin/unsquashfs
      for library in liblzma.so.5 liblzo2.so.2 liblz4.so.1 libzstd.so.1 libz.so.1
      do
        [ -e "/lib/$MULTIARCH/$library" ] || { echo "missing library $library ($MULTIARCH)" >&2; exit 1; }
        cp -L "/lib/$MULTIARCH/$library" "/runtime/lib/$library"
      done
      loader=$(ldd --version | sed -n "1p" | grep -oE "[0-9.]+$")
      # 这段在容器里执行，宿主侧的 $arch 在这里不可见，用传进来的 ARCH_NAME。
      if [ "$ARCH_NAME" = aarch64 ]; then
        # aarch64 必须用 -l:libdl.so.2 显式钉住 DT_NEEDED：见 exec-shim.c 的注释。
        # x86_64 保持原写法（真机已验证 eager 绑定可用），换 flags 会让它整体需求从
        # GLIBC_2.4 漂到 2.14，没有收益只有风险。
        gcc -shared -fPIC -O2 /shim.c -o /runtime/lib/libgb_exec.so -Wl,--no-as-needed -l:libdl.so.2
      else
        gcc -shared -fPIC -O2 /shim.c -o /runtime/lib/libgb_exec.so -Wl,--no-as-needed -ldl -Wl,--as-needed
      fi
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
      cat > /runtime/manifest.txt <<MANIFEST
FORMAT=1
LOADER=lib/$LOADER_NAME
LIBRARY_PATH=lib
GLIBC_VERSION=$loader
ARCH=$ARCH_NAME
MANIFEST
      echo "exported $ARCH_NAME appimage runtime glibc $loader"
    '
  echo "appimage runtime ($arch): $runtime_dir"
  du -sh "$runtime_dir"
}

if [ "$only" = all ] || [ "$only" = x86_64 ]; then
  export_one x86_64 "$GLIBC_BUNDLE_APPIMAGE_RUNTIME" "$base_runtime" "$GLIBC_BUNDLE_APPIMAGE_IMAGE"
fi

if [ "$only" = all ] || [ "$only" = aarch64 ]; then
  if [ -n "${GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64:-}" ]; then
    export_one aarch64 "$GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64" "$GLIBC_BUNDLE_RUNTIME_AARCH64" "${GLIBC_BUNDLE_APPIMAGE_IMAGE}-arm64"
  else
    echo "GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64 is not set; skipped the aarch64 gui runtime" >&2
  fi
fi

echo "appimage runtime: $runtime"
du -sh "$runtime"
