//! The few ntdll functions Studio's helper DLLs import directly.

use super::{memory, to_wide};
use crate::{api, modules, object, teb, warn_once};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UnicodeString {
    pub bytes: u16,
    pub cap: u16,
    pub pad: u32,
    pub ptr: *mut u16,
}

/// Loader entries by module base.
static ENTRIES: Mutex<BTreeMap<usize, (usize, usize)>> = Mutex::new(BTreeMap::new());

/// Adds a module to the loader's lists in the PEB, in load order. Programs
/// walk these lists directly.
pub fn link(base: usize, entry: usize, size: usize, path: &str, name: &str) {
    let mut e = ENTRIES.lock().unwrap();
    let p = Box::leak(vec![0usize; 64].into_boxed_slice()).as_mut_ptr() as usize;
    let text = |s: &str| {
        let v = Box::leak(to_wide(s).into_boxed_slice());
        let n = (v.len() * 2 - 2) as u16;
        UnicodeString { bytes: n, cap: n + 2, pad: 0, ptr: v.as_mut_ptr() }
    };
    // SAFETY: a fresh 512 byte block with the documented layout, appended to
    // circular lists whose heads are in the PEB's loader data.
    unsafe {
        *((p + 0x30) as *mut usize) = base;
        *((p + 0x38) as *mut usize) = entry;
        *((p + 0x40) as *mut u32) = size as u32;
        *((p + 0x48) as *mut UnicodeString) = text(path);
        *((p + 0x58) as *mut UnicodeString) = text(name);
        *((p + 0x6c) as *mut u16) = 1;
        let ldr = *((teb::peb() + 0x18) as *const usize);
        for (link, head) in [(p, ldr + 0x10), (p + 0x10, ldr + 0x20), (p + 0x20, ldr + 0x30)] {
            let last = *((head + 8) as *const usize);
            *(link as *mut usize) = head;
            *((link + 8) as *mut usize) = last;
            *(last as *mut usize) = link;
            *((head + 8) as *mut usize) = link;
        }
    }
    e.insert(base, (size, p));
}

const NOT_FOUND: u32 = 0xc000_0135;

pub fn status_to_error(s: u32) -> u32 {
    match s {
        0 => 0,
        0x103 => 997,
        0xc000_0005 => 998,
        0xc000_0008 => 6,
        0xc000_000d => 87,
        0xc000_0011 => 38,
        0xc000_0022 => 5,
        0xc000_0034 => 2,
        0xc000_0035 => 183,
        0xc000_003a => 3,
        0xc000_0120 => 995,
        0xc000_014b => 109,
        0xc000_0185 => 1117,
        0xc000_0225 => 1168,
        0x8000_0005 => 234,
        0xc000_00b5 => 121,
        0xc000_020c => 1229,
        0xc000_020d => 64,
        0xc000_0236 => 1225,
        0xc000_023c => 1231,
        0xc000_023d => 1232,
        0xc000_0241 => 1236,
        _ => 317,
    }
}

api! { exports "ntdll.dll";
    [full] fn RtlGetCurrentPeb() -> usize { teb::peb() }
    [full] fn RtlGetProcessHeaps(n: u32, out: *mut usize) -> u32 { if n > 0 { *out = super::heap::PROCESS_HEAP } 1 }
    [full] fn RtlQueryEnvironmentVariable(env: usize, name: *const u16, len: usize, out: *mut u16, cap: usize, need: *mut usize) -> u32 {
        if env != 0 { warn_once!("RtlQueryEnvironmentVariable with its own environment block is not supported"); return 0xc000_00bb }
        let n = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
        let Some(v) = super::system::env(&n) else { return 0xc000_0100 };
        let v = to_wide(&v);
        if v.len() > cap { *need = v.len(); return 0xc000_0023 }
        std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
        *need = v.len() - 1;
        0
    }
    [full] fn LdrGetDllHandle(_path: usize, _flags: usize, name: *const UnicodeString, out: *mut usize) -> u32 {
        let n = String::from_utf16_lossy(std::slice::from_raw_parts((*name).ptr, (*name).bytes as usize / 2));
        match modules::find(&n).map(|m| m.base).or_else(|| modules::builtin_handle(&n)) { Some(h) => { *out = h; 0 } None => NOT_FOUND }
    }
    [full] fn LdrFindEntryForAddress(a: usize, out: *mut usize) -> u32 {
        match ENTRIES.lock().unwrap().range(..=a).next_back() {
            Some((base, (size, e))) if a < base + size => { *out = *e; 0 }
            _ => NOT_FOUND,
        }
    }
    [full] fn NtProtectVirtualMemory(p: usize, base: *mut usize, size: *mut usize, prot: u32, old: *mut u32) -> u32 {
        if p != object::CURRENT_PROCESS { return 0xc000_0022 }
        let (from, to) = (*base & !4095, (*base + *size + 4095) & !4095);
        if memory::VirtualProtect(from, to - from, prot, old) == 0 { return 0xc000_0045 }
        (*base, *size) = (from, to - from);
        0
    }
    [full] fn RtlNtStatusToDosError(s: u32) -> u32 { status_to_error(s) }
    [full] fn RtlGetVersion(p: *mut u32) -> u32 { super::system::GetVersionExW(p); 0 }
}
