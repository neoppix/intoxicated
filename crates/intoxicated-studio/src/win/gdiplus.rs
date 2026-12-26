//! The part of GDI+ Studio uses: straight lines and rectangles.

use super::gdi;
use crate::api;

struct Graphics { dc: usize }
struct Pen { color: u32, width: f32 }

const OK: i32 = 0;
const INVALID: i32 = 2;

/// Draws with square pixels; diagonal lines are not smoothed.
unsafe fn line(g: usize, p: usize, a: (f32, f32), b: (f32, f32)) -> i32 {
    if g == 0 || p == 0 { return INVALID }
    let (g, p) = (&*(g as *const Graphics), &*(p as *const Pen));
    let Some(d) = gdi::dc(g.dc) else { return INVALID };
    let n = (b.0 - a.0).abs().max((b.1 - a.1).abs()).ceil().max(1.0) as i32;
    let w = p.width.round().max(1.0) as i32;
    let dot = |x: f32, y: f32| [x.round() as i32 - w / 2, y.round() as i32 - w / 2];
    if a.0 == b.0 || a.1 == b.1 {
        let (s, e) = (dot(a.0.min(b.0), a.1.min(b.1)), dot(a.0.max(b.0), a.1.max(b.1)));
        gdi::fill(&d, [s[0], s[1], e[0] + w, e[1] + w], p.color);
        return OK;
    }
    for i in 0..=n {
        let t = i as f32 / n as f32;
        let [x, y] = dot(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        gdi::fill(&d, [x, y, x + w, y + w], p.color);
    }
    OK
}

api! { exports "gdiplus.dll";
    [full] fn GdiplusStartup(token: *mut usize, _i: usize, _o: usize) -> i32 { *token = 1; OK }
    [full] fn GdiplusShutdown(_t: usize) {}
    [full] fn GdipCreateFromHDC(dc: usize, out: *mut usize) -> i32 { *out = Box::into_raw(Box::new(Graphics { dc })) as usize; OK }
    [full] fn GdipDeleteGraphics(g: usize) -> i32 { if g != 0 { drop(Box::from_raw(g as *mut Graphics)) } OK }
    [optional "lines are not smoothed"] fn GdipSetSmoothingMode(_g: usize, _m: i32) -> i32 { OK }
    [partial "solid pens, without transparency"] fn GdipCreatePen1(argb: u32, width: f32, _unit: i32, out: *mut usize) -> i32 { *out = Box::into_raw(Box::new(Pen { color: argb | 0xff00_0000, width })) as usize; OK }
    [full] fn GdipDeletePen(p: usize) -> i32 { if p != 0 { drop(Box::from_raw(p as *mut Pen)) } OK }
    [partial "not smoothed"] fn GdipDrawLine(g: usize, p: usize, x1: f32, y1: f32, x2: f32, y2: f32) -> i32 { line(g, p, (x1, y1), (x2, y2)) }
    [full] fn GdipDrawRectangle(g: usize, p: usize, x: f32, y: f32, w: f32, h: f32) -> i32 {
        for (a, b) in [((x, y), (x + w, y)), ((x, y + h), (x + w, y + h)), ((x, y), (x, y + h)), ((x + w, y), (x + w, y + h))] { let r = line(g, p, a, b); if r != OK { return r } }
        OK
    }
}
