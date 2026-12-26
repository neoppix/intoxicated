//! Our implementations of Windows DLLs, one file per area.

pub mod acl;
pub mod audio;
pub mod cert;
pub mod com;
pub mod console;
pub mod crypto;
pub mod dialog;
pub mod file;
pub mod heap;
pub mod icmp;
pub mod interfaces;
pub mod library;
pub mod locks;
pub mod memory;
pub mod net;
pub mod ntdll;
pub mod ole;
pub mod pool;
pub mod process;
pub mod reg;
pub mod rtl;
pub mod security;
pub mod shell;
pub mod sync;
pub mod system;
pub mod text;
pub mod thread;
pub mod watch;
pub mod winmm;

use crate::registry::{Export, Fidelity};
use crate::teb;

pub fn all() -> Vec<Export> {
    let mut v = Vec::new();
    for f in [
        sync::exports, thread::exports, heap::exports, memory::exports, rtl::exports, library::exports,
        system::exports, text::exports, file::exports, ntdll::exports, reg::exports, console::exports, winmm::exports,
        ole::exports, shell::exports, acl::exports, cert::exports, icmp::exports, interfaces::exports, pool::exports, process::exports, process::parts::all, watch::exports, net::exports, net::pipe::exports, net::afd::exports, security::exports,
        crate::win::user::exports, crate::win::gdi::exports, crate::win::clip::exports, crate::win::menu::exports, crate::win::gdiplus::exports, crate::vulkan::exports, crate::win::shell::exports, crate::win::shell::parts::all, net::extensions::exports, crypto::exports, crypto::primitives::exports,
    ] {
        v.extend(f());
    }
    v.push(rtl::capture());
    // ntdll carries the Rtl functions as well as kernel32 does.
    let rtl: Vec<Export> = v
        .iter()
        .filter(|e| e.dll == "kernel32.dll" && e.name.starts_with("Rtl"))
        .map(|e| Export { dll: "ntdll.dll", name: e.name, addr: e.addr, fidelity: e.fidelity, callback: e.callback })
        .collect();
    v.extend(rtl);
    v
}

/// Functions some DLLs export by number only.
pub fn ordinal(dll: &str, n: u16) -> Option<&'static str> {
    let t: &[(u16, &'static str)] = match dll {
        "ws2_32.dll" => &net::ORDINALS,
        "oleaut32.dll" => &[(2, "SysAllocString"), (6, "SysFreeString"), (7, "SysStringLen"), (8, "VariantInit"), (9, "VariantClear")],
        "comctl32.dll" => &[(410, "SetWindowSubclass"), (411, "GetWindowSubclass"), (412, "RemoveWindowSubclass"), (413, "DefSubclassProc")],
        _ => return None,
    };
    t.iter().find(|(i, _)| *i == n).map(|(_, s)| *s)
}

pub fn fidelity_label(f: Fidelity) -> &'static str {
    match f {
        Fidelity::Full => "full",
        Fidelity::Partial(_) => "partial",
        Fidelity::Optional(_) => "optional",
    }
}

/// Sets the last error and returns FALSE.
pub fn fail(e: u32) -> i32 {
    teb::set_last_error(e);
    0
}

pub fn ok(b: bool) -> i32 {
    b as i32
}

/// Windows error number for the last FreeBSD error.
pub fn errno() -> u32 {
    from_errno(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

pub fn from_errno(e: i32) -> u32 {
    match e {
        libc::ENOENT => 2,
        libc::ENOTDIR => 3,
        libc::EMFILE | libc::ENFILE => 4,
        libc::EACCES | libc::EPERM | libc::EISDIR | libc::EROFS => 5,
        libc::EBADF => 6,
        libc::ENOMEM => 8,
        libc::EXDEV => 17,
        libc::EEXIST => 183,
        libc::EINVAL => 87,
        libc::EPIPE => 109,
        libc::ENOSPC | libc::EDQUOT => 112,
        libc::ENOTEMPTY => 145,
        libc::EBUSY | libc::ETXTBSY => 32,
        libc::ENAMETOOLONG => 206,
        libc::EAGAIN => 33,
        _ => 31,
    }
}

/// # Safety
/// `p` is null or a zero-terminated UTF-16 string.
pub unsafe fn wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

/// Our ANSI code page is UTF-8, which Windows 10 also supports.
///
/// # Safety
/// `p` is null or a zero-terminated string.
pub unsafe fn narrow(p: *const i8) -> String {
    if p.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(p.cast()).to_string_lossy().into_owned()
}

/// Copies text with its terminator and returns its length without it. When it
/// does not fit, writes nothing and returns the size needed with it: the
/// convention of GetEnvironmentVariable, GetFullPathName and most others.
///
/// # Safety
/// `out` has room for `cap` units.
pub unsafe fn give_wide(s: &str, out: *mut u16, cap: u32) -> u32 {
    let v: Vec<u16> = s.encode_utf16().collect();
    if v.len() + 1 > cap as usize || out.is_null() {
        return v.len() as u32 + 1;
    }
    std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
    *out.add(v.len()) = 0;
    v.len() as u32
}

/// # Safety
/// As `give_wide`, in bytes.
pub unsafe fn give_narrow(s: &str, out: *mut u8, cap: u32) -> u32 {
    if s.len() + 1 > cap as usize || out.is_null() {
        return s.len() as u32 + 1;
    }
    std::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len());
    *out.add(s.len()) = 0;
    s.len() as u32
}

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
