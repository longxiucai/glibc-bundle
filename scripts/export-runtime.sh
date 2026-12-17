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
runtime=$GLIBC_BUNDLE_RUNTIME
mkdir -p "$runtime/lib" tests/build

if ! docker image inspect glibc-bundle-runtime:24.04 >/dev/null 2>&1; then
  build_args=()
  [ -n "${HTTPS_PROXY:-${https_proxy:-}}" ] && build_args+=(--build-arg "HTTPS_PROXY=${HTTPS_PROXY:-$https_proxy}" --build-arg "https_proxy=${HTTPS_PROXY:-$https_proxy}")
  [ -n "${HTTP_PROXY:-${http_proxy:-}}" ] && build_args+=(--build-arg "HTTP_PROXY=${HTTP_PROXY:-$http_proxy}" --build-arg "http_proxy=${HTTP_PROXY:-$http_proxy}")
  # 显式钉住 amd64：本地 ubuntu:24.04 标签可能被交叉构建换成 arm64，那时不带
  # --platform 会静默导出一套 arm64 的 "x86_64" 运行时，产物到目标机上才炸。
  docker build --platform linux/amd64 --network host "${build_args[@]}" --target runtime -t glibc-bundle-runtime:24.04 env/build
fi

docker run --rm --platform linux/amd64 --network none \
  -v "$root/tests/build:/output" \
  glibc-bundle-runtime:24.04 bash -lc '
    set -euo pipefail
    cat > /output/version-test.c <<"EOF"
#include <stdio.h>
#include <pthread.h>
static void *worker(void *arg) { (void)arg; return NULL; }
int main(void) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, worker, NULL) != 0) return 2;
    pthread_join(thread, NULL);
    puts("glibc 2.34+ test: OK");
    return 0;
}
EOF
    gcc -pthread /output/version-test.c -o /output/version-test
    /output/version-test

    cat > /output/private-lib.c <<"EOF"
const char *private_value(void) { return "private-lib-ok"; }
EOF
    cat > /output/private-main.c <<"EOF"
#include <stdio.h>
#include <pthread.h>
extern const char *private_value(void);
static void *worker(void *arg) { (void)arg; return NULL; }
int main(void) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, worker, NULL) != 0) return 2;
    pthread_join(thread, NULL);
    puts(private_value());
    return 0;
}
EOF
    gcc -fPIC -shared /output/private-lib.c -Wl,-soname,libprivate.so.1 -o /output/libprivate.so.1
    gcc -pthread /output/private-main.c /output/libprivate.so.1 -Wl,-rpath,\$ORIGIN -o /output/private-test
    /output/private-test

    cat > /output/exec-test.c <<"EOF"
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--child") == 0) {
        puts("exec-child-ok");
        return 0;
    }
    puts("exec-parent-start");
    char *args[] = { "/proc/self/exe", "--child", NULL };
    execvp(args[0], args);
    perror("execvp");
    return 3;
}
EOF
    gcc /output/exec-test.c -o /output/exec-test
    /output/exec-test

    cat > /output/dlplugin.c <<"EOF"
const char *dlplugin_value(void) { return "dlopen-ok"; }
EOF
    cat > /output/dlopen-test.c <<"EOF"
#include <dlfcn.h>
#include <stdio.h>
int main(void) {
    void *handle = dlopen("/opt/glibc-bundle-plugin/libdlplugin.so", RTLD_NOW);
    if (!handle) { puts(dlerror()); return 2; }
    const char *(*value)(void) = (const char *(*)(void))dlsym(handle, "dlplugin_value");
    if (!value) return 3;
    puts(value());
    return 0;
}
EOF
    gcc -fPIC -shared /output/dlplugin.c -o /output/libdlplugin.so
    gcc /output/dlopen-test.c -ldl -o /output/dlopen-test
  '

docker run --rm --platform linux/amd64 --network none \
  -v "$root/$runtime:/runtime" \
  -v "$root/tests/build:/tests" \
  -v "$root/env/build/exec-shim.c:/shim.c:ro" \
  glibc-bundle-runtime:24.04 bash -lc '
    set -euo pipefail
    mkdir -p /runtime/lib
    queue=(/tests/version-test /lib64/ld-linux-x86-64.so.2)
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
    cp -L /lib64/ld-linux-x86-64.so.2 /runtime/lib/ld-linux-x86-64.so.2
    cp -L /lib/x86_64-linux-gnu/libm.so.6 /lib/x86_64-linux-gnu/libpthread.so.0 /lib/x86_64-linux-gnu/libdl.so.2 /lib/x86_64-linux-gnu/librt.so.1 /runtime/lib/
    cp -L /lib/x86_64-linux-gnu/libnss_*.so.2 /lib/x86_64-linux-gnu/libresolv.so.2 /lib/x86_64-linux-gnu/libgcc_s.so.1 /lib/x86_64-linux-gnu/libstdc++.so.6 /runtime/lib/
    gcc -shared -fPIC -O2 /shim.c -o /runtime/lib/libgb_exec.so -Wl,--no-as-needed -ldl -Wl,--as-needed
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
    loader=$(ldd --version | sed -n '1p' | grep -oE "[0-9.]+$")
    cat > /runtime/manifest.txt <<EOF
FORMAT=1
LOADER=lib/ld-linux-x86-64.so.2
LIBRARY_PATH=lib
GLIBC_VERSION=$loader
ARCH=x86_64
EOF
    echo "exported glibc $loader"
  '
