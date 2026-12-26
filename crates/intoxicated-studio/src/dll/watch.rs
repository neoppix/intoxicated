//! Notifications about changes in a directory, through kqueue.

use super::{fail, file, wide};
use crate::object::{self, Body, Object, State};
use crate::{api, trace};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};

struct Watch { dir: PathBuf, fds: Mutex<Vec<OwnedFd>> }

/// Files watched per directory. Beyond this, only names are noticed.
const MOST: usize = 256;

static LIST: Mutex<Vec<Weak<Object>>> = Mutex::new(Vec::new());

fn queue() -> i32 {
    static Q: OnceLock<i32> = OnceLock::new();
    *Q.get_or_init(|| {
        // SAFETY: no preconditions; the thread owns the queue for good.
        let k = unsafe { libc::kqueue() };
        let _ = std::thread::Builder::new().name("watch".into()).spawn(move || loop {
            let mut e: libc::kevent = unsafe { std::mem::zeroed() };
            if unsafe { libc::kevent(k, std::ptr::null(), 0, &mut e, 1, std::ptr::null()) } < 1 { continue }
            let mut l = LIST.lock().unwrap();
            l.retain(|w| w.strong_count() > 0);
            for o in l.iter().filter_map(|w| w.upgrade()) {
                let Some(w) = body(&o) else { continue };
                if !w.fds.lock().unwrap().iter().any(|f| f.as_raw_fd() as usize == e.ident) { continue }
                trace!("files", "something changed in {}", w.dir.display());
                arm(k, w);
                o.update(|s| { if let State::Event { set, .. } = s { *set = true } ((), true) });
            }
        });
        k
    })
}

fn body(o: &Object) -> Option<&Watch> { if let Body::Other(b) = &o.body { b.downcast_ref() } else { None } }

fn arm(k: i32, w: &Watch) {
    let mut v = Vec::new();
    let files = std::fs::read_dir(&w.dir).into_iter().flatten().flatten().map(|e| e.path()).take(MOST);
    for p in std::iter::once(w.dir.clone()).chain(files) {
        use std::os::unix::ffi::OsStrExt;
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
    *w.fds.lock().unwrap() = v;
}

api! { exports "kernel32.dll";
    [partial "one directory, not the tree below it"] fn FindFirstChangeNotificationW(p: *const u16, _tree: i32, _f: u32) -> usize {
        let Some(dir) = file::to_native(&wide(p)).filter(|d| d.is_dir()) else { fail(2); return usize::MAX };
        let w = Watch { dir, fds: Mutex::default() };
        arm(queue(), &w);
        let o = Object::with(State::Event { manual: true, set: false }, Body::Other(Box::new(w)), "");
        LIST.lock().unwrap().push(Arc::downgrade(&o));
        object::insert(o)
    }
    [full] fn FindNextChangeNotification(h: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        o.update(|s| { if let State::Event { set, .. } = s { *set = false } ((), false) });
        1
    }
    [full] fn FindCloseChangeNotification(h: usize) -> i32 { if object::close(h) { 1 } else { fail(6) } }
}
