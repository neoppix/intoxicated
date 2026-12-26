//! The small DLLs around the window system: OLE clipboard and drag and drop,
//! themes, the compositor, DPI, input methods and window subclassing.

use super::{clip, msg, user};
use crate::dll::{fail, give_wide, heap, wide};
use crate::{abi, api, trace, warn_once};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::sync::Mutex;

// ---- COM objects of our own ---------------------------------------------------

const OK: u32 = 0;
const BAD_FORMAT: u32 = 0x8004_0064;
const NOT_SUPPORTED: u32 = 0x8000_4001;

/// IUnknown's three, for objects that live as long as the process.
unsafe extern "win64" fn query(this: usize, _id: usize, out: *mut usize) -> u32 { *out = this; OK }
unsafe extern "win64" fn one(_this: usize) -> u32 { 1 }

/// An object is a pointer to a table of functions.
#[repr(C)]
struct Fixed<const N: usize> { table: *const [usize; N], functions: [usize; N] }

fn fixed<const N: usize>(f: [usize; N]) -> usize {
    let b = Box::leak(Box::new(Fixed { table: std::ptr::null(), functions: f }));
    b.table = &b.functions;
    b as *const _ as usize
}
fn once<const N: usize>(at: &AtomicUsize, f: impl FnOnce() -> [usize; N]) -> usize {
    if at.load(Acquire) == 0 { let _ = at.compare_exchange(0, fixed(f()), AcqRel, Acquire); }
    at.load(Acquire)
}

/// Calls method `i` of a COM object of the program.
unsafe fn method(o: usize, i: usize, args: &[usize]) -> usize {
    let f = *((*(o as *const usize) + 8 * i) as *const usize);
    let mut a = vec![o];
    a.extend_from_slice(args);
    abi::call_pe_n(f, &a)
}

unsafe extern "win64" fn m_alloc(_t: usize, n: usize) -> usize { heap::alloc(n, false) }
unsafe extern "win64" fn m_realloc(_t: usize, p: usize, n: usize) -> usize { if p == 0 { heap::alloc(n, false) } else { heap::HeapReAlloc(heap::PROCESS_HEAP, 0, p, n) } }
unsafe extern "win64" fn m_free(_t: usize, p: usize) { heap::free(p) }
unsafe extern "win64" fn m_size(_t: usize, p: usize) -> usize { heap::GlobalSize(p) }
unsafe extern "win64" fn m_did(_t: usize, _p: usize) -> i32 { -1 }
unsafe extern "win64" fn m_nothing(_t: usize) {}

fn malloc_object() -> usize {
    static O: AtomicUsize = AtomicUsize::new(0);
    once(&O, || [query as usize, one as usize, one as usize, m_alloc as usize, m_realloc as usize, m_free as usize, m_size as usize, m_did as usize, m_nothing as usize])
}

/// FORMATETC for text in global memory.
const TEXT: [u64; 4] = [13, 0, 1 | (u32::MAX as u64) << 32, 1];

unsafe extern "win64" fn d_get(_t: usize, f: *const u8, out: *mut [usize; 3]) -> u32 {
    if *(f as *const u16) != 13 || *(f.add(24) as *const u32) & 1 == 0 { return BAD_FORMAT }
    let Some(t) = clip::foreign() else { return BAD_FORMAT };
    let v = crate::dll::to_wide(&t.replace("\r\n", "\n").replace('\n', "\r\n"));
    let p = heap::alloc(v.len() * 2, false);
    std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut u16, v.len());
    *out = [1, p, 0];
    OK
}
unsafe extern "win64" fn d_query(_t: usize, f: *const u8) -> u32 { if *(f as *const u16) == 13 && clip::foreign().is_some() { OK } else { BAD_FORMAT } }
unsafe extern "win64" fn d_enum(_t: usize, dir: u32, out: *mut usize) -> u32 {
    if dir != 1 { *out = 0; return NOT_SUPPORTED }
    #[repr(C)]
    struct Enum { table: usize, at: AtomicUsize }
    unsafe extern "win64" fn release(t: usize) -> u32 { let _ = t; 0 }
    unsafe extern "win64" fn next(t: usize, n: u32, out: *mut [u64; 4], got: *mut u32) -> u32 {
        let e = &*(t as *const Enum);
        let give = n > 0 && e.at.swap(1, Relaxed) == 0 && clip::foreign().is_some();
        if give { *out = TEXT }
        if !got.is_null() { *got = give as u32 }
        if give && n == 1 { OK } else { 1 }
    }
    unsafe extern "win64" fn skip(_t: usize, _n: u32) -> u32 { 1 }
    unsafe extern "win64" fn reset(t: usize) -> u32 { (*(t as *const Enum)).at.store(0, Relaxed); OK }
    unsafe extern "win64" fn copy(_t: usize, out: *mut usize) -> u32 { *out = 0; NOT_SUPPORTED }
    static T: AtomicUsize = AtomicUsize::new(0);
    let table = *(once(&T, || [query as usize, one as usize, release as usize, next as usize, skip as usize, reset as usize, copy as usize]) as *const usize);
    // A few bytes per paste; the program's last release cannot be told from
    // a query that never counted.
    *out = Box::leak(Box::new(Enum { table, at: 0.into() })) as *const Enum as usize;
    OK
}
unsafe extern "win64" fn d_no2(_t: usize, _a: usize) -> u32 { NOT_SUPPORTED }
unsafe extern "win64" fn d_no4(_t: usize, _a: usize, _b: usize, _c: usize) -> u32 { NOT_SUPPORTED }

/// What OleGetClipboard gives for data of other programs.
fn outside() -> usize {
    static O: AtomicUsize = AtomicUsize::new(0);
    once(&O, || [query as usize, one as usize, one as usize, d_get as usize, d_no4 as usize, d_query as usize, d_no4 as usize, d_no4 as usize, d_enum as usize, d_no4 as usize, d_no2 as usize, d_no2 as usize])
}

/// The program's own data object while it owns the clipboard, and the
/// sequence number it had then.
static OWN: Mutex<(usize, u32)> = Mutex::new((0, 0));

unsafe fn own_object() -> usize { let o = *OWN.lock().unwrap(); if o.0 != 0 && o.1 == clip::GetClipboardSequenceNumber() { o.0 } else { 0 } }

unsafe fn set_ole(o: usize) -> u32 {
    let old = std::mem::take(&mut *OWN.lock().unwrap());
    if o != 0 { method(o, 1, &[]); }
    if old.0 != 0 { method(old.0, 2, &[]); }
    clip::clear();
    if o == 0 { return OK }
    // Text is copied out now, so that other programs can have it.
    let mut m = [0usize; 3];
    if method(o, 3, &[TEXT.as_ptr() as usize, m.as_mut_ptr() as usize]) as u32 == OK && m[1] != 0 {
        clip::SetClipboardData(13, m[1]);
        ReleaseStgMedium(&m);
    } else {
        clip::set(0, 0, vec![]);
    }
    *OWN.lock().unwrap() = (o, clip::GetClipboardSequenceNumber());
    OK
}

// ---- drag and drop --------------------------------------------------------------

static TARGETS: Mutex<Option<HashMap<usize, usize>>> = Mutex::new(None);

fn target_at(p: (i32, i32)) -> (usize, usize) {
    // SAFETY: only looks windows up.
    let mut h = unsafe { user::WindowFromPoint(p.0 as u32 as u64 | (p.1 as u32 as u64) << 32) };
    while h != 0 {
        if let Some(t) = TARGETS.lock().unwrap().as_ref().and_then(|m| m.get(&h).copied()) { return (h, t) }
        h = user::with(h, |w| w.parent).unwrap_or(0);
    }
    (0, 0)
}

/// The modal loop of a drag inside the program.
unsafe fn drag(data: usize, source: usize, allowed: u32, out: *mut u32) -> u32 {
    let (cancel, drop_it) = (0x0004_0101u32, 0x0004_0100u32);
    let owner = { let q = msg::mine(); let h = q.hover(); if h != 0 { h } else { q.active() } };
    user::set_capture(owner);
    let (mut over, mut target) = (0, 0);
    let mut effect = 0u32;
    let mut last = (i32::MIN, 0);
    let mut escape = false;
    trace!("window", "drag starts from {owner:#x}");
    let result = loop {
        // Every message but the mouse and keys goes its normal way.
        while let Some(m) = msg::peek(msg::Filter { hwnd: 0, min: 0, max: 0 }, true) {
            match m.msg {
                0x200..=0x209 | 0xa0..=0xa9 => {}
                0x100..=0x108 => escape |= m.msg == 0x100 && m.w == 0x1b,
                0x12 => { msg::quit(m.w as i32); escape = true; break }
                _ => { user::DispatchMessageW(&m); }
            }
        }
        let k = msg::mine().keys();
        let down = |v: usize| k[v] & 0x80 != 0;
        let keys = down(1) as u32 | (down(2) as u32) << 1 | (down(0x10) as u32) << 2 | (down(0x11) as u32) << 3 | (down(4) as u32) << 4;
        let p = msg::CURSOR.load();
        let point = p.0 as u32 as usize | (p.1 as u32 as usize) << 32;
        let r = method(source, 3, &[escape as usize, keys as usize]) as u32;
        if r == cancel { if target != 0 { method(target, 5, &[]); } effect = 0; break r }
        let (h, t) = target_at(p);
        if h != over {
            if target != 0 { method(target, 5, &[]); }
            (over, target) = (h, t);
            effect = allowed;
            if t != 0 { method(t, 3, &[data, keys as usize, point, &mut effect as *mut u32 as usize]); } else { effect = 0 }
        } else if t != 0 && p != last {
            effect = allowed;
            method(t, 4, &[keys as usize, point, &mut effect as *mut u32 as usize]);
        }
        last = p;
        if r == drop_it {
            if target != 0 && effect != 0 {
                effect = allowed;
                method(target, 6, &[data, keys as usize, point, &mut effect as *mut u32 as usize]);
            } else if target != 0 { method(target, 5, &[]); }
            break r;
        }
        if method(source, 4, &[effect as usize]) as u32 == 0x0004_0102 {
            user::SetCursor(0x0200_0000 + if effect == 0 { 32648 } else { 32512 });
        }
        msg::wait(&[], false, 50, false, true);
    };
    user::set_capture(0);
    if !out.is_null() { *out = effect }
    trace!("window", "drag ends: {result:#x}, effect {effect}");
    result
}

api! { exports "ole32.dll";
    [full] fn CoGetMalloc(_c: u32, out: *mut usize) -> u32 { *out = malloc_object(); OK }
    [optional "objects here are not marshalled between apartments"] fn CoLockObjectExternal(_o: usize, _on: i32, _l: i32) -> u32 { OK }
    [full cb] fn RegisterDragDrop(h: usize, t: usize) -> u32 {
        if user::with(h, |_| ()).is_none() { return 0x8004_0102 }
        if TARGETS.lock().unwrap().get_or_insert_with(HashMap::new).contains_key(&h) { return 0x8004_0101 }
        method(t, 1, &[]);
        TARGETS.lock().unwrap().get_or_insert_with(HashMap::new).insert(h, t);
        OK
    }
    [full cb] fn RevokeDragDrop(h: usize) -> u32 {
        let t = TARGETS.lock().unwrap().as_mut().and_then(|m| m.remove(&h));
        match t { Some(t) => { method(t, 2, &[]); OK } None => 0x8004_0100 }
    }
    [partial "within the program only" cb] fn DoDragDrop(d: usize, s: usize, allowed: u32, out: *mut u32) -> u32 { drag(d, s, allowed, out) }
    [full cb] fn OleSetClipboard(o: usize) -> u32 { set_ole(o) }
    [full cb] fn OleGetClipboard(out: *mut usize) -> u32 { let o = own_object(); if o != 0 { method(o, 1, &[]); *out = o } else { *out = outside() } OK }
    [full] fn OleIsCurrentClipboard(o: usize) -> u32 { (o == 0 || own_object() != o) as u32 }
    [partial "only text survives the program"] fn OleFlushClipboard() -> u32 { OK }
    [partial "global memory and objects" cb] fn ReleaseStgMedium(m: *const [usize; 3]) {
        let m = *m;
        if m[2] != 0 { method(m[2], 2, &[]); return }
        match m[0] as u32 { 0 => {} 1 => heap::free(m[1]), 4 | 8 => { method(m[1], 2, &[]); } t => warn_once!("storage medium {t} is not released") }
    }
    [optional "there is no security between apartments here"] fn CoSetProxyBlanket(_p: usize, _a: u32, _b: u32, _n: usize, _l: u32, _i: u32, _u: usize, _c: u32) -> u32 { OK }
}

pub mod parts {
    use super::*;
    use crate::win::gdi::Rect;

    api! { shell32 "shell32.dll";
        [full] fn SHGetMalloc(out: *mut usize) -> u32 { *out = malloc_object(); OK }
        [optional "there are no shell icons; callers draw their own"] fn SHGetStockIconInfo(_i: u32, _f: u32, _p: usize) -> u32 { 0x8000_4005 }
        [optional "there are no shell icons; callers draw their own"] fn SHGetFileInfoW(_p: usize, _a: u32, _i: usize, _n: u32, _f: u32) -> usize { 0 }
        [partial "there is no notification area"] fn Shell_NotifyIconW(_m: u32, _p: usize) -> i32 { 0 }
        [partial "there is no notification area"] fn Shell_NotifyIconGetRect(_p: usize, _r: usize) -> u32 { 0x8000_4005 }
        [partial "there is no Windows taskbar"] fn SHAppBarMessage(_m: u32, _p: usize) -> usize { 0 }
    }
    api! { uxtheme "uxtheme.dll";
        [full] fn IsThemeActive() -> i32 { 0 }
        [optional "visual styles are off, a state Windows also has"] fn OpenThemeData(_h: usize, _c: usize) -> usize { 0 }
        [optional "visual styles are off, a state Windows also has"] fn SetWindowThemeAttribute(_h: usize, _a: u32, _p: usize, _n: u32) -> u32 { OK }
        [optional "visual styles are off, a state Windows also has"] fn GetThemeColor(_t: usize, _p: i32, _s: i32, _i: i32, _o: usize) -> u32 { 0x8007_0006 }
        [optional "visual styles are off, a state Windows also has"] fn GetThemeSysFont(_t: usize, _f: i32, _o: usize) -> u32 { 0x8007_0006 }
        [optional "visual styles are off, a state Windows also has"] fn DrawThemeBackground(_t: usize, _d: usize, _p: i32, _s: i32, _r: usize, _c: usize) -> u32 { 0x8007_0006 }
        [optional "visual styles are off, a state Windows also has"] fn DrawThemeTextEx(_t: usize, _d: usize, _p: i32, _s: i32, _x: usize, _n: i32, _f: u32, _r: usize, _o: usize) -> u32 { 0x8007_0006 }
    }
    api! { dwmapi "dwmapi.dll";
        [full] fn DwmIsCompositionEnabled(out: *mut i32) -> u32 { *out = 1; OK }
        [optional "frames and shadows belong to the window manager"] fn DwmExtendFrameIntoClientArea(h: usize, m: *const [i32; 4]) -> u32 { crate::trace!("window", "frame of {h:#x} extended by {:?}", m.as_ref()); OK }
        [optional "frames and shadows belong to the window manager"] fn DwmEnableBlurBehindWindow(h: usize, b: *const [u32; 2]) -> u32 { crate::trace!("window", "blur behind {h:#x}: {:?}", b.as_ref()); OK }
        [optional "frames and shadows belong to the window manager"] fn DwmSetWindowAttribute(_h: usize, _a: u32, _p: usize, _n: u32) -> u32 { OK }
        [optional "frames and shadows belong to the window manager"] fn DwmDefWindowProc(_h: usize, _m: u32, _w: usize, _l: isize, _r: usize) -> i32 { 0 }
        [partial "bounds and rendering state"] fn DwmGetWindowAttribute(h: usize, a: u32, p: *mut u8, n: u32) -> u32 {
            match a { 9 if n >= 16 => { user::GetWindowRect(h, p as *mut Rect); OK } 1 | 14 if n >= 4 => { *(p as *mut u32) = 0; OK } _ => 0x8007_0057 }
        }
    }
    api! { shcore "shcore.dll";
        [full] fn SetProcessDpiAwareness(_a: i32) -> u32 { OK }
        [full] fn GetProcessDpiAwareness(_p: usize, out: *mut i32) -> u32 { *out = 1; OK }
        [full] fn GetDpiForMonitor(_m: usize, _k: i32, x: *mut u32, y: *mut u32) -> u32 { (*x, *y) = (96, 96); OK }
    }
    api! { imm32 "imm32.dll";
        [optional "no input method is connected yet"] fn ImmGetContext(_h: usize) -> usize { 0 }
        [optional "no input method is connected yet"] fn ImmReleaseContext(_h: usize, _c: usize) -> i32 { 1 }
        [optional "no input method is connected yet"] fn ImmAssociateContext(_h: usize, _c: usize) -> usize { 0 }
        [optional "no input method is connected yet"] fn ImmAssociateContextEx(_h: usize, _c: usize, _f: u32) -> i32 { 1 }
        [optional "no input method is connected yet"] fn ImmGetDefaultIMEWnd(_h: usize) -> usize { 0 }
        [optional "no input method is connected yet"] fn ImmGetOpenStatus(_c: usize) -> i32 { 0 }
        [optional "no input method is connected yet"] fn ImmGetVirtualKey(_h: usize) -> u32 { 0xe5 }
        [optional "no input method is connected yet"] fn ImmNotifyIME(_c: usize, _a: u32, _i: u32, _v: u32) -> i32 { 0 }
        [optional "no input method is connected yet"] fn ImmGetCompositionStringW(_c: usize, _i: u32, _p: usize, _n: u32) -> i32 { 0 }
        [optional "no input method is connected yet"] fn ImmSetCandidateWindow(_c: usize, _p: usize) -> i32 { 0 }
        [optional "no input method is connected yet"] fn ImmSetCompositionWindow(_c: usize, _p: usize) -> i32 { 0 }
    }
    api! { wtsapi "wtsapi32.dll";
        [optional "there are no terminal sessions"] fn WTSQuerySessionInformationW(_s: usize, _i: u32, _c: i32, _p: usize, _n: usize) -> i32 { fail(1) }
        [full] fn WTSFreeMemory(p: usize) { heap::free(p) }
    }


    api! { oleaut "oleaut32.dll";
        [full] fn SysAllocString(s: *const u16) -> usize { if s.is_null() { 0 } else { bstr(&wide(s)) } }
        [full] fn SysFreeString(p: usize) { if p != 0 { heap::free(p - 8) } }
        [full] fn SysStringLen(p: usize) -> u32 { if p == 0 { 0 } else { *((p - 4) as *const u32) / 2 } }
        [full] fn VariantInit(p: *mut [u64; 3]) { *p = [0; 3] }
        [partial "arrays are refused" cb] fn VariantClear(p: *mut [u64; 3]) -> u32 {
            let (t, v) = ((*p)[0] as u16, (*p)[1] as usize);
            match t { 8 => SysFreeString(v), 9 | 13 => if v != 0 { method(v, 2, &[]); }, t if t & 0x6000 == 0x2000 => return 0x8002_0008, _ => {} }
            *p = [0; 3];
            OK
        }
    }
    unsafe fn bstr(s: &str) -> usize {
        let v = crate::dll::to_wide(s);
        let p = heap::alloc(v.len() * 2 + 8, true);
        *((p + 4) as *mut u32) = (v.len() * 2 - 2) as u32;
        std::ptr::copy_nonoverlapping(v.as_ptr(), (p + 8) as *mut u16, v.len());
        p + 8
    }

    /// (procedure, id, data) by window, newest first, with the original one.
    type Subclasses = HashMap<usize, (usize, Vec<(usize, usize, usize)>)>;
    static SUBCLASSES: Mutex<Option<Subclasses>> = Mutex::new(None);
    thread_local! { static DEPTH: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) }; }

    unsafe fn next(h: usize, i: usize, m: u32, w: usize, l: isize) -> isize {
        let Some((old, sub)) = SUBCLASSES.lock().unwrap().as_ref().and_then(|s| s.get(&h).map(|(o, v)| (*o, v.get(i).copied()))) else { return user::default(h, m, w, l, true) };
        let Some((f, id, data)) = sub else { return msg::call(old, h, m, w, l) };
        DEPTH.with_borrow_mut(|d| d.push((h, i)));
        let r = abi::call_pe_n(f, &[h, m as usize, w, l as usize, id, data]) as isize;
        DEPTH.with_borrow_mut(|d| d.pop());
        r
    }

    api! { comctl "comctl32.dll";
        [full cb] fn SubclassProcedure(h: usize, m: u32, w: usize, l: isize) -> isize {
            let r = next(h, 0, m, w, l);
            if m == 0x82 { SUBCLASSES.lock().unwrap().as_mut().and_then(|s| s.remove(&h)); }
            r
        }
        [full cb] fn SetWindowSubclass(h: usize, f: usize, id: usize, data: usize) -> i32 {
            let Some(old) = user::with(h, |w| w.proc) else { return 0 };
            let first = {
                let mut s = SUBCLASSES.lock().unwrap();
                let s = s.get_or_insert_with(HashMap::new);
                let first = !s.contains_key(&h);
                let e = s.entry(h).or_insert_with(|| (old, vec![]));
                match e.1.iter_mut().find(|x| (x.0, x.1) == (f, id)) { Some(x) => x.2 = data, None => e.1.insert(0, (f, id, data)) }
                first
            };
            if first { let t = crate::registry::table(); let p = t.address(t.find("comctl32.dll", "SubclassProcedure").unwrap()); user::with(h, |w| w.proc = p); }
            1
        }
        [full] fn GetWindowSubclass(h: usize, f: usize, id: usize, out: *mut usize) -> i32 {
            let d = SUBCLASSES.lock().unwrap().as_ref().and_then(|s| s.get(&h)?.1.iter().find(|x| (x.0, x.1) == (f, id)).map(|x| x.2));
            if !out.is_null() { *out = d.unwrap_or(0) }
            d.is_some() as i32
        }
        [full] fn RemoveWindowSubclass(h: usize, f: usize, id: usize) -> i32 {
            let mut s = SUBCLASSES.lock().unwrap();
            let Some(e) = s.as_mut().and_then(|s| s.get_mut(&h)) else { return 0 };
            let n = e.1.len();
            e.1.retain(|x| (x.0, x.1) != (f, id));
            (e.1.len() != n) as i32
        }
        [full cb] fn DefSubclassProc(h: usize, m: u32, w: usize, l: isize) -> isize {
            let i = DEPTH.with_borrow(|d| d.iter().rev().find(|x| x.0 == h).map_or(0, |x| x.1 + 1));
            next(h, i, m, w, l)
        }
    }

    api! { version "version.dll";
        [partial "version resources are not read; programs treat it as a file without one"] fn GetFileVersionInfoSizeW(_n: usize, h: *mut u32) -> u32 { if !h.is_null() { *h = 0 } fail(1812) as u32 }
        [partial "version resources are not read; programs treat it as a file without one"] fn GetFileVersionInfoSizeExW(_f: u32, _n: usize, h: *mut u32) -> u32 { if !h.is_null() { *h = 0 } fail(1812) as u32 }
        [partial "version resources are not read; programs treat it as a file without one"] fn GetFileVersionInfoW(_n: usize, _h: u32, _l: u32, _p: usize) -> i32 { fail(1812) }
        [partial "version resources are not read; programs treat it as a file without one"] fn GetFileVersionInfoExW(_f: u32, _n: usize, _h: u32, _l: u32, _p: usize) -> i32 { fail(1812) }
        [partial "version resources are not read; programs treat it as a file without one"] fn VerQueryValueW(_b: usize, _s: usize, _p: usize, _n: usize) -> i32 { fail(1812) }
    }
    api! { userenv "userenv.dll";
        [full] fn GetUserProfileDirectoryW(_t: usize, out: *mut u16, n: *mut u32) -> i32 {
            let h = crate::dll::system::env("USERPROFILE").unwrap_or_default();
            let r = give_wide(&h, out, *n);
            let ok = r < *n;
            *n = h.len() as u32 + 1;
            if ok { 1 } else { fail(122) }
        }
    }
    api! { mpr "mpr.dll";
        [full] fn WNetGetUniversalNameW(_p: usize, _l: u32, _b: usize, _n: usize) -> u32 { 2250 }
    }
    api! { netapi "netapi32.dll";
        [optional "no network shares are listed"] fn NetShareEnum(_s: usize, _l: u32, b: *mut usize, _p: u32, r: *mut u32, t: *mut u32, _h: usize) -> u32 { (*b, *r, *t) = (0, 0, 0); 2114 }
        [full] fn NetApiBufferFree(_p: usize) -> u32 { 0 }
    }
    api! { shlwapi "shlwapi.dll";
        [full] fn PathFindFileNameW(p: *const u16) -> *const u16 {
            let (mut r, mut q) = (p, p);
            while *q != 0 { if matches!(*q, 0x5c | 0x2f | 0x3a) && !matches!(*q.add(1), 0 | 0x5c | 0x2f) { r = q.add(1) } q = q.add(1) }
            r
        }
        [full] fn PathFindExtensionW(p: *const u16) -> *const u16 {
            let (mut dot, mut q) = (std::ptr::null(), p);
            while *q != 0 { match *q { 0x2e => dot = q, 0x5c | 0x20 => dot = std::ptr::null(), _ => {} } q = q.add(1) }
            if dot.is_null() { q } else { dot }
        }
        [optional "no programs are registered for file types"] fn AssocQueryStringW(_f: u32, _s: u32, _a: usize, _e: usize, _o: usize, _n: usize) -> u32 { 0x8007_0483 }
    }
    api! { wininet "wininet.dll";
        [full] fn InternetGetConnectedState(f: *mut u32, _r: u32) -> i32 { if !f.is_null() { *f = 0x12 } 1 }
    }
    api! { powrprof "powrprof.dll";
        [optional "processor power states are not reported"] fn CallNtPowerInformation(_l: u32, _i: usize, _in: u32, _o: usize, _on: u32) -> u32 { 0xc000_0002 }
    }
    pub fn all() -> Vec<crate::registry::Export> {
        [shell32, uxtheme, dwmapi, shcore, imm32, wtsapi, oleaut, comctl, version, userenv, mpr, netapi, shlwapi, wininet, powrprof].into_iter().flat_map(|f| f()).collect()
    }
}

