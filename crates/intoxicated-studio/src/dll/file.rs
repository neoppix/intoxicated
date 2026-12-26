//! Files, directories, mappings and I/O completion ports.
//!
//! Windows paths are translated through a small table of mounts, so Studio
//! sees `C:\Users\...` while the files live in ordinary FreeBSD directories.
//! `Z:` is the whole file system, which is how file dialogs reach everything.

use super::system::filetime;
use super::{errno, fail, give_narrow, give_wide, narrow, to_wide, wide};
use crate::object::{self, Body, Object, State};
use crate::{api, futex, teb, trace};
use std::collections::VecDeque;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

struct Mount {
    /// Lower case, without a trailing separator.
    windows: String,
    shown: String,
    native: PathBuf,
}

static MOUNTS: RwLock<Vec<Mount>> = RwLock::new(Vec::new());
static CWD: RwLock<String> = RwLock::new(String::new());

pub fn mount(windows: &str, native: &Path) {
    let mut m = MOUNTS.write().unwrap();
    let native = native.canonicalize().unwrap_or_else(|_| native.to_path_buf());
    m.push(Mount { windows: windows.to_lowercase(), shown: windows.into(), native });
    // Longest first, so the most specific mount wins.
    m.sort_by_key(|m| std::cmp::Reverse(m.windows.len()));
}

pub fn set_cwd(p: &str) {
    *CWD.write().unwrap() = p.trim_end_matches('\\').to_string();
}

/// Absolute, normalised Windows path: `/` becomes `\`, `.` and `..` go.
pub fn full(p: &str) -> String {
    let p = p.replace('/', "\\");
    let p = p.strip_prefix("\\\\?\\").or_else(|| p.strip_prefix("\\??\\")).unwrap_or(&p).to_string();
    if let Some(dev) = p.strip_prefix("\\\\.\\") {
        return format!("\\\\.\\{dev}");
    }
    let cwd = CWD.read().unwrap().clone();
    let has_drive = p.as_bytes().get(1) == Some(&b':');
    let joined = if has_drive && p.as_bytes().get(2) == Some(&b'\\') {
        p
    } else if has_drive {
        // "C:name" is relative to the drive's directory; only one is kept.
        if cwd[..2].eq_ignore_ascii_case(&p[..2]) { format!("{cwd}\\{}", &p[2..]) } else { format!("{}\\{}", &p[..2], &p[2..]) }
    } else if p.starts_with("\\\\") {
        return p;
    } else if p.starts_with('\\') {
        format!("{}{p}", cwd.get(..2).unwrap_or("C:"))
    } else {
        format!("{cwd}\\{p}")
    };
    let slash = joined.ends_with('\\');
    let mut parts: Vec<&str> = Vec::new();
    for c in joined[2..].split('\\') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c.trim_end_matches([' ', '.'])),
        }
    }
    let mut out = format!("{}\\{}", &joined[..2], parts.join("\\"));
    if slash && !parts.is_empty() {
        out.push('\\');
    }
    out
}

/// Follows `rest` below `dir`, matching names without regard to case where
/// the exact name does not exist.
fn descend(dir: &Path, rest: &str) -> PathBuf {
    let mut p = dir.to_path_buf();
    for c in rest.split('\\').filter(|c| !c.is_empty()) {
        let exact = p.join(c);
        if exact.symlink_metadata().is_ok() {
            p = exact;
            continue;
        }
        let low = c.to_lowercase();
        let found = std::fs::read_dir(&p)
            .ok()
            .and_then(|d| d.flatten().find(|e| e.file_name().to_string_lossy().to_lowercase() == low))
            .map(|e| e.path());
        p = found.unwrap_or(exact);
    }
    p
}

pub fn to_native(p: &str) -> Option<PathBuf> {
    // An empty path is nothing on Windows, not the current directory.
    if p.is_empty() { return None }
    let f = full(p);
    let low = f.to_lowercase();
    for m in MOUNTS.read().unwrap().iter() {
        if low.len() == f.len() && low.starts_with(&m.windows) {
            let rest = &f[m.windows.len()..];
            if rest.is_empty() || rest.starts_with('\\') {
                let n = descend(&m.native, rest);
                trace!("files", "{p} -> {}", n.display());
                return Some(n);
            }
        }
    }
    trace!("files", "{p}: no such place");
    None
}

pub fn to_windows(p: &Path) -> String {
    let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let m = MOUNTS.read().unwrap();
    let best = m.iter().filter(|m| p.starts_with(&m.native)).max_by_key(|m| m.native.as_os_str().len());
    match best {
        Some(m) => {
            let rest = p.strip_prefix(&m.native).unwrap().to_string_lossy().replace('/', "\\");
            if rest.is_empty() { m.shown.clone() + if m.shown.len() == 2 { "\\" } else { "" } } else { format!("{}\\{rest}", m.shown) }
        }
        None => p.to_string_lossy().replace('/', "\\"),
    }
}

pub struct File {
    fd: OwnedFd,
    pub path: PathBuf,
    append: bool,
    delete_on_close: bool,
    link: Link,
}

/// The connection of a file or socket to a completion port.
#[derive(Default)]
pub struct Link {
    /// The port, with the caller's key.
    port: Mutex<Option<(Arc<Object>, usize)>>,
    pub skip_port_on_success: std::sync::atomic::AtomicBool,
}

impl Link {
    /// Queues a completion unless the caller asked not to get one (low bit of
    /// the event handle).
    ///
    /// # Safety
    /// `ov` is a live OVERLAPPED.
    pub unsafe fn deliver(&self, ov: *const Overlapped, bytes: u32, status: u32) {
        self.deliver_as(ov, ov as usize, bytes, status);
    }
    /// The same with the fields read from a copy, for when the original may
    /// be gone already.
    ///
    /// # Safety
    /// `ov` is readable; `address` is only passed on.
    pub unsafe fn deliver_as(&self, ov: *const Overlapped, address: usize, bytes: u32, status: u32) {
        if (*ov).event & 1 == 0 {
            if let Some((p, key)) = &*self.port.lock().unwrap() {
                post(p, Packet { bytes, key: *key, overlapped: address, status });
            }
        }
    }
}

/// The inode behind a handle, and what its locks are filed under.
fn lock_id(h: usize) -> Option<((u64, u64), usize)> {
    let o = object::get(h)?;
    let f = file(&o)?;
    // SAFETY: a zeroed stat is valid and the descriptor is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(f.fd.as_raw_fd(), &mut st) } != 0 { return None }
    Some(((st.st_dev as u64, st.st_ino as u64), f as *const File as usize))
}

impl Drop for File {
    fn drop(&mut self) {
        super::locks::release(self as *const File as usize);
        if self.delete_on_close {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub struct Mapping {
    fd: Option<OwnedFd>,
    size: u64,
    protection: u32,
}

pub struct Find {
    items: std::vec::IntoIter<(String, std::fs::Metadata)>,
}

#[derive(Clone, Copy)]
struct Packet {
    bytes: u32,
    key: usize,
    overlapped: usize,
    status: u32,
}

pub struct Port {
    queue: Mutex<VecDeque<Packet>>,
    word: std::sync::atomic::AtomicU32,
}

fn file(o: &Object) -> Option<&File> {
    if let Body::File(f) = &o.body { Some(f) } else { None }
}

/// Queues a completion on the port of `o`, if it has one.
///
/// # Safety
/// As `Link::deliver_as`.
pub unsafe fn deliver(o: &Object, ov: *const Overlapped, address: usize, bytes: u32, status: u32) {
    if let Some(l) = link(o) {
        l.deliver_as(ov, address, bytes, status);
    }
}

pub fn descriptor(o: &Object) -> Option<i32> {
    file(o).map(|f| f.fd.as_raw_fd())
}

fn link(o: &Object) -> Option<&Link> {
    match &o.body {
        Body::File(f) => Some(&f.link),
        Body::Socket(s) => Some(&s.link),
        Body::Afd(d) => Some(&d.link),
        _ => None,
    }
}

/// The three standard handles sit in the slots reserved for them.
pub fn install_std() {
    for (i, h) in STD.iter().enumerate() {
        // SAFETY: dup of our own standard descriptors.
        let fd = unsafe { libc::fcntl(i as i32, libc::F_DUPFD_CLOEXEC, 3) };
        if fd >= 0 {
            // SAFETY: `fd` was just created.
            let f = File::new(unsafe { OwnedFd::from_raw_fd(fd) }, PathBuf::new());
            object::insert_at(*h, Object::with(State::Ready, Body::File(f), ""));
        }
    }
}
const STD: [usize; 3] = [4, 8, 12];

impl File {
    fn new(fd: OwnedFd, path: PathBuf) -> File {
        File { fd, path, append: false, delete_on_close: false, link: Link::default() }
    }
}

/// A handle for a descriptor that is not a named file.
///
/// # Safety
/// `fd` is open and nobody else closes it.
pub unsafe fn from_fd(fd: i32) -> usize {
    object::insert(Object::with(State::Event { manual: true, set: false }, Body::File(File::new(OwnedFd::from_raw_fd(fd), PathBuf::new())), ""))
}

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap_or_default()
}

unsafe fn create(name: &str, access: u32, disposition: u32, flags: u32) -> usize {
    let bad = usize::MAX;
    if super::net::pipe::is_pipe(name) {
        return super::net::pipe::open(name);
    }
    let up = name.to_uppercase();
    let path = if matches!(up.as_str(), "NUL" | "\\\\.\\NUL") {
        PathBuf::from("/dev/null")
    } else if matches!(up.as_str(), "CONOUT$" | "CONIN$" | "CON") {
        PathBuf::from("/dev/tty")
    } else {
        match to_native(name) {
            Some(p) => p,
            None => {
                fail(3);
                return bad;
            }
        }
    };
    let write = access & (0x4000_0000 | 0x1000_0000 | 0x2 | 0x100) != 0;
    let append = !write && access & 4 != 0;
    let read = access & (0x8000_0000 | 0x1000_0000 | 1) != 0;
    let mut fl = libc::O_CLOEXEC
        | match (read, write || append) {
            (_, false) => libc::O_RDONLY,
            (true, true) => libc::O_RDWR,
            (false, true) => libc::O_WRONLY,
        };
    if append {
        fl |= libc::O_APPEND;
    }
    let existed = path.exists();
    fl |= match disposition {
        1 => libc::O_CREAT | libc::O_EXCL,
        2 => libc::O_CREAT | libc::O_TRUNC,
        4 => libc::O_CREAT,
        5 => libc::O_TRUNC,
        _ => 0,
    };
    let is_dir = path.is_dir();
    if is_dir && flags & 0x0200_0000 == 0 {
        fail(5);
        return bad;
    }
    let c = cpath(&path);
    let mut fd = libc::open(c.as_ptr(), if is_dir { libc::O_RDONLY | libc::O_CLOEXEC } else { fl }, 0o644);
    if fd < 0 && !write && !append && std::io::Error::last_os_error().raw_os_error() == Some(libc::EACCES) && access & 0x8000_0000 == 0 {
        // Opened only to look at attributes.
        fd = libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
    }
    if fd < 0 {
        let e = errno();
        fail(match e {
            183 => 80,
            2 if !path.parent().is_some_and(|p| p.is_dir()) => 3,
            e => e,
        });
        return bad;
    }
    let mut f = File::new(OwnedFd::from_raw_fd(fd), path);
    f.append = append;
    f.delete_on_close = flags & 0x0400_0000 != 0;
    let h = object::insert(Object::with(State::Event { manual: true, set: false }, Body::File(f), ""));
    teb::set_last_error(if existed && matches!(disposition, 2 | 4) { 183 } else { 0 });
    h
}

#[repr(C)]
pub struct Overlapped {
    pub internal: usize,
    pub high: usize,
    pub offset: u64,
    pub event: usize,
}

/// Reports the outcome of an operation the way the handle asks for it.
unsafe fn complete(o: &Arc<Object>, f: &File, ov: *mut Overlapped, r: Result<usize, u32>, out: *mut u32) -> i32 {
    let n = *r.as_ref().unwrap_or(&0);
    if !out.is_null() {
        *out = n as u32;
    }
    if !ov.is_null() {
        let status = match r {
            Ok(_) => 0usize,
            Err(38) => 0xc000_0011,
            Err(109) => 0xc000_014b,
            Err(_) => 0xc000_0185,
        };
        (*ov).high = n;
        std::sync::atomic::AtomicUsize::from_ptr(std::ptr::addr_of_mut!((*ov).internal)).store(status, std::sync::atomic::Ordering::Release);
        let ev = (*ov).event & !1;
        if ev != 0 {
            super::sync::SetEvent(ev);
        } else {
            signal(o);
        }
        if r.is_ok() && !f.link.skip_port_on_success.load(std::sync::atomic::Ordering::Relaxed) {
            f.link.deliver(ov, n as u32, status as u32);
        }
    }
    match r {
        Ok(_) => 1,
        Err(e) => fail(e),
    }
}

fn signal(o: &Object) {
    o.update(|s| {
        if let State::Event { set, .. } = s {
            *set = true;
        }
        ((), true)
    });
}

fn post(port: &Object, p: Packet) {
    if let Body::Port(q) = &port.body {
        q.queue.lock().unwrap().push_back(p);
        q.word.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        futex::wake(&q.word, 1);
    }
}

fn dequeue(port: &Object, max: usize, ms: u32) -> Vec<Packet> {
    let Body::Port(q) = &port.body else { return Vec::new() };
    let until = futex::deadline(ms);
    loop {
        let w = q.word.load(std::sync::atomic::Ordering::SeqCst);
        {
            let mut l = q.queue.lock().unwrap();
            if !l.is_empty() {
                let n = l.len().min(max);
                return l.drain(..n).collect();
            }
        }
        if ms == 0 || !futex::wait(&q.word, w, until) {
            return Vec::new();
        }
    }
}

unsafe fn transfer(h: usize, buf: usize, n: u32, out: *mut u32, ov: *mut Overlapped, write: bool) -> i32 {
    let Some(o) = object::get(h) else { return fail(6) };
    if matches!(o.body, Body::Socket(_)) {
        return super::net::transfer(h, buf, n, out, ov, write);
    }
    let Some(f) = file(&o) else { return fail(6) };
    let fd = f.fd.as_raw_fd();
    let (p, len) = (buf as *mut libc::c_void, n as usize);
    let r = loop {
        let r = match (ov.is_null() || f.append, write) {
            (true, true) => libc::write(fd, p, len),
            (true, false) => libc::read(fd, p, len),
            (false, true) => libc::pwrite(fd, p, len, (*ov).offset as i64),
            (false, false) => libc::pread(fd, p, len, (*ov).offset as i64),
        };
        if r >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break r;
        }
    };
    let r = match r {
        r if r < 0 => Err(errno()),
        // At the end of a file a synchronous read succeeds with 0 bytes, one
        // at an explicit offset fails.
        0 if !write && n > 0 && !ov.is_null() => Err(38),
        r => Ok(r as usize),
    };
    complete(&o, f, ov, r, out)
}

unsafe fn transfer_ex(h: usize, buf: usize, n: u32, ov: *mut Overlapped, routine: usize, write: bool) -> i32 {
    let Some(o) = object::get(h) else { return fail(6) };
    if matches!(o.body, Body::Socket(_)) { return super::net::transfer_ex(h, buf, n, ov as usize, routine, write) }
    // Files are done at once; only the report waits. A copy keeps the
    // caller's event out of it.
    let mut own = Overlapped { internal: 0, high: 0, offset: (*ov).offset, event: 1 };
    let mut got = 0;
    if transfer(h, buf, n, &mut got, &mut own, write) == 0 { return 0 }
    ((*ov).internal, (*ov).high) = (0, got as usize);
    if let Some(t) = object::get(object::CURRENT_THREAD) { super::thread::queue_apc(&t, routine, [0, got as usize, ov as usize]); }
    1
}

fn attributes(p: &Path, m: &std::fs::Metadata) -> u32 {
    let mut a = 0;
    if m.is_dir() {
        a |= 0x10;
    }
    // Read-only means nobody may write. The archive bit is what plain files have.
    if m.mode() & 0o222 == 0 {
        a |= 1;
    }
    if p.file_name().is_some_and(|n| n.as_bytes().starts_with(b".")) {
        a |= 2;
    }
    if a & 0x10 == 0 {
        a |= 0x20;
    }
    a
}

fn times(m: &std::fs::Metadata) -> [u64; 3] {
    let t = |s: i64, n: i64| filetime(s, n);
    use std::os::freebsd::fs::MetadataExt as _;
    [t(m.st_birthtime(), m.st_birthtime_nsec()), t(m.atime(), m.atime_nsec()), t(m.mtime(), m.mtime_nsec())]
}

fn split(v: u64) -> [u32; 2] {
    [v as u32, (v >> 32) as u32]
}

/// The common head of WIN32_FILE_ATTRIBUTE_DATA and WIN32_FIND_DATA.
fn head(p: &Path, m: &std::fs::Metadata) -> [u32; 9] {
    let [c, a, w] = times(m).map(split);
    let s = split(if m.is_dir() { 0 } else { m.len() });
    [attributes(p, m), c[0], c[1], a[0], a[1], w[0], w[1], s[1], s[0]]
}

unsafe fn attrs(name: &str) -> u32 {
    let Some(p) = to_native(name) else { fail(3); return u32::MAX };
    match std::fs::metadata(&p) {
        Ok(m) => attributes(&p, &m),
        Err(_) => {
            fail(if p.parent().is_some_and(|d| d.is_dir()) { 2 } else { 3 });
            u32::MAX
        }
    }
}

/// DOS wildcards: `*` any run, `?` one character, and `*.*` everything.
pub fn matches(pat: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some(('*', r)) => (0..=n.len()).any(|i| go(r, &n[i..])),
            Some(('?', r)) => n.split_first().map_or_else(|| go(r, n), |(_, m)| go(r, m)),
            Some((c, r)) => n.split_first().is_some_and(|(d, m)| c == d && go(r, m)),
        }
    }
    if pat == "*.*" || pat == "*" {
        return true;
    }
    let l = |s: &str| s.to_lowercase().chars().collect::<Vec<_>>();
    go(&l(pat), &l(name))
}

unsafe fn find_first(name: &str, out: *mut u8) -> usize {
    let f = full(name);
    let (dir, pat) = f.rsplit_once('\\').unwrap_or((&f, "*"));
    let Some(d) = to_native(&format!("{dir}\\")) else { fail(3); return usize::MAX };
    let mut items = Vec::new();
    if !pat.contains(['*', '?']) {
        let p = descend(&d, pat);
        if let Ok(m) = std::fs::metadata(&p) {
            items.push((p.file_name().unwrap_or_default().to_string_lossy().into_owned(), m));
        }
    } else {
        let Ok(rd) = std::fs::read_dir(&d) else { fail(3); return usize::MAX };
        for n in [".", ".."] {
            if let (true, Ok(m)) = (matches(pat, n), std::fs::metadata(d.join(n))) {
                items.push((n.into(), m));
            }
        }
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if matches(pat, &n) {
                // Dangling links are not shown.
                if let Ok(m) = std::fs::metadata(e.path()) {
                    items.push((n, m));
                }
            }
        }
        items[..].sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    }
    let mut f = Find { items: items.into_iter() };
    if !next(&mut f, out) {
        fail(2);
        return usize::MAX;
    }
    object::insert(Object::with(State::Ready, Body::Find(Mutex::new(f)), ""))
}

unsafe fn next(f: &mut Find, out: *mut u8) -> bool {
    let Some((n, m)) = f.items.next() else { return false };
    std::ptr::write_bytes(out, 0, 592);
    let mut h = head(Path::new(&n), &m);
    if n == "." || n == ".." {
        h[0] &= !2;
    }
    std::ptr::copy_nonoverlapping(h.as_ptr().cast(), out, 36);
    let w: Vec<u16> = n.encode_utf16().take(259).collect();
    std::ptr::copy_nonoverlapping(w.as_ptr().cast::<u8>(), out.add(44), w.len() * 2);
    true
}

fn io(r: std::io::Result<()>) -> i32 {
    match r {
        Ok(()) => 1,
        Err(e) => fail(super::from_errno(e.raw_os_error().unwrap_or(0))),
    }
}

fn rename(a: &str, b: &str, flags: u32) -> i32 {
    let (Some(a), Some(b)) = (to_native(a), to_native(b)) else { return fail(3) };
    if flags & 1 == 0 && b.symlink_metadata().is_ok() && a != b {
        return fail(183);
    }
    match std::fs::rename(&a, &b) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) && flags & 2 != 0 => {
            io(std::fs::copy(&a, &b).and_then(|_| std::fs::remove_file(&a)))
        }
        r => io(r),
    }
}

unsafe fn seek(h: usize, off: i64, how: u32, out: *mut i64) -> i32 {
    let Some(o) = object::get(h) else { return fail(6) };
    let Some(f) = file(&o) else { return fail(6) };
    let r = libc::lseek(f.fd.as_raw_fd(), off, match how { 0 => libc::SEEK_SET, 1 => libc::SEEK_CUR, 2 => libc::SEEK_END, _ => return fail(87) });
    if r < 0 {
        return fail(131);
    }
    if !out.is_null() {
        *out = r;
    }
    1
}

unsafe fn stat(h: usize) -> Option<(Arc<Object>, std::fs::Metadata)> {
    let o = object::get(h)?;
    let m = std::fs::File::from(file(&o)?.fd.try_clone().ok()?).metadata().ok()?;
    Some((o, m))
}

unsafe fn create_mapping(h: usize, protection: u32, size: u64, name: &str) -> usize {
    let mut size = size;
    if h == usize::MAX && !name.is_empty() {
        let r = object::named(name, || {
            let (f, size, old) = object::gated(|| crate::shared::memory(name, size))?;
            Some((Object::with(State::Ready, Body::Mapping(Mapping { fd: Some(f.into()), size, protection }), name), old))
        });
        let Some((o, old)) = r else { return fail(5) as usize };
        teb::set_last_error(if old { 183 } else { 0 });
        return object::insert(o);
    }
    let fd = if h == usize::MAX {
        let fd = libc::shm_open(libc::SHM_ANON, libc::O_RDWR | libc::O_CLOEXEC, 0o600);
        if fd < 0 || libc::ftruncate(fd, size as i64) != 0 {
            return fail(errno()) as usize;
        }
        OwnedFd::from_raw_fd(fd)
    } else {
        let Some((o, m)) = stat(h) else { return fail(6) as usize };
        let fd = &file(&o).unwrap().fd;
        if size == 0 {
            size = m.len();
        } else if size > m.len() && libc::ftruncate(fd.as_raw_fd(), size as i64) != 0 {
            return fail(errno()) as usize;
        }
        if size == 0 {
            return fail(1006) as usize;
        }
        match fd.try_clone() { Ok(f) => f, Err(_) => return fail(4) as usize }
    };
    let make = || (Object::with(State::Ready, Body::Mapping(Mapping { fd: Some(fd), size, protection }), name), false);
    let (o, old) = if name.is_empty() { make() } else { object::named(name, || Some(make())).unwrap() };
    teb::set_last_error(if old { 183 } else { 0 });
    object::insert(o)
}

unsafe fn map_view(h: usize, access: u32, offset: u64, len: usize, at: usize) -> usize {
    let Some(o) = object::get(h) else { return fail(6) as usize };
    let Body::Mapping(m) = &o.body else { return fail(6) as usize };
    let len = if len == 0 { m.size.saturating_sub(offset) as usize } else { len };
    if offset + len as u64 > ((m.size + 4095) & !4095) || len == 0 {
        return fail(5) as usize;
    }
    let copy = access & 0x1f == 1 || m.protection & 0xff == 8;
    let write = access & 2 != 0;
    let mut prot = libc::PROT_READ;
    if write || copy {
        prot |= libc::PROT_WRITE;
    }
    if access & 0x20 != 0 {
        prot |= libc::PROT_EXEC;
    }
    let mut fl = if copy { libc::MAP_PRIVATE } else { libc::MAP_SHARED } | 16 << 24;
    if at != 0 {
        fl = fl & 0xffffff | libc::MAP_FIXED | libc::MAP_EXCL;
    }
    let p = libc::mmap(at as *mut _, len, prot, fl, m.fd.as_ref().map_or(-1, |f| f.as_raw_fd()), offset as i64);
    if p == libc::MAP_FAILED {
        return fail(errno()) as usize;
    }
    super::memory::register_view(p as usize, len, if write { 4 } else { 2 });
    p as usize
}

unsafe fn temp_name(dir: &str, prefix: &str, unique: u32) -> Option<(String, u32)> {
    let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.subsec_nanos();
    for i in 0..0xffff {
        let u = if unique != 0 { unique } else { (seed.wrapping_add(i) & 0xffff).max(1) };
        let p: String = prefix.chars().take(3).collect();
        let n = format!("{}\\{p}{u:x}.tmp", dir.trim_end_matches('\\'));
        if unique != 0 {
            return Some((n, u));
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(to_native(&n)?) {
            Ok(_) => return Some((n, u)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

pub const TEMP: &str = "C:\\Temp\\";

unsafe fn information(h: usize, class: u32, out: *mut u8, n: u32) -> i32 {
    let Some((o, m)) = stat(h) else { return fail(6) };
    let f = file(&o).unwrap();
    let t = times(&m);
    let mut w: Vec<u8> = Vec::new();
    match class {
        0 => {
            for v in [t[0], t[1], t[2], t[2]] { w.extend(v.to_le_bytes()) }
            w.extend((attributes(&f.path, &m) as u64).to_le_bytes());
        }
        1 => {
            w.extend(((m.blocks() * 512) as i64).to_le_bytes());
            w.extend((m.len() as i64).to_le_bytes());
            w.extend((m.nlink() as u32).to_le_bytes());
            w.extend([0, m.is_dir() as u8, 0, 0]);
        }
        9 => { w.extend(attributes(&f.path, &m).to_le_bytes()); w.extend([0; 4]) }
        18 => { w.extend(m.dev().to_le_bytes()); w.extend(m.ino().to_le_bytes()); w.extend([0; 8]) }
        2 => {
            let s = to_windows(&f.path);
            // Standard handles have no name.
            let v: Vec<u8> = s.get(2..).unwrap_or("").encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
            w.extend((v.len() as u32).to_le_bytes());
            w.extend(v);
        }
        c => { crate::warn_once!("GetFileInformationByHandleEx class {c} is not supported"); return fail(87) }
    }
    if w.len() > n as usize { return fail(if class == 2 { 234 } else { 24 }) }
    std::ptr::copy_nonoverlapping(w.as_ptr(), out, w.len());
    1
}

unsafe fn set_information(h: usize, class: u32, p: *const u8, n: u32) -> i32 {
    let Some(o) = object::get(h) else { return fail(6) };
    let Some(f) = file(&o) else { return fail(6) };
    match class {
        3 if n >= 24 => {
            let len = (p.add(16) as *const u32).read_unaligned() as usize / 2;
            let name = String::from_utf16_lossy(&(0..len).map(|i| (p.add(20 + 2 * i) as *const u16).read_unaligned()).collect::<Vec<_>>());
            rename(&to_windows(&f.path), &name, if *p != 0 { 1 } else { 0 })
        }
        4 | 21 => if *p != 0 { io(std::fs::remove_file(&f.path)) } else { 1 },
        5 | 6 => {
            let v = (p as *const i64).read_unaligned();
            if class == 5 { return 1 }
            if libc::ftruncate(f.fd.as_raw_fd(), v) == 0 { 1 } else { fail(errno()) }
        }
        0 => { let t = std::slice::from_raw_parts(p as *const u64, 3); set_times(f, t[1], t[2]) }
        c => { crate::warn_once!("SetFileInformationByHandle class {c} is not supported"); fail(87) }
    }
}

unsafe fn set_times(f: &File, access: u64, write: u64) -> i32 {
    let t = |v: u64| {
        if v == 0 || v == u64::MAX { return libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT } }
        let u = v as i64 - 116_444_736_000_000_000;
        libc::timespec { tv_sec: u.div_euclid(10_000_000), tv_nsec: u.rem_euclid(10_000_000) * 100 }
    };
    if libc::futimens(f.fd.as_raw_fd(), [t(access), t(write)].as_ptr()) == 0 { 1 } else { fail(errno()) }
}

unsafe fn disk(name: &str, avail: *mut u64, total: *mut u64, free: *mut u64) -> i32 {
    let Some(p) = to_native(if name.is_empty() { "." } else { name }) else { return fail(3) };
    let mut s: libc::statfs = std::mem::zeroed();
    if libc::statfs(cpath(&p).as_ptr(), &mut s) != 0 { return fail(errno()) }
    for (o, v) in [(avail, s.f_bavail.max(0) as u64), (total, s.f_blocks), (free, s.f_bfree)] {
        if !o.is_null() { *o = v * s.f_bsize }
    }
    1
}

unsafe fn full_path_w(n: *const u16, cap: u32, out: *mut u16, part: *mut *mut u16) -> u32 {
    let f = full(&wide(n));
    let r = give_wide(&f, out, cap);
    if r < cap && !part.is_null() {
        let v = to_wide(&f);
        *part = match v.iter().rposition(|c| *c == b'\\' as u16) { Some(i) if i + 2 < v.len() => out.add(i + 1), _ => std::ptr::null_mut() };
    }
    r
}

api! { exports "kernel32.dll";
    [full] fn CloseHandle(h: usize) -> i32 { if object::close(h) { 1 } else { fail(6) } }
    [partial "only within this process"] fn DuplicateHandle(sp: usize, h: usize, dp: usize, out: *mut usize, _access: u32, _inherit: i32, opt: u32) -> i32 {
        if sp != object::CURRENT_PROCESS || dp != object::CURRENT_PROCESS { return fail(5) }
        if h == object::CURRENT_PROCESS { *out = h; return 1 }
        let Some(o) = object::get(h) else { return fail(6) };
        if !out.is_null() { *out = object::insert(o) }
        if opt & 1 != 0 { object::close(h); }
        1
    }
    [optional "handles are never inherited"] fn SetHandleInformation(_h: usize, _m: u32, _f: u32) -> i32 { 1 }
    [full] fn GetStdHandle(n: u32) -> usize {
        let h = match n as i32 { -10 => 4, -11 => 8, -12 => 12, _ => { fail(6); return usize::MAX } };
        if object::get(h).is_some() { h } else { 0 }
    }
    [full] fn SetStdHandle(n: u32, h: usize) -> i32 {
        let at = match n as i32 { -10 => 4, -11 => 8, -12 => 12, _ => return fail(6) };
        if let Some(o) = object::get(h) { object::insert_at(at, o) }
        1
    }
    [full] fn GetFileType(h: usize) -> u32 {
        let Some(o) = object::get(h) else { return fail(6) as u32 };
        if matches!(o.body, Body::Socket(_)) { teb::set_last_error(0); return 3 }
        let Some(f) = file(&o) else { return fail(6) as u32 };
        let mut s: libc::stat = std::mem::zeroed();
        libc::fstat(f.fd.as_raw_fd(), &mut s);
        teb::set_last_error(0);
        match s.st_mode & libc::S_IFMT { libc::S_IFCHR => 2, libc::S_IFIFO | libc::S_IFSOCK => 3, _ => 1 }
    }
    [partial "share modes are not enforced"] fn CreateFileW(n: *const u16, a: u32, _share: u32, _sa: usize, d: u32, fl: u32, _t: usize) -> usize { create(&wide(n), a, d, fl) }
    [partial "share modes are not enforced"] fn CreateFileA(n: *const i8, a: u32, _share: u32, _sa: usize, d: u32, fl: u32, _t: usize) -> usize { create(&narrow(n), a, d, fl) }
    [partial "share modes are not enforced"] fn CreateFile2(n: *const u16, a: u32, _share: u32, d: u32, x: *const u32) -> usize {
        create(&wide(n), a, d, if x.is_null() { 0 } else { *x.add(1) | *x.add(2) })
    }
    [full] fn ReadFile(h: usize, p: usize, n: u32, out: *mut u32, ov: *mut Overlapped) -> i32 { transfer(h, p, n, out, ov, false) }
    [full] fn ReadFileEx(h: usize, p: usize, n: u32, ov: *mut Overlapped, routine: usize) -> i32 { transfer_ex(h, p, n, ov, routine, false) }
    [full] fn WriteFileEx(h: usize, p: usize, n: u32, ov: *mut Overlapped, routine: usize) -> i32 { transfer_ex(h, p, n, ov, routine, true) }
    [full] fn WriteFile(h: usize, p: usize, n: u32, out: *mut u32, ov: *mut Overlapped) -> i32 { transfer(h, p, n, out, ov, true) }
    [full] fn FlushFileBuffers(h: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Some(f) = file(&o) else { return fail(6) };
        libc::fsync(f.fd.as_raw_fd());
        1
    }
    [full] fn GetFileSizeEx(h: usize, out: *mut u64) -> i32 { match stat(h) { Some((_, m)) => { *out = m.len(); 1 } None => fail(6) } }
    [full] fn GetFileSize(h: usize, high: *mut u32) -> u32 {
        match stat(h) { Some((_, m)) => { if !high.is_null() { *high = (m.len() >> 32) as u32 } teb::set_last_error(0); m.len() as u32 } None => { fail(6); u32::MAX } }
    }
    [full] fn SetFilePointerEx(h: usize, off: i64, out: *mut i64, how: u32) -> i32 { seek(h, off, how, out) }
    [full] fn SetFilePointer(h: usize, lo: i32, high: *mut i32, how: u32) -> u32 {
        let off = if high.is_null() { lo as i64 } else { (*high as i64) << 32 | lo as u32 as i64 };
        let mut r = 0;
        if seek(h, off, how, &mut r) == 0 { return u32::MAX }
        if !high.is_null() { *high = (r >> 32) as i32 }
        teb::set_last_error(0);
        r as u32
    }
    [full] fn SetEndOfFile(h: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Some(f) = file(&o) else { return fail(6) };
        let fd = f.fd.as_raw_fd();
        if libc::ftruncate(fd, libc::lseek(fd, 0, libc::SEEK_CUR)) == 0 { 1 } else { fail(errno()) }
    }
    [full] fn GetFileAttributesW(n: *const u16) -> u32 { attrs(&wide(n)) }
    [full] fn GetFileAttributesA(n: *const i8) -> u32 { attrs(&narrow(n)) }
    [full] fn GetFileAttributesExW(n: *const u16, _l: u32, out: *mut [u32; 9]) -> i32 {
        let Some(p) = to_native(&wide(n)) else { return fail(3) };
        match std::fs::metadata(&p) { Ok(m) => { *out = head(&p, &m); 1 } Err(_) => fail(if p.parent().is_some_and(|d| d.is_dir()) { 2 } else { 3 }) }
    }
    [partial "only the read-only attribute is kept"] fn SetFileAttributesW(n: *const u16, a: u32) -> i32 {
        let Some(p) = to_native(&wide(n)) else { return fail(3) };
        let Ok(m) = std::fs::metadata(&p) else { return fail(2) };
        use std::os::unix::fs::PermissionsExt;
        let mode = if a & 1 != 0 { m.mode() & !0o222 } else { m.mode() | 0o200 };
        io(std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode & 0o7777)))
    }
    [full] fn GetFileInformationByHandle(h: usize, out: *mut [u32; 13]) -> i32 {
        let Some((o, m)) = stat(h) else { return fail(6) };
        let a = head(&file(&o).unwrap().path, &m);
        let i = split(m.ino());
        *out = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], m.dev() as u32, a[7], a[8], m.nlink() as u32, i[1], i[0]];
        1
    }
    [partial "the classes Studio uses"] fn GetFileInformationByHandleEx(h: usize, class: u32, out: *mut u8, n: u32) -> i32 { information(h, class, out, n) }
    [partial "the classes Studio uses"] fn SetFileInformationByHandle(h: usize, class: u32, p: *const u8, n: u32) -> i32 { set_information(h, class, p, n) }
    [full] fn GetFileTime(h: usize, c: *mut u64, a: *mut u64, w: *mut u64) -> i32 {
        let Some((_, m)) = stat(h) else { return fail(6) };
        for (o, v) in [c, a, w].into_iter().zip(times(&m)) { if !o.is_null() { o.write_unaligned(v) } }
        1
    }
    [partial "the creation time cannot be changed"] fn SetFileTime(h: usize, _c: *const u64, a: *const u64, w: *const u64) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Some(f) = file(&o) else { return fail(6) };
        let v = |p: *const u64| if p.is_null() { 0 } else { p.read_unaligned() };
        set_times(f, v(a), v(w))
    }
    [full] fn GetFinalPathNameByHandleW(h: usize, out: *mut u16, cap: u32, _f: u32) -> u32 {
        let Some(o) = object::get(h) else { return fail(6) as u32 };
        let Some(f) = file(&o) else { return fail(6) as u32 };
        give_wide(&format!("\\\\?\\{}", to_windows(&f.path)), out, cap)
    }
    [full] fn DeleteFileW(n: *const u16) -> i32 { match to_native(&wide(n)) { Some(p) => io(std::fs::remove_file(p)), None => fail(3) } }
    [full] fn DeleteFileA(n: *const i8) -> i32 { match to_native(&narrow(n)) { Some(p) => io(std::fs::remove_file(p)), None => fail(3) } }
    [full] fn CreateDirectoryW(n: *const u16, _sa: usize) -> i32 { match to_native(&wide(n)) { Some(p) => io(std::fs::create_dir(p)), None => fail(3) } }
    [full] fn RemoveDirectoryW(n: *const u16) -> i32 { match to_native(&wide(n)) { Some(p) => io(std::fs::remove_dir(p)), None => fail(3) } }
    [full] fn MoveFileExW(a: *const u16, b: *const u16, f: u32) -> i32 { rename(&wide(a), &wide(b), f) }
    [full] fn MoveFileExA(a: *const i8, b: *const i8, f: u32) -> i32 { rename(&narrow(a), &narrow(b), f) }
    [full] fn MoveFileW(a: *const u16, b: *const u16) -> i32 { rename(&wide(a), &wide(b), 2) }
    [full] fn ReplaceFileW(to: *const u16, from: *const u16, backup: *const u16, _f: u32, _x: usize, _r: usize) -> i32 {
        if !backup.is_null() && rename(&wide(to), &wide(backup), 1) == 0 { return 0 }
        rename(&wide(from), &wide(to), 1)
    }
    [full] fn CopyFileW(a: *const u16, b: *const u16, keep: i32) -> i32 {
        let (Some(a), Some(b)) = (to_native(&wide(a)), to_native(&wide(b))) else { return fail(3) };
        if keep != 0 && b.exists() { return fail(80) }
        io(std::fs::copy(a, b).map(|_| ()))
    }
    [full] fn FindFirstFileW(n: *const u16, out: *mut u8) -> usize { find_first(&wide(n), out) }
    [full] fn FindFirstFileExW(n: *const u16, _l: u32, out: *mut u8, _op: u32, _f: usize, _fl: u32) -> usize { find_first(&wide(n), out) }
    [full] fn FindNextFileW(h: usize, out: *mut u8) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Body::Find(f) = &o.body else { return fail(6) };
        let r = next(&mut f.lock().unwrap(), out);
        if r { 1 } else { fail(18) }
    }
    [full] fn FindClose(h: usize) -> i32 { if object::close(h) { 1 } else { fail(6) } }
    [full] fn GetFullPathNameW(n: *const u16, cap: u32, out: *mut u16, part: *mut *mut u16) -> u32 { full_path_w(n, cap, out, part) }
    [full] fn GetFullPathNameA(n: *const i8, cap: u32, out: *mut u8, part: *mut *mut u8) -> u32 {
        let f = full(&narrow(n));
        let r = give_narrow(&f, out, cap);
        if r < cap && !part.is_null() { *part = match f.rfind('\\') { Some(i) if i + 1 < f.len() => out.add(i + 1), _ => std::ptr::null_mut() } }
        r
    }
    [full] fn GetLongPathNameW(n: *const u16, out: *mut u16, cap: u32) -> u32 {
        let n = wide(n);
        if attrs(&n) == u32::MAX { return 0 }
        give_wide(&n, out, cap)
    }
    [full] fn GetCurrentDirectoryW(cap: u32, out: *mut u16) -> u32 { let c = CWD.read().unwrap().clone(); give_wide(&c, out, cap) }
    [full] fn SetCurrentDirectoryW(n: *const u16) -> i32 {
        let n = wide(n);
        if !to_native(&n).is_some_and(|p| p.is_dir()) { return fail(3) }
        let f = full(&n);
        set_cwd(&f);
        1
    }
    [full] fn GetTempPathW(cap: u32, out: *mut u16) -> u32 { give_wide(TEMP, out, cap) }
    [full] fn GetTempPathA(cap: u32, out: *mut u8) -> u32 { give_narrow(TEMP, out, cap) }
    [full] fn GetTempFileNameA(dir: *const i8, prefix: *const i8, unique: u32, out: *mut u8) -> u32 {
        match temp_name(&narrow(dir), &narrow(prefix), unique) { Some((n, u)) => { give_narrow(&n, out, 260); u } None => fail(5) as u32 }
    }
    [full] fn GetDiskFreeSpaceExW(n: *const u16, a: *mut u64, t: *mut u64, f: *mut u64) -> i32 { disk(&wide(n), a, t, f) }
    [full] fn GetDiskFreeSpaceExA(n: *const i8, a: *mut u64, t: *mut u64, f: *mut u64) -> i32 { disk(&narrow(n), a, t, f) }
    [full] fn GetDriveTypeW(n: *const u16) -> u32 {
        let r = wide(n).to_uppercase();
        if r.is_empty() || r.starts_with("C:") || r.starts_with("Z:") { 3 } else { 1 }
    }
    [partial "drives only"] fn QueryDosDeviceW(name: *const u16, out: *mut u16, n: u32) -> u32 {
        // A drive is a volume; the list ends with one more zero.
        let t = match if name.is_null() { String::new() } else { wide(name).to_uppercase() }.as_str() { "" => "C:\0Z:\0", "C:" => "\\Device\\HarddiskVolume1\0", "Z:" => "\\Device\\HarddiskVolume2\0", _ => return fail(2) as u32 };
        let r = give_wide(t, out, n);
        if r < n { r + 1 } else { fail(122) as u32 }
    }
    [full] fn GetLogicalDrives() -> u32 { 1 << 2 | 1 << 25 }
    [full] fn GetVolumePathNameW(n: *const u16, out: *mut u16, cap: u32) -> i32 {
        let f = full(&wide(n));
        if give_wide(&f[..3], out, cap) < cap { 1 } else { fail(206) }
    }
    [full] fn GetVolumeInformationW(_root: *const u16, name: *mut u16, nn: u32, serial: *mut u32, comp: *mut u32, flags: *mut u32, fs: *mut u16, fsn: u32) -> i32 {
        if !name.is_null() { give_wide("FreeBSD", name, nn); }
        if !serial.is_null() { *serial = 0x1070_c8ed }
        if !comp.is_null() { *comp = 255 }
        if !flags.is_null() { *flags = 0x6 }
        if !fs.is_null() { give_wide("NTFS", fs, fsn); }
        1
    }

    [full] fn CreateFileMappingW(h: usize, _sa: usize, p: u32, hi: u32, lo: u32, n: *const u16) -> usize { create_mapping(h, p, (hi as u64) << 32 | lo as u64, &wide(n)) }
    [full] fn CreateFileMappingA(h: usize, _sa: usize, p: u32, hi: u32, lo: u32, n: *const i8) -> usize { create_mapping(h, p, (hi as u64) << 32 | lo as u64, &narrow(n)) }
    [partial "views of named files only within this process"] fn OpenFileMappingW(_a: u32, _i: i32, n: *const u16) -> usize {
        let n = wide(n);
        object::named(&n, || {
            let (f, size, _) = object::gated(|| crate::shared::memory(&n, 0))?;
            Some((Object::with(State::Ready, Body::Mapping(Mapping { fd: Some(f.into()), size, protection: 4 }), &n), true))
        }).map_or_else(|| fail(2) as usize, |(o, _)| object::insert(o))
    }
    [full] fn MapViewOfFile(h: usize, a: u32, hi: u32, lo: u32, n: usize) -> usize { map_view(h, a, (hi as u64) << 32 | lo as u64, n, 0) }
    [full] fn MapViewOfFileEx(h: usize, a: u32, hi: u32, lo: u32, n: usize, at: usize) -> usize { map_view(h, a, (hi as u64) << 32 | lo as u64, n, at) }
    [full] fn UnmapViewOfFile(p: usize) -> i32 {
        match super::memory::unregister_view(p) { Some(n) => { libc::munmap(p as *mut _, n); 1 } None => fail(487) }
    }
    [full] fn FlushViewOfFile(p: usize, n: usize) -> i32 { if libc::msync((p & !4095) as *mut _, n, libc::MS_ASYNC) == 0 { 1 } else { fail(errno()) } }

    [full] fn CreateIoCompletionPort(h: usize, port: usize, key: usize, _threads: u32) -> usize {
        let (o, handle) = if port != 0 {
            match object::get(port) { Some(o) => (o, port), None => return fail(6) as usize }
        } else {
            let o = Object::with(State::Ready, Body::Port(Port { queue: Default::default(), word: 0.into() }), "");
            (o.clone(), object::insert(o))
        };
        if h != usize::MAX {
            let Some(t) = object::get(h) else { return fail(6) as usize };
            let Some(l) = link(&t) else { return fail(87) as usize };
            *l.port.lock().unwrap() = Some((o, key));
        }
        handle
    }
    [full] fn PostQueuedCompletionStatus(port: usize, bytes: u32, key: usize, ov: usize) -> i32 {
        let Some(o) = object::get(port) else { return fail(6) };
        post(&o, Packet { bytes, key, overlapped: ov, status: 0 });
        1
    }
    [full] fn GetQueuedCompletionStatus(port: usize, bytes: *mut u32, key: *mut usize, ov: *mut usize, ms: u32) -> i32 {
        let Some(o) = object::get(port) else { *ov = 0; return fail(6) };
        match dequeue(&o, 1, ms).pop() {
            Some(p) => { (*bytes, *key, *ov) = (p.bytes, p.key, p.overlapped); if p.status == 0 { 1 } else { fail(super::ntdll::status_to_error(p.status)) } }
            None => { *ov = 0; fail(258) }
        }
    }
    [partial "the wait is not alertable"] fn GetQueuedCompletionStatusEx(port: usize, out: *mut [usize; 4], n: u32, got: *mut u32, ms: u32, _alertable: i32) -> i32 {
        let Some(o) = object::get(port) else { return fail(6) };
        let v = dequeue(&o, n as usize, ms);
        *got = v.len() as u32;
        for (i, p) in v.iter().enumerate() { *out.add(i) = [p.key, p.overlapped, p.status as usize, p.bytes as usize] }
        if v.is_empty() { fail(258) } else { 1 }
    }
    [full] fn GetOverlappedResult(h: usize, ov: *const Overlapped, n: *mut u32, wait: i32) -> i32 {
        const PENDING: usize = 0x103;
        let st = || std::ptr::read_volatile(std::ptr::addr_of!((*ov).internal));
        while st() == PENDING {
            if wait == 0 { return fail(996) }
            let ev = (*ov).event & !1;
            super::sync::WaitForSingleObject(if ev != 0 { ev } else { h }, 50);
        }
        *n = (*ov).high as u32;
        match st() { 0 => 1, s => fail(super::ntdll::status_to_error(s as u32)) }
    }
    [full] fn SetFileCompletionNotificationModes(h: usize, m: u8) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        if let Some(f) = link(&o) { if m & 1 != 0 { f.skip_port_on_success.store(true, std::sync::atomic::Ordering::Relaxed) } }
        1
    }
    [partial "for sockets, cancels for all threads"] fn CancelIo(h: usize) -> i32 { super::watch::cancel(h); super::net::cancel(h, 0); 1 }
    [full] fn CancelIoEx(h: usize, ov: usize) -> i32 { if super::watch::cancel(h) || super::net::cancel(h, ov) { 1 } else { fail(1168) } }
    [partial "reads and writes do not check the locks of others"] fn LockFileEx(h: usize, flags: u32, _r: u32, lo: u32, hi: u32, ov: *const u8) -> i32 {
        let Some((id, owner)) = lock_id(h) else { return fail(6) };
        let (start, len) = (*(ov.add(16) as *const u64), lo as u64 | (hi as u64) << 32);
        let mut wait = 1;
        while !super::locks::lock(id, owner, start, len, flags & 2 != 0) {
            // LOCKFILE_FAIL_IMMEDIATELY
            if flags & 1 != 0 { return fail(33) }
            std::thread::sleep(std::time::Duration::from_millis(wait));
            wait = (wait * 2).min(20);
        }
        1
    }
    [full] fn UnlockFileEx(h: usize, _r: u32, lo: u32, hi: u32, ov: *const u8) -> i32 {
        let Some((id, owner)) = lock_id(h) else { return fail(6) };
        if super::locks::unlock(id, owner, *(ov.add(16) as *const u64), lo as u64 | (hi as u64) << 32) { 1 } else { fail(158) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards_follow_dos_rules() {
        assert!(matches("*.*", "noextension"));
        assert!(matches("*.RBXL", "place.rbxl"));
        assert!(!matches("*.rbxl", "place.rbxlx"));
        assert!(matches("a?c", "abc"));
        assert!(!matches("a?c", "abbc"));
    }

    #[test]
    fn an_empty_path_is_no_place() { assert!(to_native("").is_none()) }

    #[test]
    fn paths_are_normalised_and_translated() {
        // A drive of its own: other tests map C:.
        let d = std::env::temp_dir().join(format!("intox-paths-{}", std::process::id()));
        std::fs::create_dir_all(d.join("Sub Dir")).unwrap();
        mount("Q:", &d);
        set_cwd("Q:\\Sub Dir");
        assert_eq!(full("a/../b\\.\\c"), "Q:\\Sub Dir\\b\\c");
        assert_eq!(full("\\x"), "Q:\\x");
        assert_eq!(full("\\\\?\\Q:\\x"), "Q:\\x");
        assert_eq!(full("Q:\\..\\..\\x"), "Q:\\x");
        let n = to_native("q:\\SUB DIR\\new.txt").unwrap();
        assert_eq!(n, d.canonicalize().unwrap().join("Sub Dir/new.txt"));
        assert_eq!(to_windows(&d.join("Sub Dir")), "Q:\\Sub Dir");
        std::fs::remove_dir_all(d).unwrap();
    }
}
