//! The connection to the X server.
//!
//! One xcb connection is shared by all threads; xcb does its own locking. A
//! single thread reads events and hands them, untranslated, to the queue of
//! the thread that owns the window.

use crate::trace;
use std::sync::OnceLock;
use x11rb::connection::Connection;
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xproto::{self, ConnectionExt as _, *};
use x11rb::protocol::{randr, shm, xkb, Event};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;

x11rb::atom_manager! {
    pub Atoms: AtomCookies {
        WM_PROTOCOLS, WM_DELETE_WINDOW, WM_STATE, WM_CHANGE_STATE, UTF8_STRING, CLIPBOARD, TARGETS, INCR,
        INTOX_CLIPBOARD, _NET_WM_NAME, _NET_WM_PID, _NET_WM_STATE, _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ, _NET_WM_STATE_FULLSCREEN, _NET_WM_STATE_ABOVE, _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_MODAL, _NET_WM_STATE_DEMANDS_ATTENTION, _NET_ACTIVE_WINDOW, _NET_WM_MOVERESIZE, _NET_WORKAREA,
        _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_NORMAL, _NET_WM_WINDOW_TYPE_DIALOG, _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP, _NET_WM_WINDOW_TYPE_SPLASH, _NET_WM_ICON, _NET_WM_WINDOW_OPACITY,
        _MOTIF_WM_HINTS, _NET_WM_PING,
    }
}

pub struct X {
    /// The selection a compositor of this screen owns.
    compositor: u32,
    pub c: XCBConnection,
    pub root: u32,
    pub depth: u8,
    pub visual: u32,
    /// A 32-bit visual with alpha and its colour map.
    pub argb: Option<(u32, u32)>,
    pub atoms: Atoms,
    pub shm: bool,
    pub raw_motion: bool,
    pub size: (u16, u16),
}

/// The connection; stops with a clear message when there is no display.
pub fn x() -> &'static X {
    static C: OnceLock<X> = OnceLock::new();
    C.get_or_init(|| {
        let x = connect().unwrap_or_else(|e| crate::diag::fatal(&format!("cannot use the X display: {e}"), None));
        std::thread::Builder::new().name("x11".into()).spawn(read).expect("cannot start the X11 thread");
        x
    })
}

fn connect() -> Result<X, Box<dyn std::error::Error>> {
    let (c, n) = XCBConnection::connect(None)?;
    let s = c.setup().roots[n].clone();
    let atoms = Atoms::new(&c)?.reply()?;
    let argb = s.allowed_depths.iter().find(|d| d.depth == 32).and_then(|d| d.visuals.iter().find(|v| v.class == VisualClass::TRUE_COLOR)).map(|v| v.visual_id);
    let argb = match argb {
        Some(v) => {
            let m = c.generate_id()?;
            c.create_colormap(ColormapAlloc::NONE, m, s.root, v)?;
            Some((v, m))
        }
        None => None,
    };
    let shm = shm::query_version(&c)?.reply().is_ok_and(|v| (v.major_version, v.minor_version) >= (1, 2));
    let raw_motion = c.xinput_xi_query_version(2, 2)?.reply().is_ok();
    randr::query_version(&c, 1, 5)?.reply()?;
    // Held keys arrive as repeated presses without releases in between.
    xkb::use_extension(&c, 1, 0)?.reply()?;
    let (kbd, repeat) = (u16::from(xkb::ID::USE_CORE_KBD), xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT);
    xkb::per_client_flags(&c, kbd, repeat, repeat, xkb::BoolCtrl::from(0u8), xkb::BoolCtrl::from(0u8), xkb::BoolCtrl::from(0u8))?.reply()?;
    c.change_window_attributes(s.root, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;
    c.flush()?;
    trace!("window", "X display ready: depth {}, shared memory {shm}, raw motion {raw_motion}", s.root_depth);
    // The extension has to be asked for before it is used.
    let _ = x11rb::protocol::composite::query_version(&c, 0, 4)?.reply();
    let compositor = c.intern_atom(false, format!("_NET_WM_CM_S{n}").as_bytes())?.reply()?.atom;
    Ok(X { compositor, root: s.root, depth: s.root_depth, visual: s.root_visual, argb, atoms, shm, raw_motion, size: (s.width_in_pixels, s.height_in_pixels), c })
}

fn read() {
    loop {
        match x().c.wait_for_event() {
            Ok(Event::Error(e)) => trace!("window", "X error {:?} for request {:?}, value {:#x}", e.error_kind, e.request_name, e.bad_value),
            Ok(e) => super::msg::on_event(e),
            Err(e) => crate::diag::fatal(&format!("the X server connection was lost: {e}"), None),
        }
    }
}

pub fn flush() {
    let _ = x().c.flush();
}

/// Waits until the server has handled everything sent so far.
pub fn sync() {
    let _ = x().c.sync();
}

/// (x, y, w, h) of every monitor, the primary one first.
pub fn monitors() -> Vec<([i32; 4], String)> {
    let x = x();
    let mut v = Vec::new();
    if let Some(r) = randr::get_monitors(&x.c, x.root, true).ok().and_then(|c| c.reply().ok()) {
        for m in r.monitors {
            let n = x.c.get_atom_name(m.name).ok().and_then(|c| c.reply().ok()).map(|r| String::from_utf8_lossy(&r.name).into_owned());
            v.push((!m.primary, [m.x as i32, m.y as i32, m.width as i32, m.height as i32], n.unwrap_or_default()));
        }
    }
    v.sort_by_key(|m| m.0);
    if v.is_empty() {
        v.push((false, [0, 0, x.size.0 as i32, x.size.1 as i32], "screen".into()));
    }
    v.into_iter().map(|(_, r, n)| (r, n)).collect()
}

pub fn refresh_rate() -> u32 {
    let x = x();
    let Some(r) = randr::get_screen_resources_current(&x.c, x.root).ok().and_then(|c| c.reply().ok()) else { return 60 };
    for c in &r.crtcs {
        if let Some(i) = randr::get_crtc_info(&x.c, *c, 0).ok().and_then(|c| c.reply().ok()) {
            if let Some(m) = r.modes.iter().find(|m| m.id == i.mode && i.mode != 0) {
                let d = m.htotal as u64 * m.vtotal as u64;
                if d > 0 { return ((m.dot_clock as u64 + d / 2) / d) as u32 }
            }
        }
    }
    60
}

/// The screen without panels.
pub fn work_area() -> Option<[i32; 4]> {
    let x = x();
    let r = x.c.get_property(false, x.root, x.atoms._NET_WORKAREA, AtomEnum::CARDINAL, 0, 4).ok()?.reply().ok()?;
    let v: Vec<u32> = r.value32()?.collect();
    (v.len() == 4 && v[2] > 0).then(|| [v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32])
}

pub fn pointer() -> (i32, i32, u16) {
    if super::control::ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        let (x, y) = super::msg::CURSOR.load();
        return (x, y, 0);
    }
    pointer_on_screen()
}

pub fn pointer_on_screen() -> (i32, i32, u16) {
    let x = x();
    x.c.query_pointer(x.root).ok().and_then(|c| c.reply().ok()).map_or((0, 0, 0), |r| (r.root_x as i32, r.root_y as i32, u16::from(r.mask)))
}

/// Position of a window's origin on the screen.
pub fn origin(w: u32) -> Option<(i32, i32)> {
    let x = x();
    let r = x.c.translate_coordinates(w, x.root, 0, 0).ok()?.reply().ok()?;
    Some((r.dst_x as i32, r.dst_y as i32))
}

/// A request to the window manager about one of our windows.
pub fn ask_manager(w: u32, kind: u32, data: [u32; 5]) {
    let x = x();
    let e = ClientMessageEvent::new(32, w, kind, data);
    let _ = x.c.send_event(false, x.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, e);
    flush();
}

pub fn set_atoms(w: u32, p: u32, v: &[u32]) {
    let _ = x().c.change_property32(PropMode::REPLACE, w, p, AtomEnum::ATOM, v);
}
pub fn set_cardinals(w: u32, p: u32, kind: impl Into<u32>, v: &[u32]) {
    let _ = x().c.change_property32(PropMode::REPLACE, w, p, kind.into(), v);
}

pub fn get_atoms(w: u32, p: u32) -> Vec<u32> {
    let c = &x().c;
    c.get_property(false, w, p, AtomEnum::ANY, 0, 64).ok().and_then(|c| c.reply().ok()).and_then(|r| r.value32().map(|v| v.collect())).unwrap_or_default()
}

/// Whether something blends transparent windows with what is behind them.
pub fn composited() -> bool {
    let x = x();
    x.c.get_selection_owner(x.compositor).ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.owner != 0)
}

/// Cursor shapes by the names cursor themes use.
pub fn themed_cursor(name: &str) -> u32 {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static C: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None);
    let x = x();
    let mut m = C.lock().unwrap();
    *m.get_or_insert_with(HashMap::new).entry(name.into()).or_insert_with(|| {
        use x11rb::resource_manager::{new_from_default, Database};
        let load = |db: &Database| {
            let h = x11rb::cursor::Handle::new(&x.c, 0, db).ok()?.reply().ok()?;
            h.load_cursor(&x.c, name).ok().filter(|c| *c != 0)
        };
        let own = new_from_default(&x.c).ok();
        // Without a theme of the user's own there is often none called
        // "default" either. Then the one GTK programs use, then the shapes
        // every X server has.
        own.as_ref().and_then(load).or_else(|| {
            let size = own.as_ref().and_then(|d| d.get_value::<u32>("Xcursor.size", "").ok().flatten()).unwrap_or(24);
            load(&Database::new_from_data(format!("Xcursor.theme: Adwaita\nXcursor.size: {size}\n").as_bytes()))
        }).or_else(|| font_cursor(name)).unwrap_or(0)
    })
}

/// A shape from the X server's cursor font, by its place in there.
fn font_cursor(name: &str) -> Option<u32> {
    let glyph = match name {
        "xterm" => 152, "watch" | "left_ptr_watch" => 150, "crosshair" => 34, "sb_up_arrow" => 114, "fleur" => 52,
        "bottom_right_corner" => 14, "bottom_left_corner" => 12,
        "sb_h_double_arrow" => 108, "sb_v_double_arrow" => 116, "hand2" => 60, "question_arrow" => 92,
        "crossed_circle" => 0, _ => 68,
    };
    let c = &x().c;
    let (f, id) = (c.generate_id().ok()?, c.generate_id().ok()?);
    c.open_font(f, b"cursor").ok()?;
    c.create_glyph_cursor(id, f, f, glyph, glyph + 1, 0, 0, 0, !0, !0, !0).ok()?.check().ok()?;
    let _ = c.close_font(f);
    Some(id)
}

pub fn blank_cursor() -> u32 {
    static B: OnceLock<u32> = OnceLock::new();
    *B.get_or_init(|| {
        let x = x();
        let make = || -> Result<u32, Box<dyn std::error::Error>> {
            let (p, g, c) = (x.c.generate_id()?, x.c.generate_id()?, x.c.generate_id()?);
            x.c.create_pixmap(1, p, x.root, 1, 1)?;
            x.c.create_gc(g, p, &CreateGCAux::new().foreground(0))?;
            x.c.poly_fill_rectangle(p, g, &[Rectangle { x: 0, y: 0, width: 1, height: 1 }])?;
            x.c.create_cursor(c, p, p, 0, 0, 0, 0, 0, 0, 0, 0)?;
            x.c.free_gc(g)?;
            x.c.free_pixmap(p)?;
            Ok(c)
        };
        make().unwrap_or(0)
    })
}

pub use xproto::Window as Xid;
