//! Dialogs for opening and saving files: IFileDialog over the desktop's own
//! picker, kdialog under KDE and zenity elsewhere.

use super::com::{self, call, is, table, Com, POINTER};
use super::ole::{task_string, Guid};
use super::{file, wide};
use crate::object::{Object, State};
use crate::win::{msg, user};
use crate::{diag, trace};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const FAILED: u32 = 0x8000_4005;
const INVALID: u32 = 0x8007_0057;
const CANCELLED: u32 = 0x8007_04c7;
const NOT_FOUND: u32 = 0x8007_0002;

const OPEN_CLASS: &str = "{DC1C5A9C-E88A-4DDE-A5A1-60F82A20AEF7}";
const SAVE_CLASS: &str = "{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}";
const WINDOW_ID: &str = "{B4DB1657-70D7-485E-8E3E-6FCB5A5C1802}";
const DIALOG_ID: &str = "{42F85136-DB7E-439C-85F1-E4075D135FC8}";
const OPEN_ID: &str = "{D57C7288-D4AD-4768-BE02-9D969532D960}";
const SAVE_ID: &str = "{84BCCD23-5FDE-4CDB-AEA4-AF64B83D78AB}";
const ITEM_ID: &str = "{43826D1E-E718-42EE-BC55-A1E261C37BFE}";
const ITEMS_ID: &str = "{B63EA76D-1F85-456F-A19C-48159EFA858B}";

const OVERWRITE_PROMPT: u32 = 2;
const PICK_FOLDERS: u32 = 0x20;
const MULTIPLE: u32 = 0x200;

// ---- items -----------------------------------------------------------------

table!(cb item_table: refuse5, item_parent, item_name, item_attributes, item_compare);
table!(cb items_table: refuse5, refuse4, refuse4, items_attributes, items_count, items_at, refuse2);

unsafe extern "win64" fn refuse2(_t: *const Com, out: *mut usize) -> u32 { if !out.is_null() { *out = 0 } 0x8000_4001 }
unsafe extern "win64" fn refuse4(_t: *const Com, _a: usize, _b: usize, out: *mut usize) -> u32 { if !out.is_null() { *out = 0 } 0x8000_4001 }
unsafe extern "win64" fn refuse5(_t: *const Com, _a: usize, _b: usize, _c: usize, out: *mut usize) -> u32 { if !out.is_null() { *out = 0 } 0x8000_4001 }

/// A place in the file system, by its Windows path.
fn item(p: &str) -> usize { com::give(item_table(), &[ITEM_ID], p.to_string()) }

unsafe fn path_of(i: usize) -> Option<String> {
    // The program may pass an item of its own making.
    let mut p = 0usize;
    if i == 0 || call(i, 5, &[0x8005_8000, &mut p as *mut usize as usize]) as u32 != 0 || p == 0 { return None }
    let s = wide(p as *const u16);
    super::heap::free(p);
    Some(s)
}

pub unsafe fn parse_item(p: *const u16, id: &Guid, out: *mut usize) -> u32 {
    if out.is_null() || p.is_null() { return POINTER }
    *out = 0;
    let p = wide(p);
    if p.starts_with("::") || p.starts_with("shell:") { return INVALID }
    if !file::to_native(&p).is_some_and(|n| n.exists()) { return NOT_FOUND }
    com::hand_out(item(&p), id, out)
}

unsafe extern "win64" fn item_parent(t: *const Com, out: *mut usize) -> u32 {
    *out = 0;
    let p = (*t).body::<String>().trim_end_matches('\\');
    let Some((d, _)) = p.rsplit_once('\\') else { return FAILED };
    *out = item(&if d.len() == 2 { format!("{d}\\") } else { d.into() });
    0
}
unsafe extern "win64" fn item_name(t: *const Com, kind: u32, out: *mut usize) -> u32 {
    if out.is_null() { return POINTER }
    let p = (*t).body::<String>();
    let last = p.trim_end_matches('\\').rsplit('\\').next().unwrap_or(p);
    *out = task_string(&match kind {
        // SIGDN_FILESYSPATH and the two absolute names
        0x8005_8000 | 0x8002_8000 | 0x8004_c000 => p.clone(),
        // SIGDN_URL
        0x8006_8000 => format!("file:///{}", p.replace('\\', "/").replace('%', "%25").replace(' ', "%20").replace('#', "%23")),
        _ => last.into(),
    });
    0
}
/// The SFGAO bits of a path.
fn attributes(p: &str) -> u32 {
    let Some(n) = file::to_native(p) else { return 0 };
    // Copy, move, link, rename, delete, part of the file system.
    let common = 0x4000_0000 | 0x37;
    // Folders are browsable ancestors, files are streams.
    if n.is_dir() { common | 0x3000_0000 | 0x80_0008 } else { common | 0x40_0000 }
}
unsafe extern "win64" fn item_attributes(t: *const Com, mask: u32, out: *mut u32) -> u32 {
    *out = attributes((*t).body::<String>()) & mask;
    (*out != mask) as u32
}
unsafe extern "win64" fn item_compare(t: *const Com, other: usize, _hint: u32, out: *mut i32) -> u32 {
    let same = path_of(other).is_some_and(|o| o.eq_ignore_ascii_case((*t).body::<String>()));
    *out = !same as i32;
    !same as u32
}

fn items(v: Vec<String>) -> usize { com::give(items_table(), &[ITEMS_ID], v) }
unsafe extern "win64" fn items_attributes(t: *const Com, how: u32, mask: u32, out: *mut u32) -> u32 {
    let v = (*t).body::<Vec<String>>();
    // SIATTRIBFLAGS_AND is 1, _OR is 2.
    let r = if how & 1 != 0 { v.iter().fold(u32::MAX, |a, p| a & attributes(p)) } else { v.iter().fold(0, |a, p| a | attributes(p)) };
    *out = r & mask;
    (*out != mask) as u32
}
unsafe extern "win64" fn items_count(t: *const Com, out: *mut u32) -> u32 { *out = (*t).body::<Vec<String>>().len() as u32; 0 }
unsafe extern "win64" fn items_at(t: *const Com, i: u32, out: *mut usize) -> u32 {
    *out = 0;
    let Some(p) = (*t).body::<Vec<String>>().get(i as usize) else { return FAILED };
    *out = item(p);
    0
}

// ---- the dialog ------------------------------------------------------------

#[derive(Default, Clone)]
struct Setup {
    save: bool,
    options: u32,
    /// Name and patterns of each file type, and the chosen one from 1.
    types: Vec<(String, String)>,
    index: u32,
    folder: Option<String>,
    name: String,
    title: String,
    extension: String,
    events: Vec<(u32, usize)>,
    results: Vec<String>,
}
type Dialog = Mutex<Setup>;

unsafe fn of<'a>(t: *const Com) -> std::sync::MutexGuard<'a, Setup> { (*t).body::<Dialog>().lock().unwrap() }
unsafe fn text(p: *const u16) -> String { if p.is_null() { String::new() } else { wide(p) } }

macro_rules! dialog_table { ($n:ident: $($more:expr),*) => {
    table!(cb $n: show, set_types, set_index, get_index, advise, unadvise, set_options, get_options, set_default_folder, set_folder, get_folder,
        get_result, set_name, get_name, set_title, ignore, ignore, get_result, ignore, set_extension, close, ignore, ignore, ignore, $($more),*);
} }
dialog_table!(open_table: get_results, get_results);
dialog_table!(save_table: set_save_as, ignore, ignore, refuse2, ignore);

/// CoCreateInstance for the two dialogs; None for any other class.
pub unsafe fn create(class: &Guid, id: &Guid, out: *mut usize) -> Option<u32> {
    let save = is(class, SAVE_CLASS);
    if !save && !is(class, OPEN_CLASS) { return None }
    // FOS_OVERWRITEPROMPT when saving, FOS_FILEMUSTEXIST when opening, and
    // FOS_PATHMUSTEXIST are what Windows starts with.
    let d = Setup { save, options: if save { 0x802 } else { 0x1800 }, index: 1, ..Setup::default() };
    let (table, ids): (_, &'static [&'static str]) = if save { (save_table(), &[SAVE_ID, DIALOG_ID, WINDOW_ID]) } else { (open_table(), &[OPEN_ID, DIALOG_ID, WINDOW_ID]) };
    Some(com::hand_out(com::give(table, ids, Mutex::new(d)), id, out))
}

/// Labels, places and client data: the picker has no use for them.
unsafe extern "win64" fn ignore(_t: *const Com, _a: usize, _b: usize) -> u32 { 0 }
unsafe extern "win64" fn set_types(t: *const Com, n: u32, v: *const [*const u16; 2]) -> u32 {
    of(t).types = (0..n as usize).map(|i| { let [a, b] = *v.add(i); (text(a), text(b)) }).collect();
    0
}
unsafe extern "win64" fn set_index(t: *const Com, i: u32) -> u32 { of(t).index = i; 0 }
unsafe extern "win64" fn get_index(t: *const Com, out: *mut u32) -> u32 { *out = of(t).index; 0 }
unsafe extern "win64" fn advise(t: *const Com, events: usize, cookie: *mut u32) -> u32 {
    if events == 0 { return INVALID }
    call(events, 1, &[]);
    let mut d = of(t);
    let n = d.events.iter().map(|e| e.0).max().unwrap_or(0) + 1;
    d.events.push((n, events));
    *cookie = n;
    0
}
unsafe extern "win64" fn unadvise(t: *const Com, cookie: u32) -> u32 {
    let e = { let mut d = of(t); d.events.iter().position(|e| e.0 == cookie).map(|i| d.events.remove(i).1) };
    match e { Some(e) => { call(e, 2, &[]); 0 } None => INVALID }
}
unsafe extern "win64" fn set_options(t: *const Com, o: u32) -> u32 { of(t).options = o; 0 }
unsafe extern "win64" fn get_options(t: *const Com, out: *mut u32) -> u32 { *out = of(t).options; 0 }
unsafe extern "win64" fn set_default_folder(t: *const Com, i: usize) -> u32 { let p = path_of(i); let mut d = of(t); if d.folder.is_none() { d.folder = p } 0 }
unsafe extern "win64" fn set_folder(t: *const Com, i: usize) -> u32 { let p = path_of(i); of(t).folder = p; 0 }
unsafe extern "win64" fn get_folder(t: *const Com, out: *mut usize) -> u32 {
    *out = 0;
    let Some(f) = of(t).folder.clone() else { return FAILED };
    *out = item(&f);
    0
}
unsafe extern "win64" fn set_name(t: *const Com, p: *const u16) -> u32 { of(t).name = text(p); 0 }
unsafe extern "win64" fn get_name(t: *const Com, out: *mut usize) -> u32 { *out = task_string(&of(t).name); 0 }
unsafe extern "win64" fn set_title(t: *const Com, p: *const u16) -> u32 { of(t).title = text(p); 0 }
unsafe extern "win64" fn set_extension(t: *const Com, p: *const u16) -> u32 { of(t).extension = text(p).trim_start_matches('.').into(); 0 }
unsafe extern "win64" fn set_save_as(t: *const Com, i: usize) -> u32 {
    let Some(p) = path_of(i) else { return INVALID };
    if let Some((f, n)) = p.rsplit_once('\\') { let mut d = of(t); d.folder = Some(f.into()); d.name = n.into() }
    0
}
unsafe extern "win64" fn get_result(t: *const Com, out: *mut usize) -> u32 {
    *out = 0;
    let Some(p) = of(t).results.first().cloned() else { return 0x8000_ffff };
    *out = item(&p);
    0
}
unsafe extern "win64" fn get_results(t: *const Com, out: *mut usize) -> u32 {
    *out = 0;
    let v = of(t).results.clone();
    if v.is_empty() { return 0x8000_ffff }
    *out = items(v);
    0
}
unsafe extern "win64" fn close(_t: *const Com, _r: u32) -> u32 { 0 }

unsafe extern "win64" fn show(t: *const Com, owner: usize) -> u32 {
    let mut d = of(t).clone();
    d.results.clear();
    let was = if owner != 0 { user::EnableWindow(owner, 0) } else { 1 };
    let r = loop {
        match run(&d, owner) {
            Ok(v) if v.is_empty() => break CANCELLED,
            Ok(v) => {
                let (mut v, complete) = finish(&d, v);
                if !complete {
                    // The picker asked about another name than the one that
                    // would be overwritten, so it has to ask again.
                    let n = v.remove(0);
                    d.name = n.file_name().unwrap_or_default().to_string_lossy().into();
                    d.folder = n.parent().map(file::to_windows);
                    continue;
                }
                let paths: Vec<String> = v.iter().map(|p| file::to_windows(p)).collect();
                {
                    let mut s = of(t);
                    s.index = chosen_type(&d.types, d.index, &paths[0]);
                    s.folder = paths[0].rsplit_once('\\').map(|p| p.0.to_string());
                    s.name = paths[0].rsplit('\\').next().unwrap_or("").into();
                    s.results = paths;
                }
                // OnSelectionChange, then OnFileOk, which may refuse.
                let sinks: Vec<usize> = of(t).events.iter().map(|e| e.1).collect();
                for e in &sinks { call(*e, 6, &[t as usize]); }
                if sinks.iter().all(|e| call(*e, 3, &[t as usize]) as u32 == 0) { break 0 }
                of(t).results.clear();
            }
            Err(e) => { diag::line("warning", &format!("no file dialog: {e}; install zenity or kdialog")); break FAILED }
        }
    };
    if owner != 0 && was == 0 { user::EnableWindow(owner, 1); user::SetForegroundWindow(owner); }
    r
}

/// Patterns as "*.a *.b" from "*.a;*.b".
fn patterns(p: &str) -> String { p.split(';').map(str::trim).filter(|p| !p.is_empty()).map(|p| if p == "*.*" { "*" } else { p }).collect::<Vec<_>>().join(" ") }

fn matches(patterns: &str, path: &str) -> bool {
    let low = path.to_lowercase();
    patterns.split(';').map(str::trim).any(|p| p == "*.*" || p == "*" || p.strip_prefix('*').is_some_and(|e| !e.is_empty() && low.ends_with(&e.to_lowercase())))
}

/// The pickers do not tell which type was chosen; the name does.
fn chosen_type(types: &[(String, String)], now: u32, path: &str) -> u32 {
    if types.get((now as usize).wrapping_sub(1)).is_some_and(|t| matches(&t.1, path)) { return now }
    types.iter().position(|t| matches(&t.1, path)).map_or(now, |i| i as u32 + 1)
}

/// Adds the extension a name to save lacks. False when that names another
/// file which exists already.
fn finish(d: &Setup, v: Vec<PathBuf>) -> (Vec<PathBuf>, bool) {
    if !d.save || d.options & PICK_FOLDERS != 0 { return (v, true) }
    let p = &v[0];
    let name = p.to_string_lossy();
    if d.types.iter().any(|t| matches(&t.1, &name)) { return (v, true) }
    let of_type = d.types.get((d.index as usize).wrapping_sub(1)).and_then(|t| t.1.split(';').next()?.trim().strip_prefix("*.")).filter(|e| !e.contains('*'));
    let ext = of_type.unwrap_or(&d.extension);
    if ext.is_empty() { return (v, true) }
    let full = PathBuf::from(format!("{name}.{ext}"));
    let complete = d.options & OVERWRITE_PROMPT == 0 || !full.exists();
    (vec![full], complete)
}

fn found(program: &str) -> bool { std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file())) }

/// Whether a folder lies in our own drive C:, where nobody would look for
/// their files. The user's folders are elsewhere, where they exist.
fn hidden(p: &Path) -> bool { file::to_native("C:\\").is_some_and(|c| p.starts_with(c)) }

fn command(d: &Setup, kde: bool) -> Command {
    let folder = d.folder.as_deref().and_then(file::to_native).filter(|p| p.is_dir() && !hidden(p)).or_else(|| std::env::var_os("HOME").map(PathBuf::from)).unwrap_or_else(|| "/".into());
    let folders = d.options & PICK_FOLDERS != 0;
    let many = d.options & MULTIPLE != 0 && !d.save;
    // The chosen type goes first: it is the one shown.
    let mut types = d.types.clone();
    let i = (d.index as usize).wrapping_sub(1);
    if i < types.len() { let t = types.remove(i); types.insert(0, t) }
    let mut c;
    if kde {
        c = Command::new("kdialog");
        if !d.title.is_empty() { c.arg("--title").arg(&d.title); }
        if many { c.args(["--multiple", "--separate-output"]); }
        c.arg(if folders { "--getexistingdirectory" } else if d.save { "--getsavefilename" } else { "--getopenfilename" });
        c.arg(start(&folder, d));
        if !folders && !types.is_empty() { c.arg(types.iter().map(|t| format!("{}|{}", patterns(&t.1), t.0.replace('/', "\\/"))).collect::<Vec<_>>().join("\n")); }
    } else {
        c = Command::new("zenity");
        c.arg("--file-selection");
        if d.save { c.arg("--save"); if d.options & OVERWRITE_PROMPT != 0 { c.arg("--confirm-overwrite"); } }
        if folders { c.arg("--directory"); }
        if many { c.args(["--multiple", "--separator=\n"]); }
        if !d.title.is_empty() { c.arg(format!("--title={}", d.title)); }
        let mut f = std::ffi::OsString::from("--filename=");
        f.push(start(&folder, d));
        c.arg(f);
        if !folders { for t in &types { c.arg(format!("--file-filter={} | {}", t.0.replace('|', " "), patterns(&t.1))); } }
    }
    c
}

/// The folder to start in, with the proposed name.
fn start(folder: &Path, d: &Setup) -> PathBuf {
    let n = d.name.rsplit(['\\', '/']).next().unwrap_or("");
    // A trailing slash makes it a folder to look into.
    folder.join(n)
}

/// Shows the picker, while the program goes on handling its messages.
unsafe fn run(d: &Setup, owner: usize) -> std::io::Result<Vec<PathBuf>> {
    let (kdialog, zenity) = (found("kdialog"), found("zenity"));
    if !kdialog && !zenity { return Err(std::io::Error::other("neither zenity nor kdialog is there")) }
    let kde = kdialog && (!zenity || std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|v| v.to_uppercase().contains("KDE")));
    let mut c = command(d, kde);
    // Both put themselves in front of this window.
    if let Some(x) = user::native_window(owner) { c.env("WINDOWID", x.to_string()); if kde { c.arg("--attach").arg(x.to_string()); } }
    trace!("dialog", "{} for {}", if kde { "kdialog" } else { "zenity" }, if d.save { "saving" } else { "opening" });
    let child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let done = Object::new(State::Event { set: false, manual: true });
    let (signal, answer) = (done.clone(), Arc::new(Mutex::new(None)));
    let into = answer.clone();
    std::thread::spawn(move || {
        *into.lock().unwrap() = child.wait_with_output().ok();
        signal.update(|s| { if let State::Event { set, .. } = s { *set = true } ((), true) });
    });
    let mut quit = None;
    loop {
        // Anything but the first object means that messages wait.
        if msg::wait(std::slice::from_ref(&done), false, u32::MAX, false, true) == 0 { break }
        while let Some(m) = msg::peek(msg::Filter { hwnd: 0, min: 0, max: 0 }, true) {
            if m.msg == 0x12 { quit = Some(m.w); continue }
            msg::translate(&m);
            user::dispatch(&m);
        }
    }
    // WM_QUIT is for the loop of the program.
    if let Some(q) = quit { user::PostQuitMessage(q as i32) }
    let out = answer.lock().unwrap().take();
    use std::os::unix::ffi::OsStrExt;
    Ok(out.filter(|o| o.status.success()).map(|o| o.stdout.split(|b| *b == b'\n').filter(|l| l.starts_with(b"/")).map(|l| PathBuf::from(std::ffi::OsStr::from_bytes(l))).collect()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places() -> Setup {
        let t = |a: &str, b: &str| (a.to_string(), b.to_string());
        Setup { save: true, options: 0x802, index: 1, types: vec![t("Roblox Place Files", "*.rbxl"), t("Roblox XML Place Files", "*.rbxlx")], ..Setup::default() }
    }

    #[test]
    fn the_name_decides_the_type() {
        let d = places();
        assert_eq!(chosen_type(&d.types, 1, "C:\\a.RBXLX"), 2);
        assert_eq!(chosen_type(&d.types, 2, "C:\\a.rbxl"), 1);
        assert_eq!(chosen_type(&d.types, 2, "C:\\a.txt"), 2);
        assert!(matches("*.png;*.*", "x"));
        assert_eq!(patterns("*.a; *.b;*.*"), "*.a *.b *");
    }

    #[test]
    fn a_missing_extension_is_added_but_never_overwrites_unasked() {
        let dir = std::env::temp_dir().join(format!("intoxicated-dialog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("old.rbxl"), "").unwrap();
        let d = places();
        assert_eq!(finish(&d, vec![dir.join("new")]), (vec![dir.join("new.rbxl")], true));
        assert_eq!(finish(&d, vec![dir.join("v1.2")]), (vec![dir.join("v1.2.rbxl")], true));
        assert_eq!(finish(&d, vec![dir.join("b.rbxlx")]), (vec![dir.join("b.rbxlx")], true));
        assert_eq!(finish(&d, vec![dir.join("old")]), (vec![dir.join("old.rbxl")], false));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
