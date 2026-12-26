//! LoadLibrary, GetProcAddress and the queries about loaded modules.

use super::{fail, give_narrow, give_wide, narrow, wide};
use crate::pe::Symbol;
use crate::{api, modules, object, registry, trace};
use std::sync::atomic::Ordering;

fn handle_of(name: &str) -> Option<usize> {
    modules::find(name).map(|m| m.base).or_else(|| modules::builtin_handle(name))
}

fn load(name: &str) -> usize {
    if name.is_empty() {
        return fail(87) as usize;
    }
    if modules::canonical(name) == "vulkan-1.dll" && !crate::vulkan::available() {
        return fail(126) as usize;
    }
    if let Some(h) = handle_of(name) {
        crate::teb::set_last_error(0);
        return h;
    }
    // A full path names one file; anything else is searched for.
    let file = if name.contains(['\\', '/']) { super::file::to_native(name).filter(|p| p.is_file()) } else { None };
    match file.map_or_else(|| modules::load(name), modules::load_file) {
        Ok(m) => m.base,
        Err(e) => {
            trace!("probes", "LoadLibrary {name}: {e}");
            fail(match e { modules::LoadError::Init(_) => 1114, modules::LoadError::Bad(..) => 193, _ => 126 }) as usize
        }
    }
}

fn module(h: usize) -> Option<&'static modules::Module> {
    if h == 0 { modules::main_module() } else { modules::list().iter().find(|m| m.base == h & !3).copied() }
}

/// What GetModuleFileName answers.
pub fn path_of(h: usize) -> Option<String> {
    if let Some(m) = module(h) {
        return Some(super::file::to_windows(&m.path));
    }
    Some(format!("C:\\Windows\\System32\\{}", modules::builtin_name(h)?))
}

unsafe fn proc_address(h: usize, sym: Symbol) -> usize {
    let dll = match module(h) {
        Some(m) => m.name.clone(),
        None => match modules::builtin_name(h) { Some(n) => n, None => return fail(126) as usize },
    };
    match modules::bound_address(&dll, &sym) {
        Some(a) => a,
        None => { trace!("probes", "GetProcAddress {dll}!{sym}: not there"); fail(127) as usize }
    }
}

fn truncated<T>(r: u32, cap: u32, full: T, cut: impl FnOnce() -> T) -> T {
    if r >= cap { fail(122); cut() } else { full }
}

unsafe fn file_name_w(h: usize, out: *mut u16, cap: u32) -> u32 {
    let Some(p) = path_of(h) else { return fail(126) as u32 };
    let r = give_wide(&p, out, cap);
    truncated(r, cap, r, || {
        // Windows fills the buffer and reports its size.
        for (i, c) in p.encode_utf16().take(cap.saturating_sub(1) as usize).enumerate() { *out.add(i) = c }
        if cap > 0 { *out.add(cap as usize - 1) = 0 }
        cap
    })
}

api! { exports "kernel32.dll";
    [full cb] fn LoadLibraryW(n: *const u16) -> usize { load(&wide(n)) }
    [full cb] fn LoadLibraryA(n: *const i8) -> usize { load(&narrow(n)) }
    [partial "loading as a data file maps it as a program" cb] fn LoadLibraryExW(n: *const u16, _file: usize, _flags: u32) -> usize { load(&wide(n)) }
    [partial "loading as a data file maps it as a program" cb] fn LoadLibraryExA(n: *const i8, _file: usize, _flags: u32) -> usize { load(&narrow(n)) }
    [optional "modules stay loaded, as if somebody else still used them"] fn FreeLibrary(_h: usize) -> i32 { 1 }
    [optional "modules stay loaded"] fn FreeLibraryWhenCallbackReturns(_i: usize, _h: usize) {}
    [full] fn GetModuleHandleW(n: *const u16) -> usize {
        if n.is_null() { return modules::main_module().map_or(0, |m| m.base) }
        let n = wide(n);
        handle_of(&n).unwrap_or_else(|| { trace!("probes", "GetModuleHandle {n}: not loaded"); fail(126) as usize })
    }
    [full] fn GetModuleHandleA(n: *const i8) -> usize {
        if n.is_null() { return modules::main_module().map_or(0, |m| m.base) }
        let n = narrow(n);
        handle_of(&n).unwrap_or_else(|| { trace!("probes", "GetModuleHandle {n}: not loaded"); fail(126) as usize })
    }
    [full] fn GetModuleHandleExW(flags: u32, n: *const u16, out: *mut usize) -> i32 {
        let h = if flags & 4 != 0 { modules::find_by_address(n as usize).map_or(0, |m| m.base) } else { GetModuleHandleW(n) };
        *out = h;
        if h == 0 { fail(126) } else { 1 }
    }
    [full cb] fn GetProcAddress(h: usize, n: usize) -> usize {
        let h = if h == 0 { modules::main_module().map_or(0, |m| m.base) } else { h };
        proc_address(h, if n < 0x10000 { Symbol::Ordinal(n as u16) } else { Symbol::Name(narrow(n as *const i8)) })
    }
    [full] fn GetModuleFileNameW(h: usize, out: *mut u16, cap: u32) -> u32 { file_name_w(h, out, cap) }
    [full] fn GetModuleFileNameA(h: usize, out: *mut u8, cap: u32) -> u32 {
        let Some(p) = path_of(h) else { return fail(126) as u32 };
        let r = give_narrow(&p, out, cap);
        truncated(r, cap, r, || cap)
    }
    [full] fn K32GetModuleFileNameExW(p: usize, h: usize, out: *mut u16, cap: u32) -> u32 {
        if p != object::CURRENT_PROCESS { return fail(5) as u32 }
        file_name_w(h, out, cap)
    }
    [full] fn DisableThreadLibraryCalls(h: usize) -> i32 {
        match module(h) { Some(m) => { m.notify_threads.store(false, Ordering::Relaxed); 1 } None => fail(126) }
    }
    [optional "there is one search path"] fn SetSearchPathMode(_f: u32) -> i32 { 1 }
    [optional "there is one search path"] fn SetDefaultDllDirectories(_f: u32) -> i32 { 1 }
}

/// How much of the table is what, for `--coverage`.
pub fn coverage() -> [usize; 3] {
    let mut n = [0; 3];
    for e in registry::table().exports() {
        n[match e.fidelity { registry::Fidelity::Full => 0, registry::Fidelity::Partial(_) => 1, registry::Fidelity::Optional(_) => 2 }] += 1;
    }
    n
}
