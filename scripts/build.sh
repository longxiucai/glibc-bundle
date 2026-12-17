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
mkdir -p target/release "$GLIBC_BUNDLE_HOME"

# “构建器自身的架构”和“产物支持的打包架构”是两件事：
#   GLIBC_BUNDLE_TARGET_ARCHS=aarch64 决定是否额外内嵌 arm64 的运行时/启动器（交叉打包能力）；
#   GLIBC_BUNDLE_TARGET=both 决定 glibc-bundle 这个可执行文件本身编成 x86_64 还是两个都要。
# 发布 x86_64 产物时构建器就是本机，顺带跑一遍测试；aarch64 那一趟在 qemu 模拟里跑，
# 同一份源码没必要用模拟器再测一次。
target_arch=${GLIBC_BUNDLE_TARGET:-x86_64}
case "$target_arch" in
  x86_64 | both) ;;
  # aarch64 单独一档没有意义：那个构建器必须内嵌 x86_64 的解包启动器，所以 amd64 那一趟
  # 本来就省不掉，直接用 both。
  *) echo "GLIBC_BUNDLE_TARGET must be x86_64 or both (got: $target_arch)" >&2; exit 1 ;;
esac

if [ ! -f "$GLIBC_BUNDLE_RUNTIME/manifest.txt" ]; then
  ./scripts/export-runtime.sh
fi

# AppImage 解包工具必须能在本机执行，所以默认只导出宿主架构那一份 GUI 运行时。
# 想同时支持交叉打包 aarch64 的 AppImage，加 GLIBC_BUNDLE_TARGET_ARCHS=aarch64。
# GUI 运行时 = 最小运行时 + 一堆库，所以 arm64 这边必须“先导最小、再导 GUI”：
# 不加参数直接跑 export-appimage-runtime.sh 会把两档一起导，那时 arm64 的
# 最小运行时还没落地，qemu 那一趟会失败，所以这里按架构分开调用。
if [ ! -f "$GLIBC_BUNDLE_APPIMAGE_RUNTIME/manifest.txt" ]; then
  ./scripts/export-appimage-runtime.sh x86_64
fi
if [ -n "${GLIBC_BUNDLE_TARGET_ARCHS:-}" ] && [ "$GLIBC_BUNDLE_TARGET_ARCHS" != "x86_64" ]; then
  for arch in ${GLIBC_BUNDLE_TARGET_ARCHS//,/ }; do
    [ "$arch" = "aarch64" ] || continue
    if [ ! -f "${GLIBC_BUNDLE_RUNTIME_AARCH64:-env/runtime/ubuntu-24.04-aarch64}/manifest.txt" ]; then
      GLIBC_BUNDLE_RUNTIME_AARCH64="${GLIBC_BUNDLE_RUNTIME_AARCH64:-env/runtime/ubuntu-24.04-aarch64}" \
        ./scripts/export-runtime-aarch64.sh
    fi
    if [ ! -f "${GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64:-}/manifest.txt" ]; then
      ./scripts/export-appimage-runtime.sh aarch64
    fi
    # 启动器不能和运行时目录一起跳过：CI 里 env/runtime 走缓存命中，而 target/ 每次都
    # 是空的，若在这里 continue，x86_64 构建器就会内嵌一个空的 aarch64 启动器槽位，
    # 表现为“打包 arm64 包时报错/产物不可用”，而且构建本身是绿的。
    # both 模式例外：下面 arm64 容器自己会编出来并 install 到同名槽位。
    if [ "$target_arch" != both ]; then
      [ -x target/release/glibc-bundle-launcher-aarch64 ] || ./scripts/build-aarch64-launcher.sh
    fi
  done
fi

build_static_binary() {
  # 每一次 docker build/run 都显式钉住 --platform：本地 ubuntu:24.04 标签一旦被交叉构建
  # 换成 arm64（docker pull --platform linux/arm64 会覆盖同名 tag），不带 --platform 的
  # build 会静默产出一个“arm64 的构建镜像”，于是 x86_64 槽位里内嵌进 arm64 启动器，
  # bundle 到目标机上只表现为 “invalid ELF header / 无法执行二进制文件”，
  # 根本反查不到是打包阶段错了。
  # $1: docker platform, $2: 目标架构, $3: 是否跑测试, $4: 产物落地路径
  # $5: launcher —— 只编该架构的启动器就收工，用于 both 模式的第一趟
  local platform=$1 arch=$2 run_tests=$3 output=$4 kind=${5:-full}
  # 命名和其余脚本一致：amd64 直接用 GLIBC_BUNDLE_BUILD_IMAGE，arm64 加 -arm64 后缀，
  # 这样本地已构建过的镜像能被复用（CI 上是干净 runner，一定是新构建）。
  local image="$GLIBC_BUNDLE_BUILD_IMAGE"
  [ "$arch" = aarch64 ] && image="$GLIBC_BUNDLE_BUILD_IMAGE-arm64"
  local target_dir="target/static-$arch"

  if ! docker image inspect "$image" >/dev/null 2>&1; then
    local build_args=()
    [ -n "${HTTPS_PROXY:-${https_proxy:-}}" ] && build_args+=(--build-arg "HTTPS_PROXY=${HTTPS_PROXY:-$https_proxy}" --build-arg "https_proxy=${HTTPS_PROXY:-$https_proxy}")
    [ -n "${HTTP_PROXY:-${http_proxy:-}}" ] && build_args+=(--build-arg "HTTP_PROXY=${HTTP_PROXY:-$http_proxy}" --build-arg "http_proxy=${HTTP_PROXY:-$http_proxy}")
    docker build --platform "$platform" --network host "${build_args[@]}" --target builder -t "$image" env/build
  fi

  if [ "$kind" = launcher ]; then
    docker run --rm --platform "$platform" --network host \
      -v "$root:/workspace" \
      -v "$root/$GLIBC_BUNDLE_HOME/cargo-home:/usr/local/cargo" \
      -w /workspace --entrypoint bash "$image" -lc "
        set -euo pipefail
        export CARGO_TARGET_DIR=$target_dir
        export RUSTFLAGS='-C target-feature=+crt-static'
        cargo build --release --bin glibc-bundle-launcher --no-default-features
        strip $target_dir/release/glibc-bundle-launcher
        install -m 755 $target_dir/release/glibc-bundle-launcher target/release/glibc-bundle-launcher
      "
    return 0
  fi

  docker run --rm --platform "$platform" --network host \
    -v "$root:/workspace" \
    -v "$root/$GLIBC_BUNDLE_HOME/cargo-home:/usr/local/cargo" \
    -e GLIBC_BUNDLE_RUNTIME="$GLIBC_BUNDLE_RUNTIME" \
    -e GLIBC_BUNDLE_RUNTIME_AARCH64="$GLIBC_BUNDLE_RUNTIME_AARCH64" \
    -e GLIBC_BUNDLE_APPIMAGE_RUNTIME="$GLIBC_BUNDLE_APPIMAGE_RUNTIME" \
    -e GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64="${GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64:-}" \
    -e GLIBC_BUNDLE_LAUNCHER_AARCH64="${GLIBC_BUNDLE_LAUNCHER_AARCH64:-}" \
    -w /workspace --entrypoint bash "$image" -lc "
      set -euo pipefail
      # 容器内的产物一律落在 target/static-<架构>，绝不写默认的 target/debug：cargo 的
      # 目录名不带宿主架构后缀，所以这台机器上只要跑过一次 arm64 容器的构建，下一次
      # amd64 容器就会把 target/debug 里那批 aarch64 测试二进制当成自己的产物直接执行
      # （表现为 qemu-aarch64: Could not open /lib/ld-linux-aarch64.so.1）。
      export CARGO_TARGET_DIR=$target_dir
      export RUSTFLAGS='-C target-feature=+crt-static'
      if [ $run_tests = yes ]; then cargo test --release; fi
      cargo build --release --bin glibc-bundle-launcher --no-default-features
      strip $target_dir/release/glibc-bundle-launcher
      if [ $arch = x86_64 ]; then
        install -m 755 $target_dir/release/glibc-bundle-launcher target/release/glibc-bundle-launcher
        # 两个槽位都显式给绝对路径：build.rs 的 rerun-if-changed 只在“文件存在过”时才
        # 可靠，而 both 模式下 aarch64 启动器正是后落地的，靠默认相对路径可能内嵌到旧内容。
        launcher_aarch64=
        [ -f target/release/glibc-bundle-launcher-aarch64 ] && \\
          launcher_aarch64=\$PWD/target/release/glibc-bundle-launcher-aarch64
        GLIBC_BUNDLE_LAUNCHER_X86_64=\$PWD/$target_dir/release/glibc-bundle-launcher \\
        GLIBC_BUNDLE_LAUNCHER_AARCH64="\$launcher_aarch64" \\
          cargo build --release --bin glibc-bundle
      else
        # arm64 构建器自己就是 arm64，内嵌的 aarch64 启动器直接用它刚编出来的产物；
        # x86_64 槽位必须来自 amd64 那一档（build.rs 只按文件名取启动器，不看内容），
        # 放错架构就是打包机上那类 invalid ELF header。
        test -f target/release/glibc-bundle-launcher || {
          echo 'missing target/release/glibc-bundle-launcher: build GLIBC_BUNDLE_TARGET=x86_64 first' >&2
          exit 1
        }
        install -m 755 $target_dir/release/glibc-bundle-launcher target/release/glibc-bundle-launcher-aarch64
        GLIBC_BUNDLE_LAUNCHER_X86_64=\$PWD/target/release/glibc-bundle-launcher \\
        GLIBC_BUNDLE_LAUNCHER_AARCH64=\$PWD/$target_dir/release/glibc-bundle-launcher \\
          cargo build --release --bin glibc-bundle
      fi
      strip $target_dir/release/glibc-bundle
      install -m 755 $target_dir/release/glibc-bundle $output
    "
}

outputs=()
case "$target_arch" in
  x86_64)
    build_static_binary linux/amd64 x86_64 yes target/release/glibc-bundle
    outputs+=(target/release/glibc-bundle:x86_64)
    ;;
  both)
    # both = 三个 x86_64 机器上的一台机器同时产出两个架构的构建器。顺序有依赖：
    # arm64 那一趟要把 amd64 启动器内嵌进自己的 x86_64 槽位，所以先只编 amd64 启动器；
    # arm64 启动器落地之后，最后那趟 amd64 才能把两个启动器都装进 x86_64 构建器
    # ——否则 x86_64 构建器就失去了“在老 x86 机器上交叉打包 arm64 包”的能力。
    build_static_binary linux/amd64 x86_64 no /dev/null launcher
    build_static_binary linux/arm64 aarch64 no target/release/glibc-bundle-aarch64
    build_static_binary linux/amd64 x86_64 yes target/release/glibc-bundle
    cp target/release/glibc-bundle target/release/glibc-bundle-x86_64
    outputs+=(target/release/glibc-bundle:x86_64 target/release/glibc-bundle-x86_64:x86_64 \
      target/release/glibc-bundle-aarch64:aarch64)
    ;;
esac

# 产物自检：架构与静态性。构建“能过但没用”是最坏的情况，宁可在这里就失败。
# 必须 LC_ALL=C：readelf 的表头是本地化的（中文环境下是“机器:”，而不是“Machine:”），
# 不加的话 sed 取到空串，自检会永远失败（或者在写成 [ -z ] 判断时永远通过）。
verify_static_binary() {
  local path=$1 want=$2
  local machine
  machine=$(LC_ALL=C readelf -h "$path" | sed -n 's/^ *Machine: *//p')
  case "$want:$machine" in
    x86_64:*X86-64* | aarch64:*AArch64*) ;;
    ":") echo "cannot read ELF machine of $path" >&2; return 1 ;;
    *) echo "$path is $machine but the build was asked for $want" >&2; return 1 ;;
  esac
  # LC_ALL=C 不能省：非英语环境下 ldd 会把 “not a dynamic executable” 翻译成中文。
  # 也不能写成 `ldd | grep -q`：脚本开头是 set -o pipefail，而 ldd 对静态二进制恰恰
  # **以 1 退出**（x86_64 上它输出 “statically linked” 并以 0 退出），于是只有交叉产物
  # 那一档会被误判成“不是静态链接”，本地 both 模式实测就是这样挂的。
  local ldd_output
  ldd_output=$(LC_ALL=C ldd "$path" 2>&1 || true)
  case "$ldd_output" in
    *"not a dynamic executable"* | *"statically linked"*) ;;
    *) echo "$path is not statically linked: $ldd_output" >&2; return 1 ;;
  esac
  echo "verified: static $want binary at $path"
}

for artifact in "${outputs[@]}"; do
  verify_static_binary "${artifact%%:*}" "${artifact##*:}"
done
for launcher in target/release/glibc-bundle-launcher target/release/glibc-bundle-launcher-aarch64; do
  [ -f "$launcher" ] || continue
  case "$(LC_ALL=C readelf -h "$launcher" | sed -n 's/^ *Machine: *//p')" in
    *X86-64*) slot=x86_64 ;;
    *AArch64*) slot=aarch64 ;;
    *) echo "cannot classify $launcher" >&2; exit 1 ;;
  esac
  case "$launcher" in
    *-aarch64) want=aarch64 ;;
    *) want=x86_64 ;;
  esac
  # 槽位放错架构正是 Lens 那次 “invalid ELF header” 的形态：build.rs 只按文件名取
  # 内嵌启动器，不看内容，所以这里必须把关。
  [ "$slot" = "$want" ] || { echo "launcher $launcher is $slot but the slot expects $want" >&2; exit 1; }
  echo "verified launcher: $(basename "$launcher") = $slot"
done
