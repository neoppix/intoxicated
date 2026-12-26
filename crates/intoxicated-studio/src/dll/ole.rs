//! COM basics. There is no class registry: programs are told that a class is
//! not registered, which is a documented answer, and the class is reported.

use super::{heap, to_wide, wide};
use crate::api;
use std::cell::Cell;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Guid {
    pub a: u32,
    pub b: u16,
    pub c: u16,
    pub d: [u8; 8],
}

impl std::fmt::Display for Guid {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let d = &self.d;
        write!(f, "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-", self.a, self.b, self.c, d[0], d[1])?;
        d[2..].iter().try_for_each(|b| write!(f, "{b:02X}"))?;
        write!(f, "}}")
    }
}

pub fn parse_guid(s: &str) -> Option<Guid> {
    let s = s.strip_prefix('{')?.strip_suffix('}')?;
    let p: Vec<&str> = s.split('-').collect();
    if !s.is_ascii() || p.iter().map(|p| p.len()).ne([8, 4, 4, 4, 12]) {
        return None;
    }
    let tail = format!("{}{}", p[3], p[4]);
    let mut d = [0; 8];
    for (i, b) in d.iter_mut().enumerate() {
        *b = u8::from_str_radix(&tail[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(Guid { a: u32::from_str_radix(p[0], 16).ok()?, b: u16::from_str_radix(p[1], 16).ok()?, c: u16::from_str_radix(p[2], 16).ok()?, d })
}

thread_local! {
    /// How often COM was initialised on this thread, and its apartment model.
    static COM: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
}

fn enter(model: u32) -> u32 {
    let (n, m) = COM.get();
    if n > 0 && m != model {
        return 0x8001_0106;
    }
    COM.set((n + 1, model));
    (n > 0) as u32
}

fn leave() {
    let (n, m) = COM.get();
    COM.set((n.saturating_sub(1), m));
}

/// Text in memory the caller frees with CoTaskMemFree.
pub unsafe fn task_string(s: &str) -> usize {
    let v = to_wide(s);
    let p = heap::alloc(v.len() * 2, false);
    if p != 0 {
        std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut u16, v.len());
    }
    p
}

api! { exports "ole32.dll";
    [full] fn CoInitialize(_r: usize) -> u32 { enter(2) }
    [full] fn CoInitializeEx(_r: usize, f: u32) -> u32 { enter(f & 2) }
    [full] fn CoUninitialize() { leave() }
    [full] fn OleInitialize(_r: usize) -> u32 { enter(2) }
    [full] fn OleUninitialize() { leave() }
    [full] fn CoTaskMemAlloc(n: usize) -> usize { heap::alloc(n, false) }
    [full] fn CoTaskMemFree(p: usize) { heap::free(p) }
    [full] fn CoCreateGuid(out: *mut Guid) -> u32 {
        libc::arc4random_buf(out.cast(), 16);
        (*out).c = (*out).c & 0x0fff | 0x4000;
        (*out).d[0] = (*out).d[0] & 0x3f | 0x80;
        0
    }
    [full] fn StringFromGUID2(g: *const Guid, out: *mut u16, n: i32) -> i32 {
        if n < 39 { return 0 }
        super::give_wide(&(*g).to_string(), out, n as u32) as i32 + 1
    }
    [full] fn StringFromCLSID(g: *const Guid, out: *mut usize) -> u32 {
        *out = task_string(&(*g).to_string());
        if *out == 0 { 0x8007_000e } else { 0 }
    }
    [partial "program names (ProgIDs) are never registered"] fn CLSIDFromString(s: *const u16, out: *mut Guid) -> u32 {
        match parse_guid(&wide(s)) { Some(g) => { *out = g; 0 } None => 0x8004_01f3 }
    }
    [partial "sound devices and file dialogs only"] fn CoCreateInstance(c: *const Guid, _outer: usize, _ctx: u32, i: *const Guid, out: *mut usize) -> u32 {
        if out.is_null() { return 0x8000_4003 }
        *out = 0;
        if COM.get().0 != 0 && parse_guid(super::audio::ENUMERATOR_CLASS).as_ref() == Some(&*c) { return super::audio::enumerator(&*i, out) }
        if COM.get().0 != 0 { if let Some(r) = super::dialog::create(&*c, &*i, out) { return r } }
        static SEEN: std::sync::Mutex<Vec<Guid>> = std::sync::Mutex::new(Vec::new());
        let mut seen = SEEN.lock().unwrap();
        if !seen.contains(&*c) {
            seen.push(*c);
            crate::diag::line("warning", &format!("COM class {} (interface {}) is not implemented", *c, *i));
        }
        if COM.get().0 == 0 { 0x8004_01f0 } else { 0x8004_0154 }
    }
    [partial "only values that own no memory or a CoTaskMem string"] fn PropVariantClear(p: *mut u8) -> u32 {
        match *(p as *const u16) {
            0..=7 | 10 | 11 | 16..=23 | 64 => {}
            // VT_BLOB keeps its size first.
            65 => heap::free(*(p.add(16) as *const usize)),
            30 | 31 | 72 => heap::free(*(p.add(8) as *const usize)),
            t => crate::diag::fatal(&format!("PropVariantClear of type {t} is not implemented"), None),
        }
        std::ptr::write_bytes(p, 0, 24);
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_text_round_trip() {
        let t = "{00021401-0000-0000-C000-000000000046}";
        assert_eq!(parse_guid(t).unwrap().to_string(), t);
        assert!(parse_guid("{00021401-0000-0000-C000-00000000004}").is_none());
        assert!(parse_guid("Word.Application").is_none());
    }
}
