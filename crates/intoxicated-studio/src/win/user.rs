//! user32: classes and windows.
//!
//! Every window except message-only ones is an X window with the same
//! rectangle. The window manager draws frames, so there is no non-client area
//! unless the program makes one in WM_NCCALCSIZE.

use super::gdi::{self, intersect, is_empty, unite, Rect, Target};
use super::x11::{self, x};
use super::{keys, msg};
use crate::dll::{fail, narrow, wide};
use crate::{abi, object};
use crate::{api, teb, trace, warn_once};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::render::ConnectionExt as _;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, *};
use x11rb::wrapper::ConnectionExt as _;

pub const DESKTOP: usize = 0x10000;
const MESSAGE_ONLY: usize = -3isize as usize;

pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
const WS_DISABLED: u32 = 0x0800_0000;
const WS_CAPTION: u32 = 0x00c0_0000;
const WS_THICKFRAME: u32 = 0x0004_0000;
const WS_MINIMIZE: u32 = 0x2000_0000;
const WS_MAXIMIZE: u32 = 0x0100_0000;
const EX_TOPMOST: u32 = 8;
const EX_TRANSPARENT: u32 = 0x20;
const EX_TOOLWINDOW: u32 = 0x80;
const EX_NOACTIVATE: u32 = 0x0800_0000;

pub struct Class {
    pub name: String,
    pub proc: usize,
    pub style: u32,
    class_extra: i32,
    window_extra: i32,
    instance: usize,
    icon: usize,
    icon_small: usize,
    cursor: usize,
    background: usize,
    atom: u16,
    unicode: bool,
}

pub struct Window {
    pub class: Arc<Class>,
    /// 0 for top-level windows.
    pub parent: usize,
    owner: usize,
    pub style: u32,
    pub ex: u32,
    id: usize,
    user: usize,
    instance: usize,
    extra: Vec<u8>,
    pub proc: usize,
    unicode: bool,
    /// In the parent's client area, or on the screen.
    rect: Rect,
    /// The client area inside the window.
    client: Rect,
    pub tid: u32,
    pub xid: u32,
    argb: bool,
    /// Not managed by the window manager: menus, tooltips, splash screens.
    popup: bool,
    text: String,
    props: HashMap<String, usize>,
    dirty: Rect,
    erase: bool,
    /// Where it goes when it is restored.
    normal: Rect,
    /// Topmost first.
    children: Vec<usize>,
    xcursor: u32,
    /// The program calculates its own frame, so the manager draws none.
    own_frame: bool,
    asked_default: bool,
    mapped: bool,
    /// Counts pictures the program presented here, and what waits for one.
    presented: u32,
    waiting: u32,
}

#[derive(Default)]
struct All {
    map: HashMap<usize, Window>,
    xids: HashMap<u32, usize>,
    /// Top-level windows, topmost first.
    top: Vec<usize>,
    next: usize,
}

static ALL: Mutex<Option<All>> = Mutex::new(None);
static CLASSES: Mutex<Vec<Arc<Class>>> = Mutex::new(Vec::new());

struct Guard(MutexGuard<'static, Option<All>>);
impl std::ops::Deref for Guard { type Target = All; fn deref(&self) -> &All { self.0.as_ref().unwrap() } }
impl std::ops::DerefMut for Guard { fn deref_mut(&mut self) -> &mut All { self.0.as_mut().unwrap() } }

fn all() -> Guard {
    let mut g = ALL.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(|| All { next: DESKTOP + 0x10, ..All::default() });
    Guard(g)
}

/// Runs `f` on a window. Must not call into the program.
/// The X window of a window, for other programs.
pub fn native_window(h: usize) -> Option<u32> { with(h, |w| w.xid).filter(|x| *x != 0) }

pub fn with<R>(h: usize, f: impl FnOnce(&mut Window) -> R) -> Option<R> {
    all().map.get_mut(&h).map(f)
}
pub fn by_xid(x: u32) -> Option<(usize, u32)> {
    let a = all();
    let h = *a.xids.get(&x)?;
    Some((h, a.map.get(&h)?.tid))
}
pub fn unmanaged(x: u32) -> bool {
    let a = all();
    a.xids.get(&x).and_then(|h| a.map.get(h)).is_some_and(|w| w.popup)
}

pub fn is_child(p: usize, mut h: usize) -> bool {
    let a = all();
    while let Some(w) = a.map.get(&h) {
        if w.parent == 0 { return false }
        if w.parent == p { return true }
        h = w.parent;
    }
    false
}

/// The top-level window something is in.
pub fn root(mut h: usize) -> usize {
    let a = all();
    while let Some(w) = a.map.get(&h) {
        if w.parent == 0 || w.parent == MESSAGE_ONLY { return h }
        h = w.parent;
    }
    0
}

fn origin(a: &All, mut h: usize) -> (i32, i32) {
    let mut o = (0, 0);
    while let Some(w) = a.map.get(&h) {
        o = (o.0 + w.rect[0], o.1 + w.rect[1]);
        h = w.parent;
        if let Some(p) = a.map.get(&h) { o = (o.0 + p.client[0], o.1 + p.client[1]) }
    }
    o
}
/// Screen position of a window's client area.
pub fn client_origin(h: usize) -> (i32, i32) {
    let a = all();
    let Some(w) = a.map.get(&h) else { return (0, 0) };
    let o = origin(&a, h);
    (o.0 + w.client[0], o.1 + w.client[1])
}
fn screen_rect(h: usize) -> Option<Rect> {
    if h == DESKTOP { let s = x().size; return Some([0, 0, s.0 as i32, s.1 as i32]) }
    let a = all();
    let w = a.map.get(&h)?;
    let o = origin(&a, h);
    Some([o.0, o.1, o.0 + w.rect[2] - w.rect[0], o.1 + w.rect[3] - w.rect[1]])
}

fn visible(a: &All, mut h: usize) -> bool {
    while let Some(w) = a.map.get(&h) {
        if w.style & WS_VISIBLE == 0 || w.parent == MESSAGE_ONLY { return false }
        if w.parent == 0 { return w.style & WS_MINIMIZE == 0 }
        h = w.parent;
    }
    false
}

/// A window of the thread that needs painting.
pub fn dirty(tid: u32, f: impl Fn(usize) -> bool) -> Option<usize> {
    // Matching may look at windows, so the list is taken first.
    let l: Vec<usize> = { let a = all(); a.map.iter().filter(|(h, w)| w.tid == tid && !is_empty(w.dirty) && visible(&a, **h)).map(|(h, _)| *h).collect() };
    // Parents before their children, which is creation order in practice.
    l.into_iter().filter(|h| f(*h)).min()
}

pub fn expose(xid: u32, r: Rect) {
    let mut a = all();
    let Some(h) = a.xids.get(&xid).copied() else { return };
    let w = a.map.get_mut(&h).unwrap();
    let r = [r[0] - w.client[0], r[1] - w.client[1], r[2] - w.client[0], r[3] - w.client[1]];
    w.dirty = unite(w.dirty, r);
    w.erase = true;
    let t = w.tid;
    drop(a);
    msg::wake(t);
}

pub fn invalidate(h: usize, r: Option<Rect>, erase: bool, deep: bool) -> bool {
    let kids = with(h, |w| {
        let c = [0, 0, w.client[2] - w.client[0], w.client[3] - w.client[1]];
        w.dirty = unite(w.dirty, r.map_or(c, |r| intersect(r, c)));
        w.erase |= erase;
        msg::wake(w.tid);
        if deep { w.children.clone() } else { vec![] }
    });
    let Some(kids) = kids else { return false };
    kids.into_iter().for_each(|k| { invalidate(k, None, erase, true); });
    true
}

// ---- classes ---------------------------------------------------------------

fn find_class(name: &str) -> Option<Arc<Class>> {
    let atom = name.strip_prefix('#').and_then(|n| n.parse::<u16>().ok());
    CLASSES.lock().unwrap().iter().find(|c| atom.map_or(c.name.eq_ignore_ascii_case(name), |a| c.atom == a)).cloned()
}

/// A class or menu name, which may be a number instead of text.
unsafe fn name_w(p: *const u16) -> String { if (p as usize) < 0x10000 { format!("#{}", p as usize) } else { wide(p) } }
unsafe fn name_a(p: *const i8) -> String { if (p as usize) < 0x10000 { format!("#{}", p as usize) } else { narrow(p) } }

unsafe fn register(p: *const u8, ex: bool, unicode: bool) -> u16 {
    // WNDCLASSEX starts with a size where WNDCLASS has the style; everything
    // after that is at the same place.
    let q = |n: usize| *(p.add(8 + 8 * n) as *const usize);
    let style = *(p.add(if ex { 4 } else { 0 }) as *const u32);
    let [extra_c, extra_w] = *(p.add(16) as *const [i32; 2]);
    let name = if unicode { name_w(q(7) as *const u16) } else { name_a(q(7) as *const i8) };
    if name.is_empty() { return fail(87) as u16 }
    if find_class(&name).is_some() { return fail(1410) as u16 }
    let mut l = CLASSES.lock().unwrap();
    let atom = 0xc100 + l.len() as u16;
    trace!("window", "class {name}");
    l.push(Arc::new(Class {
        name, proc: q(0), style, class_extra: extra_c, window_extra: extra_w, instance: q(2), icon: q(3), icon_small: if ex { q(8) } else { 0 },
        cursor: q(4), background: q(5), atom, unicode,
    }));
    atom
}

unsafe fn class_info(name: &str, p: *mut u8, ex: bool) -> i32 {
    let Some(c) = find_class(name) else { return fail(1411) };
    *(p.add(if ex { 4 } else { 0 }) as *mut u32) = c.style;
    let q = |n: usize, v: usize| *(p.add(8 + 8 * n) as *mut usize) = v;
    q(0, c.proc);
    *(p.add(16) as *mut [i32; 2]) = [c.class_extra, c.window_extra];
    q(2, c.instance);
    q(3, c.icon);
    q(4, c.cursor);
    q(5, c.background);
    q(6, 0);
    if ex { q(8, c.icon_small) }
    c.atom as i32
}

// ---- creation and destruction ----------------------------------------------

struct New { ex: u32, class: String, text: usize, unicode: bool, style: u32, pos: [i32; 4], parent: usize, menu: usize, instance: usize, param: usize }

unsafe fn create(n: New) -> usize {
    let Some(c) = find_class(&n.class) else {
        warn_once!("window class {} is not registered", n.class);
        return fail(1407) as usize;
    };
    let text = if n.text == 0 { String::new() } else if n.unicode { name_w(n.text as *const u16) } else { name_a(n.text as *const i8) };
    let child = n.style & WS_CHILD != 0;
    let silent = n.parent == MESSAGE_ONLY;
    let (parent, owner) = if silent { (MESSAGE_ONLY, 0) } else if child { (n.parent, 0) } else { (0, root(n.parent)) };
    if child && with(parent, |_| ()).is_none() && !silent { return fail(1406) as usize }
    let [mut px, mut py, mut w, mut h] = n.pos;
    if w == i32::MIN {
        let a = work_area(&monitor_at((0, 0)));
        (w, h) = ((a[2] - a[0]) * 3 / 4, (a[3] - a[1]) * 3 / 4);
    }
    if px == i32::MIN {
        let a = work_area(&monitor_at(msg::CURSOR.load()));
        (px, py) = (a[0] + (a[2] - a[0] - w).max(0) / 2, a[1] + (a[3] - a[1] - h).max(0) / 2);
    }
    let (w, h) = (w.max(0), h.max(0));
    let tid = teb::tid();
    msg::mine();
    // A caption or a sizing border means the manager looks after it.
    // Menus and tool tips bypass the window manager. A popup with a system
    // menu or window buttons is a main window that draws its own frame.
    let main = n.style & 0x000b_0000 != 0 || n.ex & 0x4_0000 != 0;
    let popup = !child && !main && n.style & WS_CAPTION != WS_CAPTION && n.style & WS_THICKFRAME == 0 && (n.style & WS_POPUP != 0 || n.ex & EX_TOOLWINDOW != 0);
    // What is inside a transparent window has to be able to be transparent.
    let argb = !silent && if child { with(parent, |p| p.argb) == Some(true) } else { popup && x().argb.is_some() };
    let r = [px, py, px + w, py + h];
    let mut style = n.style & !WS_VISIBLE;
    if !child && style & WS_POPUP == 0 { style |= WS_CAPTION }
    let hwnd = {
        let mut a = all();
        a.next += 2;
        let hwnd = a.next;
        a.map.insert(hwnd, Window {
            parent, owner, style, ex: n.ex, id: n.menu, user: 0, instance: n.instance, extra: vec![0; c.window_extra.max(0) as usize + 8],
            proc: c.proc, unicode: c.unicode, rect: r, client: [0, 0, w, h], tid, xid: 0, argb, popup, text: text.clone(), props: HashMap::new(), dirty: [0; 4],
            erase: true, normal: r, children: vec![], xcursor: 0, own_frame: false, asked_default: false, mapped: false, presented: 0, waiting: 0, class: c.clone(),
        });
        if parent == 0 { a.top.insert(0, hwnd) } else if let Some(p) = a.map.get_mut(&parent) { p.children.insert(0, hwnd) }
        hwnd
    };
    if !silent { x_create(hwnd) }
    let (tw, ta) = (crate::dll::to_wide(&text), std::ffi::CString::new(text.clone()).unwrap_or_default());
    let (cw, ca) = (crate::dll::to_wide(&c.name), std::ffi::CString::new(c.name.clone()).unwrap_or_default());
    let mut cs = [0usize; 10];
    cs[0] = n.param;
    cs[1] = n.instance;
    cs[2] = n.menu;
    cs[3] = n.parent;
    cs[4] = h as u32 as usize | (w as u32 as usize) << 32;
    cs[5] = py as u32 as usize | (px as u32 as usize) << 32;
    cs[6] = n.style as usize;
    (cs[7], cs[8]) = if c.unicode { (tw.as_ptr() as usize, cw.as_ptr() as usize) } else { (ta.as_ptr() as usize, ca.as_ptr() as usize) };
    cs[9] = n.ex as usize;
    let csp = cs.as_ptr() as isize;
    trace!("window", "create {hwnd:#x} {} \"{text}\" style {:#x} ex {:#x} parent {:#x} at {r:?}", c.name, n.style, n.ex, n.parent);
    if !child && !silent {
        let mut m = minmax(hwnd);
        msg::send(hwnd, 0x24, 0, m.as_mut_ptr() as isize);
    }
    if msg::send(hwnd, 0x81, 0, csp) == 0 {
        destroy(hwnd);
        return 0;
    }
    if !silent { frame(hwnd, None) }
    if msg::send(hwnd, 1, 0, csp) == -1 {
        destroy(hwnd);
        return 0;
    }
    if silent { return hwnd }
    if with(hwnd, |_| ()).is_none() { return 0 }
    size_messages(hwnd, true, true);
    if child && n.ex & 4 == 0 { msg::send(parent, 0x210, 1 | (n.menu & 0xffff) << 16, hwnd as isize); }
    if n.style & WS_VISIBLE != 0 {
        show(hwnd, if n.style & WS_MAXIMIZE != 0 { 3 } else if n.style & WS_MINIMIZE != 0 { 2 } else { 5 });
    }
    hwnd
}

fn events() -> EventMask {
    EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION | EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW
}

fn x_create(h: usize) {
    let x = x();
    let Some((r, parent, popup, argb, text)) = with(h, |w| (w.rect, w.parent, w.popup, w.argb, w.text.clone())) else { return };
    let (px, off) = if parent == 0 { (x.root, (0, 0)) } else { with(parent, |p| (p.xid, (p.client[0], p.client[1]))).unwrap_or((x.root, (0, 0))) };
    let id = x.c.generate_id().unwrap_or(0);
    let mut a = CreateWindowAux::new().event_mask(if parent == 0 { events() | EventMask::KEY_PRESS | EventMask::KEY_RELEASE | EventMask::FOCUS_CHANGE | EventMask::PROPERTY_CHANGE } else { events() })
        .bit_gravity(Gravity::NORTH_WEST).override_redirect(popup as u32).background_pixel(0);
    let (depth, visual) = match (argb, x.argb) { (true, Some((v, m))) => { a = a.colormap(m).border_pixel(0).background_pixel(0); (32, v) } _ => (x11rb::COPY_DEPTH_FROM_PARENT, x11rb::COPY_FROM_PARENT) };
    // What a popup has not painted yet must not show as black.
    if popup && !argb { a.background_pixel = None; a = a.background_pixmap(x11rb::NONE) }
    // Children of an ordinary window use the screen's format.
    let (depth, visual) = if parent != 0 && !argb { a = a.border_pixel(0).colormap(x.c.setup().roots[0].default_colormap); (x.depth, x.visual) } else { (depth, visual) };
    let _ = x.c.create_window(depth, id, px, (r[0] + off.0) as i16, (r[1] + off.1) as i16, (r[2] - r[0]).max(1) as u16, (r[3] - r[1]).max(1) as u16, 0, WindowClass::INPUT_OUTPUT, visual, &a);
    { let mut a = all(); a.xids.insert(id, h); a.map.get_mut(&h).unwrap().xid = id; }
    // X forgets what is below a menu, and the program needs a while to draw
    // it again. This has the server keep the whole picture, as a compositor
    // would.
    if parent == 0 && !popup && !x11::composited() { let _ = x.c.composite_redirect_window(id, Redirect::AUTOMATIC); }
    if parent == 0 {
        x11::set_atoms(id, x.atoms.WM_PROTOCOLS, &[x.atoms.WM_DELETE_WINDOW, x.atoms._NET_WM_PING]);
        x11::set_cardinals(id, x.atoms._NET_WM_PID, AtomEnum::CARDINAL, &[std::process::id()]);
        let _ = x.c.change_property8(PropMode::REPLACE, id, AtomEnum::WM_CLASS, AtomEnum::STRING, b"intoxicated-studio\0Intoxicated Studio\0");
        title(id, &text);
        hints(h);
    }
    x11::flush();
}

fn title(xid: u32, t: &str) {
    let x = x();
    let _ = x.c.change_property8(PropMode::REPLACE, xid, x.atoms._NET_WM_NAME, x.atoms.UTF8_STRING, t.as_bytes());
    let _ = x.c.change_property8(PropMode::REPLACE, xid, AtomEnum::WM_NAME, x.atoms.UTF8_STRING, t.as_bytes());
    x11::flush();
}

/// Tells the window manager what kind of window this is.
fn hints(h: usize) {
    let x = x();
    let Some((xid, style, ex, owner, popup, own, r)) = with(h, |w| (w.xid, w.style, w.ex, w.owner, w.popup, w.own_frame, w.rect)) else { return };
    if xid == 0 || with(h, |w| w.parent) != Some(0) { return }
    let a = &x.atoms;
    let kind = if popup { if ex & EX_TRANSPARENT != 0 { a._NET_WM_WINDOW_TYPE_TOOLTIP } else { a._NET_WM_WINDOW_TYPE_POPUP_MENU } } else if owner != 0 { a._NET_WM_WINDOW_TYPE_DIALOG } else { a._NET_WM_WINDOW_TYPE_NORMAL };
    x11::set_atoms(xid, a._NET_WM_WINDOW_TYPE, &[kind]);
    if let Some(o) = with(owner, |w| w.xid).filter(|o| *o != 0) { x11::set_cardinals(xid, AtomEnum::WM_TRANSIENT_FOR.into(), AtomEnum::WINDOW, &[o]) }
    let decorated = style & WS_CAPTION == WS_CAPTION && !own;
    x11::set_cardinals(xid, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, &[2, 0, decorated as u32, 0, 0]);
    // WM_NORMAL_HINTS: a window without a sizing border has one size.
    let (w, hh) = ((r[2] - r[0]).max(1) as u32, (r[3] - r[1]).max(1) as u32);
    let mut n = [0u32; 18];
    n[0] = 1 | 2 | 4 | 8;
    n[1..5].copy_from_slice(&[r[0] as u32, r[1] as u32, w, hh]);
    if style & (WS_THICKFRAME | WS_POPUP) == 0 { n[0] |= 16 | 32; n[5..9].copy_from_slice(&[w, hh, w, hh]) }
    x11::set_cardinals(xid, AtomEnum::WM_NORMAL_HINTS.into(), AtomEnum::WM_SIZE_HINTS, &n);
    // WM_HINTS: takes the focus, starts minimised or not.
    x11::set_cardinals(xid, AtomEnum::WM_HINTS.into(), AtomEnum::WM_HINTS, &[3, (ex & EX_NOACTIVATE == 0) as u32, if style & WS_MINIMIZE != 0 { 3 } else { 1 }, 0, 0, 0, 0, 0, 0]);
}

pub unsafe fn destroy(h: usize) -> bool {
    let Some((tid, parent, owner, ex, id)) = with(h, |w| (w.tid, w.parent, w.owner, w.ex, w.id)) else { return fail(1400) != 0 };
    if tid != teb::tid() { return fail(5) != 0 }
    trace!("window", "destroy {h:#x}");
    let q = msg::mine();
    if parent != 0 && parent != MESSAGE_ONLY && ex & 4 == 0 { msg::send(parent, 0x210, 2 | (id & 0xffff) << 16, h as isize); }
    if with(h, |w| w.style & WS_VISIBLE != 0) == Some(true) { show(h, 0); }
    // Windows it owns go first.
    let owned: Vec<usize> = all().map.iter().filter(|(_, w)| w.owner == h && w.tid == tid).map(|(k, _)| *k).collect();
    for o in owned { destroy(o); }
    if q.active() == h {
        q.set_active(0);
        let next = if owner != 0 && with(owner, |w| w.style & WS_VISIBLE != 0) == Some(true) { owner } else { 0 };
        if next != 0 { activate(next, false) }
    }
    let f = q.focus();
    if f == h || is_child(h, f) { q.set_focus(0); }
    end(h);
    true
}

unsafe fn end(h: usize) {
    msg::send(h, 2, 0, 0);
    for k in with(h, |w| w.children.clone()).unwrap_or_default() { end(k) }
    msg::send(h, 0x82, 0, 0);
    raw_forget(h);
    msg::mine().forget(h);
    let mut a = all();
    let Some(w) = a.map.remove(&h) else { return };
    a.xids.remove(&w.xid);
    a.top.retain(|x| *x != h);
    if let Some(p) = a.map.get_mut(&w.parent) { p.children.retain(|x| *x != h) }
    drop(a);
    if w.xid != 0 { let _ = x().c.destroy_window(w.xid); x11::flush(); }
}

// ---- geometry ----------------------------------------------------------------

fn minmax(h: usize) -> [i32; 10] {
    let m = monitor_at(screen_rect(h).map_or((0, 0), |r| (r[0], r[1])));
    let a = work_area(&m);
    // reserved, maximised size, maximised position, minimum and maximum tracking size
    [0, 0, a[2] - a[0], a[3] - a[1], a[0] - m.0[0], a[1] - m.0[1], 1, 1, 32767, 32767]
}

/// Asks the program for its client area.
unsafe fn frame(h: usize, pos: Option<&[usize; 5]>) {
    let Some((r, old)) = with(h, |w| { w.asked_default = false; (w.rect, w.client) }) else { return };
    let mut p = [0i32; 16];
    p[..4].copy_from_slice(&r);
    p[4..8].copy_from_slice(&r);
    p[8..12].copy_from_slice(&[r[0] + old[0], r[1] + old[1], r[0] + old[2], r[1] + old[3]]);
    *(p.as_mut_ptr().add(12) as *mut usize) = pos.map_or(0, |p| p.as_ptr() as usize);
    msg::send(h, 0x83, pos.is_some() as usize, p.as_mut_ptr() as isize);
    let changed = with(h, |w| {
        w.client = [p[0] - r[0], p[1] - r[1], (p[2] - r[0]).max(p[0] - r[0]), (p[3] - r[1]).max(p[1] - r[1])];
        // A program that answers without the default handling draws its own.
        let own = pos.is_some() && !w.asked_default;
        let c = own != w.own_frame && w.parent == 0 && !w.popup && pos.is_some();
        if c { w.own_frame = own }
        c
    });
    if changed == Some(true) { trace!("window", "{h:#x} draws its own frame: {:?}", with(h, |w| w.own_frame)); hints(h) }
}

unsafe fn size_messages(h: usize, sized: bool, moved: bool) {
    let Some((c, style, r)) = with(h, |w| (w.client, w.style, w.rect)) else { return };
    if sized {
        let how = if style & WS_MINIMIZE != 0 { 1 } else if style & WS_MAXIMIZE != 0 { 2 } else { 0 };
        msg::send(h, 5, how, ((c[3] - c[1]) as isize & 0xffff) << 16 | (c[2] - c[0]) as isize & 0xffff);
    }
    if moved { msg::send(h, 3, 0, ((r[1] + c[1]) as isize & 0xffff) << 16 | (r[0] + c[0]) as isize & 0xffff); }
}

const NOSIZE: u32 = 1;
const NOMOVE: u32 = 2;
const NOZORDER: u32 = 4;
const NOREDRAW: u32 = 8;
const NOACTIVATE: u32 = 0x10;
const FRAMECHANGED: u32 = 0x20;
const SHOW: u32 = 0x40;
const HIDE: u32 = 0x80;
const NOSENDCHANGING: u32 = 0x400;

/// SetWindowPos. `from_x`: the server already did it.
pub unsafe fn place(h: usize, after: usize, pos: [i32; 4], flags: u32, from_x: bool) -> bool {
    let Some((old, old_client, parent, xid)) = with(h, |w| (w.rect, w.client, w.parent, w.xid)) else { return fail(1400) != 0 };
    let mut f = flags;
    // WINDOWPOS: hwnd, insert after, x, y, cx, cy, flags
    let mut p = [h, after, pos[0] as u32 as usize | (pos[1] as u32 as usize) << 32, pos[2] as u32 as usize | (pos[3] as u32 as usize) << 32, f as usize];
    if f & NOMOVE != 0 { p[2] = old[0] as u32 as usize | (old[1] as u32 as usize) << 32 }
    if f & NOSIZE != 0 { p[3] = (old[2] - old[0]) as u32 as usize | ((old[3] - old[1]) as u32 as usize) << 32 }
    if f & NOSENDCHANGING == 0 && !from_x {
        msg::send(h, 0x46, 0, p.as_mut_ptr() as isize);
        f = p[4] as u32;
    }
    let n = [p[2] as i32, (p[2] >> 32) as i32, p[3] as i32, (p[3] >> 32) as i32];
    let mut r = old;
    if f & NOMOVE == 0 { let (w, hh) = (r[2] - r[0], r[3] - r[1]); r = [n[0], n[1], n[0] + w, n[1] + hh] }
    if f & NOSIZE == 0 { r[2] = r[0] + n[2].max(0); r[3] = r[1] + n[3].max(0) }
    let sized = (r[2] - r[0], r[3] - r[1]) != (old[2] - old[0], old[3] - old[1]);
    let moved = (r[0], r[1]) != (old[0], old[1]);
    if !sized { f |= NOSIZE } else { f &= !NOSIZE }
    if !moved { f |= NOMOVE } else { f &= !NOMOVE }
    let restored = with(h, |w| { w.rect = r; let keep = w.style & (WS_MAXIMIZE | WS_MINIMIZE) == 0; if keep { w.normal = r } keep }).unwrap_or(false);
    if sized || f & FRAMECHANGED != 0 {
        let q = [h, after, r[0] as u32 as usize | (r[1] as u32 as usize) << 32, (r[2] - r[0]) as u32 as usize | ((r[3] - r[1]) as u32 as usize) << 32, f as usize];
        frame(h, Some(&q));
    }
    if xid != 0 && !from_x && (sized || moved) {
        let off = with(parent, |p| (p.client[0], p.client[1])).unwrap_or((0, 0));
        let mut c = ConfigureWindowAux::new();
        if moved { c = c.x(r[0] + off.0).y(r[1] + off.1) }
        if sized { c = c.width((r[2] - r[0]).max(1) as u32).height((r[3] - r[1]).max(1) as u32) }
        if restored && parent == 0 { hints(h) }
        let _ = x().c.configure_window(xid, &c);
    }
    if f & NOZORDER == 0 && !from_x { stack(h, after) }
    if f & SHOW != 0 && f & HIDE == 0 { set_visible(h, true) }
    if f & HIDE != 0 { set_visible(h, false) }
    x11::flush();
    if parent == 0 && f & (NOACTIVATE | HIDE) == 0 && !from_x && with(h, |w| w.style & WS_VISIBLE != 0) == Some(true) { activate(h, true) }
    let client = with(h, |w| w.client).unwrap_or(old_client);
    let same = |a: Rect, b: Rect| (a[2] - a[0], a[3] - a[1]) == (b[2] - b[0], b[3] - b[1]);
    if same(client, old_client) { f |= 0x800 }
    if (r[0] + client[0], r[1] + client[1]) == (old[0] + old_client[0], old[1] + old_client[1]) { f |= 0x1000 }
    if f & 0x800 == 0 && f & NOREDRAW == 0 && with(h, |w| w.class.style & 3 != 0) == Some(true) { invalidate(h, None, true, false); }
    // The common "nothing happened" case sends nothing.
    if sized || moved || f & (SHOW | HIDE | FRAMECHANGED) != 0 || f & NOZORDER == 0 {
        let q = [h, after, r[0] as u32 as usize | (r[1] as u32 as usize) << 32, (r[2] - r[0]) as u32 as usize | ((r[3] - r[1]) as u32 as usize) << 32, f as usize];
        msg::send(h, 0x47, 0, q.as_ptr() as isize);
    }
    true
}

fn stack(h: usize, after: usize) {
    let mut a = all();
    let Some((parent, popup)) = a.map.get(&h).map(|w| (w.parent, w.popup)) else { return };
    if after == -1isize as usize { a.map.get_mut(&h).unwrap().ex |= EX_TOPMOST }
    if after == -2isize as usize { a.map.get_mut(&h).unwrap().ex &= !EX_TOPMOST }
    let sibling = a.map.get(&after).map(|w| w.xid);
    let list = if parent == 0 { &mut a.top } else { match a.map.get_mut(&parent) { Some(p) => &mut p.children, None => return } };
    list.retain(|x| *x != h);
    let i = match after { 1 => list.len(), 0 => 0, a if a >= -2isize as usize => 0, a => list.iter().position(|x| *x == a).map_or(0, |i| i + 1) };
    list.insert(i, h);
    let xid = a.map[&h].xid;
    drop(a);
    if xid == 0 { return }
    let c = match (after, sibling) {
        (1, _) => ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
        (_, Some(s)) if parent != 0 || popup => ConfigureWindowAux::new().sibling(s).stack_mode(StackMode::BELOW),
        _ => ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    };
    let _ = x().c.configure_window(xid, &c);
}

/// Whether a child fills a transparent window. The child's picture is the
/// window then, and what the window paints itself is only a placeholder.
pub fn covered(h: usize) -> bool {
    let a = all();
    let Some(w) = a.map.get(&h).filter(|w| w.argb && w.popup) else { return false };
    let (x, y) = (w.client[2] - w.client[0], w.client[3] - w.client[1]);
    w.children.iter().filter_map(|c| a.map.get(c)).any(|c| c.argb && c.rect[0] <= 0 && c.rect[1] <= 0 && c.rect[2] >= x && c.rect[3] >= y)
}

pub fn transparent(h: usize) -> bool { with(h, |w| w.argb) == Some(true) }

/// A picture for this window is on its way to the screen.
pub fn presented(h: usize) { with(h, |w| w.presented += 1); }

/// Without a compositor nobody blends a transparent window, and its shadow
/// would be a black frame. Such a window stays off the screen until its first
/// picture is there, and appears cut to the outline of that.
fn hold(h: usize, xid: u32) {
    if x11::composited() { return }
    let Some(turn) = with(h, |w| { w.waiting += 1; w.waiting }) else { return };
    let c = &x().c;
    let _ = c.shape_mask(shape::SO::SET, shape::SK::BOUNDING, xid, 0, 0, x11rb::NONE);
    // Redirected by hand: the window draws as ever, but nobody shows it.
    let _ = c.composite_redirect_window(xid, Redirect::MANUAL);
    std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(3);
        let mut last = Vec::new();
        loop {
            std::thread::sleep(Duration::from_millis(8));
            let Some((visible, now, r, drawn)) = ({
                let a = all();
                a.map.get(&h).map(|w| (w.style & WS_VISIBLE != 0, w.waiting, w.rect, w.children.iter().any(|c| a.map.get(c).is_some_and(|c| c.presented > 0))))
            }) else { return };
            // Shown again: that has a watcher of its own.
            if now != turn { return }
            let rows = if drawn { picture(xid, r[2] - r[0], r[3] - r[1]).map(|b| outline(&b, (0, 0), b.w, b.h)).unwrap_or_default() } else { vec![] };
            let steady = !rows.is_empty() && rows.iter().map(|r| (r.x, r.y, r.width)).eq(last.iter().copied());
            if steady { let _ = x().c.shape_rectangles(shape::SO::SET, shape::SK::BOUNDING, ClipOrdering::YX_BANDED, xid, 0, 0, &rows); }
            if steady || !visible || Instant::now() > end {
                trace!("paint", "{h:#x} appears, cut to {} rows, ready {steady}", rows.len());
                // The server copies the picture to the screen by itself.
                let _ = x().c.composite_unredirect_window(xid, Redirect::MANUAL);
                x11::flush();
                return;
            }
            last = rows.iter().map(|r| (r.x, r.y, r.width)).collect();
        }
    });
}

/// The same for a popup that paints itself: it appears with its first paint,
/// so nobody sees it empty or on its way to its place.
fn hold_plain(h: usize, xid: u32) {
    let painted = move |a: &All| a.map.get(&h).map(|w| w.presented + w.children.iter().filter_map(|c| a.map.get(c)).map(|c| c.presented).sum::<u32>());
    // Layered windows are painted while hidden, with an opacity of their own.
    if with(h, |w| w.ex & 0x8_0000 != 0) != Some(false) { return }
    let Some(before) = painted(&all()) else { return };
    let Some(turn) = with(h, |w| { w.waiting += 1; w.waiting }) else { return };
    let (blended, opacity) = (x11::composited(), x().atoms._NET_WM_WINDOW_OPACITY);
    let c = &x().c;
    let _ = if blended { c.change_property32(PropMode::REPLACE, xid, opacity, AtomEnum::CARDINAL, &[0]) } else { c.composite_redirect_window(xid, Redirect::MANUAL) };
    std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            std::thread::sleep(Duration::from_millis(4));
            let Some((visible, now, n)) = ({ let a = all(); a.map.get(&h).map(|w| (w.style & WS_VISIBLE != 0, w.waiting, painted(&a).unwrap_or(0))) }) else { return };
            // Shown again: that has a watcher of its own.
            if now != turn { return }
            if n != before || !visible || Instant::now() > end { break }
        }
        let c = &x().c;
        let _ = if blended { c.delete_property(xid, opacity) } else { c.composite_unredirect_window(xid, Redirect::MANUAL) };
        x11::flush();
    });
}

/// What a redirected window holds, children included.
fn picture(xid: u32, w: i32, h: i32) -> Option<gdi::Bitmap> {
    let c = &x().c;
    let p = c.generate_id().ok()?;
    c.composite_name_window_pixmap(xid, p).ok()?.check().ok()?;
    let b = gdi::grab(p, (0, 0), w, h);
    let _ = c.free_pixmap(p);
    b
}

/// The parts of a picture that are more solid than transparent.
fn outline(b: &gdi::Bitmap, from: (i32, i32), w: i32, h: i32) -> Vec<Rectangle> {
    let mut rows = Vec::new();
    for y in 0..h {
        let mut x0 = -1;
        for x in 0..=w {
            // SAFETY: the caller keeps w and h inside the bitmap.
            let on = x < w && unsafe { b.get(from.0 + x, from.1 + y) } >> 24 > 127;
            if on && x0 < 0 { x0 = x }
            if !on && x0 >= 0 { rows.push(Rectangle { x: x0 as i16, y: y as i16, width: (x - x0) as u16, height: 1 }); x0 = -1 }
        }
    }
    rows
}

fn set_visible(h: usize, on: bool) {
    let Some((xid, was, popup, parent)) = with(h, |w| { let was = w.style & WS_VISIBLE != 0; if on { w.style |= WS_VISIBLE } else { w.style &= !WS_VISIBLE } (w.xid, was, w.popup, w.parent) }) else { return };
    if xid == 0 || was == on { return }
    let c = &x().c;
    if on {
        if parent == 0 { hints(h) }
        if popup { if covered(h) { hold(h, xid) } else { hold_plain(h, xid) } }
        let _ = c.map_window(xid);
        if popup { let _ = c.configure_window(xid, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)); }
    } else {
        let _ = c.unmap_window(xid);
        if parent == 0 && !popup {
            // The manager needs telling when a window withdraws itself.
            let r = x().root;
            let e = UnmapNotifyEvent { response_type: UNMAP_NOTIFY_EVENT, sequence: 0, event: r, window: xid, from_configure: false };
            let _ = c.send_event(false, r, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, e);
        }
    }
    x11::flush();
}

pub unsafe fn show(h: usize, cmd: i32) -> i32 {
    let Some((was, style, parent, xid)) = with(h, |w| (w.style & WS_VISIBLE != 0, w.style, w.parent, w.xid)) else { return fail(1400) };
    trace!("window", "show {h:#x} as {cmd}");
    let quiet = matches!(cmd, 4 | 7 | 8);
    let act = if quiet || parent != 0 { NOACTIVATE } else { 0 };
    if cmd == 0 {
        if !was { return 0 }
        msg::send(h, 0x18, 0, 0);
        place(h, 0, [0; 4], HIDE | NOSIZE | NOMOVE | NOZORDER | NOACTIVATE, false);
        let q = msg::mine();
        if q.active() == h {
            let o = with(h, |w| w.owner).unwrap_or(0);
            if o != 0 && with(o, |w| w.style & WS_VISIBLE != 0) == Some(true) { activate(o, true) } else { deactivate(0) }
        }
        return 1;
    }
    let (add, del) = match cmd {
        3 => (WS_MAXIMIZE, WS_MINIMIZE),
        2 | 6 | 7 | 11 => (WS_MINIMIZE, 0),
        1 | 4 | 9 => (0, if style & WS_MINIMIZE != 0 { WS_MINIMIZE } else { WS_MAXIMIZE }),
        _ => (0, 0),
    };
    let new = (style | add) & !del;
    with(h, |w| w.style = (w.style & !(WS_MAXIMIZE | WS_MINIMIZE)) | new & (WS_MAXIMIZE | WS_MINIMIZE));
    let state = new & (WS_MAXIMIZE | WS_MINIMIZE) != style & (WS_MAXIMIZE | WS_MINIMIZE);
    if !was { msg::send(h, 0x18, 1, 0); }
    let mut pos = [0; 4];
    let mut f = NOSIZE | NOMOVE | NOZORDER | act | if was { 0 } else { SHOW };
    if state && parent == 0 {
        if new & WS_MINIMIZE != 0 {
            if was { x11::ask_manager(xid, x().atoms.WM_CHANGE_STATE, [3, 0, 0, 0, 0]) }
            f |= NOACTIVATE;
        } else {
            let on = new & WS_MAXIMIZE != 0;
            maximise(xid, on, was);
            if style & WS_MINIMIZE != 0 && was { let _ = x().c.map_window(xid); }
            let r = if on {
                let mut m = minmax(h);
                msg::send(h, 0x24, 0, m.as_mut_ptr() as isize);
                let b = monitor_at(screen_rect(h).map_or((0, 0), |r| (r[0], r[1]))).0;
                [b[0] + m[4], b[1] + m[5], m[2], m[3]]
            } else {
                let n = with(h, |w| w.normal).unwrap_or([0; 4]);
                [n[0], n[1], n[2] - n[0], n[3] - n[1]]
            };
            pos = r;
            f &= !(NOSIZE | NOMOVE);
            f |= FRAMECHANGED;
        }
    }
    place(h, 0, pos, f, false);
    if state { size_messages(h, true, false) }
    was as i32
}

fn maximise(xid: u32, on: bool, mapped: bool) {
    let a = &x().atoms;
    let (v, z) = (a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ);
    if mapped { x11::ask_manager(xid, a._NET_WM_STATE, [on as u32, v, z, 1, 0]) } else { x11::set_atoms(xid, a._NET_WM_STATE, &[v, z][..if on { 2 } else { 0 }]) }
}

// ---- what the X server reports -------------------------------------------------

pub unsafe fn configured(h: usize, r: Rect) {
    let Some((old, parent)) = with(h, |w| (w.rect, w.parent)) else { return };
    // Children go only where the program puts them.
    if parent != 0 || old == r || r[2] - r[0] <= 1 && old[2] - old[0] <= 1 { return }
    trace!("window", "{h:#x} is now at {r:?}");
    place(h, 0, [r[0], r[1], r[2] - r[0], r[3] - r[1]], NOZORDER | NOACTIVATE, true);
}

pub unsafe fn mapped(h: usize, on: bool) { with(h, |w| w.mapped = on); }

pub unsafe fn state_changed(h: usize) {
    let Some((xid, style, parent)) = with(h, |w| (w.xid, w.style, w.parent)) else { return };
    if parent != 0 || style & WS_VISIBLE == 0 { return }
    let a = &x().atoms;
    let s = x11::get_atoms(xid, a._NET_WM_STATE);
    let max = s.contains(&a._NET_WM_STATE_MAXIMIZED_VERT) && s.contains(&a._NET_WM_STATE_MAXIMIZED_HORZ);
    let min = x11::get_atoms(xid, a.WM_STATE).first() == Some(&3) || s.contains(&a._NET_WM_STATE_HIDDEN);
    let (was_max, was_min) = (style & WS_MAXIMIZE != 0, style & WS_MINIMIZE != 0);
    // Tiling managers never report "maximised"; the program's own idea of it
    // stays, or it would jump back at once.
    if min != was_min || max && !was_max {
        with(h, |w| { if min { w.style |= WS_MINIMIZE } else { w.style &= !WS_MINIMIZE } if max { w.style |= WS_MAXIMIZE } });
        size_messages(h, true, false);
    }
}

pub unsafe fn x_focus(h: usize, on: bool) {
    if on {
        msg::FOCUSED.store(true, Relaxed);
        let q = msg::mine();
        // Popups of a window are active without holding the X focus.
        let a = q.active();
        if a == h || owner_chain(a, h) { return }
        activate(h, false);
    } else {
        let f = x().c.get_input_focus().ok().and_then(|c| c.reply().ok()).map_or(0, |r| r.focus);
        if by_xid(f).is_some() { return }
        msg::FOCUSED.store(false, Relaxed);
        msg::release_keys(&msg::mine());
        deactivate(0);
    }
}

fn owner_chain(mut h: usize, of: usize) -> bool {
    let a = all();
    while let Some(w) = a.map.get(&h) { if !w.popup { return false } h = w.owner; if h == of { return true } }
    false
}

unsafe fn deactivate(next: usize) {
    let q = msg::mine();
    let old = q.set_active(0);
    if old == 0 || with(old, |_| ()).is_none() { return }
    msg::send(old, 0x86, 0, next as isize);
    msg::send(old, 6, 0, next as isize);
    if next == 0 {
        msg::send(old, 0x1c, 0, 0);
        let f = q.set_focus(0);
        if f != 0 { msg::send(f, 8, 0, 0); }
    }
}

/// Makes a top-level window the active one.
pub unsafe fn activate(h: usize, ask: bool) {
    let Some((tid, xid, popup, parent)) = with(h, |w| (w.tid, w.xid, w.popup, w.parent)) else { return };
    let q = msg::mine();
    if tid != q.tid || parent != 0 || xid == 0 { return }
    let old = q.active();
    if old == h { return }
    if old != 0 { deactivate(h) }
    q.set_active(h);
    trace!("window", "activate {h:#x}");
    if old == 0 { msg::send(h, 0x1c, 1, 0); }
    msg::send(h, 0x86, 1, old as isize);
    msg::send(h, 6, 1, old as isize);
    if ask && !popup {
        x11::ask_manager(xid, x().atoms._NET_ACTIVE_WINDOW, [1, x11rb::CURRENT_TIME, 0, 0, 0]);
    }
}

pub unsafe fn focus(h: usize) -> usize {
    let q = msg::mine();
    if h != 0 {
        if with(h, |w| w.tid) != Some(q.tid) { return fail(1400) as usize }
        let top = root(h);
        if q.active() != top {
            activate(top, true);
            if q.focus() == h { return 0 }
        }
    }
    let old = q.set_focus(h);
    if old == h { return old }
    if old != 0 { msg::send(old, 8, h, 0); }
    if h != 0 && q.focus() == h { msg::send(h, 7, old, 0); }
    old
}

/// A button went down on a window that may not be active.
pub unsafe fn clicked(h: usize, hit: isize, m: u32) {
    let top = root(h);
    if top == 0 || msg::mine().active() == top { return }
    if with(top, |w| w.ex & EX_NOACTIVATE != 0) == Some(true) { return }
    let r = msg::send(h, 0x21, top, (m as isize) << 16 | hit & 0xffff);
    if r != 3 && r != 4 { activate(top, true) }
}

/// Where the pointer has to stay, and the unseen window that keeps it there.
static CLIP: Mutex<(Option<Rect>, u32)> = Mutex::new((None, 0));

pub fn clipped(p: [i32; 2]) -> [i32; 2] {
    match CLIP.lock().unwrap().0 { Some(r) => [p[0].clamp(r[0], r[2] - 1), p[1].clamp(r[1], r[3] - 1)], None => p }
}

/// Holds the pointer for the window with the capture and inside the clip
/// rectangle, whichever of the two there is. X has one grab for both.
fn grab(capture: usize) {
    let c = &x().c;
    let clip = { let k = CLIP.lock().unwrap(); if k.0.is_some() { k.1 } else { x11rb::NONE } };
    let h = if capture != 0 { capture } else if clip != 0 { root(msg::mine().active()) } else { 0 };
    let xid = with(h, |w| w.xid).unwrap_or(0);
    if xid == 0 {
        let _ = c.ungrab_pointer(x11rb::CURRENT_TIME);
    } else {
        // Clicks anywhere on the screen now go to this window.
        let ev = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let r = c.grab_pointer(true, xid, ev, GrabMode::ASYNC, GrabMode::ASYNC, clip, x11rb::NONE, x11rb::CURRENT_TIME).ok().and_then(|c| c.reply().ok());
        trace!("mouse", "grab for {h:#x} inside {clip:#x}: {:?}", r.map(|r| r.status));
    }
    x11::flush();
}

/// ClipCursor. A program that turns a camera clips the pointer to one point
/// and reads the raw movement.
fn clip(r: Option<Rect>) {
    let c = &x().c;
    {
        let mut k = CLIP.lock().unwrap();
        let r = r.filter(|r| !is_empty(*r));
        if k.0 == r { return }
        k.0 = r;
        if let Some(r) = r {
            if k.1 == 0 {
                let Ok(id) = c.generate_id() else { return };
                let _ = c.create_window(0, id, x().root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new().override_redirect(1));
                k.1 = id;
            }
            // At the bottom of the stack it takes no clicks from anybody.
            let _ = c.configure_window(k.1, &ConfigureWindowAux::new().x(r[0]).y(r[1]).width((r[2] - r[0]) as u32).height((r[3] - r[1]) as u32).stack_mode(StackMode::BELOW));
            let _ = c.map_window(k.1);
        } else {
            let _ = c.unmap_window(k.1);
        }
    }
    grab(msg::mine().capture());
}

/// The focus went elsewhere, which ends a clip.
pub fn unclip() {
    let mut k = CLIP.lock().unwrap();
    if k.0.take().is_some() {
        let _ = x().c.unmap_window(k.1);
        let _ = x().c.ungrab_pointer(x11rb::CURRENT_TIME);
        x11::flush();
    }
}

pub unsafe fn set_capture(h: usize) -> usize {
    let q = msg::mine();
    let old = q.set_capture(h);
    trace!("mouse", "capture {h:#x}, was {old:#x}");
    if h != 0 || old != 0 { grab(h) }
    if old != 0 && old != h { msg::send(old, 0x215, 0, h as isize); }
    old
}

// ---- monitors and metrics ------------------------------------------------------

pub type Monitor = ([i32; 4], String);

fn monitors() -> Vec<Monitor> {
    static M: Mutex<Option<(std::time::Instant, Vec<Monitor>)>> = Mutex::new(None);
    let mut m = M.lock().unwrap();
    if m.as_ref().is_none_or(|m| m.0.elapsed().as_secs() >= 2) { *m = Some((std::time::Instant::now(), x11::monitors())) }
    m.as_ref().unwrap().1.clone()
}
fn bounds(m: &Monitor) -> Rect { [m.0[0], m.0[1], m.0[0] + m.0[2], m.0[1] + m.0[3]] }
fn work_area(m: &Monitor) -> Rect {
    let b = bounds(m);
    // The property covers all monitors together.
    match x11::work_area() { Some(w) => { let r = intersect(b, [w[0], w[1], w[0] + w[2], w[1] + w[3]]); if is_empty(r) { b } else { r } } None => b }
}
fn monitor_at(p: (i32, i32)) -> Monitor {
    let m = monitors();
    m.iter().min_by_key(|m| { let b = bounds(m); let d = |v: i32, a: i32, z: i32| (a - v).max(v - z + 1).max(0) as i64; d(p.0, b[0], b[2]) + d(p.1, b[1], b[3]) }).unwrap().clone()
}
const MONITOR: usize = 0x20001;
fn handle_at(p: (i32, i32), how: u32) -> usize {
    let m = monitors();
    let i = m.iter().position(|m| { let b = bounds(m); p.0 >= b[0] && p.0 < b[2] && p.1 >= b[1] && p.1 < b[3] });
    match (i, how) { (Some(i), _) => MONITOR + i, (None, 0) => 0, (None, 1) => MONITOR, _ => { let n = monitor_at(p); MONITOR + m.iter().position(|m| *m == n).unwrap_or(0) } }
}
unsafe fn monitor_info(h: usize, p: *mut u8, unicode: bool) -> i32 {
    let m = monitors();
    let Some(k) = h.checked_sub(MONITOR).and_then(|i| m.get(i).map(|m| (i, m))) else { return fail(1461) };
    let (b, w) = (bounds(k.1), work_area(k.1));
    for (i, v) in b.iter().chain(&w).enumerate() { *(p.add(4 + 4 * i) as *mut i32) = *v }
    *(p.add(36) as *mut u32) = (k.0 == 0) as u32;
    let n = format!("\\\\.\\DISPLAY{}", k.0 + 1);
    let size = *(p as *const u32);
    if unicode && size >= 104 { crate::dll::give_wide(&n, p.add(40) as *mut u16, 32); }
    if !unicode && size >= 72 { crate::dll::give_narrow(&n, p.add(40), 32); }
    1
}

pub fn metric(i: i32) -> i32 {
    let m = monitors();
    let p = bounds(&m[0]);
    let v = m.iter().map(bounds).fold([0; 4], unite);
    match i {
        0 | 16 | 61 => p[2] - p[0],
        1 | 17 | 62 => p[3] - p[1],
        2 | 3 | 20 | 21 | 9 | 10 => 17,
        4 => 23,
        11..=14 => 32,
        15 => 20,
        19 | 75 | 91 => 1,
        28 | 34 => 136,
        29 | 35 => 39,
        30 | 31 => 22,
        36 | 37 | 68 | 69 => 4,
        38 | 39 => 75,
        43 => 5,
        45 | 46 => 2,
        49 | 50 => 16,
        51 => 23,
        52..=55 => 22,
        59 => v[2] - v[0],
        60 => v[3] - v[1],
        71 | 72 => 13,
        76 => v[0],
        77 => v[1],
        78 => v[2] - v[0],
        79 => v[3] - v[1],
        80 => m.len() as i32,
        81 => 1,
        83 | 84 => 1,
        // Frames belong to the window manager: no sizes to add.
        _ => 0,
    }
}

pub fn sys_color(i: i32) -> u32 {
    // 0x00BBGGRR, the light Windows 10 scheme.
    match i {
        0 | 17 | 16 | 21 => if i == 0 { 0xc8c8c8 } else if i == 17 { 0x6d6d6d } else if i == 16 { 0xa0a0a0 } else { 0x696969 },
        1 | 12 => if i == 1 { 0 } else { 0xababab },
        2 | 27 => 0xd1b499,
        3 | 28 => 0xdbcdbf,
        5 | 14 | 20 => 0xffffff,
        6 => 0x646464,
        7 | 8 | 9 | 18 | 19 | 23 => 0,
        10 => 0xb4b4b4,
        11 => 0xfcf7f4,
        13 | 29 => 0xd77800,
        22 => 0xe3e3e3,
        24 => 0xe1ffff,
        26 => 0xcc6600,
        _ => 0xf0f0f0,
    }
}

// ---- icons and cursors -----------------------------------------------------------

#[derive(Clone)]
pub enum Icon {
    /// A shape from the user's cursor theme.
    Named(&'static str),
    Image { w: i32, h: i32, hot: (i32, i32), pixels: Arc<Vec<u32>>, icon: bool, xid: Arc<AtomicUsize> },
}
static ICONS: Mutex<Option<HashMap<usize, Icon>>> = Mutex::new(None);
static NEXT_ICON: AtomicUsize = AtomicUsize::new(0x0300_0000);

pub fn add_icon(i: Icon) -> usize {
    let h = NEXT_ICON.fetch_add(4, Relaxed);
    ICONS.lock().unwrap().get_or_insert_with(HashMap::new).insert(h, i);
    h
}
pub fn icon(h: usize) -> Option<Icon> {
    if let Some(n) = named_cursor(h.wrapping_sub(0x0200_0000)) { return Some(Icon::Named(n)) }
    ICONS.lock().unwrap().as_ref()?.get(&h).cloned()
}
fn named_cursor(id: usize) -> Option<&'static str> {
    Some(match id {
        32512 => "left_ptr", 32513 => "xterm", 32514 => "watch", 32515 => "crosshair", 32516 => "sb_up_arrow", 32642 => "bottom_right_corner",
        32643 => "bottom_left_corner", 32644 => "sb_h_double_arrow", 32645 => "sb_v_double_arrow", 32646 => "fleur", 32648 => "crossed_circle",
        32649 => "hand2", 32650 => "left_ptr_watch", 32651 => "question_arrow",
        _ => return None,
    })
}

unsafe fn make_icon(p: *const u8) -> usize {
    // ICONINFO: fIcon, hot spot, mask at 16, colour at 24.
    let (is_icon, hx, hy) = (*(p as *const i32) != 0, *(p.add(4) as *const i32), *(p.add(8) as *const i32));
    let (mask, color) = (gdi::bitmap(*(p.add(16) as *const usize)), gdi::bitmap(*(p.add(24) as *const usize)));
    let (w, h) = match (&color, &mask) { (Some(c), _) => (c.w, c.h), (None, Some(m)) => (m.w, m.h / 2), _ => return fail(87) as usize };
    let mut v = Vec::with_capacity((w * h) as usize);
    for y in 0..h { for x in 0..w {
        v.push(match &color {
            Some(c) => c.get(x, y),
            // Monochrome: the AND mask on top, the XOR mask below.
            None => { let m = mask.as_ref().unwrap(); let (a, o) = (m.get(x, y) != 0, m.get(x, y + h) != 0); match (a, o) { (true, false) => 0, (_, true) => 0xffff_ffff, _ => 0xff00_0000 } }
        });
    } }
    if let (Some(_), true) = (&color, v.iter().all(|p| p >> 24 == 0)) {
        // No alpha: the mask says what is there.
        for y in 0..h { for x in 0..w { if !mask.as_ref().is_some_and(|m| x < m.w && y < m.h && m.get(x, y) & 0xffffff != 0) { v[(y * w + x) as usize] |= 0xff00_0000 } } }
    }
    let hot = if is_icon { (w / 2, h / 2) } else { (hx, hy) };
    add_icon(Icon::Image { w, h, hot, pixels: Arc::new(v), icon: is_icon, xid: Default::default() })
}

fn premultiply(p: u32) -> u32 {
    let a = p >> 24;
    let m = |s: u32| ((p >> s & 0xff) * a + 127) / 255 << s;
    a << 24 | m(16) | m(8) | m(0)
}

/// The X cursor for a handle; 0 (no cursor) hides the pointer.
fn x_cursor(h: usize) -> u32 {
    match icon(h) {
        None => x11::blank_cursor(),
        Some(Icon::Named(n)) => x11::themed_cursor(n),
        Some(Icon::Image { w, h, hot, pixels, xid, .. }) => {
            let c = xid.load(Relaxed);
            if c != 0 { return c as u32 }
            let id = argb_cursor(w, h, hot, &pixels).unwrap_or_else(|| x11::themed_cursor("left_ptr"));
            xid.store(id as usize, Relaxed);
            id
        }
    }
}

fn argb_cursor(w: i32, h: i32, hot: (i32, i32), px: &[u32]) -> Option<u32> {
    let c = &x().c;
    let f = c.render_query_pict_formats().ok()?.reply().ok()?;
    let f = f.formats.iter().find(|f| f.depth == 32 && f.direct.alpha_shift == 24 && f.direct.red_shift == 16)?.id;
    let (p, g, pic, cur) = (c.generate_id().ok()?, c.generate_id().ok()?, c.generate_id().ok()?, c.generate_id().ok()?);
    c.create_pixmap(32, p, x().root, w as u16, h as u16).ok()?;
    c.create_gc(g, p, &CreateGCAux::new()).ok()?;
    let d: Vec<u8> = px.iter().flat_map(|p| premultiply(*p).to_le_bytes()).collect();
    c.put_image(ImageFormat::Z_PIXMAP, p, g, w as u16, h as u16, 0, 0, 0, 32, &d).ok()?;
    c.render_create_picture(pic, p, f, &Default::default()).ok()?;
    c.render_create_cursor(cur, pic, hot.0 as u16, hot.1 as u16).ok()?.check().ok()?;
    let _ = c.render_free_picture(pic);
    let _ = c.free_gc(g);
    let _ = c.free_pixmap(p);
    Some(cur)
}

static CURSOR: AtomicUsize = AtomicUsize::new(0x0200_0000 + 32512);

fn set_cursor(h: usize) -> usize {
    let old = CURSOR.swap(h, Relaxed);
    let q = msg::mine();
    let c = x_cursor(h);
    if old != h { trace!("cursor", "{h:#x} is X cursor {c:#x} over {:#x}: {}", q.hover(), match icon(h) { None => "hidden".into(), Some(Icon::Named(n)) => n.to_string(), Some(Icon::Image { w, h, hot, pixels, .. }) => format!("{w}x{h} at {hot:?}, {} visible pixels", pixels.iter().filter(|p| **p >> 24 != 0).count()) }) }
    show_cursor(&q, c);
    old
}

/// There is one shape on Windows, whatever the pointer is over. In X each
/// window has its own and one without shows that of the window around it.
pub fn follow_cursor(q: &msg::Queue) { show_cursor(q, x_cursor(CURSOR.load(Relaxed))) }

fn show_cursor(q: &msg::Queue, c: u32) {
    for w in [q.hover(), q.capture()] {
        let xid = with(w, |v| if v.xcursor != c { v.xcursor = c; v.xid } else { 0 }).unwrap_or(0);
        if xid != 0 {
            let _ = x().c.change_window_attributes(xid, &ChangeWindowAttributesAux::new().cursor(c));
            x11::flush();
        }
    }
}

fn window_icon(h: usize, i: usize) {
    let (Some(xid), Some(Icon::Image { w, h: hh, pixels, .. })) = (with(h, |w| w.xid), icon(i)) else { return };
    let v: Vec<u32> = [w as u32, hh as u32].into_iter().chain(pixels.iter().copied()).collect();
    x11::set_cardinals(xid, x().atoms._NET_WM_ICON, AtomEnum::CARDINAL, &v);
    x11::flush();
}

// ---- default handling --------------------------------------------------------------

unsafe fn move_or_size(h: usize, how: u32) {
    let (at, xid) = (msg::CURSOR.load(), with(h, |w| w.xid).unwrap_or(0));
    set_capture(0);
    let _ = x().c.ungrab_pointer(x11rb::CURRENT_TIME);
    x11::ask_manager(xid, x().atoms._NET_WM_MOVERESIZE, [at.0 as u32, at.1 as u32, how, 1, 1]);
    // The manager swallows the release of the button.
    for v in [1usize, 2, 4] { keys::NOW[v].fetch_and(1, Relaxed); }
}

pub unsafe fn default(h: usize, m: u32, w: usize, l: isize, unicode: bool) -> isize {
    match m {
        0x81 => return 1,
        0x83 => { with(h, |w| w.asked_default = true); }
        // WM_SETTEXT, WM_GETTEXT, WM_GETTEXTLENGTH
        0xc => {
            let t = if unicode { wide(l as *const u16) } else { narrow(l as *const i8) };
            if let Some((xid, 0)) = with(h, |w| { w.text = t.clone(); (w.xid, w.parent) }) { if xid != 0 { title(xid, &t) } }
            return 1;
        }
        0xd => {
            if w == 0 { return 0 }
            let t = with(h, |w| w.text.clone()).unwrap_or_default();
            if unicode {
                let v: Vec<u16> = t.encode_utf16().take(w - 1).chain([0]).collect();
                std::ptr::copy_nonoverlapping(v.as_ptr(), l as *mut u16, v.len());
                return v.len() as isize - 1;
            }
            let n = t.len().min(w - 1);
            std::ptr::copy_nonoverlapping(t.as_ptr(), l as *mut u8, n);
            *(l as *mut u8).add(n) = 0;
            return n as isize;
        }
        0xe => return with(h, |w| if unicode { w.text.encode_utf16().count() } else { w.text.len() }).unwrap_or(0) as isize,
        0x10 => { destroy(h); }
        0xf => {
            let mut p = [0u64; 9];
            BeginPaint(h, p.as_mut_ptr().cast());
            EndPaint(h, p.as_ptr().cast());
        }
        0x14 => {
            let b = with(h, |w| w.class.background).unwrap_or(0);
            if b == 0 { return 0 }
            if let (Some(d), Some(r)) = (gdi::dc(w), client(h)) { if let Some(c) = gdi::brush_color(Some(&d), b) { gdi::fill(&d, r, c) } }
            return 1;
        }
        0x47 => {
            let f = *((l + 32) as *const u32);
            size_messages(h, f & 0x800 == 0, f & 0x1000 == 0);
        }
        0x46 => {
            // Limits from WM_GETMINMAXINFO hold for windows with a border.
            let p = l as *mut u8;
            let f = *(p.add(32) as *const u32);
            if f & NOSIZE == 0 && with(h, |w| w.style & (WS_THICKFRAME | WS_CHILD)) == Some(WS_THICKFRAME) {
                let mut m = minmax(h);
                msg::send(h, 0x24, 0, m.as_mut_ptr() as isize);
                let s = p.add(24) as *mut [i32; 2];
                *s = [(*s)[0].clamp(m[6], m[8].max(m[6])), (*s)[1].clamp(m[7], m[9].max(m[7]))];
            }
        }
        6 => if w & 0xffff != 0 && w >> 16 == 0 { if with(h, |w| w.style & WS_MINIMIZE == 0) == Some(true) { focus(h); } },
        0x84 => return 1,
        0x20 => {
            let p = with(h, |w| w.parent).unwrap_or(0);
            if p != 0 && msg::send(p, 0x20, w, l) != 0 { return 1 }
            match l & 0xffff {
                1 => { let c = with(h, |w| w.class.cursor).unwrap_or(0); if c != 0 { set_cursor(c); } }
                10 | 11 => { set_cursor(0x0200_0000 + 32644); }
                12 | 15 => { set_cursor(0x0200_0000 + 32645); }
                13 | 17 => { set_cursor(0x0200_0000 + 32642); }
                14 | 16 => { set_cursor(0x0200_0000 + 32643); }
                _ => { set_cursor(0x0200_0000 + 32512); }
            }
            return 0;
        }
        0x21 => { let p = with(h, |w| w.parent).unwrap_or(0); return if p != 0 { msg::send(p, m, w, l) } else { 1 } }
        // Non-client buttons: the program's own title bar and borders.
        0xa1 => match w as u32 {
            2 => { msg::send(h, 0x112, 0xf012, l); }
            n @ 10..=17 => { msg::send(h, 0x112, 0xf000 + n as usize - 9, l); }
            _ => {}
        },
        0xa3 => if w == 2 { let z = with(h, |w| w.style & WS_MAXIMIZE != 0) == Some(true); msg::send(h, 0x112, if z { 0xf120 } else { 0xf030 }, l); },
        0xa5 => if w == 2 { msg::send(h, 0x7b, h, l); },
        0x112 => match w & 0xfff0 {
            0xf060 => { msg::send(h, 0x10, 0, 0); }
            0xf020 => { show(h, 6); }
            0xf030 => { show(h, 3); }
            0xf120 => { show(h, 9); }
            0xf010 => move_or_size(h, 8),
            // WMSZ: left 1, right 2, top 3, topleft 4, topright 5, bottom 6, bottomleft 7, bottomright 8
            0xf000 => if let Some(d) = [7, 3, 1, 0, 2, 5, 6, 4].get((w & 15).wrapping_sub(1)) { move_or_size(h, *d) },
            _ => {}
        },
        0x86 => return 1,
        0x20a | 0x20e | 0x7b | 0x319 => { let p = with(h, |w| w.parent).unwrap_or(0); if p != 0 && p != MESSAGE_ONLY { return msg::send(p, m, w, l) } }
        0x205 => { let o = client_origin(h); msg::send(h, 0x7b, h, ((l >> 16) as i16 as isize + o.1 as isize) << 16 | (l as i16 as isize + o.0 as isize) & 0xffff); }
        0x104 => if w == 0x73 { msg::post(root(h), 0x112, 0xf060, 0); },
        0x7f => return with(h, |w| w.class.icon).unwrap_or(0) as isize,
        0x80 => { window_icon(root(h), l as usize); }
        0x37 => return with(h, |w| w.class.icon).unwrap_or(0) as isize,
        0x11 => return 1,
        0x55 => return if unicode { 2 } else { 1 },
        _ => {}
    }
    0
}

fn client(h: usize) -> Option<Rect> {
    if h == DESKTOP { return screen_rect(h) }
    with(h, |w| [0, 0, w.client[2] - w.client[0], w.client[3] - w.client[1]])
}

fn window_dc(h: usize, whole: bool) -> usize {
    if h == 0 || h == DESKTOP { return gdi::new_dc(Target::Screen) }
    let Some(t) = with(h, |w| {
        let c = if whole { [0, 0, w.rect[2] - w.rect[0], w.rect[3] - w.rect[1]] } else { w.client };
        Target::Window { hwnd: h, xid: w.xid, depth: if w.argb { 32 } else { x().depth }, size: (c[2] - c[0], c[3] - c[1]), offset: (c[0], c[1]) }
    }) else { return fail(1400) as usize };
    gdi::new_dc(t)
}

// ---- raw input ---------------------------------------------------------------------

struct RawInput { target: Option<usize>, count: usize, ring: [[u32; 12]; 256] }
static RAW: Mutex<RawInput> = Mutex::new(RawInput { target: None, count: 0, ring: [[0; 12]; 256] });
const RAW_HANDLE: usize = 0x5241_0000;

/// The window that asked for raw mouse input, while we have the focus.
pub fn raw_target() -> Option<(usize, u32)> {
    if !msg::FOCUSED.load(Relaxed) { return None }
    let h = RAW.lock().unwrap().target?;
    if h != 0 { return with(h, |w| (h, w.tid)) }
    // Without a target it goes to the window with the focus.
    let a = all();
    a.map.values().next().map(|w| w.tid).and_then(msg::of).map(|q| (q.focus(), q.tid)).filter(|q| q.0 != 0)
}
pub fn raw_forget(h: usize) { let mut r = RAW.lock().unwrap(); if r.target == Some(h) { r.target = None } }

pub unsafe fn raw_input(dx: i32, dy: i32) {
    let Some((h, _)) = raw_target() else { return };
    let mut r = RAW.lock().unwrap();
    let i = r.count % 256;
    r.count += 1;
    // RAWINPUT for a mouse: size, device, then relative movement.
    r.ring[i] = [0, 48, MOUSE as u32, 0, 0, 0, 0, 0, 0, dx as u32, dy as u32, 0];
    let id = RAW_HANDLE + i;
    trace!("mouse", "raw {dx} {dy}");
    drop(r);
    msg::post(h, 0xff, 0, id as isize);
}

const MOUSE: usize = 0x1_0001;

// ---- the functions ---------------------------------------------------------------

unsafe fn long(h: usize, i: i32) -> usize {
    with(h, |w| match i {
        -4 => w.proc,
        -6 => w.instance,
        -8 => if w.parent != 0 { w.parent } else { w.owner },
        -12 => w.id,
        -16 => w.style as usize,
        -20 => w.ex as usize,
        -21 => w.user,
        i if i >= 0 && i as usize + 8 <= w.extra.len() => usize::from_le_bytes(w.extra[i as usize..i as usize + 8].try_into().unwrap()),
        _ => 0,
    }).unwrap_or_else(|| fail(1400) as usize)
}

unsafe fn set_long(h: usize, i: i32, v: usize, bytes: usize) -> usize {
    let old = long(h, i);
    teb::set_last_error(0);
    if matches!(i, -16 | -20) {
        // STYLESTRUCT, which the program may change in WM_STYLECHANGING.
        let mut s = [old as u32, v as u32];
        msg::send(h, 0x7c, i as isize as usize, s.as_mut_ptr() as isize);
        let Some((xid, was, parent)) = with(h, |w| {
            let was = w.style & WS_VISIBLE != 0;
            // Visibility changes only through ShowWindow in the X server.
            if i == -16 { w.style = s[1] } else { w.ex = s[1] & !EX_TOPMOST | w.ex & EX_TOPMOST }
            (w.xid, was, w.parent)
        }) else { return fail(1400) as usize };
        if i == -16 && was != (s[1] & WS_VISIBLE != 0) {
            with(h, |w| w.style = w.style & !WS_VISIBLE | if was { WS_VISIBLE } else { 0 });
            set_visible(h, !was);
        }
        if xid != 0 && parent == 0 { hints(h) }
        msg::send(h, 0x7d, i as isize as usize, s.as_ptr() as isize);
        return old;
    }
    with(h, |w| match i {
        -4 => w.proc = v,
        -6 => w.instance = v,
        -8 => w.owner = v,
        -12 => w.id = v,
        -21 => w.user = v,
        i if i >= 0 && i as usize + bytes <= w.extra.len() => w.extra[i as usize..i as usize + bytes].copy_from_slice(&v.to_le_bytes()[..bytes]),
        _ => { teb::set_last_error(1413); }
    });
    if i == -8 { hints(h) }
    old
}

unsafe fn write_rect(p: *mut Rect, r: Option<Rect>) -> i32 { match r { Some(r) => { *p = r; 1 } None => fail(1400) } }

unsafe fn set_parent(h: usize, p: usize) -> usize {
    let Some((old, xid, r, was)) = with(h, |w| (w.parent, w.xid, w.rect, w.style & WS_VISIBLE != 0)) else { return fail(1400) as usize };
    let new = if p == DESKTOP { 0 } else { p };
    let (px, off) = if new == 0 { (x().root, (0, 0)) } else { match with(new, |w| (w.xid, (w.client[0], w.client[1]))) { Some(v) => v, None => return fail(1400) as usize } };
    if xid == 0 || px == 0 { return fail(1400) as usize }
    if was { let _ = x().c.unmap_window(xid); }
    {
        let mut a = all();
        a.top.retain(|x| *x != h);
        if let Some(o) = a.map.get_mut(&old) { o.children.retain(|x| *x != h) }
        if new == 0 { a.top.insert(0, h) } else { a.map.get_mut(&new).unwrap().children.insert(0, h) }
        a.map.get_mut(&h).unwrap().parent = new;
    }
    let _ = x().c.reparent_window(xid, px, (r[0] + off.0) as i16, (r[1] + off.1) as i16);
    let ev = if new == 0 { events() | EventMask::KEY_PRESS | EventMask::KEY_RELEASE | EventMask::FOCUS_CHANGE | EventMask::PROPERTY_CHANGE } else { events() };
    let _ = x().c.change_window_attributes(xid, &ChangeWindowAttributesAux::new().event_mask(ev));
    if new == 0 { x11::set_atoms(xid, x().atoms.WM_PROTOCOLS, &[x().atoms.WM_DELETE_WINDOW]); hints(h) }
    if was { let _ = x().c.map_window(xid); }
    x11::flush();
    if old == 0 { DESKTOP } else { old }
}

unsafe fn enumerate(l: Vec<usize>, f: usize, arg: usize) -> i32 {
    for h in l { if with(h, |_| ()).is_some() && abi::call_pe(f, h, arg, 0, 0) as i32 == 0 { return 0 } }
    1
}

/// The window at a point and its thread.
pub fn under(p: (i32, i32)) -> Option<(usize, u32)> {
    let h = from_point(p);
    with(h, |w| w.tid).map(|t| (h, t))
}

/// The thread that keys go to: the one with an active window.
pub fn input_thread() -> Option<u32> {
    let l: Vec<u32> = { let a = all(); a.top.iter().map(|h| a.map[h].tid).collect() };
    l.into_iter().find(|t| msg::of(*t).is_some_and(|q| q.active() != 0))
}

/// Visible top-level windows, front to back, for tests.
pub fn describe_all() -> String {
    let a = all();
    a.top.iter().filter(|h| visible(&a, **h)).map(|h| { let w = &a.map[h]; format!("{h:#x} xid {:#x} {:?} {:?} {:?}", w.xid, w.rect, w.class.name, w.text) }).collect::<Vec<_>>().join("; ")
}

fn from_point(p: (i32, i32)) -> usize {
    let a = all();
    let inside = |r: &Rect, p: (i32, i32)| p.0 >= r[0] && p.0 < r[2] && p.1 >= r[1] && p.1 < r[3];
    let Some(mut h) = a.top.iter().copied().find(|h| visible(&a, *h) && a.map[h].ex & EX_TRANSPARENT == 0 && inside(&a.map[h].rect, p)) else { return 0 };
    let mut p = p;
    loop {
        let w = &a.map[&h];
        p = (p.0 - w.rect[0] - w.client[0], p.1 - w.rect[1] - w.client[1]);
        match w.children.iter().copied().find(|c| { let w = &a.map[c]; w.style & WS_VISIBLE != 0 && w.style & WS_DISABLED == 0 && inside(&w.rect, p) }) { Some(c) => h = c, None => return h }
    }
}

unsafe fn give_msg(p: *mut msg::Msg, m: msg::Msg) -> i32 { *p = m; (m.msg != 0x12) as i32 }

pub unsafe fn dispatch(m: *const msg::Msg) -> isize {
    let m = &*m;
    if m.msg == 0x113 && m.l != 0 { abi::call_pe(m.l as usize, m.hwnd, 0x113, m.w, msg::now() as usize); return 0 }
    match with(m.hwnd, |w| w.proc) { Some(f) => { trace!("messages", "dispatch {:#x} to {:#x}: {:#x}, {:#x}", m.msg, m.hwnd, m.w, m.l); msg::call(f, m.hwnd, m.msg, m.w, m.l) } None => 0 }
}

unsafe fn objects(n: u32, h: *const usize) -> Option<Vec<Arc<object::Object>>> { (0..n as usize).map(|i| object::get(*h.add(i))).collect() }

static MESSAGES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Registered messages and clipboard formats share one range.
pub fn registered(n: &str) -> u32 {
    let mut l = MESSAGES.lock().unwrap();
    let i = l.iter().position(|x| x.eq_ignore_ascii_case(n)).unwrap_or_else(|| { l.push(n.into()); l.len() - 1 });
    0xc000 + i as u32
}
pub fn registered_name(id: u32) -> Option<String> { MESSAGES.lock().unwrap().get(id.checked_sub(0xc000)? as usize).cloned() }

unsafe fn parameters(what: u32, n: u32, p: *mut u8) -> i32 {
    let w = |v: i32| { *(p as *mut i32) = v; 1 };
    match what {
        0x30 => { *(p as *mut Rect) = work_area(&monitors()[0]); 1 }
        0x29 => {
            // NONCLIENTMETRICS
            let i = |o: usize, v: i32| (p.add(o) as *mut i32).write_unaligned(v);
            let f = |o: usize| std::ptr::copy_nonoverlapping(gdi::logfont("Segoe UI", -12, 400).as_ptr(), p.add(o), 92);
            for (o, v) in [(4, 1), (8, 17), (12, 17), (16, 36), (20, 22), (116, 22), (120, 22), (216, 19), (220, 19)] { i(o, v) }
            for o in [24, 124, 224, 316, 408] { f(o) }
            if *(p as *const u32) >= 504 { i(500, 0) }
            1
        }
        0x1f => { std::ptr::copy_nonoverlapping(gdi::logfont("Segoe UI", -12, 400).as_ptr(), p, n.min(92) as usize); 1 }
        0x42 => { *(p.add(4) as *mut u32) = 0; *(p.add(8) as *mut usize) = 0; 1 }
        0x68 | 0x6c => w(3),
        0x66 => w(400),
        0x62 | 0x64 => w(4),
        0x70 => w(10),
        0x200a => w(2),
        0x200c => w(1400),
        0x2006 => w(1),
        0x4a | 0x1024 | 0x1042 | 0x1002 | 0x1004 | 0x1016 | 0x26 => w(1),
        0x46 | 0x5f | 0x100a | 0x1012 | 0x1014 | 0x10 | 0x73 | 0x1b => w(0),
        0x3 => { *(p as *mut [i32; 3]) = [6, 10, 1]; 1 }
        // Changes to the desktop are not ours to make.
        0x25 | 0x11 | 0x14 | 0x4 | 0x71 => 1,
        c => { warn_once!("system parameter {c:#x} is not known"); fail(87) }
    }
}

unsafe fn layered(h: usize, pos: *const [i32; 2], size: *const [i32; 2], src: usize, from: *const [i32; 2], blend: *const [u8; 4]) -> i32 {
    let Some((xid, argb, r)) = with(h, |w| (w.xid, w.argb, w.rect)) else { return fail(1400) };
    let p = pos.as_ref().copied().unwrap_or([r[0], r[1]]);
    let s = size.as_ref().copied().unwrap_or([r[2] - r[0], r[3] - r[1]]);
    place(h, 0, [p[0], p[1], s[0], s[1]], NOZORDER | NOACTIVATE | NOREDRAW, false);
    let Some(b) = gdi::selected(src) else { return if src == 0 { 1 } else { fail(6) } };
    let f = from.as_ref().copied().unwrap_or([0, 0]);
    let (w, hh) = (s[0].min(b.w - f[0]), s[1].min(b.h - f[1]));
    if w <= 0 || hh <= 0 { return 1 }
    if let Some(k) = blend.as_ref() { if k[2] != 255 { x11::set_cardinals(xid, x().atoms._NET_WM_WINDOW_OPACITY, AtomEnum::CARDINAL, &[k[2] as u32 * 0x0101_0101]) } }
    if argb && x11::composited() {
        // A compositor may have been started since the outline was cut.
        let _ = x().c.shape_mask(shape::SO::SET, shape::SK::BOUNDING, xid, 0, 0, x11rb::NONE);
    } else {
        // Nobody blends: what is more transparent than not is cut away.
        let rows = outline(&b, f.into(), w, hh);
        let _ = x().c.shape_rectangles(shape::SO::SET, shape::SK::BOUNDING, ClipOrdering::YX_BANDED, xid, 0, 0, &rows);
    }
    gdi::put(&b, (f[0], f[1]), xid, if argb { 32 } else { x().depth }, (0, 0), w, hh);
    with(h, |w| w.dirty = [0; 4]);
    1
}

unsafe fn message_box(text: &str, title: &str, kind: u32) -> i32 {
    // The program is saying something important: never lose it.
    crate::diag::line("message box", &format!("{title}: {text}"));
    // Without a person to ask, take the answer that changes nothing.
    match kind & 0xf { 0 => 1, 1 | 3 | 5 => 2, 2 => 3, 4 => 7, _ => 2 }
}

unsafe fn keyboard_state() -> [u8; 256] { msg::mine().keys() }

api! { exports "user32.dll";
    [full] fn RegisterClassExW(p: *const u8) -> u16 { register(p, true, true) }
    [full] fn RegisterClassExA(p: *const u8) -> u16 { register(p, true, false) }
    [full] fn RegisterClassW(p: *const u8) -> u16 { register(p, false, true) }
    [full] fn UnregisterClassW(n: *const u16, _i: usize) -> i32 { let n = name_w(n); let mut l = CLASSES.lock().unwrap(); let k = l.len(); l.retain(|c| !c.name.eq_ignore_ascii_case(&n)); if l.len() < k { 1 } else { fail(1411) } }
    [full] fn UnregisterClassA(n: *const i8, _i: usize) -> i32 { let n = name_a(n); let mut l = CLASSES.lock().unwrap(); let k = l.len(); l.retain(|c| !c.name.eq_ignore_ascii_case(&n)); if l.len() < k { 1 } else { fail(1411) } }
    [full] fn GetClassInfoW(_i: usize, n: *const u16, p: *mut u8) -> i32 { class_info(&name_w(n), p, false) }
    [full] fn GetClassInfoExW(_i: usize, n: *const u16, p: *mut u8) -> i32 { class_info(&name_w(n), p, true) }
    [full] fn GetClassLongPtrW(h: usize, i: i32) -> usize {
        with(h, |w| { let c = &w.class; match i { -8 => 0, -10 => c.background, -12 => c.cursor, -14 => c.icon, -16 => c.instance, -18 => c.window_extra as usize, -20 => c.class_extra as usize, -24 => c.proc, -26 => c.style as usize, -32 => c.atom as usize, -34 => c.icon_small, _ => 0 } }).unwrap_or(0)
    }
    [full] fn RealGetWindowClassW(h: usize, out: *mut u16, n: u32) -> u32 { with(h, |w| w.class.name.clone()).map_or(0, |c| crate::dll::give_wide(&c, out, n)) }
    [full] fn GetClassNameW(h: usize, out: *mut u16, n: u32) -> u32 { with(h, |w| w.class.name.clone()).map_or(0, |c| crate::dll::give_wide(&c, out, n)) }

    [full cb] fn CreateWindowExW(ex: u32, c: *const u16, t: usize, style: u32, x: i32, y: i32, w: i32, h: i32, parent: usize, menu: usize, inst: usize, param: usize) -> usize { create(New { ex, class: name_w(c), text: t, unicode: true, style, pos: [x, y, w, h], parent, menu, instance: inst, param }) }
    [full cb] fn CreateWindowExA(ex: u32, c: *const i8, t: usize, style: u32, x: i32, y: i32, w: i32, h: i32, parent: usize, menu: usize, inst: usize, param: usize) -> usize { create(New { ex, class: name_a(c), text: t, unicode: false, style, pos: [x, y, w, h], parent, menu, instance: inst, param }) }
    [full cb] fn DestroyWindow(h: usize) -> i32 { destroy(h) as i32 }
    [full cb] fn DefWindowProcW(h: usize, m: u32, w: usize, l: isize) -> isize { default(h, m, w, l, true) }
    [full cb] fn DefWindowProcA(h: usize, m: u32, w: usize, l: isize) -> isize { default(h, m, w, l, false) }
    [full cb] fn CallWindowProcW(f: usize, h: usize, m: u32, w: usize, l: isize) -> isize { msg::call(f, h, m, w, l) }
    [full cb] fn CallWindowProcA(f: usize, h: usize, m: u32, w: usize, l: isize) -> isize { msg::call(f, h, m, w, l) }
    [full cb] fn ShowWindow(h: usize, c: i32) -> i32 { show(h, c) }
    [full cb] fn SetWindowPos(h: usize, after: usize, x: i32, y: i32, w: i32, hh: i32, f: u32) -> i32 { place(h, after, [x, y, w, hh], f, false) as i32 }
    [full cb] fn MoveWindow(h: usize, x: i32, y: i32, w: i32, hh: i32, redraw: i32) -> i32 { place(h, 0, [x, y, w, hh], NOZORDER | NOACTIVATE | if redraw == 0 { NOREDRAW } else { 0 }, false) as i32 }
    [full] fn BeginDeferWindowPos(_n: i32) -> usize { Box::into_raw(Box::new(Vec::<(usize, usize, [i32; 4], u32)>::new())) as usize }
    [full] fn DeferWindowPos(d: usize, h: usize, after: usize, x: i32, y: i32, w: i32, hh: i32, f: u32) -> usize { (*(d as *mut Vec<(usize, usize, [i32; 4], u32)>)).push((h, after, [x, y, w, hh], f)); d }
    [full cb] fn EndDeferWindowPos(d: usize) -> i32 { for (h, a, p, f) in *Box::from_raw(d as *mut Vec<(usize, usize, [i32; 4], u32)>) { place(h, a, p, f, false); } 1 }
    [full] fn GetWindowRect(h: usize, p: *mut Rect) -> i32 { write_rect(p, screen_rect(h)) }
    [full] fn GetClientRect(h: usize, p: *mut Rect) -> i32 { write_rect(p, client(h)) }
    [full] fn AdjustWindowRectEx(_r: usize, _s: u32, _m: i32, _e: u32) -> i32 { 1 }
    [full] fn AdjustWindowRectExForDpi(_r: usize, _s: u32, _m: i32, _e: u32, _d: u32) -> i32 { 1 }
    [full] fn ClientToScreen(h: usize, p: *mut [i32; 2]) -> i32 { let o = client_origin(h); *p = [(*p)[0] + o.0, (*p)[1] + o.1]; 1 }
    [full] fn ScreenToClient(h: usize, p: *mut [i32; 2]) -> i32 { let o = client_origin(h); *p = [(*p)[0] - o.0, (*p)[1] - o.1]; 1 }
    [full] fn MapWindowPoints(a: usize, b: usize, p: *mut [i32; 2], n: u32) -> i32 {
        let (a, b) = (client_origin(a), client_origin(b));
        let d = (a.0 - b.0, a.1 - b.1);
        for i in 0..n as usize { let q = p.add(i); *q = [(*q)[0] + d.0, (*q)[1] + d.1] }
        (d.1 & 0xffff) << 16 | d.0 & 0xffff
    }
    [full] fn GetWindowPlacement(h: usize, p: *mut [u32; 11]) -> i32 {
        let Some((s, n)) = with(h, |w| (w.style, w.normal)) else { return fail(1400) };
        *p = [44, 0, if s & WS_MINIMIZE != 0 { 2 } else if s & WS_MAXIMIZE != 0 { 3 } else if s & WS_VISIBLE == 0 { 0 } else { 1 }, u32::MAX, u32::MAX, u32::MAX, u32::MAX, n[0] as u32, n[1] as u32, n[2] as u32, n[3] as u32];
        1
    }
    [full cb] fn SetWindowPlacement(h: usize, p: *const [u32; 11]) -> i32 {
        let p = *p;
        let r = [p[7] as i32, p[8] as i32, p[9] as i32, p[10] as i32];
        if with(h, |w| w.normal = r).is_none() { return fail(1400) }
        if !matches!(p[2], 2 | 3 | 6 | 7) { place(h, 0, [r[0], r[1], r[2] - r[0], r[3] - r[1]], NOZORDER | NOACTIVATE, false); }
        show(h, p[2] as i32);
        1
    }
    [full] fn IsWindow(h: usize) -> i32 { (h == DESKTOP || with(h, |_| ()).is_some()) as i32 }
    [full] fn IsWindowVisible(h: usize) -> i32 { let a = all(); let mut k = h; let mut ok = a.map.contains_key(&h); while let Some(w) = a.map.get(&k) { ok &= w.style & WS_VISIBLE != 0; k = w.parent } ok as i32 }
    [full] fn IsWindowEnabled(h: usize) -> i32 { with(h, |w| w.style & WS_DISABLED == 0).unwrap_or(false) as i32 }
    [full cb] fn EnableWindow(h: usize, on: i32) -> i32 { let Some(was) = with(h, |w| { let o = w.style & WS_DISABLED != 0; if on != 0 { w.style &= !WS_DISABLED } else { w.style |= WS_DISABLED } o }) else { return 0 }; if was != (on == 0) { msg::send(h, 0xa, on as usize, 0); } was as i32 }
    [full] fn IsWindowUnicode(h: usize) -> i32 { with(h, |w| w.unicode).unwrap_or(false) as i32 }
    [full] fn IsIconic(h: usize) -> i32 { with(h, |w| w.style & WS_MINIMIZE != 0).unwrap_or(false) as i32 }
    [full] fn IsZoomed(h: usize) -> i32 { with(h, |w| w.style & WS_MAXIMIZE != 0).unwrap_or(false) as i32 }
    [full] fn IsChild(p: usize, h: usize) -> i32 { is_child(p, h) as i32 }
    [full] fn IsHungAppWindow(_h: usize) -> i32 { 0 }
    [full] fn GetParent(h: usize) -> usize { with(h, |w| if w.style & WS_CHILD != 0 { w.parent } else { w.owner }).unwrap_or(0) }
    [full cb] fn SetParent(h: usize, p: usize) -> usize { set_parent(h, p) }
    [full] fn GetAncestor(h: usize, how: u32) -> usize {
        if how == 1 { return with(h, |w| if w.parent == 0 { DESKTOP } else { w.parent }).unwrap_or(0) }
        let mut r = root(h);
        if how == 3 { while let Some(o) = with(r, |w| w.owner).filter(|o| *o != 0) { r = o } }
        r
    }
    [full] fn GetWindow(h: usize, how: u32) -> usize {
        let a = all();
        let Some(w) = a.map.get(&h) else { return 0 };
        let l = a.map.get(&w.parent).map_or(&a.top, |p| &p.children);
        let i = l.iter().position(|x| *x == h).unwrap_or(0);
        match how { 0 => l.first(), 1 => l.last(), 2 => l.get(i + 1), 3 => i.checked_sub(1).and_then(|i| l.get(i)), 4 => return w.owner, 5 => w.children.first(), _ => None }.copied().unwrap_or(0)
    }
    [full] fn GetDesktopWindow() -> usize { DESKTOP }
    [full] fn GetShellWindow() -> usize { 0 }
    [partial "only windows of this process"] fn WindowFromPoint(p: u64) -> usize { from_point((p as i32, (p >> 32) as i32)) }
    [partial "always skips hidden and disabled windows"] fn ChildWindowFromPointEx(h: usize, p: u64, _f: u32) -> usize {
        let p = (p as i32, (p >> 32) as i32);
        let a = all();
        let Some(w) = a.map.get(&h) else { return if h == DESKTOP { drop(a); root(from_point(p)) } else { 0 } };
        if p.0 < 0 || p.1 < 0 || p.0 >= w.client[2] - w.client[0] || p.1 >= w.client[3] - w.client[1] { return 0 }
        w.children.iter().copied().find(|c| { let c = &a.map[c]; let r = c.rect; c.style & WS_VISIBLE != 0 && c.style & WS_DISABLED == 0 && p.0 >= r[0] && p.0 < r[2] && p.1 >= r[1] && p.1 < r[3] }).unwrap_or(h)
    }
    [partial "only windows of this process"] fn FindWindowA(c: *const i8, t: *const i8) -> usize {
        let (c, t) = (if c.is_null() { None } else { Some(name_a(c)) }, if t.is_null() { None } else { Some(narrow(t)) });
        let a = all();
        a.top.iter().copied().find(|h| { let w = &a.map[h]; c.as_ref().is_none_or(|c| w.class.name.eq_ignore_ascii_case(c)) && t.as_ref().is_none_or(|t| w.text == *t) }).unwrap_or(0)
    }
    [partial "only windows of this process" cb] fn EnumWindows(f: usize, arg: usize) -> i32 { let l = all().top.clone(); enumerate(l, f, arg) }
    [full cb] fn EnumThreadWindows(t: u32, f: usize, arg: usize) -> i32 { let l = { let a = all(); a.top.iter().copied().filter(|h| a.map[h].tid == t).collect() }; enumerate(l, f, arg) }
    [full cb] fn EnumChildWindows(h: usize, f: usize, arg: usize) -> i32 {
        fn walk(a: &All, h: usize, out: &mut Vec<usize>) { if let Some(w) = a.map.get(&h) { for c in &w.children { out.push(*c); walk(a, *c, out) } } }
        let mut l = Vec::new();
        { let a = all(); if h == 0 || h == DESKTOP { l = a.top.clone() } else { walk(&a, h, &mut l) } }
        enumerate(l, f, arg)
    }
    [full] fn GetWindowThreadProcessId(h: usize, p: *mut u32) -> u32 { match with(h, |w| w.tid) { Some(t) => { if !p.is_null() { *p = std::process::id() } t } None => fail(1400) as u32 } }
    [full] fn GetWindowLongPtrW(h: usize, i: i32) -> usize { long(h, i) }
    [full] fn GetWindowLongPtrA(h: usize, i: i32) -> usize { long(h, i) }
    [full] fn GetWindowLongW(h: usize, i: i32) -> i32 { long(h, i) as i32 }
    [full] fn GetWindowLongA(h: usize, i: i32) -> i32 { long(h, i) as i32 }
    [full cb] fn SetWindowLongPtrW(h: usize, i: i32, v: usize) -> usize { set_long(h, i, v, 8) }
    [full cb] fn SetWindowLongPtrA(h: usize, i: i32, v: usize) -> usize { set_long(h, i, v, 8) }
    [full cb] fn SetWindowLongW(h: usize, i: i32, v: i32) -> i32 { set_long(h, i, v as isize as usize, 4) as i32 }
    [full cb] fn SetWindowLongA(h: usize, i: i32, v: i32) -> i32 { set_long(h, i, v as isize as usize, 4) as i32 }
    [full] fn SetPropA(h: usize, n: *const i8, v: usize) -> i32 { let n = name_a(n); with(h, |w| w.props.insert(n, v)).map_or(0, |_| 1) }
    [full] fn GetPropA(h: usize, n: *const i8) -> usize { let n = name_a(n); with(h, |w| w.props.get(&n).copied()).flatten().unwrap_or(0) }
    [full cb] fn SetWindowTextW(h: usize, t: *const u16) -> i32 {
        let unicode = with(h, |w| w.unicode).unwrap_or(true);
        if unicode { msg::send(h, 0xc, 0, t as isize) as i32 } else { let c = std::ffi::CString::new(wide(t)).unwrap_or_default(); msg::send(h, 0xc, 0, c.as_ptr() as isize) as i32 }
    }
    [full] fn GetWindowTextW(h: usize, out: *mut u16, n: i32) -> i32 { default(h, 0xd, n.max(0) as usize, out as isize, true) as i32 }

    [full cb] fn SetFocus(h: usize) -> usize { focus(h) }
    [full] fn GetFocus() -> usize { msg::mine().focus() }
    [full] fn GetActiveWindow() -> usize { msg::mine().active() }
    [full cb] fn SetActiveWindow(h: usize) -> usize { let o = msg::mine().active(); activate(h, true); o }
    [full] fn GetForegroundWindow() -> usize { if !msg::FOCUSED.load(Relaxed) { return 0 } let a = msg::mine().active(); if a != 0 { return a } let t = all().top.first().and_then(|h| with(*h, |w| w.tid)); t.and_then(msg::of).map_or(0, |q| q.active()) }
    [full cb] fn SetForegroundWindow(h: usize) -> i32 {
        if with(h, |_| ()).is_none() { return fail(1400) }
        if with(h, |w| w.tid) != Some(teb::tid()) || msg::mine().active() == h { if let Some(x1) = with(h, |w| w.xid) { x11::ask_manager(x1, x().atoms._NET_ACTIVE_WINDOW, [1, 0, 0, 0, 0]) } return 1 }
        activate(h, true);
        1
    }
    [optional "queues stay separate"] fn AttachThreadInput(_a: u32, _b: u32, _on: i32) -> i32 { 1 }
    [full cb] fn SetCapture(h: usize) -> usize { set_capture(h) }
    [full cb] fn ReleaseCapture() -> i32 { set_capture(0); 1 }
    [full] fn GetCapture() -> usize { msg::mine().capture() }
    [partial "leaving only; hovering is not reported"] fn TrackMouseEvent(p: *const u8) -> i32 {
        let (f, h) = (*(p.add(4) as *const u32), *(p.add(8) as *const usize));
        if f & 2 != 0 { msg::mine().track(if f & 0x8000_0000 != 0 { 0 } else { h }) }
        1
    }
    [full] fn GetCursorPos(p: *mut [i32; 2]) -> i32 { let (a, b, _) = x11::pointer(); *p = [a, b]; trace!("mouse", "asked, it is at {a} {b}"); 1 }
    [full] fn SetCursorPos(a: i32, b: i32) -> i32 { let [a, b] = clipped([a, b]); trace!("mouse", "put at {a} {b}"); if super::control::ACTIVE.load(Relaxed) { msg::CURSOR.store([a, b]); return 1 } let _ = x().c.warp_pointer(x11rb::NONE, x().root, 0, 0, 0, 0, a as i16, b as i16); x11::flush(); msg::CURSOR.store([a, b]); 1 }
    [full] fn ClipCursor(r: *const Rect) -> i32 {
        trace!("mouse", "clip to {:?}", r.as_ref());
        clip(r.as_ref().copied());
        1
    }
    [full] fn GetClipCursor(r: *mut Rect) -> i32 { let k = CLIP.lock().unwrap().0; *r = k.unwrap_or([0, 0, x().size.0 as i32, x().size.1 as i32]); 1 }
    [full] fn SetCursor(h: usize) -> usize { set_cursor(h) }
    [full] fn GetCursor() -> usize { CURSOR.load(Relaxed) }
    [full] fn GetCursorInfo(p: *mut u8) -> i32 { let c = CURSOR.load(Relaxed); let (a, b, _) = x11::pointer(); *(p.add(4) as *mut u32) = (c != 0) as u32; *(p.add(8) as *mut usize) = c; *(p.add(16) as *mut [i32; 2]) = [a, b]; 1 }
    [partial "standard shapes only"] fn LoadCursorW(m: usize, id: usize) -> usize { if m == 0 && named_cursor(id).is_some() { 0x0200_0000 + id } else { warn_once!("cursor resources are not read"); 0x0200_0000 + 32512 } }
    [partial "standard shapes only"] fn LoadCursorA(m: usize, id: usize) -> usize { LoadCursorW(m, id) }
    [optional "the window manager shows its own icon until the program sets one"] fn LoadIconW(_m: usize, _id: usize) -> usize { 0 }
    [optional "the window manager shows its own icon until the program sets one"] fn LoadIconA(_m: usize, _id: usize) -> usize { 0 }
    [partial "standard cursors only; callers check for failure"] fn LoadImageW(m: usize, id: usize, kind: u32, _w: i32, _h: i32, _f: u32) -> usize {
        // IMAGE_CURSOR
        if m == 0 && kind == 2 && named_cursor(id).is_some() { return 0x0200_0000 + id }
        fail(1813) as usize
    }
    [full] fn CreateIconIndirect(p: *const u8) -> usize { make_icon(p) }
    [full] fn CreateCursor(_i: usize, hx: i32, hy: i32, w: i32, h: i32, and: *const u8, xor: *const u8) -> usize {
        let s = (w as usize).div_ceil(16) * 2;
        let bit = |p: *const u8, x: i32, y: i32| *p.add(y as usize * s + x as usize / 8) >> (7 - x % 8) & 1 != 0;
        let v = (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| match (bit(and, x, y), bit(xor, x, y)) { (true, false) => 0, (_, true) => 0xffff_ffff, _ => 0xff00_0000 }).collect();
        add_icon(Icon::Image { w, h, hot: (hx, hy), pixels: Arc::new(v), icon: false, xid: Default::default() })
    }
    [full] fn DestroyIcon(h: usize) -> i32 { ICONS.lock().unwrap().as_mut().and_then(|m| m.remove(&h)); 1 }
    [full] fn DestroyCursor(h: usize) -> i32 { ICONS.lock().unwrap().as_mut().and_then(|m| m.remove(&h)); 1 }
    [full] fn GetIconInfo(h: usize, p: *mut u8) -> i32 {
        let Some(Icon::Image { w, h: hh, hot, pixels, icon, .. }) = icon(h) else { return fail(1402) };
        let (Some(c), Some(m)) = (gdi::Bitmap::new(w, hh, 32, true, false, vec![]), gdi::Bitmap::new(w, hh, 1, true, false, vec![])) else { return fail(8) };
        for y in 0..hh { for x in 0..w { let v = pixels[(y * w + x) as usize]; c.set(x, y, v); m.set(x, y, if v >> 24 == 0 { 0xffffff } else { 0 }) } }
        *(p as *mut [i32; 3]) = [icon as i32, hot.0, hot.1];
        *(p.add(16) as *mut usize) = gdi::add_bitmap(m);
        *(p.add(24) as *mut usize) = gdi::add_bitmap(c);
        1
    }

    [full cb] fn GetMessageW(p: *mut msg::Msg, h: usize, a: u32, b: u32) -> i32 { give_msg(p, msg::get(msg::Filter { hwnd: h, min: a, max: b })) }
    [full cb] fn GetMessageA(p: *mut msg::Msg, h: usize, a: u32, b: u32) -> i32 { give_msg(p, msg::get(msg::Filter { hwnd: h, min: a, max: b })) }
    [full cb] fn PeekMessageW(p: *mut msg::Msg, h: usize, a: u32, b: u32, f: u32) -> i32 { match msg::peek(msg::Filter { hwnd: h, min: a, max: b }, f & 1 != 0) { Some(m) => { *p = m; 1 } None => 0 } }
    [full cb] fn PeekMessageA(p: *mut msg::Msg, h: usize, a: u32, b: u32, f: u32) -> i32 { PeekMessageW(p, h, a, b, f) }
    [full] fn TranslateMessage(m: *const msg::Msg) -> i32 { msg::translate(&*m) as i32 }
    [full cb] fn DispatchMessageW(m: *const msg::Msg) -> isize { dispatch(m) }
    [full cb] fn DispatchMessageA(m: *const msg::Msg) -> isize { dispatch(m) }
    [full] fn PostMessageW(h: usize, m: u32, w: usize, l: isize) -> i32 { if msg::post(h, m, w, l) { 1 } else { fail(1400) } }
    [full] fn PostMessageA(h: usize, m: u32, w: usize, l: isize) -> i32 { if msg::post(h, m, w, l) { 1 } else { fail(1400) } }
    [full] fn PostThreadMessageW(t: u32, m: u32, w: usize, l: isize) -> i32 { if msg::post_thread(t, msg::message(0, m, w, l)) { 1 } else { fail(1444) } }
    [full] fn PostThreadMessageA(t: u32, m: u32, w: usize, l: isize) -> i32 { if msg::post_thread(t, msg::message(0, m, w, l)) { 1 } else { fail(1444) } }
    [full] fn PostQuitMessage(c: i32) { msg::quit(c) }
    [full cb] fn SendMessageW(h: usize, m: u32, w: usize, l: isize) -> isize { if h == 0xffff { return 1 } msg::send(h, m, w, l) }
    [full cb] fn SendMessageA(h: usize, m: u32, w: usize, l: isize) -> isize { if h == 0xffff { return 1 } msg::send(h, m, w, l) }
    [full cb] fn SendMessageTimeoutW(h: usize, m: u32, w: usize, l: isize, _f: u32, ms: u32, out: *mut isize) -> isize { match msg::send_for(h, m, w, l, ms) { Some(r) => { if !out.is_null() { *out = r } 1 } None => fail(1460) as isize } }
    [full] fn SendNotifyMessageW(h: usize, m: u32, w: usize, l: isize) -> i32 { msg::notify(h, m, w, l) as i32 }
    [full] fn GetQueueStatus(f: u32) -> u32 { let s = msg::mine().status() & f; s << 16 | s }
    [full] fn GetMessageExtraInfo() -> usize { msg::mine().extra.load(Relaxed) }
    [full] fn GetMessageTime() -> u32 { msg::mine().last.lock().unwrap().time }
    [full] fn GetMessagePos() -> u32 { let p = msg::mine().last.lock().unwrap().pt; (p[1] as u32 & 0xffff) << 16 | p[0] as u32 & 0xffff }
    [full] fn GetCurrentInputMessageSource(p: *mut [u32; 2]) -> i32 { *p = [4, 1]; 1 }
    [full cb] fn MsgWaitForMultipleObjectsEx(n: u32, h: *const usize, ms: u32, _mask: u32, f: u32) -> u32 { match objects(n, h) { Some(v) => msg::wait(&v, f & 1 != 0, ms, f & 2 != 0, f & 4 != 0), None => { fail(6); u32::MAX } } }
    [full cb] fn MsgWaitForMultipleObjects(n: u32, h: *const usize, all: i32, ms: u32, _mask: u32) -> u32 { match objects(n, h) { Some(v) => msg::wait(&v, all != 0, ms, false, false), None => { fail(6); u32::MAX } } }
    [full] fn SetTimer(h: usize, id: usize, ms: u32, f: usize) -> usize { msg::set_timer(h, id, ms, f) }
    [full] fn KillTimer(h: usize, id: usize) -> i32 { msg::kill_timer(h, id) as i32 }
    [full] fn RegisterWindowMessageW(n: *const u16) -> u32 { registered(&wide(n)) }
    [partial "hooks are remembered but only thread message hooks would run"] fn SetWindowsHookExA(kind: i32, _f: usize, _m: usize, _t: u32) -> usize { warn_once!("window hook of type {kind} is installed but never called"); 0x486f_6f6b }
    [full] fn UnhookWindowsHookEx(_h: usize) -> i32 { 1 }
    [full] fn CallNextHookEx(_h: usize, _c: i32, _w: usize, _l: isize) -> isize { 0 }
    [optional "no accessibility events are sent"] fn SetWinEventHook(_a: u32, _b: u32, _m: usize, _f: usize, _p: u32, _t: u32, _fl: u32) -> usize { 0x5765_4576 }
    [optional "no accessibility events are sent"] fn UnhookWinEvent(_h: usize) -> i32 { 1 }

    [full cb] fn BeginPaint(h: usize, p: *mut u8) -> usize {
        let Some((r, erase)) = with(h, |w| (std::mem::take(&mut w.dirty), std::mem::take(&mut w.erase))) else { return fail(1400) as usize };
        let d = window_dc(h, false);
        gdi::set_clip(d, r);
        let kept = if erase { msg::send(h, 0x14, d, 0) == 0 } else { false };
        std::ptr::write_bytes(p, 0, 72);
        *(p as *mut usize) = d;
        *(p.add(8) as *mut u32) = kept as u32;
        *(p.add(12) as *mut Rect) = r;
        d
    }
    [full] fn EndPaint(_h: usize, p: *const u8) -> i32 { gdi::delete(*(p as *const usize)); 1 }
    [full] fn GetDC(h: usize) -> usize { window_dc(h, false) }
    [partial "clipping flags are not needed: X clips children"] fn GetDCEx(h: usize, _r: usize, f: u32) -> usize { window_dc(h, f & 1 != 0) }
    [full] fn GetWindowDC(h: usize) -> usize { window_dc(h, true) }
    [full] fn ReleaseDC(_h: usize, d: usize) -> i32 { gdi::delete(d) as i32 }
    [full] fn InvalidateRect(h: usize, r: *const Rect, erase: i32) -> i32 { if h == 0 { return 1 } invalidate(h, r.as_ref().copied(), erase != 0, false) as i32 }
    [full cb] fn RedrawWindow(h: usize, r: *const Rect, _rgn: usize, f: u32) -> i32 {
        if f & 1 != 0 { invalidate(h, r.as_ref().copied(), f & 4 != 0, f & 0x80 != 0); }
        if f & 8 != 0 { with(h, |w| w.dirty = [0; 4]); }
        if f & 0x100 != 0 { UpdateWindow(h); }
        1
    }
    [full cb] fn UpdateWindow(h: usize) -> i32 { if with(h, |w| !is_empty(w.dirty)) == Some(true) && visible(&all(), h) { msg::send(h, 0xf, 0, 0); } 1 }
    [full] fn GetUpdateRect(h: usize, r: *mut Rect, _erase: i32) -> i32 { let d = with(h, |w| w.dirty).unwrap_or([0; 4]); if !r.is_null() { *r = d } !is_empty(d) as i32 }
    [full] fn FillRect(d: usize, r: *const Rect, b: usize) -> i32 { if let Some(c) = gdi::dc(d) { if let Some(k) = gdi::brush_color(Some(&c), b) { gdi::fill(&c, *r, k) } } 1 }
    [full] fn UpdateLayeredWindow(h: usize, _d: usize, pos: *const [i32; 2], size: *const [i32; 2], src: usize, from: *const [i32; 2], _key: u32, blend: *const [u8; 4], _f: u32) -> i32 { layered(h, pos, size, src, from, blend) }
    [full cb] fn UpdateLayeredWindowIndirect(h: usize, p: *const u8) -> i32 { let q = |o: usize| *(p.add(o) as *const usize); layered(h, q(16) as *const _, q(24) as *const _, q(32), q(40) as *const _, q(56) as *const _) }
    [partial "whole-window opacity; colour keys are ignored"] fn SetLayeredWindowAttributes(h: usize, _key: u32, alpha: u8, f: u32) -> i32 {
        let Some(xid) = with(h, |w| w.xid) else { return fail(1400) };
        if f & 2 != 0 { x11::set_cardinals(xid, x().atoms._NET_WM_WINDOW_OPACITY, AtomEnum::CARDINAL, &[alpha as u32 * 0x0101_0101]); x11::flush() }
        1
    }
    [full] fn SetWindowRgn(h: usize, r: usize, _redraw: i32) -> i32 {
        let Some(xid) = with(h, |w| w.xid) else { return 0 };
        if r == 0 { let _ = x().c.shape_mask(shape::SO::SET, shape::SK::BOUNDING, xid, 0, 0, x11rb::NONE); }
        else if let Some(v) = gdi::region(r) {
            let v: Vec<Rectangle> = v.iter().map(|r| Rectangle { x: r[0] as i16, y: r[1] as i16, width: (r[2] - r[0]) as u16, height: (r[3] - r[1]) as u16 }).collect();
            let _ = x().c.shape_rectangles(shape::SO::SET, shape::SK::BOUNDING, ClipOrdering::UNSORTED, xid, 0, 0, &v);
            gdi::delete(r);
        }
        x11::flush();
        1
    }
    [full] fn GetSysColor(i: i32) -> u32 { sys_color(i) }
    [full] fn GetSysColorBrush(i: i32) -> usize { i as usize + 1 }

    [full] fn GetSystemMetrics(i: i32) -> i32 { metric(i) }
    [full] fn GetSystemMetricsForDpi(i: i32, _d: u32) -> i32 { metric(i) }
    [partial "the values programs commonly read"] fn SystemParametersInfoW(a: u32, n: u32, p: *mut u8, _f: u32) -> i32 { parameters(a, n, p) }
    [partial "the values programs commonly read"] fn SystemParametersInfoA(a: u32, n: u32, p: *mut u8, _f: u32) -> i32 { if matches!(a, 0x29 | 0x1f) { warn_once!("SystemParametersInfoA for fonts is not supported"); return fail(87) } parameters(a, n, p) }
    [full] fn GetDpiForWindow(_h: usize) -> u32 { 96 }
    [full] fn GetDpiForSystem() -> u32 { 96 }
    [full] fn SetProcessDPIAware() -> i32 { 1 }
    [full] fn MonitorFromWindow(h: usize, f: u32) -> usize { let r = screen_rect(h).unwrap_or([0; 4]); handle_at(((r[0] + r[2]) / 2, (r[1] + r[3]) / 2), f) }
    [full] fn MonitorFromPoint(p: u64, f: u32) -> usize { handle_at((p as i32, (p >> 32) as i32), f) }
    [full] fn MonitorFromRect(r: *const Rect, f: u32) -> usize { let r = *r; handle_at(((r[0] + r[2]) / 2, (r[1] + r[3]) / 2), f) }
    [full] fn GetMonitorInfoW(h: usize, p: *mut u8) -> i32 { monitor_info(h, p, true) }
    [full] fn GetMonitorInfoA(h: usize, p: *mut u8) -> i32 { monitor_info(h, p, false) }
    [full cb] fn EnumDisplayMonitors(_d: usize, clip: *const Rect, f: usize, arg: usize) -> i32 {
        for (i, m) in monitors().iter().enumerate() {
            let mut b = bounds(m);
            if let Some(c) = clip.as_ref() { b = intersect(b, *c); if is_empty(b) { continue } }
            if abi::call_pe(f, MONITOR + i, 0, b.as_mut_ptr() as usize, arg) as i32 == 0 { return 0 }
        }
        1
    }
    [full] fn EnumDisplayDevicesW(dev: *const u16, i: u32, p: *mut u8, f: u32) -> i32 { display_device(if dev.is_null() { None } else { Some(wide(dev)) }, i, p, f, true) }
    [full] fn EnumDisplayDevicesA(dev: *const i8, i: u32, p: *mut u8, f: u32) -> i32 { display_device(if dev.is_null() { None } else { Some(narrow(dev)) }, i, p, f, false) }
    [partial "the current mode only"] fn EnumDisplaySettingsA(dev: *const i8, i: u32, p: *mut u8) -> i32 {
        if !matches!(i, 0 | 0xffff_ffff | 0xffff_fffe) { return 0 }
        let n = if dev.is_null() { 0 } else { narrow(dev).trim_start_matches("\\\\.\\DISPLAY").parse::<usize>().unwrap_or(1).max(1) - 1 };
        let m = monitors();
        let Some(m) = m.get(n) else { return 0 };
        // DEVMODEA: position 44, bits 104, width 108, height 112, rate 120.
        for (o, v) in [(40, 0x5c_0020u32), (44, m.0[0] as u32), (48, m.0[1] as u32), (104, 32), (108, m.0[2] as u32), (112, m.0[3] as u32), (116, 0), (120, x11::refresh_rate())] { (p.add(o) as *mut u32).write_unaligned(v) }
        1
    }

    [full] fn GetKeyState(v: i32) -> i16 { let k = keyboard_state()[v as u8 as usize]; ((k & 0x80 != 0) as i16).wrapping_neg() & !1 | (k & 1) as i16 }
    [full] fn GetAsyncKeyState(v: i32) -> i16 { if msg::FOCUSED.load(Relaxed) && keys::NOW[v as u8 as usize].load(Relaxed) & 0x80 != 0 { i16::MIN } else { 0 } }
    [full] fn GetKeyboardState(p: *mut [u8; 256]) -> i32 { *p = keyboard_state(); 1 }
    [full] fn MapVirtualKeyW(v: u32, how: u32) -> u32 { keys::map(v, how) }
    [partial "no dead keys"] fn ToUnicode(_v: u32, scan: u32, k: *const [u8; 256], out: *mut u16, n: i32, _f: u32) -> i32 {
        let ext = scan & 0x100 != 0 || matches!(_v as u8, 0x21..=0x28 | 0x2d | 0x2e | 0x5b..=0x5d | 0x6f);
        match keys::text(scan as u8, ext, &*k) { Some(c) => { let mut b = [0; 2]; let s = c.encode_utf16(&mut b); if s.len() > n.max(0) as usize { return 0 } std::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len()); if s.len() < n as usize { *out.add(s.len()) = 0 } s.len() as i32 } None => 0 }
    }
    [partial "no dead keys"] fn ToAscii(_v: u32, scan: u32, k: *const [u8; 256], out: *mut u16, _f: u32) -> i32 { match keys::text(scan as u8, false, &*k) { Some(c) if c.is_ascii() => { *out = c as u16; 1 } _ => 0 } }
    [full] fn GetKeyboardLayout(_t: u32) -> usize { 0x0409_0409 }
    [full] fn GetKeyboardLayoutList(n: i32, p: *mut usize) -> i32 { if n > 0 { *p = 0x0409_0409 } 1 }
    [full] fn GetDoubleClickTime() -> u32 { 500 }
    [full] fn GetCaretBlinkTime() -> u32 { 530 }
    [optional "Qt draws its own caret"] fn CreateCaret(_h: usize, _b: usize, _w: i32, _hh: i32) -> i32 { 1 }
    [optional "Qt draws its own caret"] fn DestroyCaret() -> i32 { 1 }
    [optional "Qt draws its own caret"] fn HideCaret(_h: usize) -> i32 { 1 }
    [optional "Qt draws its own caret"] fn ShowCaret(_h: usize) -> i32 { 1 }
    [optional "Qt draws its own caret"] fn SetCaretPos(_x: i32, _y: i32) -> i32 { 1 }

    [full] fn RegisterRawInputDevices(p: *const u8, n: u32, size: u32) -> i32 {
        for i in 0..n as usize {
            // RAWINPUTDEVICE: usage page, usage, flags, target.
            let d = p.add(i * size as usize);
            let ([page, usage], f, t) = (*(d as *const [u16; 2]), *(d.add(4) as *const u32), *(d.add(8) as *const usize));
            if (page, usage) != (1, 2) { warn_once!("raw input for usage {page}/{usage} is not supported"); continue }
            let on = f & 1 == 0;
            trace!("mouse", "raw input {on} flags {f:#x} for {t:#x}");
            RAW.lock().unwrap().target = on.then_some(t);
            use x11rb::protocol::xinput::{self, ConnectionExt as _};
            let mask = if on { xinput::XIEventMask::RAW_MOTION } else { xinput::XIEventMask::from(0u32) };
            let _ = x().c.xinput_xi_select_events(x().root, &[xinput::EventMask { deviceid: xinput::Device::ALL_MASTER.into(), mask: vec![mask] }]);
            x11::flush();
        }
        1
    }
    [full] fn GetRawInputData(h: usize, what: u32, out: *mut u8, n: *mut u32, _hdr: u32) -> u32 {
        let r = RAW.lock().unwrap();
        let Some(d) = h.checked_sub(RAW_HANDLE).and_then(|i| r.ring.get(i)) else { fail(6); return u32::MAX };
        let want = if what == 0x1000_0005 { 24 } else { 48 };
        if out.is_null() { *n = want; return 0 }
        if *n < want { *n = want; fail(122); return u32::MAX }
        std::ptr::copy_nonoverlapping(d.as_ptr().cast(), out, want as usize);
        want
    }
    [full] fn GetRawInputDeviceList(p: *mut [usize; 2], n: *mut u32, _s: u32) -> u32 { if p.is_null() { *n = 1; return 0 } if *n < 1 { *n = 1; fail(122); return u32::MAX } *p = [MOUSE, 0]; 1 }
    [partial "one mouse"] fn GetRawInputDeviceInfoA(h: usize, what: u32, p: *mut u8, n: *mut u32) -> u32 {
        if h != MOUSE { fail(6); return u32::MAX }
        match what {
            0x2000_0007 => { let s = "\\\\?\\HID#MOUSE"; if p.is_null() { *n = s.len() as u32 + 1; return 0 } crate::dll::give_narrow(s, p, *n); s.len() as u32 }
            0x2000_000b => { if p.is_null() { *n = 32; return 0 } *(p as *mut [u32; 8]) = [32, 0, 256, 5, 0, 0, 0, 0]; 32 }
            _ => { fail(87); u32::MAX }
        }
    }

    [partial "printed to the log and answered with the harmless choice"] fn MessageBoxW(_h: usize, t: *const u16, c: *const u16, k: u32) -> i32 { message_box(&wide(t), &wide(c), k) }
    [partial "printed to the log and answered with the harmless choice"] fn MessageBoxA(_h: usize, t: *const i8, c: *const i8, k: u32) -> i32 { message_box(&narrow(t), &narrow(c), k) }
    [full] fn MessageBeep(_k: u32) -> i32 { let _ = x().c.bell(0); x11::flush(); 1 }
    [full] fn FlashWindowEx(p: *const u8) -> i32 {
        let (h, f) = (*(p.add(8) as *const usize), *(p.add(16) as *const u32));
        if let Some(w) = with(h, |w| w.xid) { x11::ask_manager(w, x().atoms._NET_WM_STATE, [(f != 0) as u32, x().atoms._NET_WM_STATE_DEMANDS_ATTENTION, 0, 1, 0]) }
        0
    }
    [optional "devices are not announced"] fn RegisterDeviceNotificationW(_h: usize, _f: usize, _fl: u32) -> usize { 0x4465_7600 }
    [optional "devices are not announced"] fn UnregisterDeviceNotification(_h: usize) -> i32 { 1 }
    [optional "power changes are not announced"] fn RegisterPowerSettingNotification(_h: usize, _g: usize, _f: u32) -> usize { 0x506f_7700 }
    [optional "power changes are not announced"] fn UnregisterPowerSettingNotification(_h: usize) -> i32 { 1 }
    [optional "there is no touch screen support"] fn RegisterTouchWindow(_h: usize, _f: u32) -> i32 { fail(50) }
    [optional "there is no touch screen support"] fn UnregisterTouchWindow(_h: usize) -> i32 { fail(50) }
    [optional "there is no touch screen support"] fn IsTouchWindow(_h: usize, _f: usize) -> i32 { 0 }
    [optional "messages are not filtered between processes"] fn ChangeWindowMessageFilterEx(_h: usize, _m: u32, _a: u32, _s: usize) -> i32 { 1 }
    [full] fn GetProcessWindowStation() -> usize { 0x5753_7461 }
    [partial "flags of the visible window station"] fn GetUserObjectInformationW(_h: usize, what: i32, p: *mut u8, n: u32, need: *mut u32) -> i32 {
        if what == 1 { if !need.is_null() { *need = 12 } if n < 12 { return fail(122) } *(p as *mut [u32; 3]) = [0, 0, 1]; return 1 }
        if what == 2 { let r = crate::dll::give_wide("WinSta0", p as *mut u16, n / 2); if !need.is_null() { *need = 16 } return if r * 2 >= n { fail(122) } else { 1 } }
        fail(87)
    }

    [full] fn SetRect(p: *mut Rect, a: i32, b: i32, c: i32, d: i32) -> i32 { *p = [a, b, c, d]; 1 }
    [full] fn SetRectEmpty(p: *mut Rect) -> i32 { *p = [0; 4]; 1 }
    [full] fn CopyRect(p: *mut Rect, q: *const Rect) -> i32 { *p = *q; 1 }
    [full] fn IsRectEmpty(p: *const Rect) -> i32 { is_empty(*p) as i32 }
    [full] fn EqualRect(p: *const Rect, q: *const Rect) -> i32 { (*p == *q) as i32 }
    [full] fn PtInRect(p: *const Rect, q: u64) -> i32 { let (r, x, y) = (*p, q as i32, (q >> 32) as i32); (x >= r[0] && x < r[2] && y >= r[1] && y < r[3]) as i32 }
    [full] fn CharNextW(p: *const u16) -> *const u16 { if *p == 0 { p } else if *p & 0xfc00 == 0xd800 && *p.add(1) & 0xfc00 == 0xdc00 { p.add(2) } else { p.add(1) } }
    [full] fn CharPrevW(a: *const u16, p: *const u16) -> *const u16 { if p <= a { a } else if p.offset_from(a) >= 2 && *p.sub(1) & 0xfc00 == 0xdc00 { p.sub(2) } else { p.sub(1) } }
    [full] fn CharNextExA(_cp: u16, p: *const u8, _f: u32) -> *const u8 { if *p == 0 { return p } let mut q = p.add(1); while *q & 0xc0 == 0x80 { q = q.add(1) } q }
}

unsafe fn display_device(dev: Option<String>, i: u32, p: *mut u8, flags: u32, unicode: bool) -> i32 {
    let m = monitors();
    let k = match &dev { None => i as usize, Some(d) => if i > 0 { return 0 } else { d.trim_start_matches("\\\\.\\DISPLAY").parse::<usize>().unwrap_or(0).wrapping_sub(1) } };
    let Some(mon) = m.get(k) else { return 0 };
    let _ = flags;
    // DISPLAY_DEVICE: name 32, description 128, state, id 128, key 128.
    let (name, text) = match dev { None => (format!("\\\\.\\DISPLAY{}", k + 1), "X11 display".to_string()), Some(d) => (format!("{d}\\Monitor0"), mon.1.clone()) };
    let u = if unicode { 2 } else { 1 };
    let put = |at: usize, s: &str, n: u32| if unicode { crate::dll::give_wide(s, p.add(at) as *mut u16, n) } else { crate::dll::give_narrow(s, p.add(at), n) };
    put(4, &name, 32);
    put(4 + 32 * u, &text, 128);
    *(p.add(4 + 160 * u) as *mut u32) = 1 | if k == 0 { 4 } else { 0 };
    put(8 + 160 * u, &format!("MONITOR\\X11_{}", mon.1), 128);
    put(8 + 288 * u, "", 128);
    1
}
