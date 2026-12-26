//! Keyboard: X key codes to Windows scan codes and virtual keys, and text
//! through xkbcommon, so the user's own layout applies.

use super::x11::x;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::Mutex;

#[link(name = "xkbcommon")]
extern "C" {
    fn xkb_context_new(flags: i32) -> *mut c_void;
    fn xkb_state_new(keymap: *mut c_void) -> *mut c_void;
    fn xkb_state_unref(s: *mut c_void);
    fn xkb_keymap_unref(s: *mut c_void);
    fn xkb_state_update_mask(s: *mut c_void, dep: u32, lat: u32, lock: u32, dg: u32, lg: u32, g: u32) -> u32;
    fn xkb_state_key_get_one_sym(s: *mut c_void, key: u32) -> u32;
    fn xkb_state_key_get_utf32(s: *mut c_void, key: u32) -> u32;
    fn xkb_keysym_to_utf32(sym: u32) -> u32;
}
#[link(name = "xkbcommon-x11")]
extern "C" {
    fn xkb_x11_setup_xkb_extension(c: *mut c_void, maj: u16, min: u16, flags: i32, a: *mut u16, b: *mut u16, e: *mut u8, r: *mut u8) -> i32;
    fn xkb_x11_get_core_keyboard_device_id(c: *mut c_void) -> i32;
    fn xkb_x11_keymap_new_from_device(ctx: *mut c_void, c: *mut c_void, id: i32, flags: i32) -> *mut c_void;
}

struct Xkb {
    ctx: *mut c_void,
    map: *mut c_void,
    state: *mut c_void,
}
// SAFETY: only used under the lock.
unsafe impl Send for Xkb {}

static XKB: Mutex<Option<Xkb>> = Mutex::new(None);

fn load(ctx: *mut c_void) -> Option<(*mut c_void, *mut c_void)> {
    let c = x().c.get_raw_xcb_connection().cast();
    // SAFETY: a live connection and context; results are checked for null.
    unsafe {
        let map = xkb_x11_keymap_new_from_device(ctx, c, xkb_x11_get_core_keyboard_device_id(c), 0);
        if map.is_null() { return None }
        let state = xkb_state_new(map);
        (!state.is_null()).then_some((map, state))
    }
}

/// Runs `f` with an xkb state that has the given X modifiers and group.
fn with<R>(state: u16, f: impl FnOnce(*mut c_void) -> R) -> Option<R> {
    let mut g = XKB.lock().unwrap();
    if g.is_none() {
        let c = x().c.get_raw_xcb_connection().cast();
        // SAFETY: null output pointers are allowed.
        unsafe {
            let n = std::ptr::null_mut();
            xkb_x11_setup_xkb_extension(c, 1, 0, 0, n, n, n.cast(), n.cast());
            let ctx = xkb_context_new(0);
            let (map, state) = load(ctx)?;
            *g = Some(Xkb { ctx, map, state });
        }
    }
    let k = g.as_ref()?;
    // SAFETY: the state is alive while the lock is held.
    unsafe { xkb_state_update_mask(k.state, state as u32 & 0xff, 0, 0, 0, 0, (state as u32 >> 13) & 3) };
    Some(f(k.state))
}

/// The user changed the layout.
pub fn reload() {
    let mut g = XKB.lock().unwrap();
    if let Some(k) = g.as_mut() {
        if let Some((map, state)) = load(k.ctx) {
            // SAFETY: the old pair is not used any more.
            unsafe {
                xkb_state_unref(k.state);
                xkb_keymap_unref(k.map);
            }
            (k.map, k.state) = (map, state);
        }
    }
}

/// Extended keys: (evdev code, scan code without its E0 prefix, virtual key).
const EXTENDED: [(u8, u8, u8); 22] = [
    (96, 0x1c, 0x0d), (97, 0x1d, 0xa3), (98, 0x35, 0x6f), (99, 0x37, 0x2c), (100, 0x38, 0xa5), (102, 0x47, 0x24), (103, 0x48, 0x26),
    (104, 0x49, 0x21), (105, 0x4b, 0x25), (106, 0x4d, 0x27), (107, 0x4f, 0x23), (108, 0x50, 0x28), (109, 0x51, 0x22),
    (110, 0x52, 0x2d), (111, 0x53, 0x2e), (125, 0x5b, 0x5b), (126, 0x5c, 0x5c), (127, 0x5d, 0x5d), (113, 0x20, 0xad),
    (114, 0x2e, 0xae), (115, 0x30, 0xaf), (164, 0x22, 0xb3),
];

/// Virtual keys of scan codes 0 to 0x58 whose meaning no layout changes.
/// 0 marks keys whose virtual key depends on the layout.
const FIXED: [u8; 0x59] = [
    0, 0x1b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0x09, // 00
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0d, 0xa2, 0, 0, // 10
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xa0, 0, 0, 0, 0, 0, // 20
    0, 0, 0, 0, 0, 0, 0xa1, 0x6a, 0xa4, 0x20, 0x14, 0x70, 0x71, 0x72, 0x73, 0x74, // 30
    0x75, 0x76, 0x77, 0x78, 0x79, 0x90, 0x91, 0x67, 0x68, 0x69, 0x6d, 0x64, 0x65, 0x66, 0x6b, 0x61, // 40
    0x62, 0x63, 0x60, 0x6e, 0, 0, 0, 0x7a, 0x7b, // 50
];

/// What the keypad means while Num Lock is off, by scan code 0x47..=0x53.
const PAD: [u8; 13] = [0x24, 0x26, 0x21, 0x6d, 0x25, 0x0c, 0x27, 0x6b, 0x23, 0x28, 0x22, 0x2d, 0x2e];

/// (scan code, is extended)
pub fn scan(code: u8) -> (u8, bool) {
    let e = code.wrapping_sub(8);
    if let Some(k) = EXTENDED.iter().find(|k| k.0 == e) { return (k.1, true) }
    (if e <= 0x58 { e } else { 0 }, false)
}

fn unscan(scan: u8, ext: bool) -> u8 {
    if ext { EXTENDED.iter().find(|k| k.1 == scan).map_or(0, |k| k.0 + 8) } else { scan + 8 }
}

/// The virtual key, telling left and right modifiers apart.
pub fn vk(code: u8, state: u16) -> u8 {
    let e = code.wrapping_sub(8);
    if let Some(k) = EXTENDED.iter().find(|k| k.0 == e) { return k.2 }
    if e as usize >= FIXED.len() { return 0 }
    if (0x47..=0x53).contains(&e) && state & 0x10 == 0 { return PAD[e as usize - 0x47] }
    if e == 0x45 { return 0x90 }
    let f = FIXED[e as usize];
    if f != 0 { return f }
    // The digit row keeps its digits on every layout, as on Windows.
    if (2..=11).contains(&e) { return if e == 11 { b'0' } else { b'0' + e - 1 } }
    // SAFETY: a valid state; only the group is kept, so this is the plain key.
    let sym = with(state & 0x6000, |s| unsafe { xkb_state_key_get_one_sym(s, code as u32) }).unwrap_or(0);
    let c = unsafe { xkb_keysym_to_utf32(sym) };
    match char::from_u32(c) {
        Some(c @ 'a'..='z') => c.to_ascii_uppercase() as u8,
        Some(';') => 0xba,
        Some('=' | '+') => 0xbb,
        Some(',') => 0xbc,
        Some('-') => 0xbd,
        Some('.') => 0xbe,
        Some('/') => 0xbf,
        Some('`') => 0xc0,
        Some('[') => 0xdb,
        Some('\\') => 0xdc,
        Some(']') => 0xdd,
        Some('\'') => 0xde,
        // Keys with other characters go by position, like the OEM keys do.
        _ => match e {
            12 => 0xbd, 13 => 0xbb, 26 => 0xdb, 27 => 0xdd, 39 => 0xba, 40 => 0xde, 41 => 0xc0, 43 => 0xdc, 51 => 0xbc, 52 => 0xbe, 53 => 0xbf,
            0x56 => 0xe2,
            16..=25 => b"QWERTYUIOP"[e as usize - 16],
            30..=38 => b"ASDFGHJKL"[e as usize - 30],
            44..=50 => b"ZXCVBNM"[e as usize - 44],
            _ => 0,
        },
    }
}

/// VK_LSHIFT and the like as the messages carry them.
pub fn plain(vk: u8) -> u8 {
    match vk { 0xa0 | 0xa1 => 0x10, 0xa2 | 0xa3 => 0x11, 0xa4 | 0xa5 => 0x12, v => v }
}

/// The X state last seen with a key or button, for its layout group and locks.
pub static STATE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// Text a key makes with the modifiers in a GetKeyboardState array.
pub fn text(scan: u8, ext: bool, keys: &[u8; 256]) -> Option<char> {
    let code = unscan(scan, ext);
    let down = |v: usize| keys[v] & 0x80 != 0;
    let mut m = STATE.load(Relaxed) & 0x6010;
    if down(0x10) || down(0xa0) || down(0xa1) { m |= 1 }
    if keys[0x14] & 1 != 0 { m |= 2 }
    let (ctrl, alt) = (down(0x11) || down(0xa2) || down(0xa3), down(0x12) || down(0xa4) || down(0xa5));
    // Windows knows AltGr as Ctrl plus Alt; X layouts put it on Mod5.
    if ctrl && alt { m |= 0x80 }
    // SAFETY: a valid state.
    let c = with(m, |s| unsafe { xkb_state_key_get_utf32(s, code as u32) })?;
    let c = char::from_u32(c).filter(|c| *c != '\0')?;
    if ctrl && !alt {
        return match c.to_ascii_lowercase() {
            c @ 'a'..='z' => Some((c as u8 - b'a' + 1) as char),
            '[' => Some('\x1b'), '\\' => Some('\x1c'), ']' => Some('\x1d'), c if c < ' ' => Some(c),
            _ => None,
        };
    }
    Some(c)
}

/// MapVirtualKey.
pub fn map(v: u32, how: u32) -> u32 {
    let st = STATE.load(Relaxed) | 0x10;
    let find = |want: u8| (9..=0x60u8).chain(EXTENDED.iter().map(|k| k.0 + 8)).find(|c| { let k = vk(*c, st); k == want || plain(k) == want });
    match how {
        0 | 4 => find(v as u8).map_or(0, |c| { let (s, e) = scan(c); s as u32 | if e && how == 4 { 0xe000 } else { 0 } }),
        1 | 3 => { let k = vk(unscan(v as u8, v & 0xff00 == 0xe000), st); if how == 1 { plain(k) as u32 } else { k as u32 } }
        2 => match v {
            0x30..=0x39 | 0x41..=0x5a => v,
            _ => find(v as u8).and_then(|c| { let (s, e) = scan(c); text(s, e, &[0; 256]) }).map_or(0, |c| c.to_ascii_uppercase() as u32),
        },
        _ => 0,
    }
}

/// Keys as they are right now: bit 7 down, bit 0 toggled.
pub static NOW: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];

pub fn press(vk: u8, down: bool) {
    let hit = |v: u8| {
        let k = &NOW[v as usize];
        let o = k.load(Relaxed);
        k.store(if down { if o & 0x80 == 0 { (o ^ 1) | 0x80 } else { o } } else { o & 1 }, Relaxed);
    };
    hit(vk);
    let p = plain(vk);
    if p != vk {
        let other = match vk { 0xa0..=0xa5 => vk ^ 1, _ => vk };
        if down || NOW[other as usize].load(Relaxed) & 0x80 == 0 { hit(p) }
    }
}

/// Locks follow the X state, which other programs can change too.
pub fn follow(state: u16) {
    STATE.store(state, Relaxed);
    for (vk, bit) in [(0x14usize, 2u16), (0x90, 0x10)] {
        let o = NOW[vk].load(Relaxed);
        NOW[vk].store(o & 0x80 | (state & bit != 0) as u8, Relaxed);
    }
}

pub fn release_all() -> Vec<u8> {
    (0..=255u8).filter(|v| NOW[*v as usize].fetch_and(1, Relaxed) & 0x80 != 0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_codes_match_the_pc_keyboard() {
        assert_eq!(scan(9), (0x01, false)); // Escape
        assert_eq!(scan(38), (0x1e, false)); // A
        assert_eq!(scan(111), (0x48, true)); // Up
        assert_eq!(scan(105), (0x1d, true)); // right Ctrl
        assert_eq!((vk(111, 0), vk(50, 0), vk(9, 0), vk(67, 0)), (0x26, 0xa0, 0x1b, 0x70));
        assert_eq!((vk(80, 0x10), vk(80, 0)), (0x68, 0x26)); // keypad 8, Num Lock on and off
        assert_eq!(unscan(0x48, true), 111);
    }
}
