//! The registry: a tree of keys kept in memory and saved as a text file.

use super::{narrow, to_wide, wide};
use crate::{api, trace};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct Key {
    name: String,
    values: BTreeMap<String, (String, u32, Vec<u8>)>,
    children: BTreeMap<String, Key>,
}

#[derive(Default)]
struct Store {
    root: Key,
    handles: BTreeMap<usize, String>,
    next: usize,
    file: Option<PathBuf>,
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();

fn store() -> std::sync::MutexGuard<'static, Store> {
    STORE.get_or_init(|| Mutex::new(Store { next: 0x7000_0010, ..Store::default() })).lock().unwrap()
}

fn root(h: usize) -> Option<&'static str> {
    Some(match h as u32 {
        0x8000_0000 => "HKLM\\Software\\Classes",
        0x8000_0001 => "HKCU",
        0x8000_0002 => "HKLM",
        0x8000_0003 => "HKU",
        0x8000_0005 => "HKLM\\System\\CurrentControlSet\\Hardware Profiles\\Current",
        _ => return None,
    })
}

impl Key {
    fn find(&self, path: &str) -> Option<&Key> {
        path.split('\\').filter(|c| !c.is_empty()).try_fold(self, |k, c| k.children.get(&c.to_lowercase()))
    }
    fn make(&mut self, path: &str) -> (&mut Key, bool) {
        let mut k = self;
        let mut new = false;
        for c in path.split('\\').filter(|c| !c.is_empty()) {
            k = k.children.entry(c.to_lowercase()).or_insert_with(|| {
                new = true;
                Key { name: c.into(), ..Key::default() }
            });
        }
        (k, new)
    }
    fn dump(&self, path: &str, out: &mut String) {
        if path == VOLATILE {
            return;
        }
        if !self.values.is_empty() || self.children.is_empty() {
            *out += &format!("[{path}]\n");
            for (n, t, d) in self.values.values() {
                let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
                *out += &format!("{t}:{hex}:{}\n", n.replace('\\', "\\\\").replace('\n', "\\n"));
            }
        }
        for c in self.children.values() {
            c.dump(&if path.is_empty() { c.name.clone() } else { format!("{path}\\{}", c.name) }, out);
        }
    }
}

fn parse(text: &str, root: &mut Key) {
    let mut at = String::new();
    for l in text.lines() {
        if let Some(p) = l.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            at = p.into();
            root.make(&at);
            continue;
        }
        let mut f = l.splitn(3, ':');
        let (Some(t), Some(h), Some(n)) = (f.next(), f.next(), f.next()) else { continue };
        let Ok(t) = t.parse() else { continue };
        let d = (0..h.len() / 2).filter_map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()).collect();
        let n = n.replace("\\n", "\n").replace("\\\\", "\\");
        root.make(&at).0.values.insert(n.to_lowercase(), (n, t, d));
    }
}

/// Keys filled in at every start instead of being saved.
const VOLATILE: &str = "HKLM\\Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts";

/// Lists the installed fonts, as name and file.
pub fn set_fonts(l: Vec<(String, String)>) {
    let mut s = store();
    let k = s.root.make(VOLATILE).0;
    k.values = l.into_iter().map(|(n, f)| (n.to_lowercase(), (n, 1, bytes(&f)))).collect();
}

/// Whether programs should be dark. Studio's first pages are, so that is the
/// answer unless GTK is told to be light.
fn prefers_dark() -> bool {
    let dir = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")));
    let Some(dir) = dir else { return true };
    let set = ["gtk-4.0", "gtk-3.0"].iter().filter_map(|d| std::fs::read_to_string(dir.join(d).join("settings.ini")).ok())
        .find_map(|t| t.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim() == "gtk-application-prefer-dark-theme").map(|(_, v)| matches!(v.trim(), "1" | "true")));
    set.unwrap_or(true)
}

/// Loads the saved registry and adds what a fresh Windows would have.
pub fn open(file: PathBuf) {
    let mut s = store();
    if let Ok(t) = std::fs::read_to_string(&file) {
        parse(&t, &mut s.root);
    }
    s.file = Some(file);
    // Follows the desktop at every start.
    let light = (!prefers_dark() as u32).to_le_bytes().to_vec();
    let k = s.root.make("HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize").0;
    for n in ["AppsUseLightTheme", "SystemUsesLightTheme"] { k.values.insert(n.to_lowercase(), (n.into(), 4, light.clone())); }
    let v = "HKLM\\Software\\Microsoft\\Windows NT\\CurrentVersion";
    for (k, n, d) in [
        (v, "ProductName", "Windows 10 Pro"), (v, "CurrentBuild", "19045"), (v, "CurrentBuildNumber", "19045"),
        (v, "CurrentVersion", "6.3"), (v, "DisplayVersion", "22H2"), (v, "ReleaseId", "2009"),
        ("HKLM\\Hardware\\Description\\System\\CentralProcessor\\0", "ProcessorNameString", &cpu()),
    ] {
        let k = s.root.make(k).0;
        k.values.entry(n.to_lowercase()).or_insert_with(|| (n.into(), 1, bytes(d)));
    }
}

fn cpu() -> String {
    let mut b = [0u8; 128];
    let mut n = b.len();
    // SAFETY: at most `n` bytes are written to `b`.
    unsafe { libc::sysctlbyname(c"hw.model".as_ptr(), b.as_mut_ptr().cast(), &mut n, std::ptr::null(), 0) };
    String::from_utf8_lossy(&b[..n]).trim_end_matches('\0').trim().to_string()
}

fn bytes(s: &str) -> Vec<u8> {
    to_wide(s).iter().flat_map(|c| c.to_le_bytes()).collect()
}

fn save(s: &Store) {
    let Some(f) = &s.file else { return };
    let mut t = String::new();
    s.root.dump("", &mut t);
    // Replace as a whole: a crash must not leave half a registry.
    let tmp = f.with_extension("tmp");
    if std::fs::write(&tmp, t).and_then(|_| std::fs::rename(&tmp, f)).is_err() {
        crate::warn_once!("the registry could not be saved to {}", f.display());
    }
}

fn path(s: &Store, h: usize, sub: &str) -> Option<String> {
    let base = root(h).map(String::from).or_else(|| s.handles.get(&h).cloned())?;
    // There is no separate 32-bit view.
    Some(format!("{base}\\{sub}").replace("WOW6432Node\\", "").trim_end_matches('\\').to_string())
}

fn handle(s: &mut Store, p: String) -> usize {
    s.next += 4;
    let h = s.next;
    s.handles.insert(h, p);
    h
}

unsafe fn open_key(h: usize, sub: &str, out: *mut usize) -> u32 {
    let mut s = store();
    let Some(p) = path(&s, h, sub) else { return 6 };
    if s.root.find(&p).is_none() {
        trace!("probes", "registry: no key {p}");
        return 2;
    }
    *out = handle(&mut s, p);
    0
}

fn as_narrow(t: u32, d: &[u8]) -> Vec<u8> {
    if !matches!(t, 1 | 2 | 7) {
        return d.to_vec();
    }
    let w: Vec<u16> = d.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&w).into_bytes()
}

unsafe fn give(t: u32, d: &[u8], kind: *mut u32, out: *mut u8, len: *mut u32) -> u32 {
    if !kind.is_null() {
        *kind = t;
    }
    if len.is_null() {
        return if out.is_null() { 0 } else { 87 };
    }
    let have = *len as usize;
    *len = d.len() as u32;
    if out.is_null() {
        return 0;
    }
    if have < d.len() {
        return 234;
    }
    std::ptr::copy_nonoverlapping(d.as_ptr(), out, d.len());
    0
}

unsafe fn query(h: usize, sub: &str, name: &str, ansi: bool, kind: *mut u32, out: *mut u8, len: *mut u32) -> u32 {
    let s = store();
    let Some(p) = path(&s, h, sub) else { return 6 };
    match s.root.find(&p).and_then(|k| k.values.get(&name.to_lowercase())) {
        Some((_, t, d)) => if ansi { give(*t, &as_narrow(*t, d), kind, out, len) } else { give(*t, d, kind, out, len) },
        None => { trace!("probes", "registry: no value {p} {name}"); 2 }
    }
}

unsafe fn get(h: usize, sub: &str, name: &str, flags: u32, ansi: bool, kind: *mut u32, out: *mut u8, len: *mut u32) -> u32 {
    let mut t = 0;
    let r = query(h, sub, name, ansi, &mut t, std::ptr::null_mut(), &mut 0);
    if r != 0 { return r }
    let allowed = flags & 0xffff;
    let bit = match t { 0 => 1, 1 => 2, 2 => 4, 3 => 8, 4 => 0x10, 7 => 0x20, 11 => 0x40, _ => 0xffff };
    // RRF_RT_REG_SZ also accepts expandable strings, which are expanded.
    if allowed & bit == 0 && !(t == 2 && allowed & 2 != 0) { return 1630 }
    query(h, sub, name, ansi, kind, out, len)
}

unsafe fn enum_key(h: usize, i: u32) -> Result<String, u32> {
    let s = store();
    let p = path(&s, h, "").ok_or(6u32)?;
    s.root.find(&p).ok_or(1018u32)?.children.values().nth(i as usize).map(|k| k.name.clone()).ok_or(259)
}

unsafe fn put_w(v: &str, out: *mut u16, n: *mut u32) -> u32 {
    let r = super::give_wide(v, out, *n);
    if r >= *n { return 234 }
    *n = r;
    0
}
unsafe fn put_a(v: &str, out: *mut u8, n: *mut u32) -> u32 {
    let r = super::give_narrow(v, out, *n);
    if r >= *n { return 234 }
    *n = r;
    0
}

unsafe fn enum_value(h: usize, i: u32) -> Result<(String, u32, Vec<u8>), u32> {
    let s = store();
    let p = path(&s, h, "").ok_or(6u32)?;
    s.root.find(&p).ok_or(1018u32)?.values.values().nth(i as usize).cloned().ok_or(259)
}

unsafe fn info(h: usize, scale: u32, o: [*mut u32; 6]) -> u32 {
    let s = store();
    let Some(p) = path(&s, h, "") else { return 6 };
    let Some(k) = s.root.find(&p) else { return 1018 };
    let max = |i: &mut dyn Iterator<Item = usize>| i.max().unwrap_or(0) as u32;
    let v = [
        k.children.len() as u32,
        max(&mut k.children.values().map(|c| c.name.encode_utf16().count())),
        k.values.len() as u32,
        max(&mut k.values.values().map(|v| v.0.encode_utf16().count())),
        max(&mut k.values.values().map(|v| v.2.len())) / scale,
        0,
    ];
    for (o, v) in o.into_iter().zip(v) { if !o.is_null() { *o = v } }
    0
}

api! { exports "advapi32.dll";
    [full] fn RegOpenKeyExW(h: usize, sub: *const u16, _o: u32, _sam: u32, out: *mut usize) -> u32 { open_key(h, &wide(sub), out) }
    [full] fn RegOpenKeyExA(h: usize, sub: *const i8, _o: u32, _sam: u32, out: *mut usize) -> u32 { open_key(h, &narrow(sub), out) }
    [full] fn RegCreateKeyExW(h: usize, sub: *const u16, _r: u32, _c: usize, _o: u32, _sam: u32, _sa: usize, out: *mut usize, disp: *mut u32) -> u32 {
        let mut s = store();
        let Some(p) = path(&s, h, &wide(sub)) else { return 6 };
        let new = s.root.make(&p).1;
        if !disp.is_null() { *disp = if new { 1 } else { 2 } }
        if new { save(&s) }
        *out = handle(&mut s, p);
        0
    }
    [full] fn RegCloseKey(h: usize) -> u32 { if root(h).is_some() || store().handles.remove(&h).is_some() { 0 } else { 6 } }
    [full] fn RegFlushKey(_h: usize) -> u32 { 0 }
    [full] fn RegQueryValueExW(h: usize, n: *const u16, _r: usize, kind: *mut u32, out: *mut u8, len: *mut u32) -> u32 { query(h, "", &wide(n), false, kind, out, len) }
    [full] fn RegQueryValueExA(h: usize, n: *const i8, _r: usize, kind: *mut u32, out: *mut u8, len: *mut u32) -> u32 { query(h, "", &narrow(n), true, kind, out, len) }
    [partial "expandable strings are returned unexpanded"] fn RegGetValueW(h: usize, sub: *const u16, n: *const u16, f: u32, kind: *mut u32, out: *mut u8, len: *mut u32) -> u32 { get(h, &wide(sub), &wide(n), f, false, kind, out, len) }
    [partial "expandable strings are returned unexpanded"] fn RegGetValueA(h: usize, sub: *const i8, n: *const i8, f: u32, kind: *mut u32, out: *mut u8, len: *mut u32) -> u32 { get(h, &narrow(sub), &narrow(n), f, true, kind, out, len) }
    [full] fn RegSetValueExW(h: usize, n: *const u16, _r: u32, kind: u32, d: *const u8, len: u32) -> u32 {
        let mut s = store();
        let Some(p) = path(&s, h, "") else { return 6 };
        let n = wide(n);
        let v = if d.is_null() { vec![] } else { std::slice::from_raw_parts(d, len as usize).to_vec() };
        s.root.make(&p).0.values.insert(n.to_lowercase(), (n, kind, v));
        save(&s);
        0
    }
    [full] fn RegDeleteValueW(h: usize, n: *const u16) -> u32 {
        let mut s = store();
        let Some(p) = path(&s, h, "") else { return 6 };
        let r = s.root.make(&p).0.values.remove(&wide(n).to_lowercase());
        save(&s);
        if r.is_some() { 0 } else { 2 }
    }
    [full] fn RegDeleteKeyW(h: usize, sub: *const u16) -> u32 {
        let mut s = store();
        let Some(p) = path(&s, h, &wide(sub)) else { return 6 };
        if s.root.find(&p).is_none() { return 2 }
        let Some((up, name)) = p.rsplit_once('\\') else { return 5 };
        let k = s.root.make(up).0;
        if k.children.get(&name.to_lowercase()).is_some_and(|c| !c.children.is_empty()) { return 5 }
        k.children.remove(&name.to_lowercase());
        save(&s);
        0
    }
    [full] fn RegEnumKeyExW(h: usize, i: u32, out: *mut u16, n: *mut u32, _r: usize, _c: usize, _cn: usize, _t: usize) -> u32 { match enum_key(h, i) { Ok(k) => put_w(&k, out, n), Err(e) => e } }
    [full] fn RegEnumKeyExA(h: usize, i: u32, out: *mut u8, n: *mut u32, _r: usize, _c: usize, _cn: usize, _t: usize) -> u32 { match enum_key(h, i) { Ok(k) => put_a(&k, out, n), Err(e) => e } }
    [full] fn RegEnumValueW(h: usize, i: u32, out: *mut u16, n: *mut u32, _r: usize, kind: *mut u32, d: *mut u8, dn: *mut u32) -> u32 {
        match enum_value(h, i) { Ok((name, t, v)) => { let r = put_w(&name, out, n); if r != 0 { r } else { give(t, &v, kind, d, dn) } } Err(e) => e }
    }
    [full] fn RegEnumValueA(h: usize, i: u32, out: *mut u8, n: *mut u32, _r: usize, kind: *mut u32, d: *mut u8, dn: *mut u32) -> u32 {
        match enum_value(h, i) { Ok((name, t, v)) => { let r = put_a(&name, out, n); if r != 0 { r } else { give(t, &as_narrow(t, &v), kind, d, dn) } } Err(e) => e }
    }
    [full] fn RegQueryInfoKeyW(h: usize, _c: usize, _cn: usize, _r: usize, keys: *mut u32, kl: *mut u32, _cl: usize, vals: *mut u32, vl: *mut u32, dl: *mut u32, sd: *mut u32, _t: usize) -> u32 { info(h, 1, [keys, kl, vals, vl, dl, sd]) }
    [full] fn RegQueryInfoKeyA(h: usize, _c: usize, _cn: usize, _r: usize, keys: *mut u32, kl: *mut u32, _cl: usize, vals: *mut u32, vl: *mut u32, dl: *mut u32, sd: *mut u32, _t: usize) -> u32 { info(h, 1, [keys, kl, vals, vl, dl, sd]) }
    [optional "nothing else changes the registry, so no notification is due"] fn RegNotifyChangeKeyValue(_h: usize, _s: i32, _f: u32, _e: usize, _a: i32) -> u32 { 0 }
    [full] fn SystemFunction036(p: *mut u8, n: u32) -> u8 { libc::arc4random_buf(p.cast(), n as usize); 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_survives_a_round_trip() {
        let mut a = Key::default();
        a.make("HKCU\\Software\\Roblox").0.values.insert("x".into(), ("X".into(), 1, bytes("a:b")));
        a.make("HKCU\\Empty");
        let mut t = String::new();
        a.dump("", &mut t);
        let mut b = Key::default();
        parse(&t, &mut b);
        assert_eq!(b.find("hkcu\\SOFTWARE\\roblox").unwrap().values["x"], ("X".into(), 1, bytes("a:b")));
        assert!(b.find("HKCU\\Empty").is_some());
        assert!(b.find("HKCU\\Missing").is_none());
    }
}
