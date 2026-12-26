//! PE32+ parsing. Works on byte slices with every access bounds checked: a
//! damaged file must produce an error, not a fault.
//!
//! Headers are read from the file. Directories are read from the mapped
//! image, where an RVA is simply an offset into the slice.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn err<T>(m: impl Into<String>) -> Result<T> {
    Err(Error(m.into()))
}

pub fn bytes(d: &[u8], at: usize, n: usize) -> Result<&[u8]> {
    at.checked_add(n)
        .and_then(|e| d.get(at..e))
        .ok_or_else(|| Error(format!("read of {n} bytes at {at:#x} is outside the image")))
}
pub fn u16_at(d: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(d, at, 2)?.try_into().unwrap()))
}
pub fn u32_at(d: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(d, at, 4)?.try_into().unwrap()))
}
pub fn u64_at(d: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(d, at, 8)?.try_into().unwrap()))
}
pub fn cstr_at(d: &[u8], at: usize) -> Result<String> {
    let tail = d
        .get(at..)
        .ok_or_else(|| Error(format!("string at {at:#x} is outside the image")))?;
    let tail = &tail[..tail.len().min(4096)];
    match tail.iter().position(|b| *b == 0) {
        Some(n) => Ok(String::from_utf8_lossy(&tail[..n]).into_owned()),
        None => err(format!("string at {at:#x} has no end")),
    }
}

#[derive(Debug, Clone)]
pub struct Section {
    pub name: String,
    pub rva: usize,
    pub vsize: usize,
    pub raw: usize,
    pub raw_size: usize,
    pub flags: u32,
}

impl Section {
    pub fn executable(&self) -> bool {
        self.flags & 0x2000_0000 != 0
    }
    pub fn writable(&self) -> bool {
        self.flags & 0x8000_0000 != 0
    }
}

pub const DIR_EXPORT: usize = 0;
pub const DIR_IMPORT: usize = 1;
pub const DIR_RESOURCE: usize = 2;
pub const DIR_EXCEPTION: usize = 3;
pub const DIR_RELOC: usize = 5;
pub const DIR_TLS: usize = 9;
pub const DIR_DELAY: usize = 13;

#[derive(Debug, Clone)]
pub struct Headers {
    pub entry: usize,
    pub preferred_base: u64,
    pub size: usize,
    pub headers_size: usize,
    pub stack_reserve: usize,
    pub is_dll: bool,
    pub sections: Vec<Section>,
    pub dirs: [(usize, usize); 16],
}

/// Reads and validates the headers of a PE32+ x86-64 file.
pub fn headers(f: &[u8]) -> Result<Headers> {
    if bytes(f, 0, 2)? != b"MZ" {
        return err("not a PE file (no MZ signature)");
    }
    let nt = u32_at(f, 0x3c)? as usize;
    if bytes(f, nt, 4)? != b"PE\0\0" {
        return err("not a PE file (no PE signature)");
    }
    let machine = u16_at(f, nt + 4)?;
    if machine != 0x8664 {
        return err(format!("machine {machine:#x} is not x86-64"));
    }
    let nsec = u16_at(f, nt + 6)? as usize;
    let optsize = u16_at(f, nt + 20)? as usize;
    let characteristics = u16_at(f, nt + 22)?;
    let op = nt + 24;
    if u16_at(f, op)? != 0x20b {
        return err("optional header is not PE32+");
    }
    let section_align = u32_at(f, op + 32)? as usize;
    if section_align < 4096 || !section_align.is_power_of_two() {
        return err(format!("section alignment {section_align:#x} is not supported"));
    }
    let size = u32_at(f, op + 56)? as usize;
    if size == 0 || size > 0x7fff_0000 {
        return err(format!("image size {size:#x} is not plausible"));
    }
    let headers_size = u32_at(f, op + 60)? as usize;
    if headers_size > size || headers_size > f.len() {
        return err("header size is larger than the image");
    }
    let ndirs = (u32_at(f, op + 108)? as usize).min(16);
    let mut dirs = [(0, 0); 16];
    for (i, d) in dirs.iter_mut().enumerate().take(ndirs) {
        *d = (
            u32_at(f, op + 112 + 8 * i)? as usize,
            u32_at(f, op + 116 + 8 * i)? as usize,
        );
    }
    let mut sections = Vec::with_capacity(nsec);
    for i in 0..nsec {
        let s = op + optsize + 40 * i;
        let name = bytes(f, s, 8)?;
        let sec = Section {
            name: String::from_utf8_lossy(name).trim_end_matches('\0').to_string(),
            vsize: u32_at(f, s + 8)? as usize,
            rva: u32_at(f, s + 12)? as usize,
            raw_size: u32_at(f, s + 16)? as usize,
            raw: u32_at(f, s + 20)? as usize,
            flags: u32_at(f, s + 36)?,
        };
        let extent = sec.vsize.max(1);
        if sec.rva % 4096 != 0 || sec.rva < headers_size || sec.rva + extent > size {
            return err(format!("section {} lies outside the image", sec.name));
        }
        if sec.raw_size != 0 && sec.raw + sec.raw_size.min(extent) > f.len() {
            return err(format!("section {} is cut off in the file", sec.name));
        }
        sections.push(sec);
    }
    let entry = u32_at(f, op + 16)? as usize;
    if entry >= size {
        return err("entry point lies outside the image");
    }
    Ok(Headers {
        entry,
        preferred_base: u64_at(f, op + 24)?,
        size,
        headers_size,
        stack_reserve: u64_at(f, op + 72)? as usize,
        is_dll: characteristics & 0x2000 != 0,
        sections,
        dirs,
    })
}

/// The section table of an image that is already mapped.
pub fn headers_mapped(img: &[u8]) -> Result<Vec<Section>> {
    let nt = u32_at(img, 0x3c)? as usize;
    let first = nt + 24 + u16_at(img, nt + 20)? as usize;
    (0..u16_at(img, nt + 6)? as usize)
        .map(|i| {
            let s = first + 40 * i;
            Ok(Section {
                name: String::new(),
                vsize: u32_at(img, s + 8)? as usize,
                rva: u32_at(img, s + 12)? as usize,
                raw_size: 0,
                raw: 0,
                flags: u32_at(img, s + 36)?,
            })
        })
        .collect()
}

/// Offsets of every 64-bit field that has to move with the image.
pub fn relocations(img: &[u8], dir: (usize, usize)) -> Result<Vec<usize>> {
    let (mut at, len) = dir;
    let mut out = Vec::new();
    if len == 0 {
        return Ok(out);
    }
    let end = at + len;
    while at + 8 <= end {
        let page = u32_at(img, at)? as usize;
        let size = u32_at(img, at + 4)? as usize;
        if size < 8 || at + size > end {
            return err(format!("relocation block at {at:#x} has size {size:#x}"));
        }
        for o in (8..size - 1).step_by(2) {
            let e = u16_at(img, at + o)? as usize;
            match e >> 12 {
                0 => {}
                10 => {
                    let t = page + (e & 0xfff);
                    bytes(img, t, 8)?;
                    out.push(t);
                }
                k => return err(format!("relocation type {k} is not supported")),
            }
        }
        at += size;
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Symbol {
    Name(String),
    Ordinal(u16),
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Symbol::Name(n) => f.write_str(n),
            Symbol::Ordinal(o) => write!(f, "#{o}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Import {
    pub dll: String,
    pub symbol: Symbol,
    /// Offset of the address table entry to fill in.
    pub slot: usize,
}

fn thunks(img: &[u8], dll: &str, names: usize, slots: usize, out: &mut Vec<Import>) -> Result<()> {
    for i in 0.. {
        let v = u64_at(img, names + 8 * i)?;
        if v == 0 {
            break;
        }
        let symbol = if v >> 63 != 0 {
            Symbol::Ordinal(v as u16)
        } else {
            Symbol::Name(cstr_at(img, (v & 0x7fff_ffff) as usize + 2)?)
        };
        out.push(Import { dll: dll.to_string(), symbol, slot: slots + 8 * i });
    }
    Ok(())
}

pub fn imports(img: &[u8], dir: (usize, usize)) -> Result<Vec<Import>> {
    let mut out = Vec::new();
    if dir.1 == 0 {
        return Ok(out);
    }
    for i in 0.. {
        let d = dir.0 + 20 * i;
        let name = u32_at(img, d + 12)? as usize;
        if name == 0 {
            break;
        }
        let dll = cstr_at(img, name)?.to_ascii_lowercase();
        let slots = u32_at(img, d + 16)? as usize;
        let names = match u32_at(img, d)? as usize {
            0 => slots,
            n => n,
        };
        thunks(img, &dll, names, slots, &mut out)?;
    }
    Ok(out)
}

/// Delay-loaded imports. The image binds these itself through its own helper,
/// which calls LoadLibrary and GetProcAddress, so they are only listed here
/// for diagnostics.
pub fn delay_imports(img: &[u8], dir: (usize, usize)) -> Result<Vec<Import>> {
    let mut out = Vec::new();
    if dir.1 == 0 {
        return Ok(out);
    }
    for i in 0.. {
        let d = dir.0 + 32 * i;
        let name = u32_at(img, d + 4)? as usize;
        if name == 0 {
            break;
        }
        if u32_at(img, d)? & 1 == 0 {
            return err("delay import table uses absolute addresses");
        }
        let dll = cstr_at(img, name)?.to_ascii_lowercase();
        let slots = u32_at(img, d + 12)? as usize;
        let names = u32_at(img, d + 16)? as usize;
        thunks(img, &dll, names, slots, &mut out)?;
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Rva(usize),
    Forward(String),
}

#[derive(Debug, Default, Clone)]
pub struct Exports {
    pub names: std::collections::HashMap<String, u32>,
    pub base: u32,
    pub table: Vec<Option<Target>>,
}

impl Exports {
    pub fn get(&self, s: &Symbol) -> Option<&Target> {
        let i = match s {
            Symbol::Name(n) => *self.names.get(n)?,
            Symbol::Ordinal(o) => (*o as u32).checked_sub(self.base)?,
        };
        self.table.get(i as usize)?.as_ref()
    }
}

pub fn exports(img: &[u8], dir: (usize, usize)) -> Result<Exports> {
    let mut e = Exports::default();
    let (at, len) = dir;
    if len == 0 {
        return Ok(e);
    }
    e.base = u32_at(img, at + 16)?;
    let nfun = u32_at(img, at + 20)? as usize;
    let nname = u32_at(img, at + 24)? as usize;
    let funs = u32_at(img, at + 28)? as usize;
    let names = u32_at(img, at + 32)? as usize;
    let ords = u32_at(img, at + 36)? as usize;
    bytes(img, funs, nfun.saturating_mul(4))?;
    for i in 0..nfun {
        let r = u32_at(img, funs + 4 * i)? as usize;
        e.table.push(if r == 0 {
            None
        } else if r >= at && r < at + len {
            Some(Target::Forward(cstr_at(img, r)?))
        } else {
            Some(Target::Rva(r))
        });
    }
    for i in 0..nname {
        let n = cstr_at(img, u32_at(img, names + 4 * i)? as usize)?;
        e.names.insert(n, u16_at(img, ords + 2 * i)? as u32);
    }
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_pe_and_truncated_files() {
        assert!(headers(b"").is_err());
        assert!(headers(b"\x7fELF").is_err());
        let mut f = vec![0u8; 0x200];
        f[..2].copy_from_slice(b"MZ");
        f[0x3c..0x40].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        assert!(headers(&f).is_err());
    }

    #[test]
    fn relocation_blocks_are_validated() {
        let mut img = vec![0u8; 0x2000];
        img[0..4].copy_from_slice(&0x1000u32.to_le_bytes());
        img[4..8].copy_from_slice(&12u32.to_le_bytes());
        img[8..10].copy_from_slice(&0xa010u16.to_le_bytes());
        assert_eq!(relocations(&img, (0, 12)).unwrap(), vec![0x1010]);
        img[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert!(relocations(&img, (0, 12)).is_err());
        img[4..8].copy_from_slice(&12u32.to_le_bytes());
        img[0..4].copy_from_slice(&0x0fff_f000u32.to_le_bytes());
        assert!(relocations(&img, (0, 12)).is_err());
    }

    #[test]
    fn unterminated_strings_are_errors() {
        assert!(cstr_at(b"abc", 0).is_err());
        assert_eq!(cstr_at(b"abc\0", 1).unwrap(), "bc");
    }
}
