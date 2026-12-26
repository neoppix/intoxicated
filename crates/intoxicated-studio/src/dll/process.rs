//! Other processes, power, debug help and optional system parts.

use super::{errno, fail, give_wide, narrow, wide};
use crate::object::{self, Body, Object, State};
use crate::{api, teb, trace, warn_once};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Starts another Windows program in a runtime of its own.
unsafe fn start(app: Option<String>, line: String, info: *mut u8) -> i32 {
    let args = super::shell::split(&line);
    let Some(name) = app.or_else(|| args.first().cloned()) else { return fail(87) };
    trace!("process", "CreateProcess {name}: {line}");
    let Some(exe) = super::file::to_native(&name).filter(|p| p.is_file()) else { return fail(2) };
    if exe.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("crashhandler")) {
        // It attaches to handles of this process, which do not reach across.
        warn_once!("the crash reporter is not started; crashes are reported in the log");
        return fail(5);
    }
    let Ok(me) = std::env::current_exe() else { return fail(2) };
    let mut c = std::process::Command::new(me);
    if let Some(d) = super::file::to_native("C:\\").and_then(|p| p.parent().map(|p| p.to_path_buf())) { c.arg("--data").arg(d); }
    let child = c.arg(&exe).args(args.iter().skip(1)).spawn();
    let Ok(mut child) = child else { return fail(errno()) };
    let pid = child.id();
    let o = Object::with(State::Process { pid: pid as i32, code: None }, Body::None, "");
    let done = o.clone();
    std::thread::spawn(move || {
        let r = child.wait().ok().and_then(|s| s.code()).unwrap_or(1) as u32;
        done.update(|s| { if let State::Process { code, .. } = s { *code = Some(r) } ((), true) });
    });
    // PROCESS_INFORMATION; the thread handle can only be waited for.
    *(info as *mut [usize; 2]) = [object::insert(o.clone()), object::insert(o)];
    *(info.add(16) as *mut [u32; 2]) = [pid, pid];
    1
}

struct Snapshot { all: Vec<(u32, String)>, next: AtomicUsize }

unsafe fn next_process(h: usize, p: *mut u8, first: bool) -> i32 {
    let Some(o) = object::get(h) else { return fail(6) };
    let Body::Other(b) = &o.body else { return fail(6) };
    let Some(s) = b.downcast_ref::<Snapshot>() else { return fail(6) };
    if first { s.next.store(0, Relaxed) }
    let Some((id, path)) = s.all.get(s.next.fetch_add(1, Relaxed)) else { return fail(18) };
    // PROCESSENTRY32: id 8, threads 28, parent 32, name 44.
    let me = *id == std::process::id();
    *(p.add(8) as *mut u32) = *id;
    *(p.add(28) as *mut u32) = if me { teb::pthreads().len() as u32 } else { 1 };
    *(p.add(32) as *mut u32) = if me { libc::getppid() as u32 } else { 1 };
    super::give_narrow(path.rsplit('\\').next().unwrap_or(""), p.add(44), 260);
    1
}

/// A process we did not start: its end is noticed through kqueue.
pub fn watch(pid: u32) -> std::sync::Arc<Object> {
    let o = Object::new(State::Process { pid: pid as i32, code: None });
    let seen = std::sync::Arc::downgrade(&o);
    std::thread::spawn(move || {
        // SAFETY: a private kqueue with one filter on another process.
        unsafe {
            let q = libc::kqueue();
            let mut e: libc::kevent = std::mem::zeroed();
            (e.ident, e.filter, e.flags, e.fflags) = (pid as usize, libc::EVFILT_PROC, libc::EV_ADD, libc::NOTE_EXIT);
            let mut out = e;
            if libc::kevent(q, &e, 1, &mut out, 1, std::ptr::null()) < 0 { out.data = 0 }
            libc::close(q);
            if let Some(o) = seen.upgrade() { o.update(|s| { if let State::Process { code, .. } = s { *code = Some((out.data >> 8 & 0xff) as u32) } ((), true) }) }
        }
    });
    o
}

api! { exports "kernel32.dll";
    [partial "no inherited handles or environment block"] fn CreateProcessW(app: *const u16, line: *const u16, _pa: usize, _ta: usize, _inherit: i32, _f: u32, _env: usize, _dir: usize, _si: usize, info: *mut u8) -> i32 { start((!app.is_null()).then(|| wide(app)), if line.is_null() { String::new() } else { wide(line) }, info) }
    [partial "no inherited handles or environment block"] fn CreateProcessA(app: *const i8, line: *const i8, _pa: usize, _ta: usize, _inherit: i32, _f: u32, _env: usize, _dir: usize, _si: usize, info: *mut u8) -> i32 { start((!app.is_null()).then(|| narrow(app)), if line.is_null() { String::new() } else { narrow(line) }, info) }
    [partial "lists instances of this runtime"] fn CreateToolhelp32Snapshot(f: u32, _p: u32) -> usize {
        if f & 2 == 0 { warn_once!("snapshot of kind {f:#x} is not supported"); fail(5); return usize::MAX }
        object::insert(Object::with(State::Ready, Body::Other(Box::new(Snapshot { all: crate::shared::instances(), next: AtomicUsize::new(0) })), ""))
    }
    [full] fn Process32First(h: usize, p: *mut u8) -> i32 { next_process(h, p, true) }
    [full] fn Process32Next(h: usize, p: *mut u8) -> i32 { next_process(h, p, false) }
    [partial "instances of this runtime"] fn K32GetProcessImageFileNameA(h: usize, out: *mut u8, n: u32) -> u32 {
        let id = if h == object::CURRENT_PROCESS { Some(std::process::id()) } else { object::get(h).and_then(|o| o.update(|s| (if let State::Process { pid, .. } = s { Some(*pid as u32) } else { None }, false))) };
        let Some(p) = id.and_then(|id| crate::shared::instances().into_iter().find(|i| i.0 == id)) else { return fail(5) as u32 };
        let p = format!("\\Device\\HarddiskVolume1{}", p.1.get(2..).unwrap_or(""));
        let r = super::give_narrow(&p, out, n);
        if r >= n { fail(122) as u32 } else { r }
    }
    [full] fn CreatePipe(r: *mut usize, w: *mut usize, _s: usize, _n: u32) -> i32 {
        let mut fd = [0; 2];
        if libc::pipe2(fd.as_mut_ptr(), libc::O_CLOEXEC) != 0 { return fail(errno()) }
        (*r, *w) = (super::file::from_fd(fd[0]), super::file::from_fd(fd[1]));
        1
    }
    [optional "FreeBSD decides about sleeping"] fn PowerCreateRequest(_c: usize) -> usize { object::insert(Object::new(State::Ready)) }
    [optional "FreeBSD decides about sleeping"] fn PowerSetRequest(_h: usize, _k: u32) -> i32 { 1 }
    [optional "FreeBSD decides about sleeping"] fn PowerClearRequest(_h: usize, _k: u32) -> i32 { 1 }
}

pub mod parts {
    use super::*;

    api! { dbghelp "dbghelp.dll";
        [optional "crash reports of this runtime name functions themselves"] fn SymInitialize(_p: usize, _s: usize, _i: i32) -> i32 { 1 }
        [optional "crash reports of this runtime name functions themselves"] fn SymCleanup(_p: usize) -> i32 { 1 }
        [optional "crash reports of this runtime name functions themselves"] fn SymSetOptions(o: u32) -> u32 { o }
        [optional "crash reports of this runtime name functions themselves"] fn SymFromAddr(_p: usize, _a: u64, _d: usize, _s: usize) -> i32 { fail(487) }
        [optional "crash reports of this runtime name functions themselves"] fn SymGetSymFromAddr64(_p: usize, _a: u64, _d: usize, _s: usize) -> i32 { fail(487) }
        [optional "crash reports of this runtime name functions themselves"] fn SymGetLineFromAddr64(_p: usize, _a: u64, _d: usize, _s: usize) -> i32 { fail(487) }
        [optional "crash reports of this runtime name functions themselves"] fn SymGetModuleInfo64(_p: usize, _a: u64, _i: usize) -> i32 { fail(487) }
        [optional "crash reports of this runtime name functions themselves"] fn StackWalk64(_m: u32, _p: usize, _t: usize, _f: usize, _c: usize, _r: usize, _a: usize, _g: usize, _x: usize) -> i32 { 0 }
        [full] fn SymGetModuleBase64(_p: usize, a: u64) -> u64 { crate::modules::find_by_address(a as usize).map_or(0, |m| m.base as u64) }
        [full] fn SymFunctionTableAccess64(_p: usize, a: u64) -> usize { crate::unwind::lookup(a).map_or(0, |(_, f)| f as usize) }
    }

    const NO_CLASS: u32 = 0x8004_0154;
    const NO_CODEC: u32 = 0xc00d_36b2;

    api! { winrt "combase.dll";
        [full] fn RoInitialize(_k: u32) -> u32 { 0 }
        [full] fn RoUninitialize() {}
        [full] fn CoTaskMemFree(p: usize) { super::super::heap::free(p) }
        [optional "no WinRT classes are installed; callers have a fallback"] fn RoActivateInstance(_n: usize, out: *mut usize) -> u32 { *out = 0; NO_CLASS }
        [full] fn WindowsCreateStringReference(s: *const u16, n: u32, header: *mut u8, out: *mut usize) -> u32 {
            *(header as *mut [u32; 4]) = [1, n, 0, 0];
            *(header.add(16) as *mut usize) = s as usize;
            *out = if n == 0 { 0 } else { header as usize };
            0
        }
    }
    api! { mf "mfplat.dll";
        [optional "no Media Foundation: video files do not play"] fn MFStartup(_v: u32, _f: u32) -> u32 { warn_once!("Media Foundation is not available"); NO_CODEC }
        [optional "no Media Foundation: video files do not play"] fn MFShutdown() -> u32 { 0 }
        [optional "no Media Foundation: video files do not play"] fn MFTEnumEx(_c: usize, _f: u32, _i: usize, _o: usize, l: *mut usize, n: *mut u32) -> u32 { (*l, *n) = (0, 0); 0 }
        [optional "no Media Foundation: video files do not play"] fn MFCreateAttributes(out: *mut usize, _n: u32) -> u32 { *out = 0; NO_CODEC }
        [optional "no Media Foundation: video files do not play"] fn MFCreateMediaType(out: *mut usize) -> u32 { *out = 0; NO_CODEC }
        [optional "no Media Foundation: video files do not play"] fn MFCreateSample(out: *mut usize) -> u32 { *out = 0; NO_CODEC }
        [optional "no Media Foundation: video files do not play"] fn MFCreateMemoryBuffer(_n: u32, out: *mut usize) -> u32 { *out = 0; NO_CODEC }
        [optional "no Media Foundation: video files do not play"] fn MFCreateAlignedMemoryBuffer(_n: u32, _a: u32, out: *mut usize) -> u32 { *out = 0; NO_CODEC }
        [optional "no Media Foundation: video files do not play"] fn MFCreateDXGIDeviceManager(_t: usize, out: *mut usize) -> u32 { *out = 0; NO_CODEC }
    }
    api! { setup "setupapi.dll";
        [optional "the device tree is not described"] fn CM_Locate_DevNodeA(_o: usize, _i: usize, _f: u32) -> u32 { 0xd }
        [optional "the device tree is not described"] fn CM_Get_Parent(_o: usize, _d: u32, _f: u32) -> u32 { 0xd }
        [optional "the device tree is not described"] fn CM_Get_Device_IDA(_d: u32, _b: usize, _n: u32, _f: u32) -> u32 { 0xd }
    }
    api! { shell "shell32.dll";
        [partial "web addresses only, in the desktop's browser"] fn ShellExecuteW(_h: usize, _verb: usize, f: *const u16, _a: usize, _d: usize, _s: i32) -> usize {
            let f = if f.is_null() { String::new() } else { wide(f) };
            if !f.starts_with("https://") && !f.starts_with("http://") { warn_once!("only web addresses can be opened"); fail(1155); return 31 }
            trace!("process", "opening a web address");
            let mut c = std::process::Command::new("xdg-open");
            // Lets the browser come to the front where the window manager
            // allows it; others mark it as wanting attention.
            let t = crate::win::msg::CLICKED.load(Relaxed);
            if t != 0 { c.env("DESKTOP_STARTUP_ID", format!("intoxicated-studio-{}_TIME{t}", std::process::id())); }
            match c.arg(f).spawn() { Ok(mut c) => { std::thread::spawn(move || c.wait()); 42 } Err(_) => { fail(2); 2 } }
        }
    }
    api! { psapi "kernel32.dll";
        [full] fn GetNumaHighestNodeNumber(n: *mut u32) -> i32 { *n = 0; 1 }
        [full] fn GetVolumeNameForVolumeMountPointW(_p: usize, out: *mut u16, n: u32) -> i32 { let r = give_wide("\\\\?\\Volume{46524545-4253-4400-0000-000000000001}\\", out, n); if r < n { 1 } else { fail(111) } }
    }
    api! { modules "psapi.dll";
        [partial "of this process"] fn EnumProcessModules(p: usize, out: *mut usize, cap: u32, need: *mut u32) -> i32 {
            if p != object::CURRENT_PROCESS { return fail(5) }
            let l = crate::modules::list();
            for (i, m) in l.iter().take(cap as usize / 8).enumerate() { *out.add(i) = m.base }
            *need = 8 * l.len() as u32;
            1
        }
        [partial "of this process"] fn GetModuleFileNameExW(p: usize, h: usize, out: *mut u16, cap: u32) -> u32 { super::super::library::K32GetModuleFileNameExW(p, h, out, cap) }
        [partial "of this process"] fn GetModuleInformation(p: usize, h: usize, out: *mut [usize; 3], n: u32) -> i32 {
            if p != object::CURRENT_PROCESS { return fail(5) }
            if n < 24 { return fail(122) }
            let Some(m) = crate::modules::list().iter().find(|m| m.base == h) else { return fail(6) };
            *out = [m.base, m.size, m.entry];
            1
        }
    }
    pub fn all() -> Vec<crate::registry::Export> { [modules, dbghelp, winrt, mf, setup, shell, psapi].into_iter().flat_map(|f| f()).collect() }
}

