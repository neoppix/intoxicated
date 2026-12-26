//! Input for tests, over a local socket instead of the X server.
//!
//! With INTOXICATED_STUDIO_CONTROL=path, lines written there are fed to the
//! same queue as real input. The real pointer and keyboard are not touched,
//! so a test cannot disturb the desktop. One answer line per command:
//!
//!   move X Y | down B | up B | click X Y [B] | wheel N | delta X Y
//!   press NAME | release NAME | key NAME[+NAME...] | text WORDS | windows

use super::msg::{self, Raw};
use super::{keys, user, x11};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering::*};
use std::time::Duration;

/// Set once the first command arrived: the pointer is where we say.
pub static ACTIVE: AtomicBool = AtomicBool::new(false);
static STATE: AtomicU16 = AtomicU16::new(0);

/// Names and Linux key codes; X adds eight.
const NAMES: [(&str, u8); 48] = [
    ("esc", 1), ("minus", 12), ("equal", 13), ("backspace", 14), ("tab", 15), ("enter", 28), ("ctrl", 29), ("shift", 42), ("alt", 56),
    ("space", 57), ("capslock", 58), ("f1", 59), ("f2", 60), ("f3", 61), ("f4", 62), ("f5", 63), ("f6", 64), ("f7", 65), ("f8", 66),
    ("f9", 67), ("f10", 68), ("f11", 87), ("f12", 88), ("home", 102), ("up", 103), ("pageup", 104), ("left", 105), ("right", 106),
    ("end", 107), ("down", 108), ("pagedown", 109), ("insert", 110), ("delete", 111), ("super", 125), ("comma", 51), ("period", 52),
    ("slash", 53), ("semicolon", 39), ("quote", 40), ("backslash", 43), ("leftbracket", 26), ("rightbracket", 27), ("grave", 41),
    ("-", 12), ("=", 13), (",", 51), (".", 52), ("/", 53),
];

fn plain(c: char) -> Option<u8> {
    if let Some(i) = "1234567890-=".find(c) { return Some(2 + i as u8) }
    if let Some(i) = "qwertyuiop[]".find(c) { return Some(16 + i as u8) }
    if let Some(i) = "asdfghjkl;'`".find(c) { return Some(30 + i as u8) }
    if let Some(i) = "\\zxcvbnm,./".find(c) { return Some(43 + i as u8) }
    match c { ' ' => Some(57), '\n' => Some(28), '\t' => Some(15), _ => None }
}

fn code(name: &str) -> Option<u8> {
    let n = name.to_lowercase();
    NAMES.iter().find(|x| x.0 == n).map(|x| x.1).or_else(|| n.chars().next().filter(|_| n.len() == 1).and_then(plain)).map(|c| c + 8)
}

fn modifier(code: u8) -> u16 { match code - 8 { 42 => 1, 29 => 4, 56 => 8, 125 => 64, _ => 0 } }

fn key(code: u8, down: bool) -> bool {
    let Some(t) = user::input_thread() else { return false };
    // As in X, the state tells what was held before this event.
    keys::follow(STATE.load(Relaxed));
    keys::press(keys::vk(code, STATE.load(Relaxed)), down);
    msg::inject(t, Raw::Key { state: STATE.load(Relaxed), code, down });
    if down { STATE.fetch_or(modifier(code), Relaxed); } else { STATE.fetch_and(!modifier(code), Relaxed); }
    std::thread::sleep(Duration::from_millis(8));
    true
}

fn letter(c: char) -> bool {
    const SHIFTED: (&str, &str) = ("!@#$%^&*()_+{}|:\"~<>?", "1234567890-=[]\\;'`,./");
    let (base, shift) = match SHIFTED.0.find(c) { Some(i) => (SHIFTED.1.as_bytes()[i] as char, true), None => (c.to_ascii_lowercase(), c.is_ascii_uppercase()) };
    let Some(k) = plain(base).map(|k| k + 8) else { return false };
    if shift { key(50, true); }
    let r = key(k, true) && key(k, false);
    if shift { key(50, false); }
    r
}

fn pointer(button: Option<(u8, bool)>) -> bool {
    let (x, y) = msg::CURSOR.load();
    let Some((hwnd, tid)) = user::under((x, y)) else { return false };
    let (at, state) = ([x, y], STATE.load(Relaxed));
    let time = msg::now();
    if let Some((b, down)) = button { if let Some(vk) = [1u8, 4, 2].get(b as usize - 1) { keys::press(*vk, down) } }
    msg::inject(tid, match button { Some((button, down)) => Raw::Button { hwnd, at, state, button, down, time }, None => Raw::Motion { hwnd, at, state } });
    if let Some((b @ 1..=3, down)) = button { let m = 0x80 << b; if down { STATE.fetch_or(m, Relaxed); } else { STATE.fetch_and(!m, Relaxed); } }
    true
}

fn go(x: i32, y: i32) -> bool {
    let (a, b) = msg::CURSOR.load();
    msg::CURSOR.store(user::clipped([x, y]));
    // What a real mouse would report besides the position.
    if let Some((_, t)) = user::raw_target() { msg::inject(t, Raw::Delta { x: x - a, y: y - b }) }
    pointer(None)
}

fn run(line: &str) -> Option<String> {
    let (what, rest) = line.split_once(' ').unwrap_or((line, ""));
    let n: Vec<i32> = rest.split_whitespace().filter_map(|w| w.parse().ok()).collect();
    let pause = |ms| std::thread::sleep(Duration::from_millis(ms));
    let ok = match what {
        "move" => go(*n.first()?, *n.get(1)?),
        "down" => pointer(Some((*n.first()? as u8, true))),
        "up" => pointer(Some((*n.first()? as u8, false))),
        "click" => { let b = *n.get(2).unwrap_or(&1) as u8; go(*n.first()?, *n.get(1)?); pause(40); pointer(Some((b, true))); pause(40); pointer(Some((b, false))) }
        "wheel" => { let k = *n.first()?; for _ in 0..k.abs() { pointer(Some((if k > 0 { 4 } else { 5 }, true))); pause(15) } true }
        "delta" => { let (_, t) = user::raw_target()?; msg::inject(t, Raw::Delta { x: *n.first()?, y: *n.get(1)? }); true }
        "press" => key(code(rest)?, true),
        "release" => key(code(rest)?, false),
        "key" => { let k: Vec<u8> = rest.split('+').map(code).collect::<Option<_>>()?; k.iter().for_each(|k| { key(*k, true); }); pause(30); k.iter().rev().all(|k| key(*k, false)) }
        "text" => rest.chars().all(letter),
        "windows" => return Some(user::describe_all()),
        _ => return None,
    };
    Some(if ok { "ok".into() } else { "no window for this".into() })
}

pub fn start() {
    let Some(p) = std::env::var_os("INTOXICATED_STUDIO_CONTROL") else { return };
    let _ = std::fs::remove_file(&p);
    let l = match UnixListener::bind(&p) { Ok(l) => l, Err(e) => { eprintln!("no control socket: {e}"); return } };
    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    let _ = std::thread::Builder::new().name("control".into()).spawn(move || for c in l.incoming().flatten() {
        let Ok(mut out) = c.try_clone() else { continue };
        for line in BufReader::new(c).lines().map_while(Result::ok) {
            if !ACTIVE.swap(true, SeqCst) { let (x, y, _) = x11::pointer_on_screen(); msg::CURSOR.store([x, y]) }
            let r = run(line.trim()).unwrap_or_else(|| "not understood".into());
            if writeln!(out, "{r}").is_err() { break }
        }
    });
}
