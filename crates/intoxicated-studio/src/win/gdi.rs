//! gdi32: device contexts, bitmaps and the font list.
//!
//! Qt draws into DIB sections itself and only copies them to windows, so
//! that path is the fast one: a DIB section is shared memory that the X
//! server reads directly. Text is drawn by Qt's FreeType engine; the GDI
//! text functions are not implemented and say so when called.

use super::{user, x11};
use crate::dll::{fail, wide};
use crate::{abi, api, warn_once};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_void, CStr, CString};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use x11rb::connection::Connection;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, *};

pub type Rect = [i32; 4]; // left, top, right, bottom

pub fn intersect(a: Rect, b: Rect) -> Rect {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
}
pub fn is_empty(r: Rect) -> bool {
    r[2] <= r[0] || r[3] <= r[1]
}
pub fn unite(a: Rect, b: Rect) -> Rect {
    if is_empty(a) { return b }
    if is_empty(b) { return a }
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

pub struct Bitmap {
    pub w: i32,
    pub h: i32,
    pub bpp: u16,
    pub stride: usize,
    pub bits: *mut u8,
    pub top_down: bool,
    dib: bool,
    palette: Vec<u32>,
    size: usize,
    fd: Option<OwnedFd>,
    /// The server's name for the memory, 0 before first use.
    seg: AtomicU32,
}
// SAFETY: plain memory; GDI leaves synchronising access to the program.
unsafe impl Send for Bitmap {}
unsafe impl Sync for Bitmap {}

impl Drop for Bitmap {
    fn drop(&mut self) {
        let s = *self.seg.get_mut();
        if s != 0 {
            let _ = x11::x().c.shm_detach(s);
        }
        // SAFETY: the mapping made in `new`.
        unsafe { libc::munmap(self.bits.cast(), self.size) };
    }
}

impl Bitmap {
    pub fn new(w: i32, h: i32, bpp: u16, top_down: bool, dib: bool, palette: Vec<u32>) -> Option<Bitmap> {
        if w <= 0 || h <= 0 || w > 32768 || h > 32768 || !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) { return None }
        let stride = (w as usize * bpp as usize).div_ceil(32) * 4;
        let size = (stride * h as usize + 4095) & !4095;
        // SAFETY: a new shared memory object and mapping, owned by the result.
        unsafe {
            let fd = libc::shm_open(libc::SHM_ANON, libc::O_RDWR | libc::O_CLOEXEC, 0o600);
            if fd < 0 { return None }
            let fd = OwnedFd::from_raw_fd(fd);
            use std::os::fd::AsRawFd;
            if libc::ftruncate(fd.as_raw_fd(), size as i64) != 0 { return None }
            let p = libc::mmap(std::ptr::null_mut(), size, 3, libc::MAP_SHARED, fd.as_raw_fd(), 0);
            if p == libc::MAP_FAILED { return None }
            Some(Bitmap { w, h, bpp, stride, bits: p.cast(), top_down, dib, palette, size, fd: Some(fd), seg: 0.into() })
        }
    }
    /// The start of row `y`, counted from the top.
    pub fn row(&self, y: i32) -> *mut u8 {
        let y = if self.top_down { y } else { self.h - 1 - y };
        // SAFETY: callers pass 0 <= y < h.
        unsafe { self.bits.add(y as usize * self.stride) }
    }
    /// 0xAARRGGBB. Formats without alpha give 0.
    pub unsafe fn get(&self, x: i32, y: i32) -> u32 {
        let r = self.row(y);
        let x = x as usize;
        let pal = |i: usize| self.palette.get(i).copied().unwrap_or(if i == 0 { 0 } else { 0xffffff });
        match self.bpp {
            32 => (r as *const u32).add(x).read(),
            24 => { let p = r.add(3 * x); *p as u32 | (*p.add(1) as u32) << 8 | (*p.add(2) as u32) << 16 }
            16 => { let v = (r as *const u16).add(x).read() as u32; (v & 0x7c00) << 9 | (v & 0x3e0) << 6 | (v & 0x1f) << 3 }
            8 => pal(*r.add(x) as usize),
            4 => pal((*r.add(x / 2) >> if x % 2 == 0 { 4 } else { 0 }) as usize & 15),
            _ => pal((*r.add(x / 8) >> (7 - x % 8)) as usize & 1),
        }
    }
    pub unsafe fn set(&self, x: i32, y: i32, c: u32) {
        let r = self.row(y);
        let x = x as usize;
        match self.bpp {
            32 => (r as *mut u32).add(x).write(c),
            24 => { let p = r.add(3 * x); (*p, *p.add(1), *p.add(2)) = (c as u8, (c >> 8) as u8, (c >> 16) as u8) }
            16 => (r as *mut u16).add(x).write(((c >> 9) & 0x7c00 | (c >> 6) & 0x3e0 | (c >> 3) & 0x1f) as u16),
            1 => { let b = 0x80 >> (x % 8); let p = r.add(x / 8); if c & 0xffffff == 0xffffff { *p |= b } else { *p &= !b } }
            _ => warn_once!("drawing into {}-bit bitmaps is not supported", self.bpp),
        }
    }
    fn segment(&self) -> Option<u32> {
        let s = self.seg.load(Relaxed);
        if s != 0 { return Some(s) }
        let x = x11::x();
        if !x.shm { return None }
        let id = x.c.generate_id().ok()?;
        let fd = self.fd.as_ref()?.try_clone().ok()?;
        x.c.shm_attach_fd(id, fd, false).ok()?.check().ok()?;
        self.seg.store(id, Relaxed);
        Some(id)
    }
}

/// Copies part of a bitmap to a drawable.
pub fn put(b: &Bitmap, src: (i32, i32), target: u32, depth: u8, dst: (i32, i32), w: i32, h: i32) {
    let x = x11::x();
    let gc = gc(target, depth);
    if b.bpp == 32 && b.top_down {
        if let Some(seg) = b.segment() {
            let _ = x.c.shm_put_image(
                target, gc, (b.stride / 4) as u16, b.h as u16, src.0 as u16, src.1 as u16, w as u16, h as u16, dst.0 as i16, dst.1 as i16,
                depth, ImageFormat::Z_PIXMAP.into(), false, seg, 0,
            );
            // The program draws the next frame into the same memory.
            x11::sync();
            return;
        }
    }
    let rows = ((x11rb::connection::RequestConnection::maximum_request_bytes(&x.c) - 64) / (w as usize * 4)).clamp(1, h as usize) as i32;
    let mut y = 0;
    while y < h {
        let n = rows.min(h - y);
        let mut v: Vec<u8> = Vec::with_capacity((w * n * 4) as usize);
        for r in 0..n {
            // SAFETY: the caller clipped the rectangle to the bitmap.
            (0..w).for_each(|i| v.extend(unsafe { b.get(src.0 + i, src.1 + y + r) }.to_le_bytes()));
        }
        let _ = x.c.put_image(ImageFormat::Z_PIXMAP, target, gc, w as u16, n as u16, dst.0 as i16, (dst.1 + y) as i16, 0, depth, &v);
        y += n;
    }
    x11::flush();
}

/// A graphics context per depth; X ties them to that, not to the window.
fn gc(target: u32, depth: u8) -> u32 {
    static G: Mutex<Vec<(u8, u32)>> = Mutex::new(Vec::new());
    let mut g = G.lock().unwrap();
    if let Some(e) = g.iter().find(|e| e.0 == depth) { return e.1 }
    let x = x11::x();
    let id = x.c.generate_id().unwrap_or(0);
    // Copies between windows must not queue GraphicsExposure events. The
    // context outlives `target`.
    let _ = x.c.create_gc(id, target, &CreateGCAux::new().graphics_exposures(0));
    g.push((depth, id));
    id
}

#[derive(Clone)]
pub enum Target {
    Window { hwnd: usize, xid: u32, depth: u8, size: (i32, i32), offset: (i32, i32) },
    Memory,
    Screen,
}

#[derive(Clone)]
pub struct Dc {
    pub target: Target,
    bitmap: usize,
    brush: usize,
    pen: usize,
    font: usize,
    text: u32,
    back: u32,
    dc_brush: u32,
    mode: i32,
    align: u32,
    graphics: i32,
    layout: u32,
    clip: Option<Rect>,
}

#[derive(Clone)]
enum Gdi {
    Bitmap(Arc<Bitmap>),
    Brush(Option<u32>),
    Pen(Option<u32>),
    Font([u8; 92]),
    Region(Vec<Rect>),
    Dc(Box<Dc>),
}

static OBJECTS: Mutex<Option<HashMap<usize, Gdi>>> = Mutex::new(None);
static NEXT: AtomicU32 = AtomicU32::new(0x0101_0000);

fn add(g: Gdi) -> usize {
    let h = NEXT.fetch_add(4, Relaxed) as usize;
    OBJECTS.lock().unwrap().get_or_insert_with(HashMap::new).insert(h, g);
    h
}
fn get(h: usize) -> Option<Gdi> {
    if (STOCK..STOCK + 20).contains(&h) { return stock(h - STOCK) }
    OBJECTS.lock().unwrap().as_ref()?.get(&h).cloned()
}
const STOCK: usize = 0x0190_0000;

fn stock(i: usize) -> Option<Gdi> {
    Some(match i {
        0..=4 => Gdi::Brush(Some([0xffffff, 0xc0c0c0, 0x808080, 0x404040, 0][i])),
        5 => Gdi::Brush(None),
        6 | 7 => Gdi::Pen(Some(if i == 6 { 0xffffff } else { 0 })),
        8 => Gdi::Pen(None),
        10..=14 | 16 | 17 => Gdi::Font(logfont("Segoe UI", -12, 400)),
        18 => Gdi::Brush(Some(0xffffff)),
        19 => Gdi::Pen(Some(0)),
        _ => return None,
    })
}

pub fn logfont(face: &str, height: i32, weight: i32) -> [u8; 92] {
    let mut f = [0u8; 92];
    f[..4].copy_from_slice(&height.to_le_bytes());
    f[16..20].copy_from_slice(&weight.to_le_bytes());
    f[23] = 1;
    f[26] = 5;
    for (i, c) in face.encode_utf16().take(31).enumerate() { f[28 + 2 * i..30 + 2 * i].copy_from_slice(&c.to_le_bytes()) }
    f
}

pub fn new_dc(target: Target) -> usize {
    let bitmap = if matches!(target, Target::Memory) {
        static ONE: OnceLock<Arc<Bitmap>> = OnceLock::new();
        add(Gdi::Bitmap(ONE.get_or_init(|| Arc::new(Bitmap::new(1, 1, 1, true, false, vec![]).expect("no memory"))).clone()))
    } else { 0 };
    add(Gdi::Dc(Box::new(Dc {
        target, bitmap, brush: STOCK, pen: STOCK + 7, font: STOCK + 13, text: 0, back: 0xffffff, dc_brush: 0xffffff, mode: 2, align: 0,
        graphics: 1, layout: 0, clip: None,
    })))
}

pub fn dc(h: usize) -> Option<Dc> {
    if let Gdi::Dc(d) = get(h)? { Some(*d) } else { None }
}
fn edit<R>(h: usize, f: impl FnOnce(&mut Dc) -> R) -> Option<R> {
    match OBJECTS.lock().unwrap().as_mut()?.get_mut(&h)? { Gdi::Dc(d) => Some(f(d)), _ => None }
}
pub fn delete(h: usize) -> bool {
    // Dropped after the lock: a bitmap talks to the X server.
    let o = OBJECTS.lock().unwrap().as_mut().and_then(|m| m.remove(&h));
    o.is_some()
}
pub fn set_clip(h: usize, r: Rect) { edit(h, |d| d.clip = Some(r)); }

pub fn bitmap(h: usize) -> Option<Arc<Bitmap>> {
    if let Gdi::Bitmap(b) = get(h)? { Some(b) } else { None }
}
/// The bitmap selected into a memory context.
pub fn selected(h: usize) -> Option<Arc<Bitmap>> { bitmap(dc(h)?.bitmap) }
pub fn add_bitmap(b: Bitmap) -> usize { add(Gdi::Bitmap(Arc::new(b))) }
pub fn region(h: usize) -> Option<Vec<Rect>> {
    if let Gdi::Region(r) = get(h)? { Some(r) } else { None }
}
pub fn new_region(r: Vec<Rect>) -> usize { add(Gdi::Region(r)) }

fn swap(c: u32) -> u32 { (c & 0xff) << 16 | c & 0xff00 | (c >> 16) & 0xff }

/// Colour (0xRRGGBB) of a brush handle, or of a small COLOR_x + 1 number.
pub fn brush_color(dc: Option<&Dc>, h: usize) -> Option<u32> {
    if h == STOCK + 18 { return dc.map(|d| swap(d.dc_brush)) }
    if h > 0 && h < 64 { return Some(swap(user::sys_color(h as i32 - 1))) }
    match get(h)? { Gdi::Brush(c) => c.map(swap), _ => None }
}
pub fn new_brush(c: u32) -> usize { add(Gdi::Brush(Some(c))) }

/// Fills a rectangle; `c` is 0xRRGGBB.
pub fn fill(d: &Dc, r: Rect, c: u32) {
    let r = d.clip.map_or(r, |k| intersect(r, k));
    match &d.target {
        Target::Window { xid, depth, size, offset, .. } => {
            let r = intersect(r, [0, 0, size.0, size.1]);
            if is_empty(r) { return }
            let x = x11::x();
            let g = gc(*xid, *depth);
            let _ = x.c.change_gc(g, &ChangeGCAux::new().foreground(c | 0xff00_0000));
            let _ = x.c.poly_fill_rectangle(*xid, g, &[Rectangle { x: (r[0] + offset.0) as i16, y: (r[1] + offset.1) as i16, width: (r[2] - r[0]) as u16, height: (r[3] - r[1]) as u16 }]);
            x11::flush();
        }
        Target::Memory => if let Some(b) = bitmap(d.bitmap) {
            let r = intersect(r, [0, 0, b.w, b.h]);
            // SAFETY: clipped to the bitmap.
            for y in r[1]..r[3] { for x in r[0]..r[2] { unsafe { b.set(x, y, c) } } }
        },
        Target::Screen => {}
    }
}

/// Reads pixels of a window or the screen into a new 32-bit bitmap.
pub fn grab(xid: u32, at: (i32, i32), w: i32, h: i32) -> Option<Bitmap> {
    let r = x11::x().c.get_image(ImageFormat::Z_PIXMAP, xid, at.0 as i16, at.1 as i16, w as u16, h as u16, u32::MAX).ok()?.reply().ok()?;
    let b = Bitmap::new(w, h, 32, true, true, vec![])?;
    if r.data.len() < (w * h * 4) as usize { return None }
    // SAFETY: both hold w * h 32-bit pixels.
    unsafe { std::ptr::copy_nonoverlapping(r.data.as_ptr(), b.bits, (w * h * 4) as usize) };
    Some(b)
}

unsafe fn blit(to: usize, x: i32, y: i32, w: i32, h: i32, from: usize, sx: i32, sy: i32, rop: u32) -> i32 {
    let Some(d) = dc(to) else { return fail(6) };
    match rop & 0xffffff {
        0x42 => { fill(&d, [x, y, x + w, y + h], 0); return 1 }
        0xff0062 => { fill(&d, [x, y, x + w, y + h], 0xffffff); return 1 }
        0xf00021 => { if let Some(c) = brush_color(Some(&d), d.brush) { fill(&d, [x, y, x + w, y + h], c) } return 1 }
        _ => {}
    }
    let Some(s) = dc(from) else { return fail(6) };
    let src = match &s.target {
        Target::Memory => match bitmap(s.bitmap) { Some(b) => (b, sx, sy), None => return fail(6) },
        Target::Window { xid, offset, size, .. } => {
            let r = intersect([sx, sy, sx + w, sy + h], [0, 0, size.0, size.1]);
            if is_empty(r) { return 1 }
            match grab(*xid, (r[0] + offset.0, r[1] + offset.1), r[2] - r[0], r[3] - r[1]) { Some(b) => (Arc::new(b), sx - r[0], sy - r[1]), None => return fail(5) }
        }
        Target::Screen => {
            let sc = x11::x();
            let r = intersect([sx, sy, sx + w, sy + h], [0, 0, sc.size.0 as i32, sc.size.1 as i32]);
            if is_empty(r) { return 1 }
            match grab(sc.root, (r[0], r[1]), r[2] - r[0], r[3] - r[1]) { Some(b) => (Arc::new(b), sx - r[0], sy - r[1]), None => return fail(5) }
        }
    };
    let (b, sx, sy) = src;
    // Clip against the source, then against the destination.
    let mut r = intersect([x, y, x + w, y + h], [x - sx, y - sy, x - sx + b.w, y - sy + b.h]);
    if let Some(c) = d.clip { r = intersect(r, c) }
    let at = |r: Rect| (r[0] - x + sx, r[1] - y + sy);
    match &d.target {
        Target::Window { hwnd, xid, depth, size, offset } => {
            r = intersect(r, [0, 0, size.0, size.1]);
            if is_empty(r) { return 1 }
            if rop & 0xffffff != 0xcc0020 { warn_once!("raster operation {rop:#x} on a window is not supported"); return fail(87) }
            let (w, h, a) = (r[2] - r[0], r[3] - r[1], at(r));
            let to = (r[0] + offset.0, r[1] + offset.1);
            if *depth == 32 {
                // Never seen: a child is about to show the real picture.
                if super::user::covered(*hwnd) { return 1 }
                // A plain copy is opaque, whatever the unused byte holds.
                let Some(t) = Bitmap::new(w, h, 32, true, true, vec![]) else { return fail(8) };
                for y in 0..h { for x in 0..w { t.set(x, y, b.get(a.0 + x, a.1 + y) | 0xff00_0000) } }
                put(&t, (0, 0), *xid, 32, to, w, h);
            } else {
                put(&b, a, *xid, *depth, to, w, h);
            }
            super::user::presented(*hwnd);
        }
        Target::Memory => {
            let Some(t) = bitmap(d.bitmap) else { return fail(6) };
            r = intersect(r, [0, 0, t.w, t.h]);
            if is_empty(r) { return 1 }
            let (ax, ay) = at(r);
            if b.bpp == 32 && t.bpp == 32 && rop & 0xffffff == 0xcc0020 {
                for i in 0..r[3] - r[1] {
                    std::ptr::copy((b.row(ay + i) as *const u32).add(ax as usize), (t.row(r[1] + i) as *mut u32).add(r[0] as usize), (r[2] - r[0]) as usize);
                }
                return 1;
            }
            for i in 0..r[3] - r[1] {
                for j in 0..r[2] - r[0] {
                    let (p, q) = (b.get(ax + j, ay + i), t.get(r[0] + j, r[1] + i));
                    let v = match rop & 0xffffff {
                        0xcc0020 => p, 0x8800c6 => p & q, 0xee0086 => p | q, 0x660046 => p ^ q, 0x330008 => !p,
                        o => { warn_once!("raster operation {o:#x} is not supported"); return fail(87) }
                    };
                    t.set(r[0] + j, r[1] + i, v);
                }
            }
        }
        Target::Screen => {}
    }
    1
}

/// BITMAPINFO: (width, height, bits per pixel, top down, palette).
unsafe fn info(p: *const u8) -> (i32, i32, u16, bool, Vec<u32>) {
    let i = |o: usize| (p.add(o) as *const i32).read_unaligned();
    let bpp = (p.add(14) as *const u16).read_unaligned();
    let n = if bpp <= 8 { let c = i(32); if c == 0 { 1 << bpp } else { c.min(256) } } else { 0 };
    let pal = (0..n as usize).map(|k| i(i(0) as usize + 4 * k) as u32 & 0xffffff).collect();
    (i(4), i(8).abs(), bpp, i(8) < 0, pal)
}

unsafe fn get_bits(h: usize, start: u32, lines: u32, out: *mut u8, bi: *mut u8, usage: u32) -> i32 {
    let _ = usage;
    let Some(b) = bitmap(h) else { return fail(6) };
    let w = |o: usize, v: i32| (bi.add(o) as *mut i32).write_unaligned(v);
    if (bi.add(14) as *const u16).read_unaligned() == 0 {
        w(4, b.w);
        w(8, b.h);
        (bi.add(12) as *mut [u16; 2]).write_unaligned([1, b.bpp]);
        w(16, 0);
        w(20, (b.stride * b.h as usize) as i32);
        return 1;
    }
    let (fw, fh, bpp, top, _) = info(bi);
    let stride = (fw as usize * bpp as usize).div_ceil(32) * 4;
    w(20, (stride * fh as usize) as i32);
    if out.is_null() { return b.h }
    let Some(t) = Bitmap::new(fw, fh, bpp, top, true, vec![]) else { return fail(87) };
    for y in 0..fh.min(b.h) { for x in 0..fw.min(b.w) { t.set(x, y, b.get(x, y)) } }
    let n = (lines as usize).min((fh as usize).saturating_sub(start as usize));
    std::ptr::copy_nonoverlapping(t.bits.add(start as usize * stride), out, n * stride);
    n as i32
}

unsafe fn describe(h: usize, n: i32, out: *mut u8) -> i32 {
    let v: Vec<u8> = match get(h) {
        Some(Gdi::Bitmap(b)) => {
            let mut v = Vec::new();
            for x in [0, b.w, b.h, b.stride as i32] { v.extend(x.to_le_bytes()) }
            v.extend([1, 0]);
            v.extend(b.bpp.to_le_bytes());
            v.extend([0; 4]);
            v.extend((if b.dib { b.bits as u64 } else { 0 }).to_le_bytes());
            if b.dib && n >= 104 {
                for x in [40, b.w, b.h] { v.extend(x.to_le_bytes()) }
                v.extend([1, 0]);
                v.extend(b.bpp.to_le_bytes());
                for x in [0, (b.stride * b.h as usize) as i32, 0, 0, 0, 0] { v.extend(x.to_le_bytes()) }
                v.resize(104, 0);
            }
            v
        }
        Some(Gdi::Font(f)) => f.to_vec(),
        Some(Gdi::Brush(c)) => { let mut v = (c.is_none() as u32).to_le_bytes().to_vec(); v.extend(c.unwrap_or(0).to_le_bytes()); v.extend([0; 8]); v }
        Some(Gdi::Pen(c)) => { let mut v = (if c.is_none() { 5u32 } else { 0 }).to_le_bytes().to_vec(); v.extend([1, 0, 0, 0, 0, 0, 0, 0]); v.extend(c.unwrap_or(0).to_le_bytes()); v }
        _ => return fail(6),
    };
    if out.is_null() { return v.len() as i32 }
    let n = v.len().min(n.max(0) as usize);
    std::ptr::copy_nonoverlapping(v.as_ptr(), out, n);
    n as i32
}

// ---- fonts ---------------------------------------------------------------

#[repr(C)]
struct FcFontSet { n: i32, cap: i32, fonts: *mut *mut c_void }
#[link(name = "fontconfig")]
extern "C" {
    fn FcPatternCreate() -> *mut c_void;
    fn FcPatternDestroy(p: *mut c_void);
    fn FcObjectSetCreate() -> *mut c_void;
    fn FcObjectSetAdd(o: *mut c_void, s: *const c_char) -> i32;
    fn FcObjectSetDestroy(o: *mut c_void);
    fn FcFontList(c: *mut c_void, p: *mut c_void, o: *mut c_void) -> *mut FcFontSet;
    fn FcFontSetDestroy(s: *mut FcFontSet);
    fn FcPatternGetString(p: *mut c_void, o: *const c_char, n: i32, s: *mut *const c_char) -> i32;
    fn FcPatternGetInteger(p: *mut c_void, o: *const c_char, n: i32, i: *mut i32) -> i32;
    fn FcNameParse(s: *const c_char) -> *mut c_void;
    fn FcConfigSubstitute(c: *mut c_void, p: *mut c_void, kind: i32) -> i32;
    fn FcDefaultSubstitute(p: *mut c_void);
    fn FcFontMatch(c: *mut c_void, p: *mut c_void, r: *mut i32) -> *mut c_void;
}

#[derive(Clone, Debug)]
pub struct Face { pub family: String, pub style: String, pub file: String, pub index: i32, weight: i32, italic: bool, fixed: bool }

impl Face {
    /// The name that ties a face to its file in the registry.
    pub fn full(&self) -> String {
        if self.style.eq_ignore_ascii_case("regular") { self.family.clone() } else { format!("{} {}", self.family, self.style) }
    }
}

unsafe fn face(p: *mut c_void) -> Option<Face> {
    let text = |k: &CStr| { let mut s = std::ptr::null(); (FcPatternGetString(p, k.as_ptr(), 0, &mut s) == 0).then(|| CStr::from_ptr(s).to_string_lossy().into_owned()) };
    let int = |k: &CStr| { let mut v = 0; if FcPatternGetInteger(p, k.as_ptr(), 0, &mut v) == 0 { v } else { 0 } };
    let file = text(c"file")?;
    let low = file.to_lowercase();
    if ![".ttf", ".otf", ".ttc"].iter().any(|e| low.ends_with(e)) { return None }
    // fontconfig weights to the 100 to 900 scale.
    let w = int(c"weight");
    let weight = [(0, 100), (40, 200), (50, 300), (55, 350), (80, 400), (100, 500), (180, 600), (200, 700), (205, 800), (210, 900)]
        .iter().min_by_key(|(f, _)| (f - w).abs()).unwrap().1;
    Some(Face { family: text(c"family")?, style: text(c"style").unwrap_or_else(|| "Regular".into()), file, index: int(c"index") & 0xffff, weight, italic: int(c"slant") > 0, fixed: int(c"spacing") >= 90 })
}

/// Every scalable font, plus the Windows names Studio asks for.
pub fn faces() -> &'static BTreeMap<String, Vec<Face>> {
    static F: OnceLock<BTreeMap<String, Vec<Face>>> = OnceLock::new();
    F.get_or_init(|| {
        let mut m: BTreeMap<String, Vec<Face>> = BTreeMap::new();
        // SAFETY: fontconfig's documented call sequence; all objects are freed.
        unsafe {
            let (p, o) = (FcPatternCreate(), FcObjectSetCreate());
            for k in [c"family", c"style", c"file", c"index", c"weight", c"slant", c"spacing"] { FcObjectSetAdd(o, k.as_ptr()); }
            let s = FcFontList(std::ptr::null_mut(), p, o);
            if !s.is_null() {
                for i in 0..(*s).n as usize {
                    // LOGFONT has room for 31 characters.
                    if let Some(f) = face(*(*s).fonts.add(i)).filter(|f| f.family.len() < 32) {
                        let v = m.entry(f.family.to_lowercase()).or_default();
                        if !v.iter().any(|x| x.style == f.style) { v.push(f) }
                    }
                }
                FcFontSetDestroy(s);
            }
            FcObjectSetDestroy(o);
            FcPatternDestroy(p);
        }
        // What the user's fontconfig picks stands in for fonts that are not
        // installed, under the name programs look for.
        for (name, like) in [("Segoe UI", "sans-serif"), ("Tahoma", "sans-serif"), ("Arial", "Arial"), ("MS Shell Dlg 2", "sans-serif"), ("Consolas", "monospace"), ("Courier New", "Courier New"), ("Times New Roman", "Times New Roman")] {
            if m.contains_key(&name.to_lowercase()) { continue }
            let Some(real) = matching(like).and_then(|f| m.get(&f.family.to_lowercase()).cloned()) else { continue };
            m.insert(name.to_lowercase(), real.into_iter().map(|f| Face { family: name.into(), ..f }).collect());
        }
        m
    })
}

fn matching(name: &str) -> Option<Face> {
    let n = CString::new(name).ok()?;
    // SAFETY: as above.
    unsafe {
        let p = FcNameParse(n.as_ptr());
        FcConfigSubstitute(std::ptr::null_mut(), p, 0);
        FcDefaultSubstitute(p);
        let mut r = 0;
        let m = FcFontMatch(std::ptr::null_mut(), p, &mut r);
        FcPatternDestroy(p);
        if m.is_null() { return None }
        let f = face(m);
        FcPatternDestroy(m);
        f
    }
}

/// Registry values for ...\Windows NT\CurrentVersion\Fonts. A collection
/// lists its faces in file order.
pub fn registry_fonts() -> Vec<(String, String)> {
    let mut files: BTreeMap<(&str, bool), Vec<(i32, String)>> = BTreeMap::new();
    let mut out = Vec::new();
    for f in faces().values().flatten() {
        if f.file.to_lowercase().ends_with(".ttc") { files.entry((&f.file, true)).or_default().push((f.index, f.full())) }
        else { out.push((format!("{} (TrueType)", f.full()), windows(&f.file))) }
    }
    for ((file, _), mut v) in files {
        v.sort();
        v.dedup_by_key(|x| x.0);
        out.push((format!("{} (TrueType)", v.into_iter().map(|x| x.1).collect::<Vec<_>>().join(" & ")), windows(file)));
    }
    out
}
fn windows(p: &str) -> String { crate::dll::file::to_windows(std::path::Path::new(p)) }

/// The tables of a font file, read as needed.
struct Tables { file: std::fs::File, dir: Vec<u8> }

impl Tables {
    fn open(f: &Face) -> Option<Tables> {
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::open(&f.file).ok()?;
        let read = |at: u64, n: usize| { let mut b = vec![0u8; n]; file.read_exact_at(&mut b, at).ok().map(|_| b) };
        let mut base = 0u64;
        if &read(0, 4)?[..] == b"ttcf" { base = u32::from_be_bytes(read(12 + 4 * f.index as u64, 4)?.try_into().ok()?) as u64 }
        let h = read(base, 12)?;
        let dir = read(base + 12, u16::from_be_bytes([h[4], h[5]]) as usize * 16)?;
        Some(Tables { file, dir })
    }
    fn get(&self, tag: &[u8]) -> Option<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        let e = self.dir.chunks(16).find(|e| &e[..4] == tag)?;
        let n = |o: usize| u32::from_be_bytes(e[o..o + 4].try_into().unwrap());
        let mut b = vec![0u8; n(12) as usize];
        self.file.read_exact_at(&mut b, n(8) as u64).ok()?;
        Some(b)
    }
}

/// Unicode ranges and code pages; units per em, ascent and descent.
fn signature(f: &Face) -> Option<([u32; 6], [i32; 3])> {
    let u32b = |b: &[u8], o: usize| u32::from_be_bytes(b[o..o + 4].try_into().unwrap());
    let i16b = |b: &[u8], o: usize| i16::from_be_bytes([b[o], b[o + 1]]) as i32;
    let t = Tables::open(f)?;
    let (os2, head) = (t.get(b"OS/2").filter(|t| t.len() >= 78)?, t.get(b"head").filter(|t| t.len() >= 20)?);
    let mut s = [0u32; 6];
    for (i, o) in [42, 46, 50, 54].into_iter().enumerate() { s[i] = u32b(&os2, o) }
    if os2.len() >= 86 && i16b(&os2, 0) >= 1 { s[4] = u32b(&os2, 78); s[5] = u32b(&os2, 82) }
    if s[..4] == [0; 4] { s[0] = 1; s[4] = 1 }
    Some((s, [i16b(&head, 18), i16b(&os2, 74), i16b(&os2, 76)]))
}

/// The face a LOGFONT selects.
fn select(lf: &[u8; 92]) -> Option<&'static Face> {
    let name: Vec<u16> = lf[28..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    let name = String::from_utf16_lossy(&name).to_lowercase();
    let weight = match i32::from_le_bytes(lf[16..20].try_into().unwrap()) { 0 => 400, w => w };
    let all = faces();
    let v = all.get(&name).or_else(|| ["segoe ui", "arial", "dejavu sans", "liberation sans", "noto sans"].iter().find_map(|n| all.get(*n))).or_else(|| all.values().next())?;
    v.iter().min_by_key(|f| (f.weight - weight).abs() + if f.italic == (lf[20] != 0) { 0 } else { 2000 })
}

fn current(h: usize) -> Option<([u8; 92], &'static Face)> {
    let lf = match get(dc(h)?.font) { Some(Gdi::Font(l)) => l, _ => logfont("Segoe UI", -12, 400) };
    Some((lf, select(&lf)?))
}

unsafe fn font_data(h: usize, tag: u32, at: u32, out: *mut u8, n: u32) -> u32 {
    let data = current(h).and_then(|(_, f)| match &tag.to_le_bytes() { [0, 0, 0, 0] | b"ttcf" => std::fs::read(&f.file).ok(), t => Tables::open(f)?.get(t) });
    let Some(d) = data.as_deref().and_then(|d| d.get(at as usize..)) else { return u32::MAX };
    if out.is_null() || n == 0 { return d.len() as u32 }
    let k = d.len().min(n as usize);
    std::ptr::copy_nonoverlapping(d.as_ptr(), out, k);
    k as u32
}

/// TEXTMETRICW of the selected font at its size.
fn metrics(h: usize) -> Option<[i32; 15]> {
    let (lf, f) = current(h)?;
    let (_, [em, asc, desc]) = signature(f)?;
    let height = i32::from_le_bytes(lf[..4].try_into().unwrap());
    let px = match height { 0 => 16, h if h < 0 => -h, h => h * em / (asc + desc).max(1) };
    let s = |v: i32| (v * px + em / 2) / em;
    let last = 0x0020_fffd_u32 as i32;
    Some([s(asc) + s(desc), s(asc), s(desc), (s(asc) + s(desc) - px).max(0), 0, px / 2, px, f.weight, 0, 96, 96, 0x20 | 0xfffd_u32.wrapping_shl(16) as i32, last, f.italic as i32 | (6 | !f.fixed as i32) << 24, 0])
}

unsafe fn enum_fonts(lf: *const u8, cb: usize, arg: usize) -> i32 {
    let want = wide(lf.add(28) as *const u16).to_lowercase();
    let list: Vec<&Face> = if want.is_empty() { faces().values().filter_map(|v| v.iter().min_by_key(|f| (f.weight - 400).abs() + f.italic as i32)).collect() }
        else { faces().get(&want).map(|v| v.iter().collect()).unwrap_or_default() };
    let mut r = 1;
    for f in list {
        let (sig, [em, asc, desc]) = signature(f).unwrap_or(([1, 0, 0, 0, 1, 0], [1000, 1000, 250]));
        // One callback per script on Windows; one is enough for a caller that
        // reads the signature, as Qt does.
        let mut e = [0u8; 352];
        e[..92].copy_from_slice(&logfont(&f.family, em.max(1), f.weight));
        e[20] = f.italic as u8;
        e[23] = 0;
        e[27] = if f.fixed { 1 } else { 2 };
        let put = |e: &mut [u8], at: usize, max: usize, s: &str| for (i, c) in s.encode_utf16().take(max - 1).enumerate() { e[at + 2 * i..at + 2 * i + 2].copy_from_slice(&c.to_le_bytes()) };
        put(&mut e, 92, 64, &f.full());
        put(&mut e, 220, 32, &f.style);
        put(&mut e, 284, 32, "Western");
        let mut t = [0u32; 25];
        for (i, v) in [asc + desc, asc, desc, (asc + desc - em).max(0), 0, em / 2, em, f.weight, 0, 96, 96].into_iter().enumerate() { t[i] = v as u32 }
        t[11] = 0xfffc_0020;
        t[12] = 0x0020_001f;
        t[13] = f.italic as u32 | (6 | !f.fixed as u32) << 24;
        t[15] = if f.weight >= 700 { 0x20 } else { 0 } | f.italic as u32 | if f.weight == 400 && !f.italic { 0x40 } else { 0 };
        (t[16], t[17], t[18]) = (em as u32, (asc + desc) as u32, em as u32 / 2);
        t[19..25].copy_from_slice(&sig);
        r = abi::call_pe(cb, e.as_ptr() as usize, t.as_ptr() as usize, 4, arg) as i32;
        if r == 0 { break }
    }
    r
}

unsafe fn device_caps(d: &Dc, i: i32) -> i32 {
    let s = x11::x().size;
    match i {
        2 => 1,
        4 | 6 => (s.0.max(s.1) as f64 * 25.4 / 96.0) as i32,
        8 => s.0 as i32,
        10 => s.1 as i32,
        12 => if let (Target::Memory, Some(b)) = (&d.target, bitmap(d.bitmap)) { b.bpp as i32 } else { 32 },
        14 => 1,
        24 => -1,
        38 => 0x7e99,
        88 | 90 => 96,
        104 => 0,
        116 => x11::refresh_rate() as i32,
        117 => s.1 as i32,
        118 => s.0 as i32,
        _ => 0,
    }
}

api! { exports "gdi32.dll";
    [full] fn CreateCompatibleDC(_h: usize) -> usize { new_dc(Target::Memory) }
    [partial "only the screen; there are no printers"] fn CreateDCW(_d: usize, _n: usize, _p: usize, _m: usize) -> usize { new_dc(Target::Screen) }
    [partial "only the screen; there are no printers"] fn CreateDCA(_d: usize, _n: usize, _p: usize, _m: usize) -> usize { new_dc(Target::Screen) }
    [full] fn DeleteDC(h: usize) -> i32 { if dc(h).is_some() && delete(h) { 1 } else { fail(6) } }
    [full] fn DeleteObject(h: usize) -> i32 { if (STOCK..STOCK + 20).contains(&h) || delete(h) { 1 } else { 0 } }
    [full] fn GetStockObject(i: i32) -> usize { if stock(i as usize).is_some() { STOCK + i as usize } else { 0 } }
    [full] fn SelectObject(h: usize, o: usize) -> usize {
        if let Some(Gdi::Region(r)) = get(o) { edit(h, |d| d.clip = Some(r.into_iter().fold([0; 4], unite))); return 2 }
        let Some(g) = get(o) else { return fail(6) as usize };
        edit(h, |d| {
            let slot = match g { Gdi::Bitmap(_) if matches!(d.target, Target::Memory) => &mut d.bitmap, Gdi::Brush(_) => &mut d.brush, Gdi::Pen(_) => &mut d.pen, Gdi::Font(_) => &mut d.font, _ => return 0 };
            std::mem::replace(slot, o)
        }).unwrap_or(0)
    }
    [full] fn GetObjectW(h: usize, n: i32, out: *mut u8) -> i32 { describe(h, n, out) }
    [partial "fonts are described in the W layout only"] fn GetObjectA(h: usize, n: i32, out: *mut u8) -> i32 { if matches!(get(h), Some(Gdi::Font(_))) { warn_once!("GetObjectA on a font is not supported"); return 0 } describe(h, n, out) }
    [full] fn GetDeviceCaps(h: usize, i: i32) -> i32 { dc(h).map_or(0, |d| device_caps(&d, i)) }
    [full] fn CreateDIBSection(_h: usize, bi: *const u8, _u: u32, bits: *mut usize, section: usize, _off: u32) -> usize {
        if section != 0 { warn_once!("CreateDIBSection on a file mapping is not supported"); return fail(87) as usize }
        let (w, h, bpp, top, pal) = info(bi);
        let Some(b) = Bitmap::new(w, h, bpp, top, true, pal) else { return fail(87) as usize };
        if !bits.is_null() { *bits = b.bits as usize }
        add_bitmap(b)
    }
    [full] fn CreateCompatibleBitmap(h: usize, w: i32, hh: i32) -> usize {
        let bpp = match dc(h) { Some(d) if matches!(d.target, Target::Memory) => bitmap(d.bitmap).map_or(1, |b| b.bpp), _ => 32 };
        Bitmap::new(w.max(1), hh.max(1), bpp, true, false, vec![]).map_or_else(|| fail(8) as usize, add_bitmap)
    }
    [full] fn CreateBitmap(w: i32, h: i32, _planes: u32, bpp: u32, bits: *const u8) -> usize {
        let Some(b) = Bitmap::new(w.max(1), h.max(1), bpp as u16, true, false, vec![]) else { return fail(87) as usize };
        if !bits.is_null() {
            // Rows of the input are padded to 16 bits.
            let s = (b.w as usize * bpp as usize).div_ceil(16) * 2;
            for y in 0..b.h { std::ptr::copy_nonoverlapping(bits.add(y as usize * s), b.row(y), s) }
        }
        add_bitmap(b)
    }
    [full] fn GetBitmapBits(h: usize, n: i32, out: *mut u8) -> i32 {
        let Some(b) = bitmap(h) else { return fail(6) };
        let s = (b.w as usize * b.bpp as usize).div_ceil(16) * 2;
        let mut done = 0;
        for y in 0..b.h { if done + s > n as usize { break } std::ptr::copy_nonoverlapping(b.row(y), out.add(done), s); done += s }
        done as i32
    }
    [full] fn GetDIBits(_dc: usize, h: usize, start: u32, lines: u32, out: *mut u8, bi: *mut u8, usage: u32) -> i32 { get_bits(h, start, lines, out, bi, usage) }
    [partial "the common raster operations"] fn BitBlt(to: usize, x: i32, y: i32, w: i32, h: i32, from: usize, sx: i32, sy: i32, rop: u32) -> i32 { blit(to, x, y, w, h, from, sx, sy, rop) }
    [full] fn GdiFlush() -> i32 { x11::flush(); 1 }
    [full] fn SetBkColor(h: usize, c: u32) -> u32 { edit(h, |d| std::mem::replace(&mut d.back, c)).unwrap_or(u32::MAX) }
    [full] fn SetTextColor(h: usize, c: u32) -> u32 { edit(h, |d| std::mem::replace(&mut d.text, c)).unwrap_or(u32::MAX) }
    [full] fn SetDCBrushColor(h: usize, c: u32) -> u32 { edit(h, |d| std::mem::replace(&mut d.dc_brush, c)).unwrap_or(u32::MAX) }
    [full] fn SetBkMode(h: usize, m: i32) -> i32 { edit(h, |d| std::mem::replace(&mut d.mode, m)).unwrap_or(0) }
    [full] fn SetTextAlign(h: usize, a: u32) -> u32 { edit(h, |d| std::mem::replace(&mut d.align, a)).unwrap_or(u32::MAX) }
    [full] fn SetGraphicsMode(h: usize, m: i32) -> i32 { edit(h, |d| std::mem::replace(&mut d.graphics, m)).unwrap_or(0) }
    [partial "only left to right"] fn SetLayout(h: usize, l: u32) -> u32 { edit(h, |d| std::mem::replace(&mut d.layout, l)).unwrap_or(u32::MAX) }
    [full] fn CreateFontIndirectW(p: *const [u8; 92]) -> usize { add(Gdi::Font(p.read_unaligned())) }
    [partial "one callback per face, not per script" cb] fn EnumFontFamiliesExW(_h: usize, lf: *const u8, cb: usize, arg: usize, _f: u32) -> i32 { enum_fonts(lf, cb, arg) }
    [full] fn GetFontData(h: usize, tag: u32, at: u32, out: *mut u8, n: u32) -> u32 { font_data(h, tag, at, out, n) }
    [full] fn GetTextFaceW(h: usize, n: i32, out: *mut u16) -> i32 {
        let Some((_, f)) = current(h) else { return 0 };
        let len = f.family.encode_utf16().count() as i32 + 1;
        if out.is_null() { return len }
        crate::dll::give_wide(&f.family, out, n as u32);
        len.min(n)
    }
    [partial "average widths are estimates"] fn GetTextMetricsW(h: usize, out: *mut [i32; 15]) -> i32 { match metrics(h) { Some(m) => { *out = m; 1 } None => 0 } }
    [optional "Qt's FreeType engine loads the file itself"] fn AddFontResourceExW(_n: usize, _f: u32, _r: usize) -> i32 { 0 }
    [optional "Qt's FreeType engine loads the file itself"] fn RemoveFontResourceExW(_n: usize, _f: u32, _r: usize) -> i32 { 0 }

    [full] fn CreateRectRgn(a: i32, b: i32, c: i32, d: i32) -> usize { let r = [a.min(c), b.min(d), a.max(c), b.max(d)]; new_region(if is_empty(r) { vec![] } else { vec![r] }) }
    [partial "copy and union; the rest stops with a report"] fn CombineRgn(to: usize, a: usize, b: usize, how: i32) -> i32 {
        let Some(mut r) = region(a) else { return 0 };
        match how {
            5 => {}
            2 => r.extend(region(b).unwrap_or_default()),
            1 => { let o = region(b).unwrap_or_default(); r = r.iter().flat_map(|x| o.iter().map(|y| intersect(*x, *y))).filter(|r| !is_empty(*r)).collect() }
            h => crate::diag::fatal(&format!("CombineRgn mode {h} is not implemented"), None),
        }
        let k = match r.len() { 0 => 1, 1 => 2, _ => 3 };
        let mut m = OBJECTS.lock().unwrap();
        match m.as_mut().and_then(|m| m.get_mut(&to)) { Some(Gdi::Region(t)) => { *t = r; k } _ => 0 }
    }
    [full] fn OffsetRgn(h: usize, x: i32, y: i32) -> i32 {
        let mut m = OBJECTS.lock().unwrap();
        match m.as_mut().and_then(|m| m.get_mut(&h)) {
            Some(Gdi::Region(t)) => { t.iter_mut().for_each(|r| { r[0] += x; r[2] += x; r[1] += y; r[3] += y }); match t.len() { 0 => 1, 1 => 2, _ => 3 } }
            _ => 0,
        }
    }
    [partial "clips to the bounding rectangle"] fn SelectClipRgn(h: usize, r: usize) -> i32 {
        let c = if r == 0 { None } else { region(r).map(|v| v.into_iter().fold([0; 4], unite)) };
        edit(h, |d| d.clip = c).map_or(0, |_| 2)
    }
}
