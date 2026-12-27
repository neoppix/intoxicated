//! One picture of the game without the effects and with them, on the
//! clipboard, by a key the player picks in the menu.
//!
//! The effects are switched as the menu's own switch does it, a frame is
//! taken each way (the menu itself left out), and they are put back. The two
//! are drawn beside each other, or one above the other where the window is
//! very wide, with a label each, small enough for a chat program to take.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::paint::{Canvas, Fonts, Rect, Weight};
use super::{lock, ssr, Frame, Matcher, Verdict, BACK, LINE, TEXT};
use crate::android::frame_capture;

/// The key by its X keysym, 0 for none.
static KEY: AtomicU64 = AtomicU64::new(0);
/// The menu waits for the key to be pressed that is to be it.
static ASKING: AtomicBool = AtomicBool::new(false);
/// The key that answered, until it is let go: its release is not the game's.
static ANSWERED: AtomicU64 = AtomicU64::new(0);
static BUSY: AtomicBool = AtomicBool::new(false);
static MATCHER: Mutex<Matcher> = Mutex::new(Matcher::new(Some(ANY)));
/// A finished picture (or why there is none), for the window's thread.
static DONE: Mutex<Option<Result<Vec<u8>, String>>> = Mutex::new(None);
static NOTE: Mutex<Option<(Instant, Arc<Frame>)>> = Mutex::new(None);

/// The matcher goes by a key code; the key is told apart by its keysym here.
const ANY: i32 = 1;
const XK_ESCAPE: u64 = 0xff1b;
const XK_DELETE: u64 = 0xffff;

/// Pixels the picture has at most, both halves together.
const MOST: f64 = 4.0e6;
const GAP: usize = 4;
/// Frames until the effects have settled after they were switched on: the
/// indirect light gathers over 48.
const SETTLE_ON: usize = 90;
const SETTLE_OFF: usize = 6;

pub(super) fn key() -> u64 {
    KEY.load(Relaxed)
}

pub(super) fn set_key(k: u64) {
    KEY.store(k, Relaxed);
}

pub(super) fn asking() -> bool {
    ASKING.load(Relaxed)
}

pub(super) fn ask(on: bool) {
    ASKING.store(on, Relaxed);
}

/// Whether a picture is being taken: the menu then stays off the frame.
pub(super) fn busy() -> bool {
    BUSY.load(Relaxed)
}

/// What a key is called, for the menu.
pub(super) fn key_name(k: u64) -> String {
    let named = match k {
        0 => "None",
        0x20 => "Space",
        0xfe03 => "Alt Gr",
        0xff08 => "Backspace",
        0xff09 => "Tab",
        0xff0d => "Enter",
        0xff13 => "Pause",
        0xff14 => "Scroll lock",
        0xff50 => "Home",
        0xff51 => "Left",
        0xff52 => "Up",
        0xff53 => "Right",
        0xff54 => "Down",
        0xff55 => "Page up",
        0xff56 => "Page down",
        0xff57 => "End",
        0xff61 => "Print",
        0xff63 => "Insert",
        0xff67 => "Menu",
        0xffe1 => "Left Shift",
        0xffe2 => "Right Shift",
        0xffe3 => "Left Ctrl",
        0xffe4 => "Right Ctrl",
        0xffe5 => "Caps lock",
        0xffe9 => "Left Alt",
        0xffea => "Right Alt",
        0xffeb => "Left Super",
        0xffec => "Right Super",
        _ => "",
    };
    match k {
        _ if !named.is_empty() => named.into(),
        0x21..=0x7e | 0xa1..=0xff => char::from(k as u8).to_uppercase().collect(),
        0xffb0..=0xffb9 => format!("Numpad {}", k - 0xffb0),
        0xffbe..=0xffc9 => format!("F{}", k - 0xffbd),
        _ => format!("Key {k:x}"),
    }
}

/// What a key event is here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    /// Not ours.
    Pass,
    /// Ours, and kept from the game.
    Kept,
    /// It is the key from now on (or none is).
    Chosen,
    /// Take the picture.
    Take,
}

pub(super) fn key_event(down: bool, keysym: u64, x_state: u32, box_focused: bool) -> Key {
    if !down && keysym != 0 && ANSWERED.compare_exchange(keysym, 0, Relaxed, Relaxed).is_ok() {
        return Key::Kept;
    }
    if down && keysym != 0 && ANSWERED.load(Relaxed) == keysym {
        return Key::Kept;
    }
    if down && keysym != 0 && ASKING.swap(false, Relaxed) {
        ANSWERED.store(keysym, Relaxed);
        lock(&MATCHER).forget_held();
        match keysym {
            XK_ESCAPE => {}
            XK_DELETE => set_key(0),
            k => set_key(k),
        }
        return Key::Chosen;
    }
    if keysym == 0 || keysym != key() {
        return Key::Pass;
    }
    match lock(&MATCHER).key_event(down, ANY as u32 + 8, x_state, box_focused) {
        Verdict::Pass => Key::Pass,
        Verdict::Swallow => Key::Kept,
        Verdict::Toggle => Key::Take,
    }
}

pub(super) fn focus_changed() {
    lock(&MATCHER).forget_held();
    ANSWERED.store(0, Relaxed);
}

/// Take the two pictures, on a thread of its own.
pub(super) fn start() {
    if BUSY.swap(true, Relaxed) {
        return;
    }
    let run = || {
        let made = std::panic::catch_unwind(take).unwrap_or_else(|_| Err("it failed; the log says why".into()));
        *lock(&DONE) = Some(made);
        BUSY.store(false, Relaxed);
    };
    if let Err(e) = std::thread::Builder::new().name("intoxicated-compare".into()).spawn(run) {
        BUSY.store(false, Relaxed);
        println!("[android] menu: no comparison: {e}");
    }
}

/// The effects switched the other way, and back when this goes away.
struct Switched;

impl Switched {
    fn new() -> Switched {
        ssr::toggle_all("comparison");
        Switched
    }
}

impl Drop for Switched {
    fn drop(&mut self) {
        ssr::toggle_all("comparison");
    }
}

fn frames(n: usize) -> Result<(), String> {
    use crate::android::glcount::QUEUE_PRESENT;
    let from = QUEUE_PRESENT.load(Relaxed);
    let since = Instant::now();
    while QUEUE_PRESENT.load(Relaxed).wrapping_sub(from) < n as _ {
        if since.elapsed() > Duration::from_secs(8) {
            return Err("the game draws no frames".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn take() -> Result<Vec<u8>, String> {
    let shot = || frame_capture::request_png().and_then(|png| decode(&png));
    let (off, on);
    if ssr::all_are_off() {
        off = shot()?;
        let _back = Switched::new();
        frames(SETTLE_ON)?;
        on = shot()?;
    } else {
        if !ssr::EFFECTS.iter().any(|fx| fx.is_on()) {
            return Err("no effect is on".into());
        }
        on = shot()?;
        let _back = Switched::new();
        frames(SETTLE_OFF)?;
        off = shot()?;
    }
    let mut fonts = Fonts::load().ok();
    let (w, h, pixels) = joined(&off, &on, fonts.as_mut())?;
    Ok(encode(w, h, &pixels))
}

/// A picture as `0xRRGGBB`, row by row.
pub(super) struct Picture {
    pub w: usize,
    pub h: usize,
    pub pixels: Vec<u32>,
}

/// One of `frame_capture`'s own PNGs: 8-bit RGB, no row filter.
pub(super) fn decode(png: &[u8]) -> Result<Picture, String> {
    let bad = || "the screenshot is not understood".to_string();
    let word = |at: usize| png.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let (w, h) = (word(16).ok_or_else(bad)?, word(20).ok_or_else(bad)?);
    let (mut at, mut data) = (8, Vec::new());
    while let Some(n) = word(at) {
        if png.get(at + 4..at + 8) == Some(b"IDAT".as_slice()) {
            data.extend_from_slice(png.get(at + 8..at + 8 + n).ok_or_else(bad)?);
        }
        at += 12 + n;
    }
    let rows = miniz_oxide::inflate::decompress_to_vec_zlib(&data).map_err(|_| bad())?;
    if w == 0 || rows.len() != h * (1 + 3 * w) || rows.chunks(1 + 3 * w).any(|r| r[0] != 0) {
        return Err(bad());
    }
    let pixels =
        rows.chunks(1 + 3 * w).flat_map(|r| r[1..].chunks(3)).map(|p| u32::from_be_bytes([0, p[0], p[1], p[2]])).collect();
    Ok(Picture { w, h, pixels })
}

/// For each of `to` places over `from`: the first it covers and the share of
/// each from there on.
fn shares(from: usize, to: usize) -> Vec<(usize, Vec<f32>)> {
    let step = from as f64 / to as f64;
    (0..to)
        .map(|i| {
            let (a, b) = (i as f64 * step, ((i + 1) as f64 * step).min(from as f64));
            let first = a as usize;
            let last = (b.ceil() as usize).clamp(first + 1, from);
            let part = |k: usize| (b.min(k as f64 + 1.0) - a.max(k as f64)).max(0.0) / (b - a);
            (first, (first..last).map(|k| part(k) as f32).collect())
        })
        .collect()
}

/// Made smaller, each pixel the mean of what it covers.
fn shrink(p: &Picture, w: usize, h: usize) -> Picture {
    let channels = |c: u32| [(c >> 16 & 255) as f32, (c >> 8 & 255) as f32, (c & 255) as f32];
    let (across, down) = (shares(p.w, w), shares(p.h, h));
    let mut pixels = Vec::with_capacity(w * h);
    let mut row = vec![[0f32; 3]; p.w];
    for (y, parts) in down {
        row.fill([0.0; 3]);
        for (k, part) in parts.iter().enumerate() {
            for (sum, &c) in row.iter_mut().zip(&p.pixels[(y + k) * p.w..]) {
                let c = channels(c);
                (0..3).for_each(|i| sum[i] += part * c[i]);
            }
        }
        for (x, parts) in &across {
            let mut sum = [0f32; 3];
            for (c, part) in row[*x..].iter().zip(parts) {
                (0..3).for_each(|i| sum[i] += part * c[i]);
            }
            let [r, g, b] = sum.map(|v| (v + 0.5).clamp(0.0, 255.0) as u32);
            pixels.push(r << 16 | g << 8 | b);
        }
    }
    Picture { w, h, pixels }
}

/// Both in one, `off` first.
pub(super) fn joined(off: &Picture, on: &Picture, fonts: Option<&mut Fonts>) -> Result<(usize, usize, Vec<u32>), String> {
    if (off.w, off.h) != (on.w, on.h) {
        return Err("the window changed its size meanwhile".into());
    }
    let scale = (MOST / (2.0 * off.w as f64 * off.h as f64)).sqrt().min(1.0);
    let small = |n: usize| ((n as f64 * scale) as usize).max(1);
    let (w, h) = (small(off.w), small(off.h));
    let above = w >= 2 * h;
    let (width, height) = if above { (w, 2 * h + GAP) } else { (2 * w + GAP, h) };
    let mut c = Canvas::new(width as f32, height as f32, 1.0, fonts);
    c.pixels.fill(BACK);
    let size = (h as f32 / 28.0).max(12.0);
    for (i, (p, label)) in [(off, "Off"), (on, "On")].into_iter().enumerate() {
        let (x, y) = if above { (0, i * (h + GAP)) } else { (i * (w + GAP), 0) };
        let p = shrink(p, w, h);
        for (n, line) in p.pixels.chunks(w).enumerate() {
            let at = (y + n) * width + x;
            c.pixels[at..at + w].copy_from_slice(line);
        }
        let r = Rect::new(x as f32 + size, y as f32 + size, c.width(label, size, Weight::Bold) + 1.4 * size, 1.9 * size);
        let (back, text) = if i == 0 { (BACK, TEXT) } else { (TEXT, BACK) };
        c.fill(r, back);
        c.text(r.x + 0.7 * size, r.y + 0.5 * r.h, size, Weight::Bold, text, label);
    }
    Ok((width, height, c.pixels))
}

/// A compressed PNG: each row by the filter that leaves the least.
pub(super) fn encode(w: usize, h: usize, pixels: &[u32]) -> Vec<u8> {
    let mut data = Vec::with_capacity(h * (1 + 3 * w));
    let mut above = vec![0u8; 3 * w];
    let mut row = vec![0u8; 3 * w];
    let mut tried: [Vec<u8>; 3] = Default::default();
    for line in pixels.chunks(w) {
        for (to, c) in row.chunks_mut(3).zip(line) {
            to.copy_from_slice(&c.to_be_bytes()[1..]);
        }
        for t in &mut tried {
            t.clear();
        }
        for i in 0..row.len() {
            let left = if i < 3 { 0 } else { row[i - 3] };
            let corner = if i < 3 { 0 } else { above[i - 3] };
            let up = above[i];
            let guess = i16::from(left) + i16::from(up) - i16::from(corner);
            let off = |v: u8| (guess - i16::from(v)).abs();
            let paeth = if off(left) <= off(up) && off(left) <= off(corner) {
                left
            } else if off(up) <= off(corner) {
                up
            } else {
                corner
            };
            for (t, under) in tried.iter_mut().zip([left, up, paeth]) {
                t.push(row[i].wrapping_sub(under));
            }
        }
        let cost = |t: &Vec<u8>| t.iter().map(|&b| u64::from((b as i8).unsigned_abs())).sum::<u64>();
        let best = (0..3).min_by_key(|&k| cost(&tried[k])).expect("three");
        // The filters' numbers: Sub 1, Up 2, Paeth 4.
        data.push([1, 2, 4][best]);
        data.extend_from_slice(&tried[best]);
        std::mem::swap(&mut above, &mut row);
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], body: &[u8]| {
        png.extend((body.len() as u32).to_be_bytes());
        let from = png.len();
        png.extend_from_slice(kind);
        png.extend_from_slice(body);
        let sum = crc(&png[from..]);
        png.extend(sum.to_be_bytes());
    };
    let mut head = Vec::new();
    head.extend((w as u32).to_be_bytes());
    head.extend((h as u32).to_be_bytes());
    head.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &head);
    chunk(b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(&data, 6));
    chunk(b"IEND", &[]);
    png
}

fn crc(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let (mut c, mut k) = (i as u32, 0);
            while k < 8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    !bytes.iter().fold(!0u32, |c, &b| TABLE[((c ^ u32::from(b)) & 255) as usize] ^ (c >> 8))
}

/// The line shown over the game, while there is one.
pub(super) fn note() -> Option<Arc<Frame>> {
    lock(&NOTE).as_ref().map(|n| n.1.clone())
}

/// Every pump of the window's events: what is finished goes on the clipboard,
/// which only this thread may touch, and is said on the screen for a moment.
pub(super) fn tick(version: impl FnOnce() -> u64) {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if SHOWN.load(Relaxed) {
        let mut n = lock(&NOTE);
        if n.as_ref().is_none_or(|n| n.0.elapsed() > Duration::from_millis(2500)) {
            *n = None;
            SHOWN.store(false, Relaxed);
        }
    }
    let Some(made) = DONE.try_lock().ok().and_then(|mut d| d.take()) else { return };
    let put = made.and_then(|png| {
        let n = png.len();
        crate::android::x11_clipboard::current().ok_or("there is no window")??.set_png(png).map(|()| n)
    });
    let line = match put {
        Ok(n) => {
            println!("[android] menu: a comparison of {n} bytes is on the clipboard");
            "Off and on copied to the clipboard".to_string()
        }
        Err(why) => {
            println!("[android] menu: no comparison: {why}");
            format!("No comparison: {why}")
        }
    };
    let screen = frame_capture::extent();
    let Ok(mut fonts) = Fonts::load() else { return };
    let scale = super::scale_for(screen);
    let wide = Canvas::new(1.0, 1.0, scale, Some(&mut fonts)).width(&line, 14.0, Weight::Medium) + 32.0;
    let mut c = Canvas::new(wide, 36.0, scale, Some(&mut fonts));
    c.fill(Rect::new(0.0, 0.0, wide, 36.0), LINE);
    c.fill(Rect::new(1.0, 1.0, wide - 2.0, 34.0), BACK);
    c.text(16.0, 18.0, 14.0, Weight::Medium, TEXT, &line);
    let (w, h) = (c.w as u32, c.h as u32);
    if w > screen.0 || 3 * h > screen.1 {
        return;
    }
    let frame = Frame { version: version(), x: (screen.0 - w) / 2, y: h, w, h, pixels: c.pixels };
    *lock(&NOTE) = Some((Instant::now(), Arc::new(frame)));
    SHOWN.store(true, Relaxed);
}
