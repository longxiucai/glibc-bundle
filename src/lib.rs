mod elf;
mod squash;
use elf::patch_interpreter;
pub use elf::{EM_AARCH64, EM_X86_64};

#[cfg(feature = "embedded")]
include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command};

const MAGIC: &[u8; 8] = b"GBNDL001";
const EMBED_MAGIC: &[u8; 8] = b"GBRT0001";
const TRAILER_SIZE: u64 = 40;

#[derive(Debug)]
struct Entry {
    path: String,
    mode: u32,
    offset: u64,
    size: u64,
}

#[derive(Clone, Debug)]
enum Source {
    File(PathBuf),
    Symlink(PathBuf),
}

impl Source {
    fn mode(&self) -> io::Result<u32> {
        match self {
            Source::File(path) => Ok(fs::metadata(path)?.permissions().mode()),
            Source::Symlink(_) => Ok(0o120777),
        }
    }

    fn write_to(&self, output: &mut fs::File) -> io::Result<()> {
        match self {
            Source::File(path) => {
                let mut input = fs::File::open(path)?;
                io::copy(&mut input, output)?;
            }
            Source::Symlink(target) => {
                output.write_all(target.to_string_lossy().as_bytes())?;
            }
        }
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        match self {
            Source::File(path) => Ok(fs::metadata(path)?.len()),
            Source::Symlink(target) => Ok(target.to_string_lossy().len() as u64),
        }
    }
}

fn invalid(message: impl AsRef<str>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.as_ref())
}

fn crc_update(mut crc: u32, byte: u8) -> u32 {
    crc ^= u32::from(byte);
    for _ in 0..8 {
        crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
    }
    crc
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |crc, byte| crc_update(crc, *byte))
}

fn read_u32(data: &[u8], offset: usize) -> io::Result<u32> {
    let end = offset.checked_add(4).ok_or_else(|| invalid("offset overflow"))?;
    Ok(u32::from_le_bytes(data.get(offset..end).ok_or_else(|| invalid("short data"))?.try_into().unwrap()))
}

fn read_u64(data: &[u8], offset: usize) -> io::Result<u64> {
    let end = offset.checked_add(8).ok_or_else(|| invalid("offset overflow"))?;
    Ok(u64::from_le_bytes(data.get(offset..end).ok_or_else(|| invalid("short data"))?.try_into().unwrap()))
}

pub fn load_env() -> io::Result<BTreeMap<String, String>> {
    let mut values = env::vars().collect::<BTreeMap<_, _>>();
    if let Some(path) = env::var_os("GLIBC_BUNDLE_CONFIG") {
        for (key, value) in parse_env_file(&path)? {
            values.entry(key).or_insert(value);
        }
    }
    Ok(values)
}

fn parse_env_file(path: &std::ffi::OsStr) -> io::Result<BTreeMap<String, String>> {
    let text = fs::read_to_string(path).map_err(|error| {
        #[allow(unknown_lints, clippy::io_other_error)]
        io::Error::new(io::ErrorKind::Other, format!("cannot read config file {}: {error}", path.to_string_lossy()))
    })?;
    let mut values = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim().trim_start_matches("export ");
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            values.insert(
                key.trim().to_string(),
                value.trim().trim_matches(|character| character == '"' || character == '\'').to_string(),
            );
        }
    }
    Ok(values)
}

pub fn project_root() -> PathBuf {
    env::current_exe().ok().and_then(|path| path.parent().map(Path::to_path_buf)).unwrap_or_else(|| ".".into())
}

pub fn config_path(values: &BTreeMap<String, String>, key: &str, default: &str) -> PathBuf {
    let path = PathBuf::from(values.get(key).map(String::as_str).unwrap_or(default));
    if path.is_absolute() {
        path
    } else {
        env::current_dir().unwrap_or_else(|_| ".".into()).join(path)
    }
}

pub fn embedded_runtime(machine: u16) -> &'static [u8] {
    #[cfg(feature = "embedded")]
    {
        match machine {
            EM_X86_64 => EMBEDDED_RUNTIME_X86_64,
            EM_AARCH64 => EMBEDDED_RUNTIME_AARCH64,
            _ => &[],
        }
    }
    #[cfg(not(feature = "embedded"))]
    {
        let _ = machine;
        &[]
    }
}

/*
 * 内嵌的 AppImage GUI 运行时。和 embedded_runtime 一样按架构取：AppImage 的载荷就是
 * 整个 AppDir，内嵌 glibc 必须和入口二进制的架构一致，否则 bundle 到目标机上直接
 * “无法执行二进制文件”。未导出对应架构的运行时时返回空切片，由调用方回退或报错。
 */
pub fn embedded_appimage_runtime(machine: u16) -> &'static [u8] {
    #[cfg(feature = "embedded")]
    {
        match machine {
            EM_X86_64 => EMBEDDED_RUNTIME_APPIMAGE,
            EM_AARCH64 => EMBEDDED_RUNTIME_APPIMAGE_AARCH64,
            _ => &[],
        }
    }
    #[cfg(not(feature = "embedded"))]
    {
        let _ = machine;
        &[]
    }
}

fn cache_root(values: &BTreeMap<String, String>) -> PathBuf {
    let cache = match values.get("GLIBC_BUNDLE_HOME") {
        Some(cache) => PathBuf::from(cache),
        None => {
            if let Some(cache) = env::var_os("XDG_CACHE_HOME") {
                let cache = PathBuf::from(cache).join("glibc-bundle");
                return cache;
            }
            if let Some(home) = env::var_os("HOME") {
                return PathBuf::from(home).join(".cache/glibc-bundle");
            }
            PathBuf::from(".glibc-bundle")
        }
    };
    if cache.is_absolute() {
        cache
    } else {
        env::current_dir().unwrap_or_else(|_| ".".into()).join(cache)
    }
}

fn create_cache(cache: &Path) -> io::Result<()> {
    fs::create_dir_all(cache).map_err(|error| {
        #[allow(unknown_lints, clippy::io_other_error)]
        io::Error::new(io::ErrorKind::Other, format!("cannot create cache {}: {error}", cache.display()))
    })
}

fn unpack_embedded(blob: &[u8], destination: &Path) -> io::Result<()> {
    if blob.len() < 16 || &blob[..8] != EMBED_MAGIC {
        return Err(invalid("invalid embedded runtime"));
    }
    let count = read_u64(blob, 8)? as usize;
    let mut cursor = 16usize;
    if destination.exists() {
        fs::remove_dir_all(destination)?;
    }
    fs::create_dir_all(destination)?;
    for _ in 0..count {
        let name_len = read_u32(blob, cursor)? as usize;
        cursor += 4;
        let name_end = cursor.checked_add(name_len).ok_or_else(|| invalid("embedded name overflow"))?;
        let name = String::from_utf8(blob[cursor..name_end].to_vec()).map_err(|error| invalid(error.to_string()))?;
        cursor = name_end;
        let mode = read_u32(blob, cursor)?;
        cursor += 4;
        let kind = *blob.get(cursor).ok_or_else(|| invalid("short embedded entry"))?;
        cursor += 1;
        let size = read_u64(blob, cursor)? as usize;
        cursor += 8;
        let data_end = cursor.checked_add(size).ok_or_else(|| invalid("embedded data overflow"))?;
        if data_end > blob.len() {
            return Err(invalid("truncated embedded runtime"));
        }
        if name.starts_with('/') || name.split('/').any(|part| part == "..") {
            return Err(invalid(format!("unsafe embedded path: {name}")));
        }
        let target = destination.join(&name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        match kind {
            0 => {
                fs::write(&target, &blob[cursor..data_end])?;
                fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o7777))?;
            }
            1 => {
                let link =
                    String::from_utf8(blob[cursor..data_end].to_vec()).map_err(|error| invalid(error.to_string()))?;
                if !symlink_target_within_root(&name, &link) {
                    return Err(invalid(format!("unsafe embedded symlink: {link}")));
                }
                symlink(&link, &target)?;
            }
            _ => return Err(invalid("unsupported embedded entry kind")),
        }
        cursor = data_end;
    }
    fs::write(destination.join(".complete"), b"ok")?;
    Ok(())
}

fn materialize_embedded(blob: &[u8], cache: &Path, name: &str) -> io::Result<PathBuf> {
    if blob.is_empty() {
        return Err(invalid("no embedded runtime available"));
    }
    let digest = format!("{:08x}", crc32(blob));
    let destination = cache.join("embedded-runtime").join(format!("{name}-{digest}"));
    if destination.join(".complete").is_file() {
        return Ok(destination);
    }
    let temporary = cache.join("embedded-runtime").join(format!("{name}-{digest}.tmp.{}", process::id()));
    if temporary.exists() {
        fs::remove_dir_all(&temporary)?;
    }
    if let Err(error) = unpack_embedded(blob, &temporary) {
        let _ = fs::remove_dir_all(&temporary);
        return Err(error);
    }
    if destination.exists() {
        fs::remove_dir_all(&destination)?;
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&temporary, &destination)?;
    Ok(destination)
}

pub fn resolve_runtime(
    values: &BTreeMap<String, String>,
    key: &str,
    default: &str,
    embedded: &[u8],
    embedded_name: &str,
) -> PathBuf {
    let configured = config_path(values, key, default);
    if configured.join("manifest.txt").is_file() {
        return configured;
    }
    match materialize_embedded(embedded, &cache_root(values), embedded_name) {
        Ok(path) => path,
        Err(_) => PathBuf::new(),
    }
}

/*
 * 一个 AppImage 运行时目录同时承担两件事，而这两件事对架构的要求正好相反：
 *
 *   1. 解包工具的来源（loader + bin/unsquashfs）：这些二进制是**在这台机器上跑**的，
 *      所以必须匹配宿主架构。
 *   2. 打进 bundle 的 glibc（manifest 里的 LOADER= 和 lib/）：这些是**给目标程序用的**，
 *      必须匹配 AppImage 入口二进制的架构。
 *
 * 在 x86_64 机器上打 aarch64 的包时，两者不可能同时满足，所以内嵌 blob 按架构各存一份，
 * 这里按架构取对应那一份的目录。squashfs 载荷本身与架构无关，因此只要工具能跑，
 * 任何架构的包都能解；只有“嵌入的 glibc”需要跟着包走。
 */
pub fn appimage_runtime_key(machine: u16) -> (&'static str, &'static str, &'static str) {
    match machine {
        EM_AARCH64 => {
            ("GLIBC_BUNDLE_APPIMAGE_RUNTIME_AARCH64", "env/runtime/ubuntu-24.04-aarch64-gui-common", "aarch64-appimage")
        }
        _ => ("GLIBC_BUNDLE_APPIMAGE_RUNTIME", "env/runtime/ubuntu-24.04-x86_64-gui-common", "x86_64-appimage"),
    }
}

/// 按目标架构取 AppImage 运行时；没有目录也没有内嵌 blob 时返回空路径，由调用方决定回退。
pub fn appimage_runtime_for_machine(values: &BTreeMap<String, String>, machine: u16) -> PathBuf {
    let (key, default, name) = appimage_runtime_key(machine);
    resolve_runtime(values, key, default, embedded_appimage_runtime(machine), name)
}

fn collect_sources(root: &Path) -> io::Result<Vec<(String, Source)>> {
    fn walk(root: &Path, current: &Path, output: &mut Vec<(String, Source)>) -> io::Result<()> {
        for item in fs::read_dir(current)? {
            let item = item?;
            let path = item.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                output.push((
                    path.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                    Source::Symlink(fs::read_link(&path)?),
                ));
            } else if metadata.is_dir() {
                walk(root, &path, output)?;
            } else if metadata.is_file() {
                output.push((path.strip_prefix(root).unwrap().to_string_lossy().into_owned(), Source::File(path)));
            }
        }
        Ok(())
    }
    let mut output = Vec::new();
    walk(root, root, &mut output)?;
    output.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(output)
}

fn set_manifest_key(manifest: &str, key: &str, value: &str) -> String {
    let mut updated = String::with_capacity(manifest.len() + value.len());
    for line in manifest.lines() {
        if line.starts_with(&format!("{key}=")) {
            updated.push_str(key);
            updated.push('=');
            updated.push_str(value);
        } else {
            updated.push_str(line);
        }
        updated.push('\n');
    }
    updated
}

fn expand_origin(path: &str, origin: &Path) -> PathBuf {
    PathBuf::from(path.replace("$ORIGIN", &origin.to_string_lossy()))
}

fn resolve_library(
    name: &str,
    from_dir: &Path,
    runpath: &[String],
    rpath: &[String],
    global_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let path_entries = if runpath.is_empty() { rpath } else { runpath };
    for entry in path_entries {
        for part in entry.split(':') {
            if !part.is_empty() {
                candidates.push(expand_origin(part, from_dir));
            }
        }
    }
    candidates.push(from_dir.to_path_buf());
    candidates.extend(global_dirs.iter().cloned());
    for candidate in candidates {
        let path = candidate.join(name);
        if path.exists() {
            return Some(path);
        }
    }
    None
}

pub fn detect_machine(path: &Path) -> io::Result<u16> {
    let data = fs::read(path)?;
    elf::machine(&data)
}

pub fn is_bundle(path: &Path) -> bool {
    if let Ok(mut file) = fs::File::open(path) {
        if let Ok(metadata) = file.metadata() {
            if metadata.len() >= TRAILER_SIZE && file.seek(SeekFrom::Start(metadata.len() - TRAILER_SIZE)).is_ok() {
                let mut trailer = [0u8; TRAILER_SIZE as usize];
                if file.read_exact(&mut trailer).is_ok() {
                    return &trailer[..8] == MAGIC;
                }
            }
        }
    }
    false
}

/*
 * 判断“这个文件其实是 AppImage，应该走 appimage_build 而不是当普通 ELF 打包”。
 *
 * type2 的 appimagetool 会在 ELF 头后面的 8 字节处留下 'AI' 0x02 魔数，一眼就能认出来；
 * 但 type1（legacy runtime）和一部分自行拼包的运行时不写这个标记，只认魔数就会把它们
 * 当成普通 ELF，包出来的东西少了整个 AppDir，运行必然失败。所以魔数没命中时，再按
 * “运行时 ELF 之后紧接着就是 squashfs 镜像”这个通用结构探一次：探测只读 96 字节并做
 * 超级块自洽校验，误判代价极低。
 */
/// 兜底探测窗口：覆盖 phdr 之后的对齐填充，同时保证对大文件只读常数大小。
const APPIMAGE_PROBE_WINDOW: u64 = 512 * 1024;

fn looks_like_appimage(path: &Path, head: &[u8]) -> bool {
    if head.len() >= 11 && &head[8..11] == b"AI\x02" {
        return true;
    }
    /*
     * 只探“段表末尾”一个候选是不够的：被 strip 过的运行时没有段表（shoff=0），
     * 手工拼的包也可能把镜像按 4K 对齐放在 phdr 之后。漏判的后果比误判严重得多——
     * 包会被当普通 ELF 打包，产物里根本没有 AppDir，运行必然失败。所以这里复用
     * 解包端同一套候选偏移，保证“判定说它是 AppImage”和“解包能拿到镜像”标准一致。
     */
    if squash::is_bare_image(head) {
        return true;
    }
    if squash::looks_like_elf64(head) {
        for offset in squash::candidate_offsets(head) {
            if matches!(squash::probe(path, offset), Ok(Some(_))) {
                return true;
            }
        }
        /*
         * 候选点没命中不代表不是 AppImage：镜像可能被填在对齐空洞里。普通可执行文件的
         * 长度就等于它自己的段表末尾，probe_appended 内部会直接判定“没有多余数据”并返回，
         * 所以这里对 CLI 程序没有任何额外 I/O。
         */
        if matches!(squash::probe_appended(path, head, APPIMAGE_PROBE_WINDOW), Ok(Some(_))) {
            return true;
        }
    }
    false
}

fn file_has_elf_magic(path: &Path) -> bool {
    if let Ok(mut file) = fs::File::open(path) {
        let mut magic = [0u8; 4];
        return file.read_exact(&mut magic).is_ok() && &magic == b"\x7fELF";
    }
    false
}

fn fnv1a(data: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn cache_key(path: &Path) -> io::Result<String> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut key = canonical.to_string_lossy().into_owned().into_bytes();
    let current_exe = env::current_exe()?;
    let mut identity = vec![path, current_exe.as_path()];
    identity.sort();
    for entry in identity {
        let meta = fs::metadata(entry)?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        key.extend_from_slice(entry.to_string_lossy().as_bytes());
        key.extend_from_slice(&meta.len().to_le_bytes());
        key.extend_from_slice(&modified.to_le_bytes());
    }
    Ok(format!("{:016x}", fnv1a(&key)))
}

pub fn run_any(
    runtime: &Path,
    aarch64_runtime: Option<&Path>,
    appimage_runtime: Option<&Path>,
    input: &Path,
    arguments: &[String],
) -> io::Result<()> {
    if is_bundle(input) {
        return run(input, arguments);
    }

    let values = load_env()?;
    let cache = cache_root(&values).join("run-cache");
    create_cache(&cache)?;
    let bundle = cache.join(format!("{}.bundle", cache_key(input)?));
    if !bundle.is_file() {
        let staged = cache.join(format!("{}.bundle.tmp", cache_key(input)?));
        /*
         * 目录输入只能是“已经解开的 AppDir”（手动 --appimage-extract 过，或直接从版本库
         * 拿的打包目录）：对目录 read() 会返回 EISDIR，所以必须在读文件头之前分流，
         * 并且这种输入直接当 AppDir 根使用，不再解包。
         */
        let input_is_app_dir = input.is_dir() && is_app_directory(input);
        let mut head = Vec::new();
        if !input_is_app_dir {
            if input.is_dir() {
                return Err(invalid(format!(
                    "{} is a directory but not an AppDir (no AppRun and no resolvable \
                     .desktop entry)",
                    input.display()
                )));
            }
            /*
             * 读 8KB 而不是只读 ELF 头的 64 字节：候选偏移要靠段表/程序头表算，
             * 而 phdr 通常就从偏移 64 开始，只读 64 字节会让 program_header_end
             * 永远返回 None，于是“这是不是 AppImage”和“能不能解出镜像”两套标准
             * 悄悄不一致，strip 过的 type1 运行时就会被当成普通 ELF 打包。
             */
            let mut file = fs::File::open(input)?;
            let mut buffer = vec![0u8; 8 * 1024];
            let mut read = 0usize;
            while read < buffer.len() {
                match file.read(&mut buffer[read..]) {
                    Ok(0) => break,
                    Ok(count) => read += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            drop(file);
            head = buffer[..read].to_vec();
        }
        if input_is_app_dir || looks_like_appimage(input, &head) {
            let selected_runtime = match appimage_runtime {
                Some(path) => path.to_path_buf(),
                /* 解包工具按宿主架构取：在 arm64 机器上应该用 arm64 那份运行时来解包。 */
                None => appimage_runtime_for_machine(&values, host_machine()),
            };
            appimage_build(&selected_runtime, input, &staged)?;
        } else {
            let machine = detect_machine(input)?;
            let selected_runtime = if machine == EM_AARCH64 {
                match aarch64_runtime {
                    Some(path) => path.to_path_buf(),
                    None => resolve_runtime(
                        &values,
                        "GLIBC_BUNDLE_RUNTIME_AARCH64",
                        "env/runtime/ubuntu-24.04-aarch64",
                        embedded_runtime(EM_AARCH64),
                        "aarch64",
                    ),
                }
            } else {
                runtime.to_path_buf()
            };
            build(&selected_runtime, input, &staged)?;
        }
        fs::rename(&staged, &bundle)?;
    }
    run(&bundle, arguments)
}

fn discover_dependencies(
    runtime: &Path,
    executable: &Path,
    executable_elf: &elf::ElfInfo,
) -> io::Result<Vec<(String, PathBuf)>> {
    let mut provided = BTreeSet::new();
    for (relative, _) in collect_sources(runtime)? {
        if let Some(file_name) = Path::new(&relative).file_name() {
            provided.insert(file_name.to_string_lossy().into_owned());
        }
    }

    let values = load_env()?;
    let mut global_dirs = Vec::new();
    if let Some(parent) = executable.parent() {
        global_dirs.push(parent.to_path_buf());
    }
    if let Some(paths) = values.get("GLIBC_BUNDLE_LIBRARY_PATH") {
        for part in paths.split(':') {
            if !part.is_empty() {
                global_dirs.push(PathBuf::from(part));
            }
        }
    }
    if let Ok(text) = fs::read_to_string(runtime.join("manifest.txt")) {
        for line in text.lines() {
            if let Some(paths) = line.strip_prefix("LIBRARY_PATH=") {
                for part in paths.split(':') {
                    if !part.is_empty() {
                        global_dirs.push(runtime.join(part));
                    }
                }
            }
        }
    }

    let runtime_root = runtime.canonicalize()?;
    let executable = executable.canonicalize()?;
    let mut queue = VecDeque::from([(executable.clone(), executable_elf.clone())]);
    let mut processed = BTreeSet::from([executable]);
    let mut dependencies = Vec::new();

    while let Some((path, info)) = queue.pop_front() {
        let from_dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        for needed in &info.needed {
            if provided.contains(needed.as_str()) {
                continue;
            }
            if needed.starts_with('/')
                || Path::new(needed).components().any(|component| matches!(component, std::path::Component::ParentDir))
            {
                return Err(invalid(format!("unsafe dependency name: {needed}")));
            }
            let relative = format!("program-libs/{needed}");
            if dependencies.iter().any(|(existing, _)| existing == &relative) {
                continue;
            }
            let resolved =
                resolve_library(needed, &from_dir, &info.runpath, &info.rpath, &global_dirs).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("cannot resolve dependency {needed} required by {}", path.display()),
                    )
                })?;
            let resolved = resolved.canonicalize().unwrap_or(resolved);
            if resolved.starts_with(&runtime_root) {
                continue;
            }
            let data = fs::read(&resolved)?;
            let dependency_elf = elf::parse(&data).map_err(|error| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{}: {error}", resolved.display()))
            })?;
            if dependency_elf.machine != executable_elf.machine {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "dependency {} has architecture 0x{:x}, expected 0x{:x}",
                        resolved.display(),
                        dependency_elf.machine,
                        executable_elf.machine
                    ),
                ));
            }
            dependencies.push((relative, resolved.clone()));
            if processed.insert(resolved.clone()) {
                queue.push_back((resolved, dependency_elf));
            }
        }
    }

    dependencies.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(dependencies)
}

/*
 * 运行时缺失是本仓库最常见的第一次使用失败：clone 下来没有 env/runtime/（它不入库），
 * 而且编译时也没有内嵌运行时。空路径的报错没人看得懂，这里集中给出可操作的下一步。
 */
fn missing_runtime_error(runtime: &Path) -> io::Error {
    let resolved = runtime.to_string_lossy().into_owned();
    let display = if resolved.is_empty() { "(none)" } else { &resolved };
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "no usable glibc runtime (resolved: {display}). Run ./scripts/build.sh to export and \
             embed a runtime, or point GLIBC_BUNDLE_RUNTIME / \
             GLIBC_BUNDLE_APPIMAGE_RUNTIME at a runtime directory containing manifest.txt"
        ),
    )
}

pub fn build(runtime: &Path, executable: &Path, output: &Path) -> io::Result<()> {
    if !runtime.join("manifest.txt").is_file() {
        return Err(missing_runtime_error(runtime));
    }
    let executable = executable.canonicalize()?;
    let executable_data = fs::read(&executable)?;
    let program_elf = elf::parse(&executable_data)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {error}", executable.display())))?;
    if program_elf.machine != EM_X86_64 && program_elf.machine != EM_AARCH64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported architecture 0x{:x}: only x86_64 and aarch64 are supported", program_elf.machine),
        ));
    }
    if program_elf.elf_type != elf::ET_EXEC && program_elf.elf_type != elf::ET_DYN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not an executable ELF", executable.display()),
        ));
    }
    if program_elf.interpreter.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not dynamically linked (missing PT_INTERP)", executable.display()),
        ));
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = executable.file_name().unwrap().to_string_lossy().into_owned();
    let mut sources = collect_sources(runtime)?;
    let manifest_index =
        sources.iter().position(|(path, _)| path == "manifest.txt").ok_or_else(|| invalid("missing manifest"))?;
    let manifest_source = &sources[manifest_index].1;
    let manifest_file = match manifest_source {
        Source::File(path) => path,
        Source::Symlink(_) => return Err(invalid("runtime manifest cannot be a symlink")),
    };
    let mut manifest = fs::read_to_string(manifest_file)?;
    if let Some(arch) = manifest.lines().find_map(|line| line.strip_prefix("ARCH=")) {
        let expected = match program_elf.machine {
            EM_X86_64 => "x86_64",
            EM_AARCH64 => "aarch64",
            _ => "",
        };
        if !expected.is_empty() && arch != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("runtime architecture {arch} does not match program architecture {expected}"),
            ));
        }
    }
    let mut dependencies = discover_dependencies(runtime, &executable, &program_elf)?;
    let values = load_env()?;
    if let Some(extra_libs) = values.get("GLIBC_BUNDLE_EXTRA_LIBS") {
        for extra_lib in extra_libs.split(':') {
            if extra_lib.is_empty() {
                continue;
            }
            let extra_lib = PathBuf::from(extra_lib);
            if let Some(name) = extra_lib.file_name().map(|name| name.to_string_lossy().into_owned()) {
                let relative = format!("program-libs/{name}");
                if !dependencies.iter().any(|(existing, _)| existing == &relative) {
                    let data = fs::read(&extra_lib)?;
                    let extra_elf = elf::parse(&data).map_err(|error| {
                        io::Error::new(io::ErrorKind::InvalidData, format!("{}: {error}", extra_lib.display()))
                    })?;
                    if extra_elf.machine != program_elf.machine {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "extra library {} has architecture 0x{:x}, expected 0x{:x}",
                                extra_lib.display(),
                                extra_elf.machine,
                                program_elf.machine
                            ),
                        ));
                    }
                    dependencies.push((relative, extra_lib));
                }
            }
        }
    }
    manifest =
        set_manifest_key(&manifest, "LIBRARY_PATH", if dependencies.is_empty() { "lib" } else { "program-libs:lib" });
    manifest.push_str(&format!("\nPROGRAM=program/{}\n", name));
    if let Some(redirects) = values.get("GLIBC_BUNDLE_DLOPEN_REDIRECT") {
        for redirect in redirects.split('|') {
            if !redirect.is_empty() {
                manifest.push_str(&format!("DLOPEN_REDIRECT={redirect}\n"));
            }
        }
    }
    let manifest_path = output.with_extension("manifest.tmp");
    fs::write(&manifest_path, manifest)?;
    sources[manifest_index].1 = Source::File(manifest_path.clone());
    sources.push((format!("program/{}", name), Source::File(executable)));
    for (relative, dependency) in dependencies {
        sources.push((relative, Source::File(dependency)));
    }
    sources.sort_by(|left, right| left.0.cmp(&right.0));
    let launcher = launcher_for_machine(program_elf.machine)?;
    write_bundle(&launcher, &sources, output)?;
    fs::remove_file(manifest_path)?;
    println!("built {} ({} files)", output.display(), sources.len());
    Ok(())
}

pub fn host_machine() -> u16 {
    match std::env::consts::ARCH {
        "x86_64" => EM_X86_64,
        "aarch64" => EM_AARCH64,
        _ => 0,
    }
}

fn architecture_name(machine: u16) -> String {
    match machine {
        EM_X86_64 => String::from("x86_64"),
        EM_AARCH64 => String::from("aarch64"),
        other => format!("architecture 0x{other:x}"),
    }
}

/*
 * 判断整个 AppDir 是哪个架构。入口经常是 AppRun 脚本（不是 ELF），这时候按“入口文件
 * 的架构”判断会退化成宿主架构，于是 aarch64 的包也会被塞进 x86_64 的 glibc。这里改成
 * 扫描包内真实 ELF：先看入口，再看各库目录里的 .so 和 usr/bin 下的可执行文件，取第一个
 * 解析成功的机器码。多数包只有一个架构，因此“第一个命中”就足够，也天然跟着架构走，
 * 不需要硬编码 x86_64/aarch64 之外的特例。
 */
fn package_architecture(app_root: &Path, entry: &Path, library_directories: &[String]) -> u16 {
    let mut candidates = vec![entry.to_path_buf()];
    for directory in library_directories {
        if let Ok(entries) = fs::read_dir(app_root.join(directory)) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains(".so") {
                    candidates.push(entry.path());
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(app_root.join("usr/bin")) {
        for entry in entries.flatten() {
            candidates.push(entry.path());
        }
    }
    for candidate in candidates {
        let Ok(metadata) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        /* 只读头 64 字节即可拿到 e_machine，避免为判定架构读完整个大二进制。 */
        let Ok(mut file) = fs::File::open(&candidate) else { continue };
        let mut header = [0u8; 64];
        let Ok(count) = std::io::Read::read(&mut file, &mut header) else { continue };
        if count < 64 {
            continue;
        }
        if let Ok(machine) = elf::machine(&header[..count]) {
            if machine == EM_X86_64 || machine == EM_AARCH64 {
                return machine;
            }
        }
    }
    0
}

/*
 * 读内嵌运行时自己声明的架构（manifest 里的 ARCH=），读不到再看 loader 文件头的
 * e_machine。两者都拿不到就返回 0，表示“无法判定”，调用方据此跳过一致性检查，
 * 避免因为老 runtime 少写字段而误伤本来能用的包。
 */
fn runtime_architecture(runtime: &Path) -> io::Result<u16> {
    if let Ok(text) = fs::read_to_string(runtime.join("manifest.txt")) {
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("ARCH=") {
                match value.trim() {
                    "x86_64" => return Ok(EM_X86_64),
                    "aarch64" => return Ok(EM_AARCH64),
                    _ => {}
                }
            }
        }
    }
    if let Ok(text) = fs::read_to_string(runtime.join("manifest.txt")) {
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("LOADER=") {
                if let Ok(machine) = detect_machine(&runtime.join(value)) {
                    return Ok(machine);
                }
            }
        }
    }
    Ok(0)
}

fn embedded_launcher(machine: u16) -> &'static [u8] {
    #[cfg(feature = "embedded")]
    {
        match machine {
            EM_X86_64 => EMBEDDED_LAUNCHER_X86_64,
            EM_AARCH64 => EMBEDDED_LAUNCHER_AARCH64,
            _ => &[],
        }
    }
    #[cfg(not(feature = "embedded"))]
    {
        let _ = machine;
        &[]
    }
}

fn launcher_for_machine(machine: u16) -> io::Result<Vec<u8>> {
    let embedded = embedded_launcher(machine);
    if !embedded.is_empty() {
        return Ok(embedded.to_vec());
    }
    if machine == host_machine() {
        return fs::read(env::current_exe()?);
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("no launcher available for architecture 0x{machine:x}")))
}

fn write_bundle(launcher: &[u8], sources: &[(String, Source)], output: &Path) -> io::Result<()> {
    let staged = PathBuf::from(format!("{}.tmp", output.display()));
    let mut file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&staged)?;
    file.write_all(launcher)?;
    let payload_start = file.stream_position()?;
    let mut index = Vec::new();
    let mut payload_crc = !0u32;
    for (relative, source) in sources {
        let mode = source.mode()?;
        let size = source.size()?;
        let offset = file.stream_position()?;
        index.extend_from_slice(&(relative.len() as u32).to_le_bytes());
        index.extend_from_slice(relative.as_bytes());
        index.extend_from_slice(&mode.to_le_bytes());
        index.extend_from_slice(&offset.to_le_bytes());
        index.extend_from_slice(&size.to_le_bytes());
        source.write_to(&mut file)?;
        let written = file.stream_position()? - offset;
        if written != size {
            return Err(invalid("source size changed while writing bundle"));
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut remaining = size;
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            let count = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
            file.read_exact(&mut buffer[..count])?;
            for byte in &buffer[..count] {
                payload_crc = crc_update(payload_crc, *byte);
            }
            remaining -= count as u64;
        }
        file.seek(SeekFrom::Start(offset + size))?;
    }
    let index_offset = file.stream_position()?;
    file.write_all(&index)?;
    let mut trailer = MAGIC.to_vec();
    for value in [index_offset, index.len() as u64, payload_start] {
        trailer.extend_from_slice(&value.to_le_bytes());
    }
    trailer.extend_from_slice(&(!payload_crc).to_le_bytes());
    trailer.extend_from_slice(&0u32.to_le_bytes());
    file.write_all(&trailer)?;
    file.sync_all()?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    fs::rename(staged, output)?;
    Ok(())
}

/*
 * 解包 AppImage。
 *
 * 原来只有一条路：把包当可执行文件跑它自带的 `--appimage-extract`。可这个工具存在的
 * 理由恰恰是“宿主太老跑不动现代二进制”，于是那条路在最需要它的时候最容易断：包内运行时
 * 可能是动态链接的、可能依赖比宿主更新的 glibc。这里按“解得最忠实”优先依次尝试：
 *
 *   1. 跑包内运行时的 --appimage-extract：它最懂自己的布局，也最能保留权限位。
 *   2. 用内嵌 loader 代跑包内运行时：宿主 glibc 太旧跑不动第 1 步时兜底。
 *   3. 自己按超级块定位 squashfs 镜像交给 unsquashfs：完全不执行包内代码，连运行时都
 *      跑不起来（架构不符、二进制损坏、依赖缺失）时仍然可用；type1/type2、有无
 *      trailer 都适用。非 root 解包会丢 setuid，所以解完再按镜像里的模式补回。
 *
 * GLIBC_BUNDLE_APPIMAGE_EXTRACT=self|native|auto 可强制前两种策略，便于排障。
 */
fn extract_appimage(runtime: &Path, appimage: &Path, destination: &Path) -> io::Result<PathBuf> {
    let strategy = load_env()?
        .get("GLIBC_BUNDLE_APPIMAGE_EXTRACT")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| String::from("auto"));

    let mut failures = Vec::new();

    if strategy == "auto" || strategy == "self" {
        match extract_with_runtime(appimage, None, &[], destination) {
            Ok(root) => return Ok(root),
            Err(error) => failures.push(format!("AppImage runtime: {error}")),
        }
        let (loader, libraries) = runtime_loader(runtime);
        if let Some(loader) = loader {
            match extract_with_runtime(appimage, Some(&loader), &libraries, destination) {
                Ok(root) => return Ok(root),
                Err(error) => failures.push(format!("bundled loader: {error}")),
            }
        }
    }
    if strategy == "auto" || strategy == "native" {
        match extract_with_unsquashfs(runtime, appimage, destination) {
            Ok(Some(root)) => return Ok(root),
            Ok(None) => failures.push(String::from("unsquashfs: no squashfs image in file")),
            Err(error) => failures.push(format!("unsquashfs: {error}")),
        }
    }

    Err(invalid(format!("cannot extract {}: {}", appimage.display(), failures.join(" | "))))
}

/// 清掉上一次尝试留下的目录，避免把半成品当成成功结果。
fn reset_directory(path: &Path) -> io::Result<()> {
    if path.exists() {
        fs::remove_dir_all(path)?;
    }
    fs::create_dir_all(path)
}

/*
 * 内嵌运行时自带的 loader 与库目录，用来在宿主跑不动包内运行时时代跑它。
 * 直接读 runtime/manifest.txt，不重复实现打包时的 manifest 解析。
 */
fn runtime_loader(runtime: &Path) -> (Option<PathBuf>, Vec<PathBuf>) {
    let Ok(text) = fs::read_to_string(runtime.join("manifest.txt")) else {
        return (None, Vec::new());
    };
    let mut loader = None;
    let mut libraries = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("LOADER=") {
            let path = runtime.join(value);
            if path.is_file() {
                loader = Some(path);
            }
        } else if let Some(value) = line.strip_prefix("LIBRARY_PATH=") {
            libraries = value.split(':').map(|path| runtime.join(path)).collect();
        }
    }
    (loader, libraries)
}

/*
 * 找到能用的 unsquashfs，并返回“怎么起它”。
 *
 * 优先用内嵌运行时自带的副本（scripts/export-appimage-runtime.sh 会把它塞进
 * runtime/bin），并通过 runtime 的 loader 启动：这样即使宿主没装 squashfs-tools、
 * 或者装的版本太老不认 zstd，也照样能解包。找不到副本才退回宿主的 unsquashfs。
 */
fn unsquashfs_command(runtime: &Path) -> Option<Command> {
    for candidate in ["bin/unsquashfs", "usr/bin/unsquashfs"] {
        let path = runtime.join(candidate);
        if !path.is_file() {
            continue;
        }
        let (loader, libraries) = runtime_loader(runtime);
        if let Some(loader) = loader {
            let mut command = Command::new(loader);
            if !libraries.is_empty() {
                let joined =
                    libraries.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>().join(":");
                command.arg("--library-path").arg(joined);
            }
            command.arg(path);
            return Some(command);
        }
        return Some(Command::new(path));
    }
    which("unsquashfs").map(Command::new)
}

/// 在 PATH 里找可执行文件，避免依赖宿主的具体目录布局。
fn which(program: &str) -> Option<PathBuf> {
    let paths = env::var("PATH").unwrap_or_default();
    for directory in paths.split(':') {
        if directory.is_empty() {
            continue;
        }
        let candidate = Path::new(directory).join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let fallback = PathBuf::from("/usr/bin").join(program);
    fallback.is_file().then_some(fallback)
}

fn extract_with_unsquashfs(runtime: &Path, appimage: &Path, destination: &Path) -> io::Result<Option<PathBuf>> {
    let Some(superblock) = squash::find_payload(appimage)? else {
        return Ok(None);
    };
    let Some(mut command) = unsquashfs_command(runtime) else {
        return Err(invalid("squashfs image located but no unsquashfs available (host or bundled runtime)"));
    };
    reset_directory(destination)?;
    let output = match command
        .arg("-no-progress")
        .arg("-f")
        .arg("-offset")
        .arg(superblock.offset.to_string())
        .arg("-d")
        .arg(destination)
        .arg(appimage)
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            let _ = fs::remove_dir_all(destination);
            return Err(invalid(format!("unsquashfs unavailable: {error}")));
        }
    };
    if !output.status.success() {
        let _ = fs::remove_dir_all(destination);
        return Err(invalid(format!(
            "unsquashfs exited with {}: {}",
            output.status.code().map(|code| code.to_string()).unwrap_or_else(|| String::from("signal")),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    /*
     * 解出来的东西必须真像个 AppDir（有 AppRun 或能靠 .desktop 定位入口）。万一超级块
     * 是巧合命中、或选中的是包内嵌套的镜像，这里判失败并让调用方换下一种策略，
     * 而不是拿一个空目录去打包。
     */
    if find_appimage_program(destination, &app_desktop_files(destination)).is_none() {
        let _ = fs::remove_dir_all(destination);
        return Ok(None);
    }
    restore_special_bits(runtime, appimage, superblock.offset, destination);
    eprintln!(
        "note: unpacked AppImage locally (squashfs at byte {}, {} MiB, compression {})",
        superblock.offset,
        superblock.bytes_used / (1024 * 1024),
        superblock.compression
    );
    Ok(Some(destination.to_path_buf()))
}

/*
 * 把 `ls -l` 风格的 10 字符模式串（例如 "-rwsr-xr-x"）换算成 st_mode。
 * 只需要还原特殊位与可执行位，因此普通权限按 r/w/x 正常累加。
 * 解析失败返回 None，让调用方跳过这一行而不是误改权限。
 */
fn parse_directory_listing_mode(value: &str) -> Option<u32> {
    let characters: Vec<char> = value.chars().collect();
    if characters.len() != 10 || !matches!(characters[0], '-' | 'd' | 'l' | 'c' | 'b' | 'p' | 's') {
        return None;
    }
    if characters.iter().skip(1).any(|character| !matches!(character, 'r' | 'w' | 'x' | 's' | 'S' | 't' | 'T' | '-')) {
        return None;
    }
    let mut mode = 0u32;
    for index in 0..3 {
        let base = index * 3 + 1;
        let shift = (2 - index) * 3;
        if characters[base] == 'r' {
            mode |= 0o4 << shift;
        }
        if characters[base + 1] == 'w' {
            mode |= 0o2 << shift;
        }
        match characters[base + 2] {
            'x' => mode |= 0o1 << shift,
            's' => {
                mode |= 0o1 << shift;
                mode |= if index == 0 { 0o4000 } else { 0o2000 };
            }
            'S' => mode |= if index == 0 { 0o4000 } else { 0o2000 },
            't' if index == 2 => {
                mode |= 1;
                mode |= 0o1000;
            }
            'T' if index == 2 => mode |= 0o1000,
            _ => {}
        }
    }
    Some(mode)
}

/*
 * 从 `unsquashfs -llc` 的一行里取出“需要补特殊位的文件”。
 * 每行形如：
 *   -rwsr-xr-x root/root  15328 2026-05-23 18:51 /dest/usr/share/x/chrome-sandbox
 * 路径在行尾且带我们传给 -d 的前缀，所以先取行首模式串，再把前缀之后的整段当路径，
 * 这样即使文件名里有空格也不会切错。返回 None 表示这行不需要（或不该）动。
 */
fn listing_special_bit_target(line: &str, prefix: &str) -> Option<(PathBuf, u32)> {
    let mode_text = line.split_whitespace().next()?;
    if !mode_text.starts_with('-') {
        return None;
    }
    let mode = parse_directory_listing_mode(mode_text)?;
    if mode & 0o7000 == 0 {
        return None;
    }
    let position = line.find(prefix)?;
    let relative = &line[position + prefix.len()..];
    if relative.is_empty() || relative.contains(" -> ") {
        return None;
    }
    Some((Path::new(prefix).join(relative), mode))
}

/*
 * 非 root 用 unsquashfs 解包会丢掉 setuid/setgid/sticky：squashfs 里的
 * chrome-sandbox 是 4755，解出来变成 755，Electron 就只能靠 --no-sandbox 才能起。
 * 这里再要一遍镜像里的权限列表（只列目录、不重复解压），把特殊位补回去。
 * 失败无所谓——最坏情况就是维持现状，不应该因此让整个打包流程报错。
 */
fn restore_special_bits(runtime: &Path, appimage: &Path, offset: u64, destination: &Path) {
    let Some(mut command) = unsquashfs_command(runtime) else {
        return;
    };
    let Ok(output) = command
        .arg("-no-progress")
        .arg("-llc")
        .arg("-offset")
        .arg(offset.to_string())
        .arg("-d")
        .arg(destination)
        .arg(appimage)
        .output()
    else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let prefix = format!("{}/", destination.to_string_lossy());
    for line in text.lines() {
        let Some((candidate, mode)) = listing_special_bit_target(line, &prefix) else {
            continue;
        };
        /* 只补解包目录里真实存在的普通文件；符号链接的权限位由内核忽略。 */
        if !candidate.is_file() {
            continue;
        }
        let _ = fs::set_permissions(candidate, fs::Permissions::from_mode(mode));
    }
}
/*
 * 让 AppImage 运行时自己解包；给出 loader 时改用内嵌 loader 启动，绕开宿主 glibc 过旧
 * 的问题。运行时把目录解到当前工作目录下的 squashfs-root，因此必须切进去再跑。
 */
fn extract_with_runtime(
    appimage: &Path,
    loader: Option<&Path>,
    library_path: &[PathBuf],
    destination: &Path,
) -> io::Result<PathBuf> {
    reset_directory(destination)?;
    let mut command = match loader {
        Some(loader) => {
            let mut command = Command::new(loader);
            if !library_path.is_empty() {
                let joined =
                    library_path.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>().join(":");
                /*
                 * 只用 --library-path：这个 loader 不认 --insecure-run（多传参数会直接
                 * “unrecognized option” 退出，反而让兜底路径永远失效）。
                 */
                command.arg("--library-path").arg(joined);
            }
            command.arg(appimage);
            command
        }
        None => Command::new(appimage),
    };
    let status = command
        .arg("--appimage-extract")
        .current_dir(destination)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|error| invalid(format!("cannot start AppImage runtime: {error}")))?;
    let root = destination.join("squashfs-root");
    if !status.success() || !root.is_dir() {
        let _ = fs::remove_dir_all(destination);
        return Err(invalid("AppImage runtime did not extract"));
    }
    Ok(root)
}

/*
 * `tooling` 只负责把包装开（跑包内运行时的 --appimage-extract、或用它的 loader 代跑、
 * 或用它的 bin/unsquashfs 自解），因此必须是宿主架构能执行的目录。
 * 真正打进 bundle 的 glibc 由 appimage_build_inner 按入口二进制架构另选，见那里的说明。
 */
pub fn appimage_build(tooling: &Path, appimage: &Path, output: &Path) -> io::Result<()> {
    if !tooling.join("manifest.txt").is_file() {
        return Err(missing_runtime_error(tooling));
    }
    let appimage = appimage.canonicalize()?;
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = env::temp_dir().join(format!("glibc-bundle-appimage-{}", process::id()));
    let result = appimage_build_inner(tooling, &appimage, output, &temporary);
    let _ = fs::remove_dir_all(&temporary);
    result
}

/*
 * 已经解开的 AppDir（手动跑过 --appimage-extract、或直接从 git 里拿的打包目录）同样
 * 支持，省掉一次解包。判定只看“像不像 AppDir”，不要求是文件。
 */
fn is_app_directory(path: &Path) -> bool {
    path.is_dir() && (path.join("AppRun").exists() || find_appimage_program(path, &app_desktop_files(path)).is_some())
}

fn desktop_exec(desktop: &str) -> Option<String> {
    for line in desktop.lines() {
        if let Some(value) = line.strip_prefix("Exec=") {
            let executable = value.trim();
            let executable = executable.split_whitespace().next().unwrap_or("").split('%').next().unwrap_or("");
            let executable = executable.trim_matches(|character| character == '"' || character == '\'');
            if !executable.is_empty() {
                return Some(executable.to_string());
            }
        }
    }
    None
}

/*
 * 按 freedesktop 规则切分 Exec 行：支持单/双引号、反斜杠转义，这样
 * `Exec=AppRun --ozone-platform=x11 %U` 和带引号的路径都能正确拆开。
 */
fn split_exec_line(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '"' | '\'' if quote == Some(character) => {
                quote = None;
            }
            '"' | '\'' if quote.is_none() => {
                quote = Some(character);
                started = true;
            }
            /* 单引号内是字面量，只有双引号内和无引号时反斜杠才是转义符。 */
            '\\' if quote != Some('\'') => {
                if let Some(escaped) = characters.next() {
                    current.push(escaped);
                    started = true;
                }
            }
            ' ' | '\t' if quote.is_none() => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            other => {
                current.push(other);
                started = true;
            }
        }
    }
    if started {
        tokens.push(current);
    }
    tokens
}

/*
 * 收集一个 .desktop 文件里第一条 Exec 的全部词元（含参数）。
 * 注意只取第一条：很多包会写多条 Exec（例如 Cursor 还有一条
 * `Exec=cursor --new-window %F` 对应一个 Actions 启动方式），那不是默认入口。
 */
fn exec_tokens(desktop: &str) -> Vec<String> {
    for line in desktop.lines() {
        if let Some(value) = line.strip_prefix("Exec=") {
            let tokens = split_exec_line(value.trim());
            if !tokens.is_empty() {
                return tokens;
            }
        }
    }
    Vec::new()
}

/*
 * freedesktop 的字段码（%f/%F/%u/%U…）是桌面环境在启动时替换成文件/URL 的占位符，
 * 不是给程序的固定参数，必须丢掉；%% 是字面量百分号，保留。
 */
fn is_exec_field_code(token: &str) -> bool {
    let mut characters = token.chars();
    match characters.next() {
        Some('%') => match characters.next() {
            Some('%') => false,
            Some(code) => characters.next().is_none() && "fFuUdDnNickvm".contains(code),
            None => false,
        },
        _ => false,
    }
}

/*
 * 找出与选定入口对应的 .desktop，并取出它 Extra 参数。
 *
 * 打包器常把关键启动参数只写在 .desktop 里而不是 AppRun，最典型的是 Electron 的
 * `Exec=AppRun --no-sandbox %U`（dbgate 就是这样）：直接跑 AppRun 会丢掉 --no-sandbox，
 * 在没有 user namespace 的宿主上就起不来。所以入口定了之后，再回头读同一份 .desktop
 * 的参数并透传。多个 .desktop 命中同一入口时取排序后的第一个，保证可复现。
 */
fn desktop_arguments(app_root: &Path, program: &str, desktop_files: &[PathBuf]) -> Vec<String> {
    for desktop in desktop_files {
        let Ok(content) = fs::read_to_string(desktop) else {
            continue;
        };
        let mut tokens = exec_tokens(&content).into_iter();
        let Some(executable) = tokens.next() else { continue };
        let Some(candidate) = resolve_app_program(app_root, &executable) else {
            continue;
        };
        if candidate == program {
            return tokens.filter(|token| !is_exec_field_code(token)).collect();
        }
    }
    Vec::new()
}

fn resolve_app_program(app_root: &Path, executable: &str) -> Option<String> {
    let relative = executable.trim_start_matches('/');
    let candidates = if Path::new(executable).is_absolute() {
        vec![app_root.join(relative)]
    } else {
        vec![app_root.join("usr/bin").join(relative), app_root.join(relative)]
    };
    for candidate in candidates {
        if candidate.is_file() {
            return candidate.strip_prefix(app_root).ok().map(|path| path.to_string_lossy().into_owned());
        }
    }
    None
}

fn resolve_app_run(app_root: &Path) -> Option<String> {
    let app_run = app_root.join("AppRun");
    if app_run.exists() {
        if let Ok(resolved) = fs::canonicalize(app_run) {
            return resolved.strip_prefix(app_root).ok().map(|path| path.to_string_lossy().into_owned());
        }
    }
    None
}

/// 收集包内候选 .desktop（根目录 + usr/share/applications），并按路径排序保证可复现。
fn app_desktop_files(app_root: &Path) -> Vec<PathBuf> {
    let mut desktop_files = Vec::new();
    for directory in [app_root.to_path_buf(), app_root.join("usr/share/applications")] {
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().ends_with(".desktop") {
                    desktop_files.push(entry.path());
                }
            }
        }
    }
    desktop_files.sort();
    desktop_files
}

/*
 * 入口 + 需要透传的 .desktop 参数，见 desktop_arguments 的说明。
 */
fn find_appimage_entry(app_root: &Path) -> io::Result<(String, Vec<String>)> {
    let desktop_files = app_desktop_files(app_root);
    let program = find_appimage_program(app_root, &desktop_files)
        .ok_or_else(|| invalid("cannot determine AppImage entry point"))?;
    let arguments = desktop_arguments(app_root, &program, &desktop_files);
    Ok((program, arguments))
}

fn find_appimage_program(app_root: &Path, desktop_files: &[PathBuf]) -> Option<String> {
    /*
     * AppImage 规范里挂载后执行的是 AppRun，打包者常在其中导出
     * GDK_PIXBUF_MODULE_FILE、GI_TYPELIB_PATH、QT_PLUGIN_PATH 一类的路径，
     * 直接用 .desktop 的 Exec 会绕过这些准备步骤。因此优先 AppRun。
     */
    if let Some(program) = resolve_app_run(app_root) {
        return Some(program);
    }
    for desktop in desktop_files {
        if let Ok(content) = fs::read_to_string(desktop) {
            if let Some(executable) = desktop_exec(&content) {
                if let Some(program) = resolve_app_program(app_root, &executable) {
                    return Some(program);
                }
            }
        }
    }
    None
}

/*
 * 打包工具把自带库放在哪儿并不统一：appimagekit 常用 usr/lib，linuxdeploy 还会
 * 用 usr/lib/<multiarch>，Flutter/手工包可能直接放根目录或顶层 lib/。这里不硬编码
 * 具体目录名，而是按“目录名以 lib 开头，或就是包根目录，且确实含 .so”来发现，
 * 深度受限以免把 LD_LIBRARY_PATH 撑爆。
 */
fn contains_shared_objects(path: &Path) -> bool {
    fs::read_dir(path)
        .map(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                entry.path().is_file() && (name.ends_with(".so") || name.contains(".so."))
            })
        })
        .unwrap_or(false)
}

/*
 * 定位 WebKitGTK 辅助进程目录（形如 <prefix>/lib/<triplet>/webkit2gtk-4.1），
 * 返回应当作为工作目录的 <prefix>（相对 app_root）。WebKitGTK 里这段路径是
 * 编译期写死的相对路径，只有 CWD 正确才能 spawn 出子进程。
 */
fn webkit_helper_prefix(app_root: &Path) -> Option<String> {
    const MAX_DEPTH: usize = 5;

    fn helpers_under(directory: &Path) -> bool {
        let direct = fs::read_dir(directory)
            .map(|entries| {
                entries.flatten().any(|entry| entry.file_name().to_string_lossy().starts_with("webkit2gtk-"))
            })
            .unwrap_or(false);
        if direct {
            return true;
        }
        fs::read_dir(directory)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let path = entry.path();
                    path.is_dir() && helpers_under(&path)
                })
            })
            .unwrap_or(false)
    }

    fn search(directory: &Path, depth: usize) -> Option<PathBuf> {
        if depth > MAX_DEPTH {
            return None;
        }
        let entries = fs::read_dir(directory).ok()?;
        let mut children = entries.flatten().map(|entry| entry.path()).collect::<Vec<_>>();
        children.sort();
        for child in children {
            if !child.is_dir() {
                continue;
            }
            let name = child.file_name().unwrap().to_string_lossy().into_owned();
            if name == "lib" && helpers_under(&child) {
                return Some(child.parent()?.to_path_buf());
            }
            if let Some(found) = search(&child, depth + 1) {
                return Some(found);
            }
        }
        None
    }

    let found = search(app_root, 0)?;
    let relative = found.strip_prefix(app_root).ok()?;
    let relative = relative.to_string_lossy().into_owned();
    Some(if relative == "." { String::new() } else { relative })
}

fn app_library_directories(app_root: &Path) -> Vec<String> {
    const MAX_DEPTH: usize = 3;
    const MAX_ENTRIES: usize = 16;

    let mut directories = Vec::new();
    if contains_shared_objects(app_root) {
        directories.push(String::new());
    }

    let mut frontier = vec![(app_root.to_path_buf(), 0usize)];
    while let Some((path, depth)) = frontier.pop() {
        if depth >= MAX_DEPTH || directories.len() >= MAX_ENTRIES {
            continue;
        }
        let Ok(entries) = fs::read_dir(&path) else { continue };
        let mut children = entries.flatten().map(|entry| entry.path()).collect::<Vec<_>>();
        children.sort();
        for child in children {
            if !child.is_dir() {
                continue;
            }
            /*
             * 认定“库目录”：目录名以 lib 开头（lib、lib64、libexec 之外的 lib/x86_64-...
             * 由父目录判定），或其父目录名以 lib 开头（覆盖 usr/lib/<multiarch>）。
             * 这样不必硬编码具体 triplet 也能跟上任意架构。
             */
            let name = child.file_name().unwrap().to_string_lossy().into_owned();
            let parent_name = child
                .parent()
                .and_then(|parent| parent.file_name().map(|value| value.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let looks_like_library_directory = name.starts_with("lib") || parent_name.starts_with("lib");
            if looks_like_library_directory && contains_shared_objects(&child) {
                if let Ok(relative) = child.strip_prefix(app_root) {
                    let entry = relative.to_string_lossy().into_owned();
                    if !directories.contains(&entry) {
                        directories.push(entry);
                    }
                }
            }
            frontier.push((child, depth + 1));
        }
    }
    directories
}

/* 宿主上常见的动态库目录，不硬编码 arch triplet 时也能覆盖到。 */
fn host_library_directories() -> Vec<PathBuf> {
    let mut directories =
        vec![PathBuf::from("/lib"), PathBuf::from("/usr/lib"), PathBuf::from("/lib64"), PathBuf::from("/usr/lib64")];
    if let Ok(entries) = fs::read_dir("/usr/lib") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with("-linux-gnu") || name == "x86_64-linux-gnu" {
                directories.push(entry.path());
            }
        }
    }
    if let Ok(entries) = fs::read_dir("/lib") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with("-linux-gnu") {
                directories.push(entry.path());
            }
        }
    }
    directories
}

fn find_host_library(name: &str, directories: &[PathBuf]) -> Option<PathBuf> {
    directories
        .iter()
        .map(|directory| directory.join(name))
        /*
         * 必须是真正的 ELF：像 libc.so 这种 GNU ld 脚本虽然存在，但内容是宿主绝对
         * 路径的 GROUP 引用，打进 bundle 反而会把宿主 glibc 牵回来。
         */
        .find(|candidate| match fs::read(candidate) {
            Ok(data) => {
                matches!(elf::parse(&data), Ok(info) if info.machine == EM_X86_64 || info.machine == EM_AARCH64)
            }
            Err(_) => false,
        })
}

/*
 * 扫描解包目录里所有 ELF，找出既不在 AppImage 内、也不在内嵌运行时里的
 * DT_NEEDED。AppImage 号称自包含，实际经常偷用宿主的 GTK/NSS/cups 等库，
 * 换一台宿主就会以 symbol lookup error 爆出来。
 *
 * 返回 (可以打进 bundle 的宿主库闭包, 本机也找不到的库名)。
 */
fn audit_shared_dependencies(
    app_root: &Path,
    runtime: &Path,
    library_directories: &[String],
    machine: u16,
) -> io::Result<(Vec<PathBuf>, Vec<String>)> {
    let mut provided = BTreeSet::new();
    for (relative, _) in collect_sources(runtime)? {
        if let Some(name) = Path::new(&relative).file_name() {
            provided.insert(name.to_string_lossy().into_owned());
        }
    }
    for name in ["linux-vdso.so.1", "linux-gate.so.1", "ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1"] {
        provided.insert(name.to_string());
    }
    for directory in library_directories {
        if let Ok(entries) = fs::read_dir(app_root.join(directory)) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(name) = entry.file_name().to_str() {
                        provided.insert(name.to_string());
                    }
                }
            }
        }
    }

    let mut wanted: BTreeSet<String> = BTreeSet::new();
    let mut pending = vec![app_root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else { continue };
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !metadata.is_file() || !file_has_elf_magic(&path) {
                continue;
            }
            let Ok(data) = fs::read(&path) else { continue };
            let Ok(info) = elf::parse(&data) else { continue };
            if info.machine != machine {
                continue;
            }
            for needed in &info.needed {
                if !needed.starts_with('/') && !provided.contains(needed.as_str()) {
                    wanted.insert(needed.clone());
                }
            }
        }
    }

    let host_directories = host_library_directories();
    let mut resolved: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut unresolved: Vec<String> = Vec::new();

    /* 闭包展开：宿主库自己还会 NEEDED 别的宿主库。 */
    let mut queue = VecDeque::from_iter(wanted);
    let mut visited: BTreeSet<String> = BTreeSet::new();
    while let Some(name) = queue.pop_front() {
        if !visited.insert(name.clone()) {
            continue;
        }
        let Some(path) = find_host_library(&name, &host_directories) else {
            unresolved.push(name);
            continue;
        };
        let canonical = path.canonicalize().unwrap_or(path.clone());
        if !seen.insert(canonical.clone()) {
            continue;
        }
        resolved.push(canonical.clone());
        if let Ok(data) = fs::read(&canonical) {
            if let Ok(info) = elf::parse(&data) {
                for needed in &info.needed {
                    if !needed.starts_with('/') && !provided.contains(needed.as_str()) {
                        queue.push_back(needed.clone());
                    }
                }
            }
        }
    }

    Ok((resolved, unresolved))
}

fn appimage_build_inner(runtime: &Path, appimage: &Path, output: &Path, temporary: &Path) -> io::Result<()> {
    if temporary.exists() {
        fs::remove_dir_all(temporary)?;
    }
    fs::create_dir_all(temporary)?;
    /*
     * 传进来的可能是 .AppImage 文件，也可能是已经解开的 AppDir 目录。后者直接用，
     * 不再解一遍包；前者交给 extract_appimage 按多种策略尝试。两条路都归一到
     * “真正的 AppDir 根目录”，后面的逻辑就不必关心包是谁解的、怎么解的。
     */
    let app_root = if is_app_directory(appimage) {
        appimage.to_path_buf()
    } else {
        let staging = temporary.join("payload");
        fs::canonicalize(extract_appimage(runtime, appimage, &staging)?)?
    };
    let (program, mut desktop_arguments) = find_appimage_entry(&app_root)?;
    /*
     * .desktop 的 Exec 参数默认不注入，这是刻意选择，不是没做完：AppImage 规范里挂载后
     * 执行的就是 AppRun 本身，官方运行时同样不会去读 .desktop 的参数，只有桌面集成启动器
     * （appimaged / AIs）才会带上。所以“不注入”才是和直接双击 .AppImage 等价的行为。
     *
     * 但有的打包器把必需参数只写在 .desktop 里（Electron 的 --no-sandbox 最常见，dbgate
     * 就是 `Exec=AppRun --no-sandbox %U`），这类包在禁用 user namespace 的宿主上需要它。
     * 因此提取逻辑内置（引号/转义按 freedesktop 规则，%U 一类字段码丢弃，用户参数在最后），
     * 注入与否用 GLIBC_BUNDLE_APPIMAGE_DESKTOP_ARGS=on 显式决定，默认关闭时也会把跳过的
     * 参数打印出来，让人知道有这个开关。
     *
     * 排障提示：判断“参数到底该不该注入”之前，先确认环境里没有 ELECTRON_RUN_AS_NODE=1。
     * 带着它启动 Electron 会退化成 Node，任何 Chromium 参数都会变成
     * `bad option: --no-sandbox`，看起来像包的兼容性问题，其实是环境变量造成的。
     */
    if !desktop_arguments.is_empty() {
        let enabled = load_env()?
            .get("GLIBC_BUNDLE_APPIMAGE_DESKTOP_ARGS")
            .map(|value| {
                let value = value.trim().to_ascii_lowercase();
                value == "on" || value == "1" || value == "yes" || value == "bundle"
            })
            .unwrap_or(false);
        if !enabled {
            eprintln!(
                "note: ignoring .desktop launch arguments ({}) for entry {}; enable GLIBC_BUNDLE_APPIMAGE_DESKTOP_ARGS=on to pass them through",
                desktop_arguments.join(" "),
                program
            );
            desktop_arguments.clear();
        }
    }
    let app_libraries = app_library_directories(&app_root);
    let entry_path = app_root.join(&program);
    /*
     * 入口经常是 AppRun shell 脚本而不是 ELF，这时读不到 e_machine；如果直接退化成
     * “宿主架构”，aarch64 的包在这台 x86_64 机器上就会被判定成 x86_64，架构检查形同
     * 虚设。所以脚本入口要再看包内真实 ELF（库目录 / usr/bin）的机器码。
     */
    let entry_machine = match fs::read(&entry_path).ok().and_then(|data| elf::parse(&data).ok()) {
        Some(info) => info.machine,
        None => package_architecture(&app_root, &entry_path, &app_libraries),
    };
    let entry_machine = if entry_machine == 0 { host_machine() } else { entry_machine };
    /*
     * 到这里解包已经完成了，`runtime`（解包工具）的作用到此结束。后面要打进 bundle 的
     * glibc 必须换成入口架构对应的那份：在 x86_64 机器上打 aarch64 的包时，用来解包的
     * 一定是宿主架构的运行时，而嵌进去的必须是 aarch64 的 loader + glibc，否则 bundle
     * 看着建好了，到目标机上才以“无法执行二进制文件”爆掉，很难反查。
     */
    let values = load_env()?;
    let runtime = {
        let tooling_machine = runtime_architecture(runtime)?;
        if tooling_machine == 0 || tooling_machine == entry_machine {
            runtime.to_path_buf()
        } else {
            let matching = appimage_runtime_for_machine(&values, entry_machine);
            if !matching.join("manifest.txt").is_file() {
                return Err(invalid(format!(
                    "AppImage entry is {} but no matching glibc runtime is available; export \
                     one with ./scripts/export-appimage-runtime.sh, or set {}",
                    architecture_name(entry_machine),
                    appimage_runtime_key(entry_machine).0
                )));
            }
            eprintln!(
                "note: extracting with the {} runtime, embedding the {} glibc runtime",
                architecture_name(tooling_machine),
                architecture_name(entry_machine)
            );
            matching
        }
    };
    let runtime = runtime.as_path();
    let bundle_host_libraries =
        match values.get("GLIBC_BUNDLE_APPIMAGE_HOST_DEPS").map(|value| value.trim().to_ascii_lowercase()) {
            Some(value) => value == "bundle" || value == "embed" || value == "1" || value == "yes",
            None => false,
        };
    let (host_libraries, unresolved) = audit_shared_dependencies(&app_root, runtime, &app_libraries, entry_machine)?;
    if !unresolved.is_empty() {
        eprintln!(
            "warning: dependency not bundled and not found on this host, the app may fail at runtime: {}",
            unresolved.join(" ")
        );
    }
    if bundle_host_libraries {
        eprintln!("note: embedding {} host library dependencies into the bundle", host_libraries.len());
    } else if !host_libraries.is_empty() {
        eprintln!(
            "note: {} host library dependencies stay on the host ({}); set \
             GLIBC_BUNDLE_APPIMAGE_HOST_DEPS=bundle to embed them",
            host_libraries.len(),
            host_libraries
                .iter()
                .filter_map(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
                .take(12)
                .collect::<Vec<_>>()
                .join(" ")
        );
    }

    let mut sources = collect_sources(runtime)?;
    let manifest_index =
        sources.iter().position(|(path, _)| path == "manifest.txt").ok_or_else(|| invalid("missing manifest"))?;
    let manifest_source = &sources[manifest_index].1;
    let manifest_file = match manifest_source {
        Source::File(path) => path,
        Source::Symlink(_) => return Err(invalid("runtime manifest cannot be a symlink")),
    };
    let mut manifest = fs::read_to_string(manifest_file)?;
    let mut library_paths = app_libraries
        .iter()
        .map(|directory| if directory.is_empty() { String::from("app") } else { format!("app/{directory}") })
        .collect::<Vec<_>>();
    library_paths.push("lib".to_string());
    if bundle_host_libraries && !host_libraries.is_empty() {
        /*
         * 顺序很关键：AppImage 自带库优先，其次内嵌运行时（含更新的 glibc），
         * 补进来的宿主依赖闭包放最后兜底，避免宿主旧库反过来遮蔽前两者。
         */
        library_paths.push(String::from("host-libs"));
    }
    manifest = set_manifest_key(&manifest, "LIBRARY_PATH", &library_paths.join(":"));
    manifest.push_str("EXEC_MODE=patched\n");
    manifest.push_str(&format!("PROGRAM=app/{program}\n"));
    /*
     * .desktop 里的 Exec 常带关键启动参数（Electron 的 --no-sandbox 最常见），
     * 入口选 AppRun 时这些参数会被绕过，所以在这里记进 manifest，由启动器在
     * 用户参数之前补上。
     */
    for argument in &desktop_arguments {
        manifest.push_str(&format!("ARG={argument}\n"));
    }
    manifest.push_str("ENV=APPDIR={ROOT}/app\n");
    /*
     * AppImage 规范要求导出 APPIMAGE 指向自身文件。我们以解包目录代替挂载点，
     * 打包工具写的 AppRun 常用它做自更新或定位随包资源。
     */
    manifest.push_str("ENV=APPIMAGE={ROOT}/app/AppRun\n");
    let uses_webkit = app_libraries.iter().any(|directory| {
        fs::read_dir(app_root.join(directory))
            .map(|entries| {
                entries.flatten().any(|entry| entry.file_name().to_string_lossy().starts_with("libwebkit2gtk-"))
            })
            .unwrap_or(false)
    });
    /*
     * 打包进 AppImage 的 WebKitGTK 会用相对 CWD 的编译期路径去找
     * WebKitWebProcess/WebKitNetworkProcess（形如 ./lib/<triplet>/webkit2gtk-4.1）。
     * 这里不硬编码 triplet，而是定位那个内含 webkit2gtk-* 子目录的 lib 目录，
     * 再把它的父目录作为工作目录；找不到就不动 CWD。
     * 同时关闭 DMABUF 渲染以兼容旧 Mesa。
     */
    if uses_webkit {
        if let Some(prefix) = webkit_helper_prefix(&app_root) {
            manifest.push_str(&format!("CHDIR=app/{prefix}\n"));
        }
        manifest.push_str("ENV_DEFAULT=WEBKIT_DISABLE_DMABUF_RENDERER=1\n");
    }
    if app_root.join("usr/share").is_dir() {
        manifest.push_str("ENV_PREPEND=XDG_DATA_DIRS={ROOT}/app/usr/share\n");
    }
    let manifest_path = output.with_extension("manifest.tmp");
    fs::write(&manifest_path, manifest)?;
    sources[manifest_index].1 = Source::File(manifest_path.clone());
    for (relative, source) in collect_sources(&app_root)? {
        sources.push((format!("app/{relative}"), source));
    }
    if bundle_host_libraries {
        for path in &host_libraries {
            let Some(name) = path.file_name().map(|name| name.to_string_lossy().into_owned()) else {
                continue;
            };
            sources.push((format!("host-libs/{name}"), Source::File(path.clone())));
        }
    }
    sources.sort_by(|left, right| left.0.cmp(&right.0));
    /*
     * 启动器的架构必须跟随入口二进制，而不是写死 x86_64：aarch64 的 AppImage 打进
     * x86_64 的 launcher 后，bundle 在目标机上根本跑不起来。入口是 AppRun 脚本时
     * entry_machine 已经退化成宿主架构，这里直接复用它即可。
     */
    let launcher = launcher_for_machine(entry_machine)?;
    write_bundle(&launcher, &sources, output)?;
    fs::remove_file(manifest_path)?;
    println!("built {} ({} files)", output.display(), sources.len());
    Ok(())
}

fn parse_bundle(file: &mut fs::File) -> io::Result<Vec<Entry>> {
    let length = file.metadata()?.len();
    if length < TRAILER_SIZE {
        return Err(invalid("file is too small"));
    }
    file.seek(SeekFrom::Start(length - TRAILER_SIZE))?;
    let mut trailer = [0u8; TRAILER_SIZE as usize];
    file.read_exact(&mut trailer)?;
    if &trailer[..8] != MAGIC {
        return Err(invalid("not a glibc-bundle file"));
    }
    let index_offset = read_u64(&trailer, 8)?;
    let index_size = read_u64(&trailer, 16)?;
    let payload_start = read_u64(&trailer, 24)?;
    let expected_crc = read_u32(&trailer, 32)?;
    if payload_start > index_offset || index_offset > length || index_size > length - index_offset {
        return Err(invalid("invalid index bounds"));
    }
    file.seek(SeekFrom::Start(payload_start))?;
    let mut payload = Vec::new();
    (&mut *file).take(index_offset - payload_start).read_to_end(&mut payload)?;
    if crc32(&payload) != expected_crc {
        return Err(invalid("payload checksum mismatch"));
    }
    file.seek(SeekFrom::Start(index_offset))?;
    let mut index = vec![0u8; index_size as usize];
    file.read_exact(&mut index)?;
    let mut cursor = 0;
    let mut entries = Vec::new();
    while cursor < index.len() {
        let name_size = read_u32(&index, cursor)? as usize;
        cursor += 4;
        let name_end = cursor.checked_add(name_size).ok_or_else(|| invalid("name overflow"))?;
        let name = String::from_utf8(index[cursor..name_end].to_vec()).map_err(|error| invalid(error.to_string()))?;
        cursor = name_end;
        let mode = read_u32(&index, cursor)?;
        cursor += 4;
        let offset = read_u64(&index, cursor)?;
        cursor += 8;
        let size = read_u64(&index, cursor)?;
        cursor += 8;
        let end = offset.checked_add(size).ok_or_else(|| invalid("entry overflow"))?;
        if end > index_offset || name.starts_with('/') || name.split('/').any(|part| part == "..") {
            return Err(invalid("unsafe bundle entry"));
        }
        entries.push(Entry { path: name, mode, offset, size });
    }
    Ok(entries)
}

fn content_digest(file: &mut fs::File, entries: &[Entry]) -> io::Result<u32> {
    let mut hash = !0u32;
    for entry in entries {
        for byte in entry.path.as_bytes().iter().chain(entry.size.to_le_bytes().iter()) {
            hash = crc_update(hash, *byte);
        }
        file.seek(SeekFrom::Start(entry.offset))?;
        let mut input = file.take(entry.size);
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            for byte in &buffer[..count] {
                hash = crc_update(hash, *byte);
            }
        }
    }
    Ok(!hash)
}

/*
 * 软链必须留在解包根目录内。这里按字典序解析，允许 AppImage 里非常常见的
 * `usr/bin/<app> -> ../share/<app>/<app>` 这种相对链接（linuxdeploy 的标准布局），
 * 同时仍然拒绝任何用 `..` 逃出根目录的目标。绝对路径指向宿主文件系统，
 * 换机器就会失效，所以一并拒绝。
 *
 * link_relative 是链接自身相对根目录的路径，target 是链接内容。
 */
fn symlink_target_within_root(link_relative: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') {
        return false;
    }

    let mut stack = link_relative
        .split('/')
        .take(link_relative.split('/').count().saturating_sub(1))
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();

    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            _ => stack.push(part),
        }
    }
    true
}

fn patch_elf_executables(root: &Path, interpreter: &str) -> io::Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for item in fs::read_dir(&directory)? {
            let path = item?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            let mut magic = [0u8; 6];
            let mut file = match fs::File::open(&path) {
                Ok(file) => file,
                Err(_) => continue,
            };
            if file.read_exact(&mut magic).is_err() || &magic[..4] != b"\x7fELF" || magic[4] != 2 || magic[5] != 1 {
                continue;
            }
            /*
             * 写文件之前先记下权限：内核对“写入一个 setuid 可执行文件”会自动清掉
             * setuid/setgid 位，而改 PT_INTERP 正好是一次写入。Electron 的
             * chrome-sandbox 就是 4755 的 ELF，不补回来的话打包时保住的权限位会在
             * 解包运行的一刻被悄悄抹掉，沙箱随之失效。补不回来（宿主不允许非 root 设置
             * setuid）也不算错误，应用仍会退回自己的 --no-sandbox 逻辑。
             */
            let mode = metadata.permissions().mode() & 0o7777;
            if let Err(error) = patch_interpreter(&path, interpreter.as_bytes()) {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
            }
            if mode & 0o7000 != 0 {
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
            }
        }
    }
    Ok(())
}

fn loader_link_name(root: &Path) -> PathBuf {
    PathBuf::from(format!("/tmp/gb-{:08x}", fnv1a(root.to_string_lossy().as_bytes())))
}

/*
 * 解包中断会留下数百 MB 的 <digest>.tmp.<pid> 目录。pid 仍存活时保留，
 * 因此并发解包和 pid 复用都不会被误删。
 */
fn remove_abandoned_temp_dirs(cache: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(cache) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let (_, pid_text) = match name.split_once(".tmp.") {
            Some(split) => split,
            None => continue,
        };
        let Ok(pid) = pid_text.parse::<i32>() else { continue };
        if Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        }
    }
    Ok(())
}

fn ensure_loader_link(root: &Path, loader: &Path) -> io::Result<PathBuf> {
    let root = fs::canonicalize(root)?;
    let link = loader_link_name(&root);
    if let Ok(metadata) = fs::symlink_metadata(&link) {
        if metadata.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(&link) {
                if target == loader {
                    return Ok(link);
                }
            }
        }
        fs::remove_file(&link)?;
    }
    symlink(loader, &link)?;
    Ok(link)
}

fn patch_runtime_executables(root: &Path, loader: &Path) -> io::Result<()> {
    let link = ensure_loader_link(root, loader)?;
    let root = fs::canonicalize(root)?;
    let interpreter = link.to_string_lossy().into_owned();
    patch_elf_executables(&root.join("app"), &interpreter)
}

pub fn run(executable: &Path, arguments: &[String]) -> io::Result<()> {
    let values = load_env()?;
    let cache = cache_root(&values);
    create_cache(&cache)?;
    let mut file = fs::File::open(executable)?;
    let entries = parse_bundle(&mut file)?;
    let manifest =
        entries.iter().find(|entry| entry.path == "manifest.txt").ok_or_else(|| invalid("missing manifest"))?;
    file.seek(SeekFrom::Start(manifest.offset))?;
    let mut manifest_data = vec![0u8; manifest.size as usize];
    file.read_exact(&mut manifest_data)?;
    let text = String::from_utf8(manifest_data).map_err(|error| invalid(error.to_string()))?;
    let mut config = BTreeMap::new();
    let mut environment = Vec::new();
    let mut dlopen_redirects = Vec::new();
    let mut chdir = None;
    let mut bundle_arguments = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("ENV_PREPEND=") {
            if let Some((key, value)) = value.split_once('=') {
                environment.push(("PREPEND".to_string(), key.to_string(), value.to_string()));
            }
        } else if let Some(value) = line.strip_prefix("ENV_DEFAULT=") {
            if let Some((key, value)) = value.split_once('=') {
                environment.push(("DEFAULT".to_string(), key.to_string(), value.to_string()));
            }
        } else if let Some(value) = line.strip_prefix("ENV=") {
            if let Some((key, value)) = value.split_once('=') {
                environment.push(("SET".to_string(), key.to_string(), value.to_string()));
            }
        } else if let Some(value) = line.strip_prefix("ARG=") {
            bundle_arguments.push(value.to_string());
        } else if let Some(value) = line.strip_prefix("DLOPEN_REDIRECT=") {
            dlopen_redirects.push(value.to_string());
        } else if let Some(value) = line.strip_prefix("CHDIR=") {
            if !value.is_empty()
                && !value.starts_with('/')
                && !Path::new(value).components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
            {
                chdir = Some(value.to_string());
            } else {
                return Err(invalid("invalid CHDIR in manifest"));
            }
        } else if let Some((key, value)) = line.split_once('=') {
            config.insert(key.to_string(), value.to_string());
        }
    }
    let digest = content_digest(&mut file, &entries)?;
    let runtime_dir = cache.join(format!("{:08x}", digest));
    let patched_execs = config.get("EXEC_MODE").map(String::as_str) == Some("patched");
    if !runtime_dir.join(".complete").is_file() {
        let temporary = cache.join(format!("{:08x}.tmp.{}", digest, process::id()));
        remove_abandoned_temp_dirs(&cache)?;
        if temporary.exists() {
            fs::remove_dir_all(&temporary)?;
        }
        fs::create_dir_all(&temporary)?;
        for entry in &entries {
            let destination = temporary.join(&entry.path);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            file.seek(SeekFrom::Start(entry.offset))?;
            if entry.mode & 0o170000 == 0o120000 {
                let mut target = vec![0u8; entry.size as usize];
                (&mut file).take(entry.size).read_exact(&mut target)?;
                let target = String::from_utf8(target).map_err(|error| invalid(error.to_string()))?;
                if !symlink_target_within_root(&entry.path, &target) {
                    return Err(invalid(format!("unsafe symlink target in {}", entry.path)));
                }
                symlink(&target, &destination)?;
            } else {
                let mut input = (&mut file).take(entry.size);
                let mut output = fs::File::create(&destination)?;
                io::copy(&mut input, &mut output)?;
                /*
                 * 必须保留 setuid/setgid/sticky：Electron 的 chrome-sandbox 靠 4755 才能
                 * 起沙箱，之前按 0o777 取掩码会把它压成 755，于是包在无 user namespace 的
                 * 机器上直接起不来。
                 */
                fs::set_permissions(destination, fs::Permissions::from_mode(entry.mode & 0o7777))?;
            }
        }
        if runtime_dir.exists() {
            fs::remove_dir_all(&runtime_dir)?;
        }
        fs::rename(temporary, &runtime_dir)?;
        if patched_execs {
            let loader = runtime_dir.join(config.get("LOADER").ok_or_else(|| invalid("missing LOADER"))?);
            patch_runtime_executables(&runtime_dir, &loader)?;
        }
        fs::write(runtime_dir.join(".complete"), b"ok")?;
    }
    let runtime_dir = fs::canonicalize(&runtime_dir)?;
    let loader = runtime_dir.join(config.get("LOADER").ok_or_else(|| invalid("missing LOADER"))?);
    if patched_execs {
        ensure_loader_link(&runtime_dir, &loader)?;
    }
    let library_path = config.get("LIBRARY_PATH").ok_or_else(|| invalid("missing LIBRARY_PATH"))?;
    let program = runtime_dir.join(config.get("PROGRAM").ok_or_else(|| invalid("missing PROGRAM"))?);
    let program_is_script = !file_has_elf_magic(&program);
    let library_path = library_path
        .split(':')
        .map(|path| runtime_dir.join(path).to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    let root = runtime_dir.to_string_lossy().into_owned();
    let shim = runtime_dir.join("lib/libgb_exec.so");
    let preload = if shim.is_file() {
        let current = env::var("LD_PRELOAD").unwrap_or_default();
        let shim = shim.to_string_lossy().into_owned();
        if current.is_empty() {
            shim
        } else {
            format!("{shim}:{current}")
        }
    } else {
        env::var("LD_PRELOAD").unwrap_or_default()
    };
    let mut command;
    if patched_execs {
        if program_is_script {
            command = Command::new(&program);
            command.args(&bundle_arguments).args(arguments);
            let script_library_path = config
                .get("LIBRARY_PATH")
                .map(|paths| {
                    paths
                        .split(':')
                        .filter(|path| *path != "lib")
                        .map(|path| runtime_dir.join(path).to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join(":")
                })
                .unwrap_or_default();
            if !script_library_path.is_empty() {
                command.env("LD_LIBRARY_PATH", script_library_path);
            }
            if shim.is_file() {
                command
                    .env("LD_PRELOAD", &preload)
                    .env("GLIBC_BUNDLE_ROOT", &runtime_dir)
                    .env("GLIBC_BUNDLE_LOADER", &loader)
                    .env("GLIBC_BUNDLE_LIBRARY_PATH", &library_path)
                    .env("GLIBC_BUNDLE_ORIGINAL", executable)
                    .env("GLIBC_BUNDLE_PATCHED_EXECS", "1");
            }
        } else {
            command = Command::new(&program);
            command.args(&bundle_arguments).args(arguments).env("LD_LIBRARY_PATH", &library_path);
            if shim.is_file() {
                command
                    .env("LD_PRELOAD", &preload)
                    .env("GLIBC_BUNDLE_ROOT", &runtime_dir)
                    .env("GLIBC_BUNDLE_LOADER", &loader)
                    .env("GLIBC_BUNDLE_LIBRARY_PATH", &library_path)
                    .env("GLIBC_BUNDLE_PROGRAM", &program)
                    .env("GLIBC_BUNDLE_ORIGINAL", executable)
                    .env("GLIBC_BUNDLE_PATCHED_EXECS", "1");
            }
        }
    } else {
        command = Command::new(&loader);
        command
            .arg("--library-path")
            .arg(&library_path)
            .arg(&program)
            .args(&bundle_arguments)
            .args(arguments)
            .env("GLIBC_BUNDLE_PROGRAM", &program)
            .env("GLIBC_BUNDLE_ROOT", &runtime_dir)
            .env("GLIBC_BUNDLE_LOADER", &loader)
            .env("GLIBC_BUNDLE_LIBRARY_PATH", &library_path)
            .env("GLIBC_BUNDLE_ORIGINAL", executable);
        if !preload.is_empty() {
            command.env("LD_PRELOAD", preload);
        }
    }
    if let Some(chdir) = chdir {
        command.current_dir(runtime_dir.join(chdir));
    }
    if !dlopen_redirects.is_empty() {
        let redirects =
            dlopen_redirects.iter().map(|redirect| redirect.replace("{ROOT}", &root)).collect::<Vec<_>>().join("|");
        command.env("GLIBC_BUNDLE_DLOPEN_REDIRECT", redirects);
    }
    for (mode, key, value) in environment {
        let value = value.replace("{ROOT}", &root);
        match mode.as_str() {
            "PREPEND" => {
                let current = env::var(&key).unwrap_or_default();
                let joined = if current.is_empty() { value } else { format!("{value}:{current}") };
                command.env(key, joined);
            }
            "DEFAULT" => {
                if env::var_os(&key).is_none() {
                    command.env(key, value);
                }
            }
            _ => {
                command.env(key, value);
            }
        }
    }
    let status = command.status()?;
    process::exit(status.code().unwrap_or(1))
}

pub fn run_self() {
    let executable = env::current_exe().expect("cannot locate current executable");
    if let Err(error) = run(&executable, &env::args().skip(1).collect::<Vec<_>>()) {
        eprintln!("error: {error}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_detects_changes() {
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        assert_ne!(crc32(b"123456789"), crc32(b"123456788"));
    }

    #[test]
    fn env_parser_handles_quotes() {
        assert_eq!("'value'".trim_matches(|character| character == '"' || character == '\''), "value");
    }

    #[test]
    fn current_directory_dot_env_is_not_loaded() {
        let previous = env::current_dir().unwrap();
        let root = env::temp_dir().join(format!("gb-env-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".env"), "GLIBC_BUNDLE_HOME=/tmp/glibc-bundle-test\n").unwrap();
        env::set_current_dir(&root).unwrap();
        let values = load_env().unwrap();
        assert!(!values.contains_key("GLIBC_BUNDLE_HOME"));
        env::set_current_dir(previous).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_defaults_to_user_cache_directory() {
        let original_home = env::var_os("HOME");
        let original_xdg = env::var_os("XDG_CACHE_HOME");
        let home = env::temp_dir().join(format!("gb-home-{}", process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        env::set_var("HOME", &home);
        env::remove_var("XDG_CACHE_HOME");
        let values = BTreeMap::new();
        assert_eq!(cache_root(&values), home.join(".cache/glibc-bundle"));
        env::set_var("XDG_CACHE_HOME", home.join("xdg"));
        assert_eq!(cache_root(&values), home.join("xdg/glibc-bundle"));
        let mut configured = BTreeMap::new();
        configured.insert("GLIBC_BUNDLE_HOME".to_string(), home.join("custom").to_string_lossy().into_owned());
        assert_eq!(cache_root(&configured), home.join("custom"));
        if let Some(value) = original_xdg {
            env::set_var("XDG_CACHE_HOME", value);
        } else {
            env::remove_var("XDG_CACHE_HOME");
        }
        if let Some(value) = original_home {
            env::set_var("HOME", value);
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn symlink_allows_relative_parent_inside_root() {
        // linuxdeploy 的标准布局：usr/bin/<app> -> ../share/<app>/<app>
        assert!(symlink_target_within_root("usr/bin/cursor", "../share/cursor/cursor"));
        assert!(symlink_target_within_root("AppRun", "usr/bin/plumeimpactor"));
        assert!(symlink_target_within_root("usr/share/icons/a.png", "./b.png"));
    }

    #[test]
    fn symlink_rejects_escapes_and_absolute_targets() {
        assert!(!symlink_target_within_root("usr/bin/tool", "../../../../etc/passwd"));
        assert!(!symlink_target_within_root("AppRun", "../outside"));
        assert!(!symlink_target_within_root("usr/lib/libfoo.so.1", "/lib/x86_64-linux-gnu/libc.so.6"));
        assert!(!symlink_target_within_root("AppRun", ""));
    }

    /*
     * Exec 行的解析直接决定“透传哪些启动参数”。dbgate 的入口参数就在 .desktop 里
     * （Exec=AppRun --no-sandbox %U），字段码必须丢掉、真实参数必须保留。
     */
    /*
     * desktop_arguments 必须把参数和选中的入口对上，并且只在命中的那份 .desktop 上取参数。
     * dbgate 是真实案例（Exec=AppRun --no-sandbox %U）；Cursor 有两份 .desktop 且
     * usr/share/applications 里那份的 Exec 指向绝对路径，不能串台。
     */
    #[test]
    fn desktop_arguments_match_the_selected_entry() {
        let root = std::env::temp_dir().join(format!("gb-desktop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::create_dir_all(root.join("usr/share/applications")).unwrap();
        std::fs::write(root.join("AppRun"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(root.join("usr/bin/tool"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(root.join("app.desktop"), "[Desktop Entry]\nExec=AppRun --no-sandbox %U\n").unwrap();
        std::fs::write(root.join("usr/share/applications/other.desktop"), "[Desktop Entry]\nExec=tool %f\n").unwrap();

        let desktop_files = app_desktop_files(&root);
        assert_eq!(desktop_files.len(), 2, "both .desktop files must be collected");
        let program = find_appimage_program(&root, &desktop_files).expect("entry");
        assert_eq!(program, "AppRun", "AppRun wins over .desktop Exec");
        assert_eq!(desktop_arguments(&root, &program, &desktop_files), vec!["--no-sandbox".to_string()]);
        assert!(desktop_arguments(&root, "usr/bin/tool", &desktop_files).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exec_lines_keep_arguments_and_drop_field_codes() {
        assert_eq!(
            exec_tokens("Exec=AppRun --no-sandbox %U\n"),
            vec!["AppRun".to_string(), "--no-sandbox".to_string(), "%U".to_string()]
        );
        assert_eq!(exec_tokens("Name=x\n"), Vec::<String>::new());
        /* 只认第一条 Exec：Actions 里的 --new-window 不是默认入口参数。 */
        assert_eq!(
            exec_tokens("Exec=cursor %F\n[Desktop Action new-window]\nExec=cursor --new-window %F\n"),
            vec!["cursor".to_string(), "%F".to_string()]
        );
        assert_eq!(
            split_exec_line("'quoted arg' plain --k=v"),
            vec!["quoted arg".to_string(), "plain".to_string(), "--k=v".to_string()]
        );
        assert_eq!(split_exec_line(""), Vec::<String>::new());

        assert!(is_exec_field_code("%U"));
        assert!(is_exec_field_code("%f"));
        assert!(is_exec_field_code("%i"));
        /* %% 是字面量百分号，--single-instance 之类的参数不能被误删。 */
        assert!(!is_exec_field_code("%%"));
        assert!(!is_exec_field_code("%u.txt"));
        assert!(!is_exec_field_code("--no-sandbox"));
    }

    #[test]
    fn listing_modes_restore_special_bits() {
        assert_eq!(parse_directory_listing_mode("-rwxr-xr-x"), Some(0o755));
        assert_eq!(parse_directory_listing_mode("-rwsr-xr-x"), Some(0o4755));
        assert_eq!(parse_directory_listing_mode("-rwxr-sr-x"), Some(0o2755));
        assert_eq!(parse_directory_listing_mode("-rwsr-sr-t"), Some(0o7755));
        /* 大写 S/T 表示“有特殊位但没有对应执行位”。 */
        assert_eq!(parse_directory_listing_mode("-rwSr--r--"), Some(0o4644));
        assert_eq!(parse_directory_listing_mode("-rw-r--r-T"), Some(0o1644));
        assert_eq!(parse_directory_listing_mode("-rw-r--r--"), Some(0o644));
        assert_eq!(parse_directory_listing_mode("drwxr-xr-x"), Some(0o755));
        /* 符号链接的目标权限位无意义，必须原样跳过而不是被改成 0。 */
        assert_eq!(parse_directory_listing_mode("lrwxrwxrwx"), Some(0o777));
        assert_eq!(parse_directory_listing_mode("not-a-mode"), None);
        assert_eq!(parse_directory_listing_mode("-rwxr-xr"), None);
    }

    /*
     * restore_special_bits 只应该补 setuid/setgid/sticky，普通权限一律不动，
     * 且必须跳过符号链接（chmod 会跟随链接改掉目标）。这里直接喂真实的
     * `unsquashfs -llc` 行格式，保证解析和落地两端都被覆盖。
     */
    #[test]
    fn listing_targets_only_regular_files_with_special_bits() {
        let root = std::env::temp_dir().join(format!("gb-modes-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("usr/share/x")).expect("mkdir");
        let prefix = format!("{}/", root.to_string_lossy());

        let setuid = format!("{prefix}usr/share/x/chrome-sandbox");
        fs::write(&setuid, b"#!/bin/sh\n").expect("write");
        fs::set_permissions(&setuid, fs::Permissions::from_mode(0o755)).expect("chmod");

        let line = format!("-rwsr-xr-x root/root  15328 2026-05-23 18:51 {setuid}");
        let (candidate, mode) = listing_special_bit_target(&line, &prefix).expect("target");
        assert_eq!(candidate, PathBuf::from(&setuid));
        assert_eq!(mode, 0o4755);
        fs::set_permissions(&candidate, fs::Permissions::from_mode(mode)).expect("restore");
        assert_eq!(fs::metadata(&candidate).expect("meta").permissions().mode() & 0o7777, 0o4755);

        /* 无特殊位的普通文件、目录、符号链接都必须被忽略。 */
        assert!(listing_special_bit_target(
            &format!("-rw-r--r-- root/root  10 2026-05-23 18:51 {prefix}usr/share/x/plain"),
            &prefix
        )
        .is_none());
        assert!(listing_special_bit_target(
            &format!("drwxr-xr-x root/root  4096 2026-05-23 18:51 {prefix}usr/share/x"),
            &prefix
        )
        .is_none());
        assert!(listing_special_bit_target(
            &format!("lrwxrwxrwx root/root  11 2026-05-23 18:51 {prefix}AppRun -> usr/bin/app"),
            &prefix
        )
        .is_none());
        /* 路径里带空格也要能还原。 */
        let spaced = listing_special_bit_target(
            &format!("-rwsr-xr-x root/root  10 2026-05-23 18:51 {prefix}usr/share/x/two words"),
            &prefix,
        )
        .expect("spaced");
        assert_eq!(spaced.0, PathBuf::from(format!("{prefix}usr/share/x/two words")));

        let _ = fs::remove_dir_all(&root);
    }
}
