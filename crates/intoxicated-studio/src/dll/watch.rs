//! Notifications about changes in a directory, through kqueue.
//!
//! kqueue says that something happened to a directory or file, not what. For
//! ReadDirectoryChangesW the difference is found by comparing listings.

use super::file::{self, Overlapped};
use super::{fail, thread, wide};
use crate::object::{self, Body, Object, State};
use crate::{api, teb, trace};
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

/// Entries watched per call. Beyond this, only directories noticed so far
/// report changes.
const MOST: usize = 2048;

type Listing = BTreeMap<PathBuf, (bool, u64, i64, i64)>;

/// One watched directory.
struct Watch { dir: PathBuf, tree: bool, fds: Vec<OwnedFd>, seen: Listing, changes: Vec<(u32, String)>, request: Option<Request> }

/// A pending ReadDirectoryChangesW.
struct Request { buf: usize, len: usize, ov: usize, routine: usize, thread: Option<Arc<Object>> }

/// By object: a change notification or an open directory.
static LIST: Mutex<Vec<(Weak<Object>, Watch)>> = Mutex::new(Vec::new());

fn list(dir: &Path, tree: bool) -> Listing {
    let mut out = Listing::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if out.len() >= MOST { return out }
            if m.is_dir() && tree { todo.push(e.path()) }
            out.insert(e.path().strip_prefix(dir).unwrap().to_path_buf(), (m.is_dir(), m.len(), m.mtime(), m.mtime_nsec()));
        }
    }
    out
}

fn queue() -> i32 {
    static Q: OnceLock<i32> = OnceLock::new();
    *Q.get_or_init(|| {
        // SAFETY: no preconditions; the thread owns the queue for good.
        let k = unsafe { libc::kqueue() };
        let _ = std::thread::Builder::new().name("watch".into()).spawn(move || serve(k));
        k
    })
}

/// Has no TEB.
fn serve(k: i32) {
    loop {
        // SAFETY: kevent fills at most 64 entries.
        let mut e: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        let mut n = unsafe { libc::kevent(k, std::ptr::null(), 0, e.as_mut_ptr(), 1, std::ptr::null()) };
        if n < 1 { continue }
        // Saving a file is several steps; look once they are over.
        std::thread::sleep(Duration::from_millis(20));
        let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        n += unsafe { libc::kevent(k, std::ptr::null(), 0, e.as_mut_ptr().add(1), 63, &now) }.max(0);
        let hit: Vec<usize> = e[..n as usize].iter().map(|e| e.ident).collect();
        let mut l = LIST.lock().unwrap();
        l.retain(|(w, _)| w.strong_count() > 0);
        for (o, w) in l.iter_mut() {
            if !w.fds.iter().any(|f| hit.contains(&(f.as_raw_fd() as usize))) { continue }
            let Some(o) = o.upgrade() else { continue };
            let new = list(&w.dir, w.tree);
            let name = |p: &Path| p.to_string_lossy().replace('/', "\\");
            for p in w.seen.keys().filter(|p| !new.contains_key(*p)) { w.changes.push((2, name(p))) }
            for (p, m) in &new { match w.seen.get(p) { None => w.changes.push((1, name(p))), Some(x) if x != m && !m.0 => w.changes.push((3, name(p))), _ => {} } }
            trace!("files", "{} changes in {}", w.changes.len(), w.dir.display());
            w.seen = new;
            arm(k, w);
            if matches!(&o.body, Body::File(_)) { deliver(&o, w) } else { w.changes.clear(); set(&o) }
        }
    }
}

fn set(o: &Object) { o.update(|s| { if let State::Event { set, .. } = s { *set = true } ((), true) }) }

fn arm(k: i32, w: &mut Watch) {
    let mut v = Vec::new();
    for p in std::iter::once(w.dir.clone()).chain(w.seen.keys().map(|p| w.dir.join(p))) {
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { continue };
        // SAFETY: O_PATH neither blocks on fifos nor needs read permission.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 { continue }
        let mut e: libc::kevent = unsafe { std::mem::zeroed() };
        e.ident = fd as usize;
        e.filter = libc::EVFILT_VNODE;
        e.flags = libc::EV_ADD | libc::EV_CLEAR;
        e.fflags = libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB | libc::NOTE_DELETE | libc::NOTE_RENAME;
        unsafe { libc::kevent(k, &e, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        v.push(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    w.fds = v;
}

fn watch(dir: PathBuf, tree: bool) -> Watch {
    let mut w = Watch { seen: list(&dir, tree), dir, tree, fds: vec![], changes: vec![], request: None };
    arm(queue(), &mut w);
    w
}

/// Answers the pending request if there is something to say.
fn deliver(o: &Arc<Object>, w: &mut Watch) {
    if w.changes.is_empty() { return }
    let Some(r) = w.request.take() else { return };
    // FILE_NOTIFY_INFORMATION: offset of the next, action, length, name.
    let mut out: Vec<u8> = Vec::new();
    let mut last = 0;
    for (a, n) in w.changes.drain(..) {
        let at = out.len().next_multiple_of(4);
        let n: Vec<u8> = n.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
        // Too much for the buffer: Windows says 0 bytes, meaning "look yourself".
        if at + 12 + n.len() > r.len { out.clear(); break }
        out.resize(at, 0);
        if at > 0 { out[last..last + 4].copy_from_slice(&((at - last) as u32).to_le_bytes()) }
        last = at;
        out.extend(0u32.to_le_bytes());
        out.extend(a.to_le_bytes());
        out.extend((n.len() as u32).to_le_bytes());
        out.extend(n);
    }
    w.changes.clear();
    // SAFETY: the buffer is the caller's until the request completes.
    unsafe { std::ptr::copy_nonoverlapping(out.as_ptr(), r.buf as *mut u8, out.len()) };
    finish(o, r, out.len(), 0);
}

fn finish(o: &Arc<Object>, r: Request, n: usize, status: u32) {
    // SAFETY: the OVERLAPPED is live until its status changes.
    unsafe {
        let ov = r.ov as *mut Overlapped;
        let event = (*ov).event;
        (*ov).high = n;
        let copy = Overlapped { internal: 0, high: n, offset: 0, event };
        AtomicUsize::from_ptr(std::ptr::addr_of_mut!((*ov).internal)).store(status as usize, Release);
        if r.routine != 0 {
            if let Some(t) = r.thread { thread::queue_apc(&t, r.routine, [if status == 0 { 0 } else { 995 }, n, r.ov]); }
            return;
        }
        file::deliver(o, &copy, r.ov, n as u32, status);
        match object::get(event & !1) { Some(e) => set(&e), None => set(o) }
    }
}

/// Ends the pending request on a directory.
pub fn cancel(h: usize) -> bool {
    let Some(o) = object::get(h) else { return false };
    let r = LIST.lock().unwrap().iter_mut().find(|(w, _)| w.as_ptr() == Arc::as_ptr(&o)).and_then(|(_, w)| w.request.take());
    match r { Some(r) => { finish(&o, r, 0, 0xc000_0120); true } None => false }
}

api! { exports "kernel32.dll";
    [full] fn FindFirstChangeNotificationW(p: *const u16, tree: i32, _f: u32) -> usize {
        let Some(dir) = file::to_native(&wide(p)).filter(|d| d.is_dir()) else { fail(2); return usize::MAX };
        let w = watch(dir, tree != 0);
        let o = Object::with(State::Event { manual: true, set: false }, Body::None, "");
        LIST.lock().unwrap().push((Arc::downgrade(&o), w));
        object::insert(o)
    }
    [full] fn FindNextChangeNotification(h: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        o.update(|s| { if let State::Event { set, .. } = s { *set = false } ((), false) });
        1
    }
    [full] fn FindCloseChangeNotification(h: usize) -> i32 { if object::close(h) { 1 } else { fail(6) } }
    [partial "overlapped only; a rename is reported as removed and added"] fn ReadDirectoryChangesW(h: usize, buf: usize, n: u32, tree: i32, _filter: u32, _got: *mut u32, ov: usize, routine: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Body::File(f) = &o.body else { return fail(6) };
        if !f.path.is_dir() { return fail(87) }
        if ov == 0 { crate::warn_once!("ReadDirectoryChangesW without OVERLAPPED is not supported"); return fail(50) }
        let known = LIST.lock().unwrap().iter().any(|(w, _)| w.as_ptr() == Arc::as_ptr(&o));
        // The first call says what is watched from then on.
        let fresh = if known { None } else { Some(watch(f.path.clone(), tree != 0)) };
        let mut l = LIST.lock().unwrap();
        if let Some(w) = fresh { l.push((Arc::downgrade(&o), w)) }
        let w = &mut l.iter_mut().find(|(w, _)| w.as_ptr() == Arc::as_ptr(&o)).unwrap().1;
        let v = ov as *mut Overlapped;
        (*v).internal = 0x103;
        if routine == 0 && (*v).event & !1 != 0 { super::sync::ResetEvent((*v).event & !1); }
        w.request = Some(Request { buf, len: n as usize, ov, routine, thread: teb::host().object.get().cloned() });
        deliver(&o, w);
        teb::set_last_error(0);
        1
    }
}
