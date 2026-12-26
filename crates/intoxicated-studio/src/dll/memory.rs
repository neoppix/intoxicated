//! VirtualAlloc and friends on mmap.

use super::{errno, fail};
use crate::{api, modules, object, teb};
use std::collections::BTreeMap;
use std::sync::Mutex;

const PAGE: usize = 4096;
const COMMIT: u32 = 0x1000;
const RESERVE: u32 = 0x2000;
const DECOMMIT: u32 = 0x4000;
const RELEASE: u32 = 0x8000;
const RESET: u32 = 0x8_0000;
const RESET_UNDO: u32 = 0x100_0000;

struct Region {
    size: usize,
    initial: u32,
    /// Windows protection per page, 0 where only reserved.
    pages: Vec<u16>,
    /// Views of files are released with UnmapViewOfFile.
    view: bool,
}

static REGIONS: Mutex<BTreeMap<usize, Region>> = Mutex::new(BTreeMap::new());

pub fn native_protection(p: u32) -> Option<i32> {
    if p & 0x100 != 0 {
        return Some(libc::PROT_NONE);
    }
    Some(match p & 0xff {
        0x01 => libc::PROT_NONE,
        0x02 => libc::PROT_READ,
        0x04 | 0x08 => libc::PROT_READ | libc::PROT_WRITE,
        0x10 | 0x20 => libc::PROT_READ | libc::PROT_EXEC,
        0x40 | 0x80 => libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
        _ => return None,
    })
}

fn up(n: usize) -> usize {
    (n + PAGE - 1) & !(PAGE - 1)
}

/// Registers a mapping made elsewhere, for VirtualQuery.
pub fn register_view(base: usize, size: usize, protection: u32) {
    let size = up(size);
    let r = Region { size, initial: protection, pages: vec![protection as u16; size / PAGE], view: true };
    REGIONS.lock().unwrap().insert(base, r);
}

pub fn unregister_view(base: usize) -> Option<usize> {
    let mut r = REGIONS.lock().unwrap();
    r.get(&base).filter(|r| r.view)?;
    r.remove(&base).map(|r| r.size)
}

unsafe fn allocate(addr: usize, size: usize, kind: u32, prot: u32, align: usize) -> Result<usize, u32> {
    let Some(native) = native_protection(prot) else { return Err(87) };
    if size == 0 || size > 1 << 46 {
        return Err(87);
    }
    let mut regions = REGIONS.lock().unwrap();
    if kind & (RESET | RESET_UNDO) != 0 {
        if kind & RESET != 0 {
            libc::madvise((addr & !(PAGE - 1)) as *mut _, up(size), libc::MADV_FREE);
        }
        return Ok(addr);
    }
    let inside = regions.range(..=addr).next_back().filter(|(b, r)| addr != 0 && addr < **b + r.size).map(|(b, _)| *b);
    let base = match inside {
        Some(b) if kind & RESERVE == 0 => b,
        Some(_) => return Err(487),
        None if kind & RESERVE == 0 && addr != 0 => return Err(487),
        None => {
            let shift = align.max(0x1_0000).trailing_zeros() as i32;
            let start = addr & !0xffff;
            let n = up(size + (addr - start));
            let mut flags = libc::MAP_PRIVATE | libc::MAP_ANON | shift << 24;
            if addr != 0 {
                flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED | libc::MAP_EXCL;
            }
            let p = libc::mmap(start as *mut _, n, libc::PROT_NONE, flags, -1, 0);
            if p == libc::MAP_FAILED {
                return Err(if addr != 0 { 487 } else { 8 });
            }
            regions.insert(p as usize, Region { size: n, initial: prot, pages: vec![0; n / PAGE], view: false });
            p as usize
        }
    };
    let r = regions.get_mut(&base).unwrap();
    if kind & COMMIT != 0 {
        let from = if addr == 0 { base } else { addr & !(PAGE - 1) };
        let to = up(if addr == 0 { base + size } else { addr + size });
        if to > base + r.size {
            return Err(487);
        }
        if libc::mprotect(from as *mut _, to - from, native) != 0 {
            return Err(errno());
        }
        r.pages[(from - base) / PAGE..(to - base) / PAGE].fill(prot as u16);
        return Ok(from);
    }
    Ok(if addr == 0 { base } else { addr & !0xffff })
}

unsafe fn release(addr: usize, size: usize, kind: u32) -> i32 {
    let mut regions = REGIONS.lock().unwrap();
    if kind & RELEASE != 0 {
        if size != 0 {
            return fail(87);
        }
        return match regions.get(&addr) {
            Some(r) if !r.view => {
                libc::munmap(addr as *mut _, r.size);
                regions.remove(&addr);
                1
            }
            _ => fail(487),
        };
    }
    if kind & DECOMMIT == 0 {
        return fail(87);
    }
    let Some((base, r)) = regions.range_mut(..=addr).next_back().filter(|(b, r)| addr < **b + r.size) else { return fail(487) };
    let (from, to) = if size == 0 { (*base, *base + r.size) } else { (addr & !(PAGE - 1), up(addr + size)) };
    if to > *base + r.size {
        return fail(487);
    }
    let p = libc::mmap(from as *mut _, to - from, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED, -1, 0);
    if p == libc::MAP_FAILED {
        return fail(errno());
    }
    r.pages[(from - base) / PAGE..(to - base) / PAGE].fill(0);
    1
}

#[repr(C)]
#[derive(Default)]
pub struct Info {
    base: usize,
    allocation_base: usize,
    allocation_protect: u32,
    partition: u32,
    size: usize,
    state: u32,
    protect: u32,
    kind: u32,
    pad: u32,
}

/// Protection changes made to module pages, which are not in REGIONS.
static IMAGE_PAGES: Mutex<BTreeMap<usize, u32>> = Mutex::new(BTreeMap::new());

fn image_protection(m: &modules::Module, page: usize) -> u32 {
    if let Some(p) = IMAGE_PAGES.lock().unwrap().get(&page) {
        return *p;
    }
    let img = m.image();
    let rva = page - m.base;
    match crate::pe::headers_mapped(img).ok().and_then(|s| s.into_iter().find(|s| rva >= s.rva && rva < up(s.rva + s.vsize.max(1)))) {
        Some(s) => match (s.executable(), s.writable()) {
            (true, true) => 0x40,
            (true, false) => 0x20,
            (false, true) => 0x04,
            (false, false) => 0x02,
        },
        None => 0x02,
    }
}

fn query(a: usize) -> Option<Info> {
    let page = a & !(PAGE - 1);
    if let Some(m) = modules::find_by_address(a) {
        let protect = image_protection(m, page);
        let mut n = PAGE;
        while page + n < m.base + m.size && image_protection(m, page + n) == protect && n < 256 << 20 {
            n += PAGE;
            if n > 64 * PAGE && !IMAGE_PAGES.lock().unwrap().is_empty() {
                break;
            }
        }
        return Some(Info { base: page, allocation_base: m.base, allocation_protect: 0x80, size: n, state: COMMIT, protect, kind: 0x100_0000, ..Info::default() });
    }
    let regions = REGIONS.lock().unwrap();
    if let Some((b, r)) = regions.range(..=a).next_back().filter(|(b, r)| a < **b + r.size) {
        let i = (page - b) / PAGE;
        let n = r.pages[i..].iter().take_while(|p| **p == r.pages[i]).count();
        let p = r.pages[i] as u32;
        return Some(Info {
            base: page,
            allocation_base: *b,
            allocation_protect: r.initial,
            size: n * PAGE,
            state: if p == 0 { RESERVE } else { COMMIT },
            protect: p,
            kind: if r.view { 0x4_0000 } else { 0x2_0000 },
            ..Info::default()
        });
    }
    let (lo, hi) = teb::stack();
    if (lo as usize..hi as usize).contains(&a) {
        return Some(Info {
            base: page, allocation_base: lo as usize, allocation_protect: 4, size: hi as usize - page, state: COMMIT, protect: 4, kind: 0x2_0000, ..Info::default()
        });
    }
    if a >= 1 << 47 {
        return None;
    }
    // Memory of our own process that Windows code did not allocate: ask the
    // kernel whether it is there, and report one page.
    let there = crate::diag::peek(page, 1).is_some();
    Some(Info {
        base: page, allocation_base: if there { page } else { 0 }, size: PAGE,
        state: if there { COMMIT } else { 0x1_0000 }, protect: if there { 4 } else { 1 }, kind: if there { 0x2_0000 } else { 0 }, ..Info::default()
    })
}

unsafe fn protect(addr: usize, size: usize, prot: u32, old: *mut u32) -> i32 {
    let Some(native) = native_protection(prot) else { return fail(87) };
    if old.is_null() || size == 0 {
        return fail(998);
    }
    let (from, to) = (addr & !(PAGE - 1), up(addr + size));
    let before = match query(from) {
        Some(i) if i.state == COMMIT => i.protect,
        _ => return fail(487),
    };
    if libc::mprotect(from as *mut _, to - from, native) != 0 {
        return fail(errno());
    }
    if modules::find_by_address(from).is_some() {
        let mut p = IMAGE_PAGES.lock().unwrap();
        for a in (from..to).step_by(PAGE) {
            p.insert(a, prot);
        }
    } else {
        let mut regions = REGIONS.lock().unwrap();
        if let Some((b, r)) = regions.range_mut(..=from).next_back().filter(|(b, r)| to <= **b + r.size) {
            r.pages[(from - b) / PAGE..(to - b) / PAGE].fill(prot as u16);
        }
    }
    *old = before;
    1
}

#[repr(C)]
struct Range {
    addr: usize,
    size: usize,
}

api! { exports "kernel32.dll";
    [full] fn VirtualAlloc(addr: usize, size: usize, kind: u32, prot: u32) -> usize {
        match allocate(addr, size, kind, prot, 0) { Ok(p) => p, Err(e) => fail(e) as usize }
    }
    [full] fn VirtualFree(addr: usize, size: usize, kind: u32) -> i32 { release(addr, size, kind) }
    [full] fn VirtualProtect(addr: usize, size: usize, prot: u32, old: *mut u32) -> i32 { protect(addr, size, prot, old) }
    [full] fn VirtualQuery(addr: usize, out: *mut Info, n: usize) -> usize {
        match query(addr) { Some(i) if n >= 48 => { *out = i; 48 } _ => fail(87) as usize }
    }
    [full] fn VirtualLock(addr: usize, size: usize) -> i32 { if libc::mlock(addr as *const _, size) == 0 { 1 } else { fail(1453) } }
    [full] fn VirtualUnlock(addr: usize, size: usize) -> i32 { if libc::munlock(addr as *const _, size) == 0 { 1 } else { fail(158) } }
    [optional "a hint"] fn PrefetchVirtualMemory(p: usize, n: usize, r: *const Range, _f: u32) -> i32 {
        if p == object::CURRENT_PROCESS {
            for r in std::slice::from_raw_parts(r, n) { libc::madvise((r.addr & !4095) as *mut _, r.size, libc::MADV_WILLNEED); }
        }
        1
    }
    [optional "x86 keeps instruction and data caches coherent"] fn FlushInstructionCache(_p: usize, _a: usize, _n: usize) -> i32 { 1 }
}
