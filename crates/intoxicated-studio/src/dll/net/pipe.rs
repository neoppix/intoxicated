//! Named pipes, as local sockets in a directory only the user can open.
//!
//! An instance starts as an unconnected socket. When a client arrives, the
//! accepted connection takes over its descriptor, so the handle the program
//! holds never changes.

use super::*;
use crate::dll::fail;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};

const AF_UNIX: i32 = libc::AF_UNIX;

/// The listening side of one pipe name, shared by its instances.
struct Server { path: std::path::PathBuf, fd: OwnedFd, kind: i32, waiting: Mutex<VecDeque<(Arc<Object>, usize)>>, running: AtomicBool }

impl Drop for Server {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.path); }
}

static SERVERS: Mutex<Option<HashMap<String, Weak<Server>>>> = Mutex::new(None);
/// The server each instance belongs to, by socket id.
static INSTANCES: Mutex<Option<HashMap<usize, Arc<Server>>>> = Mutex::new(None);

pub(super) fn closed(id: usize) {
    let s = INSTANCES.lock().unwrap().as_mut().and_then(|m| m.remove(&id));
    drop(s);
}

/// A directory only this user can enter, for what processes share.
pub fn private_dir() -> Option<std::path::PathBuf> {
    // SAFETY: no preconditions.
    let me = unsafe { libc::getuid() };
    let dir = std::path::PathBuf::from(format!("/tmp/.intoxicated-studio-{me}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    if !m.is_dir() || m.uid() != me || m.mode() & 0o077 != 0 { warn_once!("{} is not private and not used", dir.display()); return None }
    Some(dir)
}

/// Socket paths are short, so names become numbers.
fn place(name: &str) -> Option<std::path::PathBuf> {
    let dir = private_dir()?;
    let home = crate::dll::file::to_native("C:\\")?;
    let text = format!("{}|{}", home.display(), name.to_lowercase());
    let h = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    Some(dir.join(format!("{h:016x}")))
}

fn name_of(p: &str) -> Option<&str> {
    let p = p.strip_prefix("\\\\.\\").or_else(|| p.strip_prefix("\\\\?\\"))?;
    p.get(..5).filter(|x| x.eq_ignore_ascii_case("pipe\\"))?;
    p.get(5..)
}
pub fn is_pipe(p: &str) -> bool { name_of(p).is_some() }

fn address(p: &std::path::Path) -> (libc::sockaddr_un, u32) {
    // SAFETY: zero is a valid address structure.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = AF_UNIX as u8;
    for (d, s) in a.sun_path.iter_mut().zip(p.to_string_lossy().bytes()) { *d = s as i8 }
    (a, std::mem::size_of::<libc::sockaddr_un>() as u32)
}

unsafe fn dial(p: &std::path::Path) -> Result<(i32, i32), i32> {
    let mut e = libc::ENOENT;
    for kind in [libc::SOCK_STREAM, libc::SOCK_SEQPACKET] {
        let fd = libc::socket(AF_UNIX, kind | libc::SOCK_CLOEXEC, 0);
        let (a, n) = address(p);
        if libc::connect(fd, (&a as *const libc::sockaddr_un).cast(), n) == 0 { return Ok((fd, kind)) }
        e = last();
        libc::close(fd);
        if e != libc::EPROTOTYPE { break }
    }
    Err(e)
}

/// CreateFile on a pipe name.
pub unsafe fn open(p: &str) -> usize {
    let r = name_of(p).and_then(place).map_or(Err(libc::ENOENT), |p| dial(&p));
    match r {
        Ok((fd, kind)) => { let h = adopt(fd, AF_UNIX, kind, 0); trace!("net", "opened pipe {p}: {h:#x}"); teb::set_last_error(0); h }
        Err(e) => { trace!("net", "pipe {p} cannot be opened: {e}"); fail(if e == libc::EAGAIN { 231 } else { 2 }); usize::MAX }
    }
}

unsafe fn create(name: &str, open_mode: u32, mode: u32) -> usize {
    let bad = |e| { fail(e); usize::MAX };
    let Some(n) = name_of(name) else { return bad(123) };
    let kind = if mode & 4 != 0 { libc::SOCK_SEQPACKET } else { libc::SOCK_STREAM };
    let server = {
        let mut m = SERVERS.lock().unwrap();
        let m = m.get_or_insert_with(HashMap::new);
        let key = n.to_lowercase();
        match m.get(&key).and_then(|w| w.upgrade()) {
            Some(_) if open_mode & 0x8_0000 != 0 => return bad(5),
            Some(s) => s,
            None => {
                let Some(path) = place(n) else { return bad(5) };
                let fd = libc::socket(AF_UNIX, kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
                if fd < 0 { return bad(8) }
                let fd = OwnedFd::from_raw_fd(fd);
                let (a, len) = address(&path);
                let mut r = libc::bind(fd.as_raw_fd(), (&a as *const libc::sockaddr_un).cast(), len);
                if r != 0 && last() == libc::EADDRINUSE {
                    // Left behind by a program that is gone, or in use.
                    match dial(&path) {
                        Ok((c, _)) => { libc::close(c); return bad(5) }
                        Err(_) => { let _ = std::fs::remove_file(&path); r = libc::bind(fd.as_raw_fd(), (&a as *const libc::sockaddr_un).cast(), len) }
                    }
                }
                if r != 0 || libc::listen(fd.as_raw_fd(), 32) != 0 { return bad(5) }
                let s = Arc::new(Server { path, fd, kind, waiting: Mutex::default(), running: false.into() });
                m.insert(key, Arc::downgrade(&s));
                s
            }
        }
    };
    let fd = libc::socket(AF_UNIX, server.kind | libc::SOCK_CLOEXEC, 0);
    if fd < 0 { return bad(8) }
    let h = adopt(fd, AF_UNIX, server.kind, 0);
    let o = object::get(h).unwrap();
    let s = sock(&o).unwrap();
    s.nonblocking.store(mode & 1 != 0, SeqCst);
    INSTANCES.lock().unwrap().get_or_insert_with(HashMap::new).insert(s.id, server);
    trace!("net", "created pipe {name}: {h:#x}");
    h
}

/// Gives the next client to `o`. False when none is waiting.
unsafe fn take(server: &Server, o: &Object) -> bool {
    let fd = libc::accept4(server.fd.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC);
    if fd < 0 { return false }
    let t = sock(o).unwrap().fd.as_raw_fd();
    libc::dup2(fd, t);
    libc::fcntl(t, libc::F_SETFD, libc::FD_CLOEXEC);
    libc::close(fd);
    let one = 1i32;
    libc::setsockopt(t, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&one as *const i32).cast(), 4);
    true
}

/// Waits for clients while overlapped connects are pending. Has no TEB.
fn listen(server: Weak<Server>) {
    loop {
        let Some(s) = server.upgrade() else { return };
        if s.waiting.lock().unwrap().is_empty() {
            s.running.store(false, SeqCst);
            // Someone may have queued between the two lines above.
            if s.waiting.lock().unwrap().is_empty() || s.running.swap(true, SeqCst) { return }
        }
        let mut p = libc::pollfd { fd: s.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid entry. A slice, so that a dropped pipe ends us.
        if unsafe { libc::poll(&mut p, 1, 500) } < 1 { continue }
        let Some((o, ov)) = s.waiting.lock().unwrap().pop_front() else { continue };
        // SAFETY: the OVERLAPPED stays valid until it is completed.
        unsafe { if take(&s, &o) { finish(&o, ov, Ok(0), false) } else { s.waiting.lock().unwrap().push_front((o, ov)) } }
    }
}

unsafe fn connect(h: usize, ov: usize) -> i32 {
    let Some(o) = object::get(h) else { return fail(6) };
    let Some(s) = sock(&o) else { return fail(6) };
    let Some(server) = INSTANCES.lock().unwrap().as_ref().and_then(|m| m.get(&s.id).cloned()) else { return fail(6) };
    if has_peer(s) { return fail(535) }
    if ov == 0 {
        loop {
            if take(&server, &o) { return 1 }
            if s.nonblocking.load(SeqCst) { return fail(536) }
            if s.closed.load(SeqCst) { return fail(995) }
            let mut p = libc::pollfd { fd: server.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            libc::poll(&mut p, 1, 200);
        }
    }
    let v = ov as *mut Overlapped;
    (*v).internal = 0x103;
    if (*v).event & !1 != 0 { crate::dll::sync::ResetEvent((*v).event & !1); }
    // A client that came first is reported at once, without a completion.
    if server.waiting.lock().unwrap().is_empty() && take(&server, &o) { (*v).internal = 0; return fail(535) }
    server.waiting.lock().unwrap().push_back((o.clone(), ov));
    if !server.running.swap(true, SeqCst) {
        let w = Arc::downgrade(&server);
        let _ = std::thread::Builder::new().name("pipe".into()).spawn(move || listen(w));
    }
    fail(997)
}

/// Pending connects are cancelled like reads and writes.
pub(super) fn cancel(o: &Object, ov: usize) -> Vec<usize> {
    let Some(s) = sock(o) else { return vec![] };
    let Some(server) = INSTANCES.lock().unwrap().as_ref().and_then(|m| m.get(&s.id).cloned()) else { return vec![] };
    let mut hit = Vec::new();
    server.waiting.lock().unwrap().retain(|(x, v)| if std::ptr::eq(&**x, o) && (ov == 0 || *v == ov) { hit.push(*v); false } else { true });
    hit
}

/// Turns socket errors of the last call into those of pipes.
pub(super) fn translate() {
    let e = match teb::last_error() { 10057 => 536, 10058 | 10054 | 10053 => 109, 10035 => 232, 10004 => 995, e => e };
    teb::set_last_error(e);
}

api! { exports "kernel32.dll";
    [partial "access lists and quotas are not applied: the pipe is private to the user"] fn CreateNamedPipeW(n: *const u16, open: u32, mode: u32, _max: u32, _o: u32, _i: u32, _t: u32, _s: usize) -> usize { create(&wide(n), open, mode) }
    [partial "access lists and quotas are not applied: the pipe is private to the user"] fn CreateNamedPipeA(n: *const i8, open: u32, mode: u32, _max: u32, _o: u32, _i: u32, _t: u32, _s: usize) -> usize { create(&narrow(n), open, mode) }
    [full] fn ConnectNamedPipe(h: usize, ov: usize) -> i32 { connect(h, ov) }
    [full] fn DisconnectNamedPipe(h: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Some(s) = sock(&o) else { return fail(6) };
        let fresh = libc::socket(AF_UNIX, s.kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fresh < 0 { return fail(8) }
        libc::shutdown(s.fd.as_raw_fd(), libc::SHUT_RDWR);
        libc::dup2(fresh, s.fd.as_raw_fd());
        libc::fcntl(s.fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        libc::close(fresh);
        1
    }
    [full] fn WaitNamedPipeW(n: *const u16, ms: u32) -> i32 {
        let Some(p) = name_of(&wide(n)).and_then(place) else { return fail(2) };
        let _ = ms;
        // Clients queue at the socket, so a pipe that exists is never busy.
        if p.exists() { 1 } else { fail(2) }
    }
    [full] fn SetNamedPipeHandleState(h: usize, mode: *const u32, _c: usize, _t: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Some(s) = sock(&o) else { return fail(6) };
        if let Some(m) = mode.as_ref() { s.nonblocking.store(m & 1 != 0, SeqCst) }
        1
    }
    [partial "state only"] fn GetNamedPipeHandleStateA(h: usize, state: *mut u32, n: *mut u32, _c: usize, _t: usize, _u: usize, _s: u32) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Some(s) = sock(&o) else { return fail(6) };
        if !state.is_null() { *state = s.nonblocking.load(SeqCst) as u32 | if s.kind == libc::SOCK_SEQPACKET { 2 } else { 0 } }
        if !n.is_null() { *n = 1 }
        1
    }
    [full] fn PeekNamedPipe(h: usize, buf: *mut u8, n: u32, got: *mut u32, avail: *mut u32, left: *mut u32) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let Some(fd) = sock(&o).map(|s| s.fd.as_raw_fd()).or_else(|| crate::dll::file::descriptor(&o)) else { return fail(6) };
        let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        libc::poll(&mut p, 1, 0);
        let mut have = 0i32;
        libc::ioctl(fd, libc::FIONREAD, &mut have);
        if have == 0 && p.revents & (libc::POLLHUP | libc::POLLERR) != 0 { return fail(109) }
        let r = if buf.is_null() || n == 0 || have == 0 { 0 } else { libc::recv(fd, buf.cast(), n as usize, libc::MSG_PEEK | libc::MSG_DONTWAIT).max(0) as u32 };
        if !got.is_null() { *got = r }
        if !avail.is_null() { *avail = have as u32 }
        if !left.is_null() { *left = 0 }
        1
    }
    [full] fn TransactNamedPipe(h: usize, a: usize, an: u32, b: usize, bn: u32, got: *mut u32, _ov: usize) -> i32 {
        let mut n = 0;
        if transfer(h, a, an, &mut n, std::ptr::null_mut(), true) == 0 { return 0 }
        transfer(h, b, bn, got, std::ptr::null_mut(), false)
    }
}
