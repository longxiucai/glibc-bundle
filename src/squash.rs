/*
 * AppImage 的载荷就是一个 squashfs 镜像，但“镜像从第几个字节开始”各家运行时写法并不
 * 统一：appimagetool 在 squashfs 之后追加 trailer（'AI' + 版本 + u64 偏移），有的构建
 * 工具不写 trailer，或写完又被 zsync 的零填充顶开；type1 镜像根本没有 trailer。
 * 与其枚举这些私有布局，不如直接按 squashfs 超级块自身的字段把它认出来——下面这些
 * 约束同时成立的概率极低，因此对任何打包工具生成的镜像都成立，也不依赖宿主有 FUSE。
 *
 * squashfs 4.x `struct squashfs_super_block` 的实测偏移（用 mksquashfs -b 4096/131072、
 * gzip/zstd 与真机 AppImage 交叉验证过）：
 *   0  s_magic "hsqs"      4  inodes        8  mkfs_time     12 block_size
 *  16  fragments          20  compression   22 block_log     24 flags
 *  26  no_ids             28  s_major       30 s_minor       32 root_inode
 *  40  bytes_used         48  id_table_start ...
 */

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

pub const SQ_MAGIC: &[u8] = b"hsqs";
pub const SUPERBLOCK_SIZE: usize = 96;

/// 超级块里判定真伪与定位镜像所需的字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superblock {
    pub offset: u64,
    pub bytes_used: u64,
    pub inodes: u32,
    pub block_size: u32,
    pub block_log: u16,
    pub compression: u16,
    pub major: u16,
    pub minor: u16,
}

impl Superblock {
    /// 镜像末尾（不含）在原始文件中的绝对偏移。
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.bytes_used)
    }
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    Some(u32::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

fn u64_at(data: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    Some(u64::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    Some(u16::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

/*
 * 校验 superblock（恰好 SUPERBLOCK_SIZE 字节）并说明它属于哪个文件。
 * file_offset 用于换算镜像结尾，file_length 用来确认镜像完整落在文件内。
 */
pub fn parse(superblock: &[u8], file_offset: u64, file_length: u64) -> Option<Superblock> {
    if superblock.len() < SUPERBLOCK_SIZE || &superblock[..SQ_MAGIC.len()] != SQ_MAGIC {
        return None;
    }
    let inodes = u32_at(superblock, 4)?;
    let block_size = u32_at(superblock, 12)?;
    let compression = u16_at(superblock, 20)?;
    let block_log = u16_at(superblock, 22)?;
    let major = u16_at(superblock, 28)?;
    let minor = u16_at(superblock, 30)?;
    let bytes_used = u64_at(superblock, 40)?;

    if major != 4 || minor > 2 {
        return None;
    }
    /* squashfs 只支持 2^12..2^20 的块，且 block_size 必须等于 1<<block_log。 */
    if !(12..=20).contains(&block_log) || block_size != 1u32 << block_log {
        return None;
    }
    /* 已知压缩算法 id 到 6(zstd)/7(lz4sc)，留点余量给未来格式。 */
    if compression > 15 {
        return None;
    }
    if inodes == 0 || inodes > 100_000_000 {
        return None;
    }
    let end = file_offset.checked_add(bytes_used)?;
    if bytes_used < SUPERBLOCK_SIZE as u64 || end > file_length {
        return None;
    }

    Some(Superblock { offset: file_offset, bytes_used, inodes, block_size, block_log, compression, major, minor })
}

/// 在内存里扫描所有合法超级块（用于小包或测试）。
#[allow(dead_code)]
pub fn scan(data: &[u8]) -> Vec<Superblock> {
    let mut found = Vec::new();
    let length = data.len() as u64;
    for offset in magic_positions(data, 0) {
        if let Some(superblock) = parse(&data[offset..], offset as u64, length) {
            found.push(superblock);
        }
    }
    found
}

fn magic_positions(data: &[u8], from: usize) -> Vec<usize> {
    let mut positions = Vec::new();
    if from >= data.len() {
        return positions;
    }
    let mut index = from;
    while index < data.len() {
        if data[index] != SQ_MAGIC[0] {
            index += 1;
            continue;
        }
        if data.len() - index >= SQ_MAGIC.len() && &data[index..index + SQ_MAGIC.len()] == SQ_MAGIC {
            positions.push(index);
            index += SQ_MAGIC.len();
            continue;
        }
        index += 1;
    }
    positions
}

/*
 * 流式扫描：AppImage 动辄几百 MB，不能为了找一个 96 字节的头就整体读入内存。
 * 每轮把上一轮尾部 magic 长度-1 的字节接在新块前面，保证跨块的 magic 也能命中；
 * 扫描只推进到“窗口末尾减去重叠区”，重叠区留给下一轮，因此每个偏移恰好被查一次。
 * 命中后单独 seek 回读 96 字节校验，内存占用恒定。
 */
pub fn scan_file(path: &Path) -> io::Result<Vec<Superblock>> {
    const CHUNK: usize = 4 * 1024 * 1024;
    let overlap = SQ_MAGIC.len() - 1;

    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut found = Vec::new();
    let mut carry: Vec<u8> = Vec::new();
    let mut base: u64 = 0;

    loop {
        let mut chunk = vec![0u8; CHUNK];
        let mut filled = 0usize;
        while filled < CHUNK {
            match file.read(&mut chunk[filled..]) {
                Ok(0) => break,
                Ok(count) => filled += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        let reached_end = filled < CHUNK;

        let mut window = std::mem::take(&mut carry);
        window.extend_from_slice(&chunk[..filled]);
        let win_len = window.len();
        /* 未到文件末尾时，尾部重叠区留给下一轮，避免同一个 magic 查两次。 */
        let scan_limit = if reached_end { win_len } else { win_len.saturating_sub(overlap) };

        for position in magic_positions(&window, 0) {
            if position >= scan_limit {
                break;
            }
            let absolute = base + position as u64;
            let mut head = [0u8; SUPERBLOCK_SIZE];
            file.seek(SeekFrom::Start(absolute))?;
            let mut read = 0usize;
            while read < head.len() {
                match file.read(&mut head[read..]) {
                    Ok(0) => break,
                    Ok(count) => read += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            if read == head.len() {
                if let Some(superblock) = parse(&head, absolute, length) {
                    found.push(superblock);
                }
            }
        }

        if reached_end {
            break;
        }
        let keep = win_len.min(overlap);
        carry = window.split_off(win_len - keep);
        base += win_len as u64 - keep as u64;
        if filled == 0 {
            break;
        }
    }

    Ok(found)
}

/*
 * 一个 AppImage 只应有一个根镜像。若扫出多个（例如载荷里又嵌了 squashfs），取
 * “镜像结尾最靠后”的那个：AppDir 主镜像一定占据文件绝大部分，嵌套镜像只会更小。
 */
pub fn select(candidates: Vec<Superblock>) -> Option<Superblock> {
    candidates.into_iter().max_by_key(|superblock| (superblock.end(), superblock.bytes_used))
}

fn read_head(path: &Path, offset: u64, length: u64) -> Option<Superblock> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; SUPERBLOCK_SIZE];
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut read = 0usize;
    while read < head.len() {
        match file.read(&mut head[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if read != head.len() {
        return None;
    }
    parse(&head, offset, length)
}

/*
 * appimagetool 把 squashfs 直接接在运行时 ELF 之后，所以“段表结束的位置”几乎总是
 * 镜像开头：e_shoff + e_shnum * e_shentsize。这里只借 ELF 头里那几个字段算出候选，
 * 真正是不是镜像仍由超级块校验决定，因此猜错也不会误判。
 */
pub fn section_table_end(data: &[u8]) -> Option<u64> {
    if !looks_like_elf64(data) {
        return None;
    }
    let shoff = u64_at(data, 40)?;
    let shentsize = u16_at(data, 58)? as u64;
    let shnum = u16_at(data, 60)? as u64;
    if shoff == 0 || shentsize == 0 || shnum == 0 {
        return None;
    }
    shoff.checked_add(shentsize.checked_mul(shnum)?)
}

/*
 * 判断“这段字节看起来是 ELF 头”，供调用方决定是否值得再花一次小读取去探测镜像。
 * 只读头部，不需要整个文件。
 */
pub fn looks_like_elf64(data: &[u8]) -> bool {
    data.len() >= 64 && &data[..4] == b"\x7fELF" && data[4] == 2
}

/*
 * ELF 自身声明占到的最后一个字节。段表和程序头都读不出来的（被清零、被 strip），
 * 返回 None，让调用方退回到“只看候选偏移”的行为。
 */
pub fn elf_extent(head: &[u8]) -> Option<u64> {
    let section = section_table_end(head);
    let program = program_header_end(head);
    match (section, program) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/*
 * “ELF 之后还挂着一大块数据”时的兜底探测。
 *
 * 判定“这是不是 AppImage”必须和解包用同一套标准，否则漏判的代价远大于误判：真包会被
 * 当成普通 ELF 打包，产物里根本没有 AppDir，看起来建好了，到目标机上才失败。常见漏判
 * 来源是 ELF 元数据不可信（strip 掉段表、头部被打码）而镜像实际落在 phdr 末尾之后的
 * 对齐填充里。这里只在“文件明显比 ELF 自身范围大”时才多读一个窗口：普通可执行文件的
 * 长度就等于段表末尾，条件不成立，一次额外 I/O 都没有。
 */
pub fn probe_appended(path: &Path, head: &[u8], window: u64) -> io::Result<Option<Superblock>> {
    let length = std::fs::metadata(path)?.len();
    let Some(extent) = elf_extent(head) else {
        return Ok(None);
    };
    /* 没有明显多余的数据：不可能是一个带载荷的 AppImage。 */
    if extent + 4096 > length {
        return Ok(None);
    }
    let span = window.min(length - extent);
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(extent))?;
    let mut data = vec![0u8; span as usize];
    let mut read = 0usize;
    while read < data.len() {
        match file.read(&mut data[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    data.truncate(read);
    /*
     * 这里不能直接用 scan()：它按“窗口长度”校验 bytes_used，镜像声明的尺寸只要
     * 超出这个几 KB 的窗口就会被误判为不合法。所以只在窗口里找 magic，真正的
     * 自洽性校验交给 read_head，用文件总长度判定。
     */
    for position in magic_positions(&data, 0) {
        if let Some(superblock) = read_head(path, extent + position as u64, length) {
            return Ok(Some(superblock));
        }
    }
    Ok(None)
}

/// 探测文件指定偏移是否正好是一个合法 squashfs 超级块。
pub fn probe(path: &Path, offset: u64) -> io::Result<Option<Superblock>> {
    let length = std::fs::metadata(path)?.len();
    Ok(read_head(path, offset, length))
}

/*
 * 也试一下 program header 覆盖到的最后一个字节：静态链接、去段表或加了填充的运行时
 * 会走这条路。以及 appimagetool 在尾部写的 'AI\2A' + u64 trailer（type2 的标准写法）。
 */
fn program_header_end(data: &[u8]) -> Option<u64> {
    if !looks_like_elf64(data) {
        return None;
    }
    let phoff = u64_at(data, 32)?;
    let phentsize = u16_at(data, 54)? as u64;
    let phnum = u16_at(data, 56)? as u64;
    if phoff == 0 || phentsize < 56 || phnum == 0 {
        return None;
    }
    let mut end = 0u64;
    for index in 0..phnum {
        let offset = phoff.checked_add(index.checked_mul(phentsize)?)?;
        let p_offset = u64_at(data, offset as usize + 8)?;
        let p_filesz = u64_at(data, offset as usize + 32)?;
        end = end.max(p_offset.checked_add(p_filesz)?);
    }
    if end == 0 {
        None
    } else {
        Some(end)
    }
}

/*
 * 按 AppImage 的通用结构（运行时 ELF 之后紧接着就是 squashfs 镜像）算出候选偏移。
 * find_payload 和上层的“这是不是 AppImage”判定共用同一套候选，避免两处标准不一致：
 * 判定用的候选比解包少，就会把真包当成普通 ELF，包出来的东西少了整个 AppDir。
 */
pub fn candidate_offsets(head: &[u8]) -> Vec<u64> {
    let mut candidates: Vec<u64> = Vec::new();
    if let Some(end) = section_table_end(head) {
        candidates.push(end);
    }
    if let Some(end) = program_header_end(head) {
        candidates.push(end);
    }
    /* 某些构建工具会先把镜像按 4K/16K 对齐，所以把上面的候选再对齐试一次。 */
    let aligned = candidates
        .iter()
        .flat_map(|end| [end + (4096 - end % 4096), end + (16 * 1024 - end % (16 * 1024))])
        .collect::<Vec<_>>();
    candidates.extend(aligned);
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

/// 整个文件就是裸 squashfs 镜像（没有 ELF 外壳），某些工具会直接产出这种包。
pub fn is_bare_image(head: &[u8]) -> bool {
    head.len() >= SQ_MAGIC.len() && &head[..SQ_MAGIC.len()] == SQ_MAGIC
}

/* type2 trailer：'A' 'I' 0x02 'A' 后跟 u64 镜像偏移，写在文件末尾附近。 */
fn trailer_offset(data: &[u8]) -> Option<u64> {
    let marker = b"AI\x02A";
    let mut index = data.len();
    while index >= marker.len() {
        if &data[index - marker.len()..index] == marker {
            if let Some(offset) = u64_at(data, index - marker.len() + marker.len()) {
                if offset > 0 {
                    return Some(offset);
                }
            }
        }
        index -= 1;
    }
    None
}

/*
 * 定位 AppImage 载荷里的 squashfs 镜像。
 *
 * 顺序很重要：先按“运行时 ELF 之后紧接着就是镜像”这类有依据的候选点直读，命中就返回，
 * 这样对几百 MB 的包也是常数开销；实在猜不中才退化成全文扫描，保证面对没见过的打包
 * 方式也不会失败。任何候选都必须通过超级块校验，猜错最多是白读 96 字节。
 */
pub fn find_payload(path: &Path) -> io::Result<Option<Superblock>> {
    let length = std::fs::metadata(path)?.len();

    let mut head = vec![0u8; 8 * 1024];
    let mut file = File::open(path)?;
    let mut read = 0usize;
    while read < head.len() {
        match file.read(&mut head[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    head.truncate(read);

    /* 裸 squashfs（没有 ELF 外壳的 .fs/AppDir 镜像）。 */
    if let Some(superblock) = read_head(path, 0, length) {
        return Ok(Some(superblock));
    }
    let candidates = candidate_offsets(&head);
    for candidate in candidates {
        if candidate >= length {
            continue;
        }
        if let Some(superblock) = read_head(path, candidate, length) {
            return Ok(Some(superblock));
        }
    }

    /* 尾部 trailer 指向的偏移。 */
    let mut tail = vec![0u8; (8 * 1024).min(length as usize)];
    if !tail.is_empty() {
        file.seek(SeekFrom::End(-(tail.len() as i64)))?;
        let mut read = 0usize;
        while read < tail.len() {
            match file.read(&mut tail[read..]) {
                Ok(0) => break,
                Ok(count) => read += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        tail.truncate(read);
        if let Some(offset) = trailer_offset(&tail) {
            if let Some(superblock) = read_head(path, offset, length) {
                return Ok(Some(superblock));
            }
        }
    }

    Ok(select(scan_file(path)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic(block_log: u16, bytes_used: u64, inodes: u32) -> Vec<u8> {
        let mut data = vec![0u8; SUPERBLOCK_SIZE];
        data[..4].copy_from_slice(SQ_MAGIC);
        data[4..8].copy_from_slice(&inodes.to_le_bytes());
        data[12..16].copy_from_slice(&(1u32 << block_log).to_le_bytes());
        data[20..22].copy_from_slice(&1u16.to_le_bytes());
        data[22..24].copy_from_slice(&block_log.to_le_bytes());
        data[28..30].copy_from_slice(&4u16.to_le_bytes());
        data[40..48].copy_from_slice(&bytes_used.to_le_bytes());
        data
    }

    #[test]
    fn accepts_consistent_superblock() {
        let data = synthetic(17, 4096, 12);
        let superblock = parse(&data, 0, 8192).expect("valid");
        assert_eq!(superblock.block_size, 131072);
        assert_eq!(superblock.bytes_used, 4096);
        assert_eq!(superblock.end(), 4096);
    }

    #[test]
    fn rejects_block_size_mismatch() {
        let mut data = synthetic(17, 4096, 12);
        data[12..16].copy_from_slice(&1234u32.to_le_bytes());
        assert!(parse(&data, 0, 8192).is_none());
    }

    #[test]
    fn detects_payload_in_alignment_gap() {
        let path = std::env::temp_dir().join(format!("gb-gap-{}", std::process::id()));
        let mut runtime = std::fs::read("/bin/true").expect("need /bin/true");
        /* 抹掉段表：模拟被 strip 过、只剩程序头的 type1 运行时。 */
        runtime[40..48].copy_from_slice(&0u64.to_le_bytes());
        runtime[60..62].copy_from_slice(&0u16.to_le_bytes());
        /* 96 字节的合成超级块要配上声明尺寸的空白，否则“镜像超出文件末尾”，
        校验会正确地拒绝它——这里要测的是定位能力，不是尺寸合法性。 */
        let mut image = synthetic(17, 4096, 8);
        image.resize(4096, 0);
        /* 故意落在 phdr 末尾之后的对齐空洞里，候选偏移表命不中。 */
        let phdr_end = program_header_end(&runtime).expect("phdr end");
        let gap = (4096 - (phdr_end as usize % 4096)) + 64;
        let mut data = runtime.clone();
        data.resize(phdr_end as usize, 0);
        // 用 resize 而不是 repeat().take()：clippy 建议的 std::iter::repeat_n 要 Rust
        // 1.82，而内嵌运行时的构建容器是发行版自带的 1.75，写了就编不过。
        data.resize(data.len() + gap, 0);
        data.extend_from_slice(&image);
        std::fs::write(&path, &data).unwrap();
        let head = &data[..8192.min(data.len())];
        assert!(elf_extent(head).is_some(), "elf extent should still be derivable");
        let found = probe_appended(&path, head, 512 * 1024).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(found.is_some(), "payload in the alignment gap must still be located");
    }

    #[test]
    fn rejects_filesystem_running_past_end() {
        let data = synthetic(17, 10_000, 12);
        assert!(parse(&data, 0, 1_000).is_none());
        assert!(parse(&data, 0, 20_000).is_some());
    }

    #[test]
    fn rejects_bad_version() {
        let mut data = synthetic(17, 4096, 12);
        data[28..30].copy_from_slice(&3u16.to_le_bytes());
        assert!(parse(&data, 0, 8192).is_none());
    }

    #[test]
    fn ignores_magic_inside_other_bytes() {
        let mut data = vec![0u8; 20_000];
        data[100..104].copy_from_slice(b"hxyz");
        data[150..154].copy_from_slice(SQ_MAGIC);
        assert_eq!(magic_positions(&data, 0), vec![150]);
    }

    #[test]
    fn picks_image_reaching_furthest() {
        let mut data = vec![0u8; 40_000];
        let small = synthetic(17, 1_000, 5);
        let large = synthetic(17, 30_000, 9);
        data[..SUPERBLOCK_SIZE].copy_from_slice(&small);
        data[2_000..2_000 + SUPERBLOCK_SIZE].copy_from_slice(&large);
        let chosen = select(scan(&data)).expect("one");
        assert_eq!(chosen.offset, 2_000);
        assert_eq!(chosen.inodes, 9);
    }

    #[test]
    fn stream_scan_matches_memory_scan() {
        let path = std::env::temp_dir().join(format!("gb-squash-test-{}", std::process::id()));
        let mut data = vec![0u8; 9_000];
        let head = synthetic(12, 4_000, 7);
        data[4_096..4_096 + SUPERBLOCK_SIZE].copy_from_slice(&head);
        std::fs::write(&path, &data).expect("write");
        let streamed = scan_file(&path).expect("scan");
        let in_memory = scan(&data);
        let _ = std::fs::remove_file(&path);
        assert_eq!(streamed.len(), 1);
        assert_eq!(streamed[0].offset, 4_096);
        assert_eq!(in_memory[0].offset, streamed[0].offset);
        assert_eq!(in_memory[0].inodes, streamed[0].inodes);
    }

    /*
     * magic 正好跨在 4MB 分块边界上时，靠重叠区才能命中；这里直接把它放在边界，
     * 保证分块推进与 carry 逻辑被真正覆盖。
     */
    #[test]
    fn stream_scan_finds_magic_on_chunk_boundary() {
        const CHUNK: usize = 4 * 1024 * 1024;
        let path = std::env::temp_dir().join(format!("gb-squash-edge-{}", std::process::id()));
        let offset = CHUNK - 2;
        let mut data = vec![0u8; offset + SUPERBLOCK_SIZE + 4_096];
        let head = synthetic(12, 4_000, 11);
        data[offset..offset + SUPERBLOCK_SIZE].copy_from_slice(&head);
        std::fs::write(&path, &data).expect("write");
        let streamed = scan_file(&path).expect("scan");
        let _ = std::fs::remove_file(&path);
        assert_eq!(streamed.len(), 1, "boundary magic must be found");
        assert_eq!(streamed[0].offset, offset as u64);
    }
}
