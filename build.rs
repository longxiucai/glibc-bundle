use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const EMBED_MAGIC: &[u8; 8] = b"GBRT0001";

fn project_path(value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join(path)
    }
}

fn env_path(key: &str, default: &str) -> PathBuf {
    match env::var(key) {
        Ok(value) if !value.is_empty() => project_path(&value),
        _ => project_path(default),
    }
}

fn push_u32(output: &mut Vec<u8>, value: u32) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(output: &mut Vec<u8>, value: u64) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn pack_directory(root: &Path) -> io::Result<Vec<u8>> {
    fn walk(root: &Path, current: &Path, output: &mut Vec<(String, u32, u8, Vec<u8>)>) -> io::Result<()> {
        for item in fs::read_dir(current)? {
            let item = item?;
            let path = item.path();
            let relative = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(&path)?;
                output.push((relative, 0o120777, 1, target.to_string_lossy().into_owned().into_bytes()));
            } else if metadata.is_dir() {
                walk(root, &path, output)?;
            } else if metadata.is_file() {
                #[cfg(unix)]
                let mode = metadata.permissions().mode();
                #[cfg(not(unix))]
                let mode = 0o644;
                output.push((relative, mode, 0, fs::read(&path)?));
            }
        }
        Ok(())
    }

    let mut entries = Vec::new();
    walk(root, root, &mut entries)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut output = Vec::new();
    output.extend_from_slice(EMBED_MAGIC);
    push_u64(&mut output, entries.len() as u64);
    for (name, mode, kind, data) in entries {
        push_u32(&mut output, name.len() as u32);
        output.extend_from_slice(name.as_bytes());
        push_u32(&mut output, mode);
        output.push(kind);
        push_u64(&mut output, data.len() as u64);
        output.extend_from_slice(&data);
    }
    Ok(output)
}

fn write_blob(out_dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    fs::write(out_dir.join(name), data)
}

/*
 * 内嵌启动器只按文件名取是不够的：喂进错架构（或错格式）的文件时构建依然是绿的，
 * 但产出的 bundle 到目标机上只表现为 “invalid ELF header / 无法执行二进制文件”，
 * 根本反查不到是打包阶段错了 —— Lens 那次就是这个形态。所以在这里读 e_machine
 * 校验槽位（0x3e=x86_64，0xb7=aarch64），不对就直接让构建失败。
 * 启动器不存在（还没编）不算错，只警告：CI 与本地都存在分档构建的顺序。
 */
fn check_launcher_arch(path: &Path, data: &[u8], want: u16, slot: &str) {
    let name = slot.strip_prefix("launcher-").unwrap_or(slot);
    if data.is_empty() {
        println!(
            "cargo:warning=no {name} launcher at {}; bundles will not be executable \
             standalone until scripts/build.sh produces it",
            path.display()
        );
        return;
    }
    if data.len() < 20 || &data[..4] != b"\x7fELF" {
        panic!("launcher slot {slot} is not an ELF file: {}", path.display());
    }
    let machine = u16::from_le_bytes([data[18], data[19]]);
    if machine != want {
        panic!("launcher slot {slot} holds e_machine 0x{machine:x} but must be 0x{want:x}: {}", path.display());
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=GLIBC_BUNDLE_RUNTIME");
    println!("cargo:rerun-if-env-changed=GLIBC_BUNDLE_RUNTIME_AARCH64");
    println!("cargo:rerun-if-env-changed=GLIBC_BUNDLE_APPIMAGE_RUNTIME");
    println!("cargo:rerun-if-env-changed=GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64");
    println!("cargo:rerun-if-env-changed=GLIBC_BUNDLE_LAUNCHER_X86_64");
    println!("cargo:rerun-if-env-changed=GLIBC_BUNDLE_LAUNCHER_AARCH64");
    println!("cargo:rerun-if-changed=env/runtime/ubuntu-24.04-x86_64");
    println!("cargo:rerun-if-changed=env/runtime/ubuntu-24.04-aarch64");
    println!("cargo:rerun-if-changed=env/runtime/ubuntu-24.04-aarch64-gui-common");
    println!("cargo:rerun-if-changed=env/runtime/ubuntu-24.04-x86_64-gui-common");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::create_dir_all(&out_dir).unwrap();

    let runtime_x86_64 = env_path("GLIBC_BUNDLE_RUNTIME", "env/runtime/ubuntu-24.04-x86_64");
    let runtime_aarch64 = env_path("GLIBC_BUNDLE_RUNTIME_AARCH64", "env/runtime/ubuntu-24.04-aarch64");
    let runtime_appimage = env_path("GLIBC_BUNDLE_APPIMAGE_RUNTIME", "env/runtime/ubuntu-24.04-x86_64-gui-common");
    let runtime_appimage_aarch64 =
        env_path("GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64", "env/runtime/ubuntu-24.04-aarch64-gui-common");

    let blob_x86_64 = if runtime_x86_64.join("manifest.txt").is_file() {
        pack_directory(&runtime_x86_64).unwrap()
    } else {
        Vec::new()
    };
    let blob_aarch64 = if runtime_aarch64.join("manifest.txt").is_file() {
        pack_directory(&runtime_aarch64).unwrap()
    } else {
        Vec::new()
    };
    let blob_appimage = if runtime_appimage.join("manifest.txt").is_file() {
        pack_directory(&runtime_appimage).unwrap()
    } else {
        Vec::new()
    };
    let blob_appimage_aarch64 = if runtime_appimage_aarch64.join("manifest.txt").is_file() {
        pack_directory(&runtime_appimage_aarch64).unwrap()
    } else {
        Vec::new()
    };

    let launcher_x86_64 = env_path("GLIBC_BUNDLE_LAUNCHER_X86_64", "target/release/glibc-bundle-launcher");
    let launcher_aarch64 = env_path("GLIBC_BUNDLE_LAUNCHER_AARCH64", "target/release/glibc-bundle-launcher-aarch64");
    /*
     * 必须显式声明对 launcher 文件的依赖：默认只对 env/runtime 目录和几个环境变量
     * 敏感，而 launcher 是同一个 workspace 里的另一个二进制目标。少了这两行，
     * “先编 launcher 再编主程序”的那次 cargo build 会把**上一次**的 launcher 内嵌进
     * bundle，于是 bundle 里直接执行时用的是旧启动器逻辑（新加的 manifest 字段全部失效），
     * 且要连编两次才恢复正常——对 clone 后一次性构建的用户来说是隐性错误产物。
     */
    println!("cargo:rerun-if-changed={}", launcher_x86_64.display());
    println!("cargo:rerun-if-changed={}", launcher_aarch64.display());
    let launcher_blob_x86_64 = fs::read(&launcher_x86_64).unwrap_or_default();
    let launcher_blob_aarch64 = fs::read(&launcher_aarch64).unwrap_or_default();
    check_launcher_arch(&launcher_x86_64, &launcher_blob_x86_64, 0x3e, "launcher-x86_64");
    check_launcher_arch(&launcher_aarch64, &launcher_blob_aarch64, 0xb7, "launcher-aarch64");

    write_blob(&out_dir, "runtime-x86_64.bin", &blob_x86_64).unwrap();
    write_blob(&out_dir, "runtime-aarch64.bin", &blob_aarch64).unwrap();
    write_blob(&out_dir, "runtime-appimage.bin", &blob_appimage).unwrap();
    write_blob(&out_dir, "runtime-appimage-aarch64.bin", &blob_appimage_aarch64).unwrap();
    write_blob(&out_dir, "launcher-x86_64.bin", &launcher_blob_x86_64).unwrap();
    write_blob(&out_dir, "launcher-aarch64.bin", &launcher_blob_aarch64).unwrap();

    let mut generated = String::new();
    generated.push_str(
        "#[allow(dead_code)]\npub static EMBEDDED_RUNTIME_X86_64: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/runtime-x86_64.bin\"));\n",
    );
    generated.push_str(
        "#[allow(dead_code)]\npub static EMBEDDED_RUNTIME_AARCH64: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/runtime-aarch64.bin\"));\n",
    );
    generated.push_str(
        "#[allow(dead_code)]\npub static EMBEDDED_RUNTIME_APPIMAGE: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/runtime-appimage.bin\"));\n",
    );
    generated.push_str(
        "#[allow(dead_code)]\npub static EMBEDDED_RUNTIME_APPIMAGE_AARCH64: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/runtime-appimage-aarch64.bin\"));\n",
    );
    generated.push_str(
        "#[allow(dead_code)]\npub static EMBEDDED_LAUNCHER_X86_64: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/launcher-x86_64.bin\"));\n",
    );
    generated.push_str(
        "#[allow(dead_code)]\npub static EMBEDDED_LAUNCHER_AARCH64: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/launcher-aarch64.bin\"));\n",
    );
    /*
     * 运行时不入库（体积大且受上游发行版许可证约束），所以 clone 之后直接
     * cargo build 会得到一个能编译、能运行、但每次调用都报“没有可用运行时”的空壳。
     * 与其让人对着 13MB 的二进制猜原因，不如在构建阶段就把话说明白。
     */
    let embedded = env::var("CARGO_FEATURE_EMBEDDED").is_ok();
    if embedded && blob_x86_64.is_empty() && blob_appimage.is_empty() {
        println!(
            "cargo:warning=no runtime found in {} or {}; the binary will not be able to \
             bundle anything until you run ./scripts/build.sh (needs Docker), or point \
             GLIBC_BUNDLE_RUNTIME / GLIBC_BUNDLE_APPIMAGE_RUNTIME at a directory containing \
             manifest.txt",
            runtime_x86_64.display(),
            runtime_appimage.display()
        );
    }

    fs::write(out_dir.join("embedded.rs"), generated).unwrap();
}
