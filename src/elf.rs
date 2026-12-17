use std::fs;
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const EM_X86_64: u16 = 62;
pub const EM_AARCH64: u16 = 183;

pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;

const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_LOAD: u32 = 1;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_STRSZ: u64 = 10;
const DT_SONAME: u64 = 14;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;

#[derive(Debug, Clone, Default)]
pub struct ElfInfo {
    pub machine: u16,
    pub elf_type: u16,
    pub interpreter: Option<String>,
    pub soname: Option<String>,
    pub needed: Vec<String>,
    pub runpath: Vec<String>,
    pub rpath: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct Load {
    offset: u64,
    vaddr: u64,
    filesz: u64,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_u16(data: &[u8], offset: usize) -> io::Result<u16> {
    let end = offset.checked_add(2).ok_or_else(|| invalid("offset overflow"))?;
    let bytes: [u8; 2] = data.get(offset..end).ok_or_else(|| invalid("truncated ELF"))?.try_into().unwrap();
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(data: &[u8], offset: usize) -> io::Result<u32> {
    let end = offset.checked_add(4).ok_or_else(|| invalid("offset overflow"))?;
    let bytes: [u8; 4] = data.get(offset..end).ok_or_else(|| invalid("truncated ELF"))?.try_into().unwrap();
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(data: &[u8], offset: usize) -> io::Result<u64> {
    let end = offset.checked_add(8).ok_or_else(|| invalid("offset overflow"))?;
    let bytes: [u8; 8] = data.get(offset..end).ok_or_else(|| invalid("truncated ELF"))?.try_into().unwrap();
    Ok(u64::from_le_bytes(bytes))
}

fn c_string(data: &[u8], start: usize, end: usize) -> io::Result<String> {
    if start >= end || end > data.len() {
        return Err(invalid("ELF string out of range"));
    }
    let mut index = start;
    while index < end && data[index] != 0 {
        index += 1;
    }
    String::from_utf8(data[start..index].to_vec()).map_err(|_| invalid("invalid UTF-8 in ELF string"))
}

fn vaddr_to_offset(loads: &[Load], vaddr: u64) -> io::Result<usize> {
    for load in loads {
        if vaddr >= load.vaddr && vaddr < load.vaddr.saturating_add(load.filesz) {
            return usize::try_from(load.offset + (vaddr - load.vaddr)).map_err(|_| invalid("ELF address overflow"));
        }
    }
    Err(invalid("virtual address is not mapped in the ELF file"))
}

pub fn parse(data: &[u8]) -> io::Result<ElfInfo> {
    if data.len() < 64 {
        return Err(invalid("not an ELF file"));
    }
    if &data[0..4] != b"\x7fELF" {
        return Err(invalid("not an ELF file"));
    }
    if data[4] != 2 {
        return Err(invalid("only 64-bit ELF is supported"));
    }
    if data[5] != 1 {
        return Err(invalid("only little-endian ELF is supported"));
    }

    let elf_type = read_u16(data, 16)?;
    let machine = read_u16(data, 18)?;
    let phoff = read_u64(data, 32)?;
    let phentsize = read_u16(data, 54)?;
    let phnum = read_u16(data, 56)?;
    if phentsize != 56 {
        return Err(invalid("unexpected ELF program header size"));
    }
    let ph_end = phoff.checked_add(u64::from(phnum) * 56).ok_or_else(|| invalid("program header offset overflow"))?;
    if ph_end > data.len() as u64 {
        return Err(invalid("truncated program headers"));
    }

    let mut loads = Vec::new();
    let mut interpreter = None;
    let mut dynamic = None;

    for index in 0..phnum {
        let offset = phoff as usize + index as usize * 56;
        let p_type = read_u32(data, offset)?;
        let p_offset = read_u64(data, offset + 8)?;
        let p_vaddr = read_u64(data, offset + 16)?;
        let p_filesz = read_u64(data, offset + 32)?;
        match p_type {
            PT_LOAD => loads.push(Load { offset: p_offset, vaddr: p_vaddr, filesz: p_filesz }),
            PT_INTERP => {
                let start = p_offset as usize;
                let end = (p_offset + p_filesz) as usize;
                interpreter = Some(c_string(data, start, end)?);
            }
            PT_DYNAMIC => dynamic = Some((p_offset, p_filesz)),
            _ => {}
        }
    }

    let mut info = ElfInfo { machine, elf_type, interpreter, ..Default::default() };

    if let Some((dyn_offset, dyn_size)) = dynamic {
        let dyn_end = dyn_offset.checked_add(dyn_size).ok_or_else(|| invalid("dynamic section offset overflow"))?;
        if dyn_end > data.len() as u64 {
            return Err(invalid("truncated dynamic section"));
        }

        let mut strtab_vaddr = None;
        let mut strtab_size = None;
        let mut references = Vec::new();
        let entry_count = (dyn_size / 16) as usize;
        for index in 0..entry_count {
            let offset = dyn_offset as usize + index * 16;
            let tag = read_u64(data, offset)?;
            let value = read_u64(data, offset + 8)?;
            match tag {
                DT_NULL => break,
                DT_STRTAB => strtab_vaddr = Some(value),
                DT_STRSZ => strtab_size = Some(value),
                DT_NEEDED | DT_SONAME | DT_RPATH | DT_RUNPATH => references.push((tag, value)),
                _ => {}
            }
        }

        let strtab_vaddr = strtab_vaddr.ok_or_else(|| invalid("missing dynamic string table"))?;
        let strtab_size = strtab_size.ok_or_else(|| invalid("missing dynamic string table size"))?;
        let strtab_offset = vaddr_to_offset(&loads, strtab_vaddr)?;
        let strtab_end =
            strtab_offset.checked_add(strtab_size as usize).ok_or_else(|| invalid("dynamic string table overflow"))?;

        for (tag, value) in references {
            let string_vaddr =
                strtab_vaddr.checked_add(value).ok_or_else(|| invalid("dynamic string offset overflow"))?;
            let string_offset = vaddr_to_offset(&loads, string_vaddr)?;
            let name = c_string(data, string_offset, strtab_end)?;
            match tag {
                DT_NEEDED => info.needed.push(name),
                DT_SONAME => info.soname = Some(name),
                DT_RPATH => info.rpath.push(name),
                DT_RUNPATH => info.runpath.push(name),
                _ => {}
            }
        }
    }

    Ok(info)
}

pub fn machine(data: &[u8]) -> io::Result<u16> {
    if data.len() < 20 {
        return Err(invalid("not an ELF file"));
    }
    if &data[0..4] != b"\x7fELF" {
        return Err(invalid("not an ELF file"));
    }
    read_u16(data, 18)
}

pub fn patch_interpreter(path: &Path, interpreter: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let length = file.metadata()?.len();
    let mut header = [0u8; 64];
    file.read_exact(&mut header)?;
    if &header[0..4] != b"\x7fELF" {
        return Err(invalid("not an ELF file"));
    }
    if header[4] != 2 || header[5] != 1 {
        return Err(invalid("only 64-bit little-endian ELF is supported"));
    }
    let phoff = read_u64(&header, 32)?;
    let phentsize = read_u16(&header, 54)?;
    let phnum = read_u16(&header, 56)?;
    if phentsize != 56 {
        return Err(invalid("unexpected ELF program header size"));
    }
    for index in 0..phnum {
        let mut program_header = [0u8; 56];
        file.seek(SeekFrom::Start(phoff + u64::from(index) * 56))?;
        file.read_exact(&mut program_header)?;
        if read_u32(&program_header, 0)? != PT_INTERP {
            continue;
        }
        let offset = read_u64(&program_header, 8)?;
        let size = read_u64(&program_header, 32)?;
        if interpreter.len() as u64 + 1 > size || offset.checked_add(size).is_none() || offset + size > length {
            return Err(invalid("new interpreter path does not fit in ELF"));
        }
        let section = vec![0u8; size as usize];
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&section)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(interpreter)?;
        file.write_all(&[0])?;
        file.sync_all()?;
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "ELF has no PT_INTERP segment"))
}
