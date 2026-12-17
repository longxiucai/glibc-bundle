# glibc-bundle

Run modern Linux binaries and AppImages on old glibc.

`glibc-bundle` packs a dynamic ELF executable — or an entire **AppImage** — together with a
matching glibc runtime into **one file** you can copy to any machine. No root, no system
libraries touched, no container runtime, no FUSE. The payload is verified with CRC32 and
extracted into the user's content-addressed cache on first run.

[English](#english) · [中文](#%E4%B8%AD%E6%96%87)

---

<a id="english"></a>

## Why

The `GLIBC_2.xx not found` error is the most common reason a freshly downloaded Linux
binary refuses to start on an enterprise or LTS desktop. Those machines ship glibc from
2019–2021; upstream binaries are built against 2.35+. The usual answers all have a cost:

| Approach | Problem |
| --- | --- |
| **AppImage** | Solves packaging, not the host glibc floor — the runtime itself needs a new glibc. |
| **Distrobox / container** | Needs a container runtime, an image, and a daemon on the target machine. |
| **`LD_PRELOAD` of a new libc** | Breaks as soon as the program re-execs or spawns a child. |
| **polyglotbin** | Stopped shipping glibc > 2.17 (defunct). |
| **AI-Elf / brainglot** | Patch the interpreter, but do not follow `exec*`/`posix_spawn`/`dlopen` into child processes, and don't handle AppImages. |
| **`glibc-bundle`** | Single file, follows every child process, unpacks AppImages without running them, and never writes to the system. |

## Proof (measured on this machine)

Host: Kylin V10 SP1, `ldd (Ubuntu GLIBC 2.31-0kylin9.1k22.5) 2.31`.

```console
$ ./iloader-linux-amd64.AppImage --version
iloader: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.32' not found (required by iloader)
iloader: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.33' not found (required by iloader)
iloader: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.34' not found (required by iloader)

$ glibc-bundle appimage ./iloader-linux-amd64.AppImage iloader.bundle
built iloader.bundle (446 files)

$ ./iloader.bundle --version          # runs
```

Same story for a plain ELF. A binary linked against `pthread_create` from glibc 2.34:

```console
$ ./version-test
./version-test: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.34' not found
$ glibc-bundle build ./version-test version-test.bundle && ./version-test.bundle
glibc 2.34+ test: OK
```

## Install

Grab the single static binary from [releases](../../releases) — it references no glibc
symbols at all, so it runs on a host older than the binaries you are trying to fix. Each
release ships one asset per architecture, and **both** assets can package both architectures
(they embed the x86_64 *and* aarch64 runtimes and launchers); the only difference is which
CPU the tool itself runs on:

```bash
arch=$(uname -m)          # x86_64 or aarch64
curl -LO "https://github.com/longxiucai/glibc-bundle/releases/latest/download/glibc-bundle-$arch"
chmod +x "glibc-bundle-$arch" && mv "glibc-bundle-$arch" /usr/local/bin/glibc-bundle
ldd glibc-bundle          # "not a dynamic executable" / "statically linked"
```

Or build from source (needs Docker, which is only used to export the Ubuntu 24.04 runtimes):

```bash
git clone https://github.com/longxiucai/glibc-bundle && cd glibc-bundle
cp .env.example .env
./scripts/build.sh          # -> target/release/glibc-bundle (static, runtimes embedded)
./scripts/test.sh
```

Runtimes are **not** committed (size + upstream distribution licenses). `build.sh` exports
them and embeds them at compile time, so the resulting binary is fully self-contained. A
plain `cargo build` succeeds too, but warns that no runtime was found — until you run
`build.sh` or point `GLIBC_BUNDLE_RUNTIME` at a runtime directory.

### aarch64 runtime

Yes — arm64 needs its own GUI runtime, exactly like `env/runtime/ubuntu-24.04-x86_64-gui-common`:
the glibc that gets embedded into a bundle has to match the architecture of the binary inside
it. Set both variables in `.env` and the export script builds the second pair (under qemu, so
it is slow):

```bash
# .env (already present in .env.example)
GLIBC_BUNDLE_RUNTIME_AARCH64=env/runtime/ubuntu-24.04-aarch64
GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64=env/runtime/ubuntu-24.04-aarch64-gui-common

GLIBC_BUNDLE_TARGET_ARCHS=aarch64 ./scripts/build.sh
```

`build.sh` exports only the host architecture unless `GLIBC_BUNDLE_TARGET_ARCHS` asks for
more, because the extraction tooling has to run on the build machine. With
`GLIBC_BUNDLE_TARGET_ARCHS=aarch64` it additionally exports the arm64 CLI runtime and arm64
GUI runtime and builds the static arm64 launcher, so one binary can package both
architectures. Each export script is also runnable on its own
(`export-runtime-aarch64.sh`, `export-appimage-runtime.sh`, `build-aarch64-launcher.sh`), and
`export-appimage-runtime.sh` handles both architectures in one pass whenever the
`GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64` directory is configured.

## Usage

One entry point for all three input kinds — plain ELF, AppImage, existing bundle:

```bash
glibc-bundle <program|appimage|bundle> [args...]     # auto-detect, cache, run
glibc-bundle build   <program>   <out.bundle>        # single file for a plain ELF
glibc-bundle appimage <appimage> <out.bundle>        # single file for an AppImage
glibc-bundle run     <bundle>    [args...]
```

The generated `.bundle` is a standalone executable: send it anywhere and run it directly.

## How it works

- **Static launcher.** A tiny `crt-static` Rust launcher carries the payload; it depends on
  no host glibc symbols. It verifies the trailing CRC32, extracts on first run into a
  content-addressed cache, and reuses it afterwards.
- **Bundled glibc.** Ubuntu 24.04's loader and libraries start the target program via
  `--library-path`, so the host's libc is never consulted.
- **`PT_INTERP` rewriting for AppImages.** Extracted executables get their interpreter
  patched instead of being launched through the loader, which preserves `/proc/self/exe` —
  essential for Electron/Chromium apps that locate resources relative to their own path.
- **An `LD_PRELOAD` shim covers process spawning.** `exec*` (all seven variants),
  `posix_spawn`/`posix_spawnp` and `dlopen` are intercepted, so child processes stay inside
  the bundled glibc world — and the inverse holds too: host programs the app spawns
  (`git`, `ssh`, a shell) get the unpack directory *removed* from `LD_LIBRARY_PATH`, which
  is what prevents `_dl_audit_symbind_alt`-style symbol poisoning.
- **Dependency closure at build time.** `DT_NEEDED` plus `RUNPATH`/`RPATH` are resolved and
  private `.so` files are collected; anything still missing is reported during the build
  rather than at 3 a.m. on the target machine.

## AppImage compatibility

AppImages are built by many different tools (appimagekit, linuxdeploy, Electron Builder,
hand-rolled scripts), so behaviour is driven by the format and by on-disk evidence, never by
per-package rules:

- **Extraction never requires running the package.** Three strategies, in order of fidelity:
  let the bundled runtime do `--appimage-extract`; else run it with our own loader (works
  when the host glibc is too old to execute it); else locate the squashfs image from its
  **superblock self-consistency** (`block_size == 1 << block_log`, major 4, image fits in the
  file) and unpack it with the `unsquashfs` embedded in the runtime. Type-1 and type-2 both
  work — a missing `AI\x02` trailer or a bogus `e_machine` doesn't stop it. Candidate offsets
  (ELF section-table end, program-header end, 4K/16K-aligned, the `AI\x02A` trailer, then a
  single bounded 512 KB window after the program headers) are tried first, so locating the
  image costs a handful of 96-byte probes plus at most one 512 KB read, independent of package
  size — the largest package in the local test set is a 271 MB Electron app. Only if all of
  those miss does the streaming full-file scan run, in 4 MB chunks with overlap, so it never
  holds the file in memory.
  Force a strategy with `GLIBC_BUNDLE_APPIMAGE_EXTRACT=self|native|auto`.
  **Detection and extraction share one candidate set on purpose.** Misclassifying a real
  package as a plain ELF is far worse than the reverse: the bundle builds "successfully"
  without its AppDir and only fails on the customer's machine. Auto-detection still needs the
  file to look like ELF64, so a package with a fully **zeroed** header has to be built with
  the explicit `glibc-bundle appimage ...` subcommand (extraction itself handles it via the
  streaming scan).
- **Setuid survives the whole pipeline.** `chrome-sandbox` is `4755` in the image, and
  rewriting `PT_INTERP` is a write — which silently clears setuid. Modes are read back from
  `unsquashfs -llc` and re-applied after extraction and after patching, so Electron's
  sandbox doesn't quietly degrade.
- **Entry point: `AppRun` first.** Packers put `QT_PLUGIN_PATH`, `GI_TYPELIB_PATH`,
  `GDK_PIXBUF_MODULE_FILE` and friends into `AppRun`/`apprun-hooks`; going straight to the
  `.desktop` `Exec` skips them. `.desktop` files are sorted before selection so the same
  package always produces the same bundle.
- **`.desktop` launch flags are extracted but not injected by default.** Mounting an
  AppImage runs `AppRun` itself; only desktop integrations (appimaged, AIs) append the
  `.desktop` arguments, so not injecting them is what double-clicking the package would
  have done. Some packers do put a required flag only in the desktop file - `dbgate`
  ships `Exec=AppRun --no-sandbox %U`, which matters on hosts with user namespaces
  disabled. Extraction is therefore built in (quoting and escapes per the freedesktop
  spec, `%U`/`%f` field codes dropped, user arguments last) and injection is opt-in via
  `GLIBC_BUNDLE_APPIMAGE_DESKTOP_ARGS=on`; when off, the build prints exactly which
  arguments it skipped. One trap when testing this: with `ELECTRON_RUN_AS_NODE=1` in the
  environment, Electron starts as plain Node and rejects every Chromium flag as
  `bad option: --no-sandbox`, which looks like a packaging bug but is not.
- **Library directories are discovered, not guessed.** Any directory whose name starts with
  `lib`, or whose parent does, and that actually contains `.so` files — covering `usr/lib`,
  `usr/lib/<multiarch>`, top-level `lib/`, and the package root. No hard-coded triplet.
- **WebKitGTK helper processes found.** `WebKitNetworkProcess`/`WebKitWebProcess` are located
  through a compile-time *relative* path, so the working directory is set to the `lib`
  parent that actually holds `webkit2gtk-*` — only when `libwebkit2gtk-*` is present.
- **Architecture follows the package.** When `AppRun` is a shell script (no `e_machine` to
  read), the architecture comes from real ELFs inside the package. Extraction tooling and the
  embedded glibc are chosen **separately** — tooling must run on the build host, the glibc
  must match the target — so cross-arch packaging is possible and a mismatch fails loudly at
  build time instead of on the customer's desktop.
- **Already-extracted AppDirs work too.** Pass the directory instead of the file.

## Configuration

| Variable | Meaning |
| --- | --- |
| `GLIBC_BUNDLE_HOME` | Unpack cache; default `$XDG_CACHE_HOME/glibc-bundle` or `$HOME/.cache/glibc-bundle`. |
| `GLIBC_BUNDLE_CONFIG` | Optional config file for the installed tool. Unlike build scripts, the tool never reads `./.env`, so a random working directory cannot inject settings. |
| `GLIBC_BUNDLE_RUNTIME` | x86_64 CLI runtime directory. |
| `GLIBC_BUNDLE_RUNTIME_AARCH64` | aarch64 CLI runtime directory. |
| `GLIBC_BUNDLE_APPIMAGE_RUNTIME` | GUI runtime used to unpack x86_64 AppImages. |
| `GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64` | aarch64 GUI runtime (embedded glibc for arm64 packages). |
| `GLIBC_BUNDLE_APPIMAGE_EXTRACT` | `auto` (default), `self`, or `native`. |
| `GLIBC_BUNDLE_APPIMAGE_HOST_DEPS` | Default: warn only. Set `bundle` to also embed the host dependency closure into `host-libs/`. |
| `GLIBC_BUNDLE_APPIMAGE_DESKTOP_ARGS` | Default: off (extracted arguments are reported, not injected). Set `on` to pass `.desktop` `Exec=` arguments through. |
| `GLIBC_BUNDLE_TARGET_ARCHS` | Build-time only: extra architectures `build.sh` should export runtimes and launchers for (e.g. `aarch64`). Host architecture is always built. |
| `GLIBC_BUNDLE_LIBRARY_PATH` | Extra dependency search paths, `:`-separated. |
| `GLIBC_BUNDLE_EXTRA_LIBS` | Extra libraries to place in `program-libs/`. |
| `GLIBC_BUNDLE_DLOPEN_REDIRECT` | `from=to` redirects, `|`-separated; `{ROOT}` supported. |

Runtime configuration is read from the environment, then from the file named by
`GLIBC_BUNDLE_CONFIG`; relative paths resolve against the current directory. Build scripts
still read the repository's `.env`/`.env.example`, which affects export/build time only.

## Test coverage

`scripts/regress-appimages.sh` runs real packages end to end. Six AppImages from four
different toolkits — Cursor (VS Code / Electron), Lens (Electron), dbgate (Electron 30),
Reqable, iLoader (WebKitGTK), Plume Impactor (GTK) — build and launch with **no**
`symbol lookup error`, `undefined symbol`, `invalid ELF header`, `Unable to spawn a new
child process`, or `GLIBC_* not found`. Unit tests (17) cover squashfs location (including a
payload hidden in the alignment gap), manifest parsing, `Exec=` tokenising, permission
restoration, and symlink-escape safety.

## Limitations (honest)

- **The primary, fully-tested target is an old x86_64 host** — the six regression AppImages
  are x86_64 and were built and launched natively here. aarch64 is covered too, but with
  smaller packages.
- **aarch64 is verified on real ARM silicon**, not only under qemu: a Kylin V10 (Sword)
  aarch64 machine, kernel 4.19.90, **glibc 2.28**. There, the release binary
  `glibc-bundle-aarch64` is statically linked and runs, a program needing `GLIBC_2.34` fails
  natively and works once bundled (including a private `DT_NEEDED` library and the
  `execvp`-re-exec child), and **two real upstream aarch64 AppImages** (appimagetool and
  linuxdeploy, continuous builds) bundle and run. Cross-arch was also exercised in the
  awkward direction: an x86_64 bundle produced *on that ARM machine* runs on an x86_64 host.
  What is still **not** tested on ARM silicon: a large Electron/GPU arm64 application — the
  arm64 GUI runtime's library set was built from x86_64 package names and only checked
  mechanically, so treat heavyweight arm64 GUI apps as unverified.
- **Eager binding is covered.** The shim's `dlsym` reference must resolve against
  `libdl.so.2`, because hosts older than glibc 2.34 do not export `dlsym` from `libc.so.6`
  at all. Lazy binding hides a wrong attribution through the loader's cross-library
  fallback, but full-RELRO child binaries (which carry `DF_BIND_NOW` themselves) resolve at
  startup and die with a relocation error, so `LD_BIND_NOW=1` and bundled subprocesses are
  both exercised on an old aarch64 host.
- **This fixes a glibc/runtime version gap, not a missing graphics stack.** X11/Wayland,
  D-Bus, fonts, GPU drivers and services such as `usbmuxd` still have to exist on the host.
- **AppImage support is best-effort by design.** Packages that mount themselves, require a
  real FUSE path, or self-update are not covered — we hand them an unpacked AppDir, not a
  mount point.
- The embedded runtime is Ubuntu 24.04 glibc 2.39. You are responsible for your own
  redistribution compliance with the upstream distribution's licenses.
- CRC32 detects corruption. It is **not** a security signature; don't treat a bundle as a
  trusted artifact.

## Development

```bash
cargo test --release                    # unit tests, no Docker needed
./scripts/build.sh                      # static binary with embedded runtimes
./scripts/test.sh                       # static-ness + glibc-version + exec/dlopen checks
./scripts/regress-appimages.sh a.AppImage b.AppImage ...
```

`GLIBC_BUNDLE_TARGET=both ./scripts/build.sh` also cross-builds the aarch64 binary. The arm64
container runs under qemu, so it costs roughly 20 extra minutes on this machine; that single
command is what `.github/workflows/release.yml` runs on every tag, so a local build and a
release build go through the same code path instead of two that can drift apart.

Roughly 3.6k lines of Rust, **zero crates** — `Cargo.lock` contains a single entry.

## License

MIT — see `LICENSE`. The embedded glibc comes from Ubuntu 24.04 packages; redistributing a
built binary means you are redistributing those libraries too, so check the upstream
distribution licenses before you ship bundles to third parties.

---

<a id="中文"></a>

## 中文

把动态 ELF 程序或 **AppImage** 连同匹配的 glibc 运行时封装成**单个文件**，拷到任意
Linux 机器上直接运行。不写系统目录、不需要 root、不需要容器运行时、不依赖 FUSE。
载荷带 CRC32 校验，首次运行按内容摘要解包缓存，之后复用。

### 解决什么问题

企业/LTS 桌面常见的 `GLIBC_2.xx not found`：宿主 glibc 是 2019–2021 年的，上游二进制
按 2.35+ 构建。现有方案各有代价：AppImage 只解决打包、不解决宿主 glibc 下限（它自带的
运行时本身就要求较新的 glibc）；容器方案要装运行时和镜像；`LD_PRELOAD` 新 libc 在程序
重新 `exec` 或派生子进程时就失效；polyglotbin 已停更（不再提供 2.17 以上的 glibc）；
AI-Elf / brainglot 会改解释器，但不跟随 `exec*`/`posix_spawn`/`dlopen`，也不处理
AppImage。

### 实测证据

宿主：Kylin V10 SP1，`ldd (Ubuntu GLIBC 2.31-0kylin9.1k22.5) 2.31`。

```console
$ ./iloader-linux-amd64.AppImage --version
iloader: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.32' not found (required by iloader)
iloader: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.33' not found (required by iloader)
iloader: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.34' not found (required by iloader)

$ glibc-bundle appimage ./iloader-linux-amd64.AppImage iloader.bundle
built iloader.bundle (446 files)

$ ./iloader.bundle --version          # 正常启动
```

### 安装

Release 里每个架构各一个纯静态二进制，不依赖任何宿主 glibc 符号。**两个产物的能力相同**
（都内嵌 x86_64 与 aarch64 两套运行时和启动器，都能打包两种架构的程序），区别只在于工具
本身跑在什么 CPU 上：

```bash
arch=$(uname -m)          # x86_64 或 aarch64
curl -LO "https://github.com/longxiucai/glibc-bundle/releases/latest/download/glibc-bundle-$arch"
chmod +x "glibc-bundle-$arch" && mv "glibc-bundle-$arch" /usr/local/bin/glibc-bundle
```

也可以从源码构建（只有导出运行时这一步需要 Docker）：

```bash
git clone https://github.com/longxiucai/glibc-bundle && cd glibc-bundle
cp .env.example .env
./scripts/build.sh          # 产出 target/release/glibc-bundle，运行时已内嵌
./scripts/test.sh
```

运行时目录不入库（体积与上游发行版许可证），由脚本从 Ubuntu 24.04 镜像导出并在编译期
内嵌，最终产物自包含。直接 `cargo build` 也能过，但会警告“没有找到运行时”，在没跑
`build.sh` 之前无法打包任何东西。

### 工作方式

- **静态启动器**不依赖宿主 glibc，负责解包、CRC32 校验与按摘要缓存。
- **内嵌 Ubuntu 24.04 的 loader 与库**，用 `--library-path` 启动目标程序，完全不碰宿主 libc。
- **AppImage 走 `PT_INTERP` 重写**而不是套 loader，保留 `/proc/self/exe`，兼容
  Electron/Chromium 这类按自身路径定位资源的程序。
- **`LD_PRELOAD` shim 覆盖进程派生**：拦截全部 `exec*`（`execve`/`execv`/`execl`/
  `execlp`/`execle`/`execvp`/`execvpe`）与 `posix_spawn`/`posix_spawnp`/`dlopen`。
  bundle 内的 ELF 继续留在内嵌 glibc 环境；被拉起的宿主程序（`git`/`ssh`/shell）反而会
  从 `LD_LIBRARY_PATH` 里剔除解包目录，避免 `_dl_audit_symbind_alt` 一类符号毒化。
- **构建期解析依赖**：读 `DT_NEEDED` 与 `RUNPATH`/`RPATH` 收集程序私有 `.so`，并对
  “包里没有、宿主也找不到”的依赖当场报出，而不是等目标机上运行时才炸。

### AppImage 兼容性

不同打包工具差异很大，这里只按格式与磁盘证据处理，**不做任何按具体包的特例**：

- **解包不依赖宿主能跑这个包**：依次尝试包内运行时自解 → 用内嵌 loader 代跑它 →
  按 squashfs **超级块自洽性**（`block_size == 1 << block_log`、major=4、镜像长度不超出
  文件）定位镜像后用内嵌 `unsquashfs` 解包。type1/type2、有无 `AI\x02` trailer、
  `e_machine` 被改错都不影响。先按候选偏移直读（段表末、phdr 末、4K/16K 对齐、trailer
  声明值，随后最多再读一个 512 KB 的窗口），全部落空才退化成流式全文扫描，所以定位镜像
  的开销与包大小无关（本地最大的测试包是 271 MB 的 Electron 应用）。
  **“这是不是 AppImage”的判定与解包刻意共用同一套候选**：把真包误判成普通 ELF 的代价
  远大于反向——产物看着建好了却没有 AppDir，只会在目标机上失败。不过自动识别仍要求文件
  看起来是 ELF64，所以 ELF 头被**整段清零**的包要显式用 `glibc-bundle appimage ...`
  子命令（解包本身靠流式扫描是能处理的）。
- **setuid 全程保留**：改 `PT_INTERP` 本身就是一次写操作，内核会顺手清掉 setuid；
  这里会从 `unsquashfs -llc` 读回权限并在解包、打补丁之后补回，`chrome-sandbox` 维持 4755，
  Electron 沙箱不会静默失效。
- **入口优先 `AppRun`**（打包器把 `QT_PLUGIN_PATH`、`GI_TYPELIB_PATH` 等准备步骤写在里面），
  多个 `.desktop` 时按路径排序后选取，保证同一包每次产出一致。
- **`.desktop` 的启动参数会提取、但默认不注入**：挂载 AppImage 时执行的就是 AppRun 本身，
  只有桌面集成（appimaged、AIs）才会附加 `.desktop` 里的参数，所以“不注入”才等价于
  双击运行。确实有打包器把必需参数只写在 desktop 文件里——dbgate 的
  `Exec=AppRun --no-sandbox %U` 就是这样，在禁用了 user namespace 的宿主上会需要它。
  因此提取逻辑内置（按 freedesktop 规则处理引号与转义、丢弃 `%U/%f` 字段码、用户参数排在
  最后），注入用 `GLIBC_BUNDLE_APPIMAGE_DESKTOP_ARGS=on` 显式打开；关闭时建包会打印跳过了
  哪些参数，便于发现这个开关。排查参数问题前先确认环境里没有 `ELECTRON_RUN_AS_NODE=1`：
  带着它启动 Electron 会退化成 Node，任何 Chromium 参数都会变成 `bad option: --no-sandbox`。
- **库目录靠扫描发现**，不硬编码 `x86_64-linux-gnu` 之类 triplet，覆盖 `usr/lib`、
  `usr/lib/<multiarch>`、顶层 `lib/` 与包根目录。
- **WebKitGTK 的辅助进程能找到**：`WebKitNetworkProcess`/`WebKitWebProcess` 用的是编译期
  写死的**相对**路径，因此只在检测到 `libwebkit2gtk-*` 时，才把工作目录切到真正含有
  `webkit2gtk-*` 子目录的那个 `lib` 的父目录，其他包保持用户当前目录不变。
- **架构跟随包**：入口是 shell 脚本时改用包内真实 ELF 判定架构。“解包工具”按宿主架构选、
  “内嵌 glibc”按目标架构选，两者分开，因此可以交叉打包；配错架构会在建包时**明确报错并给出
  修复方式**，而不是等 bundle 到客户机器上以“无法执行二进制文件”失败。
- 已经解开的 AppDir 目录可以直接当输入，不必给 `.AppImage` 文件。

### 测试覆盖

`scripts/regress-appimages.sh` 跑真实包端到端回归。来自 4 种打包工具的 6 个 AppImage
（Cursor=VS Code/Electron、Lens=Electron、dbgate=Electron 30、Reqable、iLoader=WebKitGTK、
Plume Impactor=GTK）都能建包并启动，输出中没有 `symbol lookup error`、
`undefined symbol`、`invalid ELF header`、`Unable to spawn a new child process` 或
`GLIBC_* not found`。另有 17 个单元测试覆盖 squashfs 定位（含藏在对齐空洞里的载荷）、
manifest 解析、`Exec=` 词元切分、权限还原与符号链接越界防护。

### 限制（不粉饰）

- **主要且已完整验证的目标是“老旧 x86_64 宿主”**：回归用的 6 个 AppImage 全是 x86_64，
  在本机原生建包并启动。aarch64 是次要路径。
- **aarch64 只做了机制层面的验证，没上真机。** 在这台 x86_64 机器上打 aarch64 的包，产物里
  的启动器、`LOADER=lib/ld-linux-aarch64.so.1` 与 glibc 全是 aarch64，并且能在
  `docker run --platform linux/arm64` 里跑起来。两点说明：那个容器是 **qemu 用户态模拟**
  而不是 ARM 真机（它只能证明架构选择和加载链路是对的，证明不了 GPU/驱动行为）；测试用的
  arm64 包是我**自己拼的 AppDir**（内含真实 aarch64 载荷），因为本机没有厂商的 arm64
  AppImage。真实部署场景其实和交叉打包相反：在 glibc 太旧的 ARM 桌面上直接跑 aarch64 版
  的 `glibc-bundle`。
- **解决的是 glibc/运行库版本差，不是图形环境**：X11/Wayland、D-Bus、字体、GPU 驱动、
  `usbmuxd` 等服务仍需宿主提供。
- AppImage 为 best-effort：依赖自身挂载点、自更新或特殊 FUSE 行为的包不覆盖——我们提供
  解包后的 AppDir，不提供挂载路径。
- 内嵌运行时为 Ubuntu 24.04 glibc 2.39，二次分发请自行遵守上游发行版许可证。
- CRC32 只用于检测损坏，**不是安全签名**，不要把 bundle 当作可信制品。
