//! Windows Sockets over FreeBSD sockets.
//!
//! Every descriptor is non-blocking underneath. Calls on a blocking socket
//! wait in poll(). Overlapped calls that cannot finish at once are queued on
//! the socket and finished by one kqueue thread, which also produces the
//! events of WSAEventSelect and WSAAsyncSelect.
//!
//! That thread has no TEB, so nothing it calls may touch the last error.

use super::file::{Link, Overlapped};
use super::{give_narrow, give_wide, heap, narrow, ntdll, ole::Guid, to_wide, wide};
use crate::object::{self, Body, Object, State};
use crate::{abi, api, teb, trace, warn_once};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

pub mod afd;
pub mod pipe;

pub struct Socket {
    fd: OwnedFd,
    id: usize,
    family: i32,
    kind: i32,
    protocol: i32,
    pub link: Link,
    nonblocking: AtomicBool,
    listening: AtomicBool,
    connecting: AtomicBool,
    /// Why connecting failed, until the program asks: the kernel tells only once.
    failure: AtomicI32,
    closed: AtomicBool,
    /// SO_RCVTIMEO and SO_SNDTIMEO in milliseconds, 0 for none.
    timeouts: [AtomicU32; 2],
    queues: Mutex<Queues>,
}

#[derive(Default)]
struct Queues {
    read: VecDeque<Op>,
    write: VecDeque<Op>,
    watch: Watch,
    /// Requests to the socket device.
    polls: Vec<afd::Poll>,
}

/// What WSAEventSelect or WSAAsyncSelect asked for.
#[derive(Default)]
struct Watch {
    mask: u32,
    /// Events that may be reported now. Reporting one clears it until the
    /// matching call is made again.
    armed: u32,
    /// Reported since the last WSAEnumNetworkEvents.
    seen: u32,
    errors: [u32; 10],
    event: Option<Arc<Object>>,
    window: (usize, u32),
    handle: usize,
}

const FD_READ: u32 = 1;
const FD_WRITE: u32 = 2;
const FD_ACCEPT: u32 = 8;
const FD_CONNECT: u32 = 16;
const FD_CLOSE: u32 = 32;

struct Op {
    ov: usize,
    kind: Kind,
}

enum Kind {
    Recv { bufs: Vec<libc::iovec>, flags: i32, from: usize, len: usize, msg: usize },
    Send { bufs: Vec<libc::iovec>, to: Option<Addr>, done: usize },
    Accept { into: Arc<Object>, buf: usize, data: u32, local: u32 },
    Connect { buf: usize, len: usize },
}

// SAFETY: the raw pointers are the caller's buffers, which must stay valid
// until the operation completes; that is the contract of overlapped I/O.
unsafe impl Send for Op {}

extern "C" {
    #[link_name = "inet_addr"]
    fn inet_addr_native(s: *const libc::c_char) -> u32;
}

/// Posts a window message; set by user32.
pub static POST: OnceLock<fn(usize, u32, usize, usize)> = OnceLock::new();

type Addr = (libc::sockaddr_storage, libc::socklen_t);

pub const ORDINALS: [(u16, &str); 38] = [
    (1, "accept"), (2, "bind"), (3, "closesocket"), (4, "connect"), (5, "getpeername"), (6, "getsockname"), (7, "getsockopt"),
    (8, "htonl"), (9, "htons"), (10, "ioctlsocket"), (11, "inet_addr"), (12, "inet_ntoa"), (13, "listen"), (14, "ntohl"),
    (15, "ntohs"), (16, "recv"), (17, "recvfrom"), (18, "select"), (19, "send"), (20, "sendto"), (21, "setsockopt"),
    (22, "shutdown"), (23, "socket"), (51, "gethostbyaddr"), (52, "gethostbyname"), (53, "getprotobyname"),
    (54, "getprotobynumber"), (55, "getservbyname"), (56, "getservbyport"), (57, "gethostname"), (101, "WSAAsyncSelect"),
    (111, "WSAGetLastError"), (112, "WSASetLastError"), (115, "WSAStartup"), (116, "WSACleanup"), (151, "__WSAFDIsSet"),
    (500, "WEP"), (24, "GetAddrInfoW"),
];

fn last() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn wsa(e: i32) -> u32 {
    match e {
        libc::EINTR => 10004,
        libc::EBADF | libc::ENOTSOCK => 10038,
        libc::EACCES | libc::EPERM => 10013,
        libc::EFAULT => 10014,
        libc::EINVAL => 10022,
        libc::EMFILE | libc::ENFILE => 10024,
        libc::EAGAIN => 10035,
        libc::EINPROGRESS => 10036,
        libc::EALREADY => 10037,
        libc::EDESTADDRREQ => 10039,
        libc::EMSGSIZE => 10040,
        libc::EPROTOTYPE => 10041,
        libc::ENOPROTOOPT => 10042,
        libc::EPROTONOSUPPORT => 10043,
        libc::ESOCKTNOSUPPORT => 10044,
        libc::EOPNOTSUPP => 10045,
        libc::EPFNOSUPPORT => 10046,
        libc::EAFNOSUPPORT => 10047,
        libc::EADDRINUSE => 10048,
        libc::EADDRNOTAVAIL => 10049,
        libc::ENETDOWN => 10050,
        libc::ENETUNREACH => 10051,
        libc::ENETRESET => 10052,
        libc::ECONNABORTED => 10053,
        libc::ECONNRESET => 10054,
        libc::EPIPE => 10058,
        libc::ENOBUFS | libc::ENOMEM => 10055,
        libc::EISCONN => 10056,
        libc::ENOTCONN => 10057,
        libc::ETIMEDOUT => 10060,
        libc::ECONNREFUSED => 10061,
        libc::EHOSTDOWN => 10064,
        libc::EHOSTUNREACH => 10065,
        _ => 10022,
    }
}

/// The status an overlapped operation ends with.
fn status(e: i32) -> u32 {
    match e {
        0 => 0,
        libc::ECANCELED => 0xc000_0120,
        libc::ECONNRESET | libc::EPIPE => 0xc000_020d,
        libc::ECONNREFUSED => 0xc000_0236,
        libc::ENETUNREACH => 0xc000_023c,
        libc::EHOSTUNREACH | libc::EHOSTDOWN => 0xc000_023d,
        libc::ETIMEDOUT => 0xc000_00b5,
        libc::ECONNABORTED => 0xc000_0241,
        libc::ENOTCONN => 0xc000_020c,
        libc::EMSGSIZE => 0x8000_0005,
        libc::EINVAL => 0xc000_000d,
        _ => 0xc000_0185,
    }
}

fn status_to_wsa(s: u32) -> u32 {
    match s {
        0xc000_020d => 10054,
        0xc000_0236 => 10061,
        0xc000_023c => 10051,
        0xc000_023d => 10065,
        0xc000_00b5 => 10060,
        0xc000_0241 => 10053,
        0xc000_020c => 10057,
        0x8000_0005 => 10040,
        0xc000_000d => 10022,
        s => ntdll::status_to_error(s),
    }
}

/// Sets the error and returns SOCKET_ERROR.
fn bad(e: u32) -> i32 {
    teb::set_last_error(e);
    -1
}

fn sock(o: &Object) -> Option<&Socket> {
    if let Body::Socket(s) = &o.body { Some(s) } else { None }
}

macro_rules! open {
    ($h:expr, $o:ident, $s:ident) => {
        let Some($o) = object::get($h) else { return bad(10038) };
        let Some($s) = sock(&$o) else { return bad(10038) };
    };
}

fn family_in(f: i32) -> i32 {
    match f { 23 => libc::AF_INET6, f => f }
}
fn family_out(f: i32) -> u16 {
    match f { libc::AF_INET6 => 23, f => f as u16 }
}

/// Windows has a 16-bit family where BSD has a length and an 8-bit family.
/// Everything after that is laid out alike for IPv4 and IPv6.
unsafe fn addr_in(p: usize, n: i32) -> Option<Addr> {
    let need = match *(p as *const u16) { 2 => 16, 23 => 28, _ => return None };
    if p == 0 || n < need {
        return None;
    }
    let mut a: libc::sockaddr_storage = std::mem::zeroed();
    std::ptr::copy_nonoverlapping(p as *const u8, (&mut a as *mut libc::sockaddr_storage).cast(), need as usize);
    a.ss_len = need as u8;
    a.ss_family = if need == 28 { libc::AF_INET6 } else { libc::AF_INET } as u8;
    if need == 16 {
        std::ptr::write_bytes((&mut a as *mut libc::sockaddr_storage).cast::<u8>().add(8), 0, 8);
    }
    Some((a, need as u32))
}

fn addr_bytes(a: &Addr) -> Vec<u8> {
    // SAFETY: a sockaddr_storage is plain bytes and longer than `a.1`.
    let mut v = unsafe { std::slice::from_raw_parts((&a.0 as *const libc::sockaddr_storage).cast::<u8>(), a.1 as usize) }.to_vec();
    if v.len() >= 2 {
        let f = family_out(a.0.ss_family as i32).to_le_bytes();
        v[..2].copy_from_slice(&f);
    }
    v
}

unsafe fn addr_out(a: &Addr, p: usize, n: *mut i32) -> bool {
    if p == 0 || n.is_null() {
        return true;
    }
    let v = addr_bytes(a);
    if (*n as usize) < v.len() {
        return false;
    }
    std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut u8, v.len());
    *n = v.len() as i32;
    true
}

fn empty() -> Addr {
    // SAFETY: all zeroes is a valid value.
    (unsafe { std::mem::zeroed() }, std::mem::size_of::<libc::sockaddr_storage>() as u32)
}

static IDS: AtomicUsize = AtomicUsize::new(1);
static SOCKETS: Mutex<Option<HashMap<usize, Weak<Object>>>> = Mutex::new(None);

unsafe fn adopt(fd: i32, family: i32, kind: i32, protocol: i32) -> usize {
    libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    let one = 1i32;
    libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&one as *const i32).cast(), 4);
    let id = IDS.fetch_add(1, Relaxed);
    let s = Socket {
        fd: OwnedFd::from_raw_fd(fd), id, family, kind, protocol, link: Link::default(), nonblocking: false.into(),
        listening: false.into(), connecting: false.into(), failure: 0.into(), closed: false.into(), timeouts: [0.into(), 0.into()], queues: Default::default(),
    };
    let o = Object::with(State::Event { manual: true, set: false }, Body::Socket(s), "");
    SOCKETS.lock().unwrap().get_or_insert_with(HashMap::new).insert(id, Arc::downgrade(&o));
    object::insert(o)
}

unsafe fn create(family: i32, kind: i32, protocol: i32) -> usize {
    let fd = libc::socket(family_in(family), kind | libc::SOCK_CLOEXEC, protocol);
    if fd < 0 {
        bad(wsa(last()));
        return usize::MAX;
    }
    if family == 23 {
        // Windows sockets are IPv6 only unless told otherwise.
        let one = 1i32;
        libc::setsockopt(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, (&one as *const i32).cast(), 4);
    }
    let h = adopt(fd, family, kind, protocol);
    trace!("net", "socket {h:#x}: family {family} type {kind} protocol {protocol}");
    h
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(m) = SOCKETS.lock().unwrap().as_mut() {
            m.remove(&self.id);
        }
        if self.family == libc::AF_UNIX {
            pipe::closed(self.id);
        }
    }
}

fn kq() -> i32 {
    static KQ: OnceLock<i32> = OnceLock::new();
    *KQ.get_or_init(|| {
        // SAFETY: no preconditions.
        let k = unsafe { libc::kqueue() };
        assert!(k >= 0, "kqueue failed");
        std::thread::Builder::new().name("sockets".into()).spawn(move || reactor(k)).expect("cannot start the socket thread");
        k
    })
}

fn reactor(k: i32) {
    loop {
        // SAFETY: kevent fills at most 64 entries of the local array.
        let mut ev: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        let n = unsafe { libc::kevent(k, std::ptr::null(), 0, ev.as_mut_ptr(), 64, std::ptr::null()) };
        for e in ev.iter().take(n.max(0) as usize) {
            let o = SOCKETS.lock().unwrap().as_ref().and_then(|m| m.get(&(e.udata as usize)).and_then(|w| w.upgrade()));
            if let Some(o) = o {
                // SAFETY: pending operations keep their buffers valid.
                unsafe { ready(&o, e.filter == libc::EVFILT_WRITE) };
            }
        }
    }
}

/// Asks the kernel for whatever the queues and the watch need next.
fn arm(s: &Socket, q: &Queues) {
    let w = &q.watch;
    let mut ch: Vec<libc::kevent> = Vec::new();
    let mut add = |filter: i16| {
        ch.push(libc::kevent {
            ident: s.fd.as_raw_fd() as usize, filter, flags: libc::EV_ADD | libc::EV_ONESHOT, fflags: 0, data: 0,
            udata: s.id as *mut _, ext: [0; 4],
        })
    };
    let connecting = s.connecting.load(SeqCst);
    let (r, wr) = afd::wanted(&q.polls);
    if r || !q.read.is_empty() || (!connecting && if s.listening.load(SeqCst) { w.mask & w.armed & FD_ACCEPT != 0 } else { w.mask & (FD_READ | FD_CLOSE) != 0 && w.armed & FD_READ != 0 }) {
        add(libc::EVFILT_READ);
    }
    if wr || !q.write.is_empty() || w.mask & w.armed & if connecting { FD_CONNECT | FD_WRITE } else { FD_WRITE } != 0 {
        add(libc::EVFILT_WRITE);
    }
    if !ch.is_empty() {
        // SAFETY: `ch` describes valid changes for our own queue.
        unsafe { libc::kevent(kq(), ch.as_ptr(), ch.len() as i32, std::ptr::null_mut(), 0, std::ptr::null()) };
    }
}

/// Tries an operation. None means it has to wait.
unsafe fn attempt(s: &Socket, k: &mut Kind) -> Option<Result<usize, i32>> {
    // Until it is connected a socket neither sends nor receives. The kernel is
    // not asked: its answer would be why the connection failed, told only once,
    // and whoever waits for the connection would take it for a good one.
    if s.kind == libc::SOCK_STREAM && matches!(k, Kind::Send { .. } | Kind::Recv { .. }) {
        let made = if s.connecting.load(SeqCst) { matches!(connected(s), Some(Ok(()))) } else { s.failure.load(SeqCst) == 0 };
        if !made { return Some(Err(libc::ENOTCONN)) }
    }
    let fd = s.fd.as_raw_fd();
    let again = |r: isize| -> Option<Result<usize, i32>> {
        if r >= 0 {
            return Some(Ok(r as usize));
        }
        match last() {
            libc::EAGAIN | libc::EINTR => None,
            e => Some(Err(e)),
        }
    };
    match k {
        Kind::Recv { bufs, flags, from, len, msg } => {
            let mut a = empty();
            let mut m: libc::msghdr = std::mem::zeroed();
            m.msg_name = (&mut a.0 as *mut libc::sockaddr_storage).cast();
            m.msg_namelen = a.1;
            m.msg_iov = bufs.as_mut_ptr();
            m.msg_iovlen = bufs.len() as i32;
            let r = again(libc::recvmsg(fd, &mut m, *flags))?;
            a.1 = m.msg_namelen;
            if r.is_ok() && a.1 > 0 {
                addr_out(&a, *from, *len as *mut i32);
            }
            if *msg != 0 {
                // WSAMSG: no control data is passed on.
                *((*msg + 32) as *mut u32) = 0;
                *((*msg + 48) as *mut u32) = if m.msg_flags & libc::MSG_TRUNC != 0 { 0x100 } else { 0 };
            }
            // The end of a pipe is an error, not an empty read.
            if s.family == libc::AF_UNIX && r == Ok(0) && bufs.iter().any(|b| b.iov_len > 0) {
                return Some(Err(libc::EPIPE));
            }
            if r.is_ok() && m.msg_flags & libc::MSG_TRUNC != 0 {
                return Some(Err(libc::EMSGSIZE));
            }
            Some(r)
        }
        Kind::Send { bufs, to, done } => loop {
            let mut m: libc::msghdr = std::mem::zeroed();
            if let Some(a) = to {
                m.msg_name = (&mut a.0 as *mut libc::sockaddr_storage).cast();
                m.msg_namelen = a.1;
            }
            m.msg_iov = bufs.as_mut_ptr();
            m.msg_iovlen = bufs.len() as i32;
            let n = match again(libc::sendmsg(fd, &m, libc::MSG_NOSIGNAL))? { Ok(n) => n, Err(e) => return Some(Err(e)) };
            *done += n;
            if s.kind != libc::SOCK_STREAM {
                return Some(Ok(*done));
            }
            // A stream send completes only when everything is accepted.
            let mut left = n;
            bufs.retain_mut(|b| {
                let k = left.min(b.iov_len);
                left -= k;
                b.iov_base = (b.iov_base as *mut u8).add(k).cast();
                b.iov_len -= k;
                b.iov_len > 0
            });
            if bufs.is_empty() {
                return Some(Ok(*done));
            }
        },
        Kind::Accept { into, buf, data, local } => {
            let mut a = empty();
            let r = libc::accept4(fd, (&mut a.0 as *mut libc::sockaddr_storage).cast(), &mut a.1, libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC);
            if let Err(e) = again(r as isize)? {
                return Some(Err(e));
            }
            // The caller already owns a socket handle for the connection.
            let t = sock(into).unwrap();
            libc::dup2(r, t.fd.as_raw_fd());
            libc::fcntl(t.fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            libc::close(r);
            let mut l = empty();
            libc::getsockname(t.fd.as_raw_fd(), (&mut l.0 as *mut libc::sockaddr_storage).cast(), &mut l.1);
            for (at, a) in [(*data, &l), (*data + *local, &a)] {
                let v = addr_bytes(a);
                std::ptr::copy_nonoverlapping(v.as_ptr(), (*buf + at as usize) as *mut u8, v.len());
            }
            Some(Ok(0))
        }
        Kind::Connect { buf, len } => {
            match connected(s) {
                None => return None,
                Some(Err(e)) => { s.connecting.store(false, SeqCst); return Some(Err(e)) }
                Some(Ok(())) => s.connecting.store(false, SeqCst),
            }
            Some(if *len > 0 { again(libc::send(fd, *buf as *const _, *len, libc::MSG_NOSIGNAL)).unwrap_or(Ok(0)) } else { Ok(0) })
        }
    }
}

/// How a connection attempt ended, or None while it is under way.
/// SO_ERROR. The kernel tells it once and clears it, so whoever asks first
/// keeps the reason of a failed connection for the others.
unsafe fn error(s: &Socket) -> i32 {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    let (mut e, mut n) = (0i32, 4u32);
    libc::getsockopt(s.fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, (&mut e as *mut i32).cast(), &mut n);
    if e != 0 && s.connecting.load(SeqCst) { s.failure.store(e, SeqCst) }
    if e != 0 { e } else { s.failure.load(SeqCst) }
}

unsafe fn connected(s: &Socket) -> Option<Result<(), i32>> {
    let fd = s.fd.as_raw_fd();
    let mut p = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
    if libc::poll(&mut p, 1, 0) <= 0 {
        return None;
    }
    let e = error(s);
    Some(if e == 0 { Ok(()) } else { Err(e) })
}

/// Completion routines of pending ReadFileEx and WriteFileEx calls, by
/// OVERLAPPED, with the thread each one runs on.
static ROUTINES: Mutex<Vec<(usize, Arc<Object>, usize)>> = Mutex::new(Vec::new());

fn has_routine(ov: usize) -> bool { ROUTINES.lock().unwrap().iter().any(|r| r.0 == ov) }

/// ReadFileEx and WriteFileEx: the result goes to `routine` once the calling
/// thread waits alertably. The event field belongs to the caller.
pub unsafe fn transfer_ex(h: usize, buf: usize, n: u32, ov: usize, routine: usize, write: bool) -> i32 {
    let Some(me) = object::get(object::CURRENT_THREAD) else { bad(6); return 0 };
    ROUTINES.lock().unwrap().push((ov, me, routine));
    let good = transfer(h, buf, n, std::ptr::null_mut(), ov as *mut Overlapped, write) != 0;
    if good || teb::last_error() == 997 { teb::set_last_error(0); return 1 }
    ROUTINES.lock().unwrap().retain(|r| r.0 != ov);
    0
}

/// Finishes an overlapped operation. Safe on threads without a TEB.
unsafe fn finish(o: &Object, ov: usize, r: Result<usize, i32>, immediate: bool) {
    let ov = ov as *mut Overlapped;
    let (n, st) = match r { Ok(n) => (n, 0), Err(e) => (0, status(e)) };
    let s = sock(o).unwrap();
    // The end of a pipe has a status of its own.
    let st = if st == 0xc000_020d && s.family == libc::AF_UNIX { 0xc000_014b } else { st };
    (*ov).high = n;
    let routine = { let mut l = ROUTINES.lock().unwrap(); l.iter().position(|r| r.0 == ov as usize).map(|i| l.swap_remove(i)) };
    if let Some((_, thread, f)) = routine {
        AtomicUsize::from_ptr(std::ptr::addr_of_mut!((*ov).internal)).store(st as usize, Release);
        super::thread::queue_apc(&thread, f, [ntdll::status_to_error(st) as usize, n, ov as usize]);
        return;
    }
    let ev = (*ov).event & !1;
    let skip = immediate && s.link.skip_port_on_success.load(Relaxed);
    // The program may free `ov` as soon as it sees the status, so the event
    // is read before and the port gets its packet before.
    let copy = Overlapped { internal: 0, high: n, offset: 0, event: (*ov).event };
    AtomicUsize::from_ptr(std::ptr::addr_of_mut!((*ov).internal)).store(st as usize, Release);
    if !skip {
        s.link.deliver_as(&copy, ov as usize, n as u32, st);
    }
    let target = if ev != 0 { object::get(ev) } else { None };
    set(target.as_deref().unwrap_or(o));
}

fn set(o: &Object) {
    o.update(|s| {
        if let State::Event { set, .. } = s { *set = true }
        ((), true)
    });
}

/// The kernel says the socket is readable or writable.
unsafe fn ready(o: &Arc<Object>, write: bool) {
    let s = sock(o).unwrap();
    let mut done = Vec::new();
    let mut q = s.queues.lock().unwrap();
    let list = if write { &mut q.write } else { &mut q.read };
    while let Some(op) = list.front_mut() {
        let Some(r) = attempt(s, &mut op.kind) else { break };
        done.push((list.pop_front().unwrap().ov, r));
    }
    notice(s, &mut q.watch, write);
    let polls = afd::due(s, &mut q.polls);
    if !s.closed.load(SeqCst) {
        arm(s, &q);
    }
    drop(q);
    for (ov, r) in done {
        finish(o, ov, r, false);
    }
    afd::answer(polls, 0);
}

/// Reports network events to whoever selected them.
unsafe fn notice(s: &Socket, w: &mut Watch, write: bool) {
    if w.mask == 0 {
        return;
    }
    // After a refusal there is no more news, and asking again would never end.
    if !s.connecting.load(SeqCst) && s.failure.load(SeqCst) != 0 {
        w.armed = 0;
        return;
    }
    let fd = s.fd.as_raw_fd();
    let mut hits: Vec<(u32, i32)> = Vec::new();
    // Any news of a connection being made is about that. Reading here would
    // take the error that says why it failed.
    if write || s.connecting.load(SeqCst) {
        if s.connecting.load(SeqCst) {
            match connected(s) {
                Some(r) => {
                    s.connecting.store(false, SeqCst);
                    hits.push((FD_CONNECT, r.err().unwrap_or(0)));
                    if r.is_ok() { hits.push((FD_WRITE, 0)) }
                }
                None => return,
            }
        } else {
            hits.push((FD_WRITE, 0));
        }
    } else if s.listening.load(SeqCst) {
        hits.push((FD_ACCEPT, 0));
    } else {
        let mut b = 0u8;
        match libc::recv(fd, (&mut b as *mut u8).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) {
            0 if s.kind == libc::SOCK_STREAM => hits.push((FD_CLOSE, 0)),
            n if n >= 0 => hits.push((FD_READ, 0)),
            _ => match last() { libc::EAGAIN => {} libc::ENOTCONN => w.armed &= !FD_READ, e => hits.push((FD_CLOSE, e)) },
        }
    }
    for (what, e) in hits {
        let new = w.mask & w.armed & what != 0;
        // Data stays until the program reads it and an end stays for good:
        // the kernel is asked again only once the program has read.
        w.armed &= !if what == FD_CLOSE { FD_READ | FD_CLOSE } else { what };
        if !new {
            continue;
        }
        let e = if e == 0 { 0 } else { wsa(e) };
        trace!("net", "event {what:#x} error {e} for socket {:#x}", w.handle);
        w.seen |= what;
        w.errors[what.trailing_zeros() as usize] = e;
        if let Some(ev) = &w.event { set(ev) }
        if w.window.0 != 0 {
            if let Some(p) = POST.get() { p(w.window.0, w.window.1, w.handle, (what | e << 16) as usize) }
        }
    }
}

/// A call was made that lets an event be reported again.
fn rearm(s: &Socket, what: u32) {
    let mut q = s.queues.lock().unwrap();
    if q.watch.mask != 0 && what & !q.watch.armed != 0 {
        q.watch.armed |= what;
        arm(s, &q);
    }
}

fn watch(o: &Object, s: &Socket, h: usize, mask: u32, event: Option<Arc<Object>>, window: (usize, u32)) {
    let _ = o;
    let mut q = s.queues.lock().unwrap();
    q.watch = Watch { mask, armed: u32::MAX, seen: 0, errors: [0; 10], event, window, handle: h };
    if mask != 0 {
        s.nonblocking.store(true, SeqCst);
    }
    // An idle stream socket has nothing to report yet; a wait on it would
    // come back at once as "hung up".
    if s.kind == libc::SOCK_STREAM && !s.listening.load(SeqCst) && !s.connecting.load(SeqCst) && !has_peer(s) {
        q.watch.armed = FD_CONNECT | FD_ACCEPT;
        return;
    }
    arm(s, &q);
}

fn has_peer(s: &Socket) -> bool {
    let mut a = empty();
    // SAFETY: writes at most the size passed.
    unsafe { libc::getpeername(s.fd.as_raw_fd(), (&mut a.0 as *mut libc::sockaddr_storage).cast(), &mut a.1) == 0 }
}

/// Starts or performs an operation for the calling thread.
unsafe fn perform(o: &Arc<Object>, s: &Socket, mut kind: Kind, ov: usize, count: *mut u32) -> i32 {
    let write = matches!(kind, Kind::Send { .. } | Kind::Connect { .. });
    if ov != 0 {
        let p = ov as *mut Overlapped;
        (*p).internal = 0x103;
        if (*p).event & !1 != 0 && !has_routine(ov) {
            super::sync::ResetEvent((*p).event & !1);
        }
        let mut q = s.queues.lock().unwrap();
        let list = if write { &mut q.write } else { &mut q.read };
        // Order matters, so nothing overtakes what is already waiting.
        let r = if list.is_empty() { attempt(s, &mut kind) } else { None };
        let Some(r) = r else {
            list.push_back(Op { ov, kind });
            arm(s, &q);
            return bad(997);
        };
        drop(q);
        if let Err(e) = r {
            // Failing at once means no completion is ever queued.
            (*p).internal = status(e) as usize;
            return bad(wsa(e));
        }
        if !count.is_null() { *count = r.unwrap_or(0) as u32 }
        finish(o, ov, r, true);
        return 0;
    }
    let limit = s.timeouts[write as usize].load(Relaxed);
    let until = (limit != 0).then(|| Instant::now() + Duration::from_millis(limit as u64));
    loop {
        let r = attempt(s, &mut kind);
        match r {
            Some(Ok(n)) => {
                if !count.is_null() { *count = n as u32 }
                if !write { rearm(s, FD_READ) }
                return 0;
            }
            Some(Err(e)) => {
                if !write { rearm(s, FD_READ) }
                return bad(wsa(e));
            }
            None => {}
        }
        if s.nonblocking.load(SeqCst) {
            if let Kind::Send { done, .. } = &kind {
                // A partial send on a non-blocking socket is a success.
                if *done > 0 { *count = *done as u32; rearm(s, FD_WRITE); return 0 }
            }
            rearm(s, if write { FD_WRITE } else { FD_READ });
            return bad(10035);
        }
        if !block(s, write, until) {
            return bad(if s.closed.load(SeqCst) { 10004 } else { 10060 });
        }
    }
}

/// Waits until a blocking call may continue. False on timeout or close.
unsafe fn block(s: &Socket, write: bool, until: Option<Instant>) -> bool {
    loop {
        if s.closed.load(SeqCst) {
            return false;
        }
        // Short slices, so that closing the socket ends the wait.
        let mut ms = 200;
        if let Some(u) = until {
            let left = u.saturating_duration_since(Instant::now()).as_millis() as i32;
            if left == 0 { return false }
            ms = ms.min(left);
        }
        let mut p = libc::pollfd { fd: s.fd.as_raw_fd(), events: if write { libc::POLLOUT } else { libc::POLLIN }, revents: 0 };
        if libc::poll(&mut p, 1, ms) > 0 {
            return true;
        }
    }
}

/// Ends pending operations: one, or with `ov` 0 all of them.
pub unsafe fn cancel(h: usize, ov: usize) -> bool {
    let Some(o) = object::get(h) else { return false };
    let Some(s) = sock(&o) else { return false };
    cancel_on(&o, s, ov)
}

unsafe fn cancel_on(o: &Object, s: &Socket, ov: usize) -> bool {
    let mut hit = Vec::new();
    {
        let mut q = s.queues.lock().unwrap();
        let Queues { read, write, .. } = &mut *q;
        for l in [read, write] {
            l.retain(|op| if ov == 0 || op.ov == ov { hit.push(op.ov); false } else { true });
        }
    }
    hit.extend(pipe::cancel(o, ov));
    for ov in &hit {
        finish(o, *ov, Err(libc::ECANCELED), false);
    }
    !hit.is_empty()
}

/// ReadFile and WriteFile on a socket.
pub unsafe fn transfer(h: usize, buf: usize, n: u32, out: *mut u32, ov: *mut Overlapped, write: bool) -> i32 {
    let b = [n as usize, buf];
    let r = if write { WSASend(h, b.as_ptr() as usize, 1, out, 0, ov as usize, 0) } else { WSARecv(h, b.as_ptr() as usize, 1, out, &mut 0, ov as usize, 0) };
    if r != 0 && object::get(h).as_deref().and_then(sock).is_some_and(|s| s.family == libc::AF_UNIX) {
        pipe::translate();
    }
    (r == 0) as i32
}

unsafe fn iov(p: usize, n: u32) -> Vec<libc::iovec> {
    (0..n as usize).map(|i| {
        let b = p + 16 * i;
        libc::iovec { iov_base: *((b + 8) as *const usize) as *mut _, iov_len: *(b as *const u32) as usize }
    }).collect()
}

fn no_routine(f: usize, what: &str) {
    if f != 0 {
        crate::diag::fatal(&format!("{what} with a completion routine is not implemented"), None);
    }
}

unsafe fn recv_flags(f: u32) -> i32 {
    // MSG_OOB, MSG_PEEK; MSG_WAITALL is 8 on Windows. MSG_PARTIAL is dropped.
    (f & 3) as i32 | if f & 8 != 0 { libc::MSG_WAITALL } else { 0 }
}

/// (level, name) as FreeBSD knows them. None: accept and ignore.
fn option(level: i32, name: i32) -> Result<Option<(i32, i32)>, u32> {
    Ok(Some(match (level, name) {
        (0xffff, 4 | 8 | 0x10 | 0x20 | 0x80 | 0x100 | 0x1001..=0x1004 | 0x1007 | 0x1008) => (level, name),
        // SO_EXCLUSIVEADDRUSE is how FreeBSD behaves anyway; the others only
        // finish AcceptEx and ConnectEx or give hints.
        (0xffff, -5 | 0x3005 | 0x3007 | 0x700b | 0x7010) => return Ok(None),
        (6, 1) => (6, libc::TCP_NODELAY),
        (6, 3) => (6, libc::TCP_KEEPIDLE),
        (6, 16) => (6, libc::TCP_KEEPCNT),
        (6, 17) => (6, libc::TCP_KEEPINTVL),
        (6, 15) => (6, libc::TCP_FASTOPEN),
        (0, 2 | 3 | 4 | 9..=13) => (0, name),
        (0, 14) => (0, libc::IP_DONTFRAG),
        (41, 4 | 9..=13 | 27) => (41, name),
        (41, 14) => (41, libc::IPV6_DONTFRAG),
        _ => return Err(10042),
    }))
}

/// Text form of an address, with the port when there is one.
fn show(a: &Addr) -> String {
    let b = addr_bytes(a);
    let port = u16::from_be_bytes([b[2], b[3]]);
    if b.len() == 16 {
        let ip = std::net::Ipv4Addr::new(b[4], b[5], b[6], b[7]);
        if port == 0 { ip.to_string() } else { format!("{ip}:{port}") }
    } else {
        let ip = std::net::Ipv6Addr::from(<[u8; 16]>::try_from(&b[8..24]).unwrap());
        if port == 0 { ip.to_string() } else { format!("[{ip}]:{port}") }
    }
}

fn eai(e: i32) -> i32 {
    match e {
        0 => 0,
        libc::EAI_AGAIN => 11002,
        libc::EAI_BADFLAGS => 10022,
        libc::EAI_FAIL => 11003,
        libc::EAI_FAMILY => 10047,
        libc::EAI_MEMORY => 8,
        libc::EAI_SERVICE => 10109,
        libc::EAI_SOCKTYPE => 10044,
        _ => 11001,
    }
}

struct Found { flags: i32, family: i32, kind: i32, protocol: i32, name: Option<String>, addr: Vec<u8> }

fn lookup(node: Option<&str>, service: Option<&str>, hint: Option<[i32; 4]>) -> Result<Vec<Found>, i32> {
    let c = |s: Option<&str>| s.and_then(|s| std::ffi::CString::new(s).ok());
    let (n, v) = (c(node), c(service.filter(|s| !s.is_empty())));
    let ptr = |c: &Option<std::ffi::CString>| c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    // SAFETY: getaddrinfo's list is read and then freed once.
    unsafe {
        let mut h: libc::addrinfo = std::mem::zeroed();
        if let Some([fl, fa, k, p]) = hint {
            h.ai_flags = fl & 0xd0f;
            h.ai_family = family_in(fa);
            h.ai_socktype = k;
            h.ai_protocol = p;
        }
        let mut res = std::ptr::null_mut();
        let e = libc::getaddrinfo(ptr(&n), ptr(&v), &h, &mut res);
        trace!("net", "resolve {node:?} {service:?}: {e}");
        if e != 0 {
            return Err(eai(e));
        }
        let mut out = Vec::new();
        let mut p = res;
        while let Some(a) = p.as_ref() {
            if a.ai_family == libc::AF_INET || a.ai_family == libc::AF_INET6 {
                let mut s = empty();
                std::ptr::copy_nonoverlapping(a.ai_addr.cast::<u8>(), (&mut s.0 as *mut libc::sockaddr_storage).cast(), a.ai_addrlen as usize);
                s.1 = a.ai_addrlen;
                out.push(Found {
                    flags: a.ai_flags & 0xf, family: family_out(a.ai_family) as i32,
                    // Without a hint Windows reports each address once, untyped.
                    kind: if h.ai_socktype == 0 { 0 } else { a.ai_socktype }, protocol: if h.ai_socktype == 0 { 0 } else { a.ai_protocol },
                    name: (!a.ai_canonname.is_null()).then(|| std::ffi::CStr::from_ptr(a.ai_canonname).to_string_lossy().into_owned()),
                    addr: addr_bytes(&s),
                });
            }
            p = a.ai_next;
        }
        libc::freeaddrinfo(res);
        let mut seen: Vec<(i32, Vec<u8>)> = Vec::new();
        out.retain(|f| { let k = (f.kind, f.addr.clone()); let new = !seen.contains(&k); if new { seen.push(k) } new });
        if out.is_empty() { Err(11001) } else { Ok(out) }
    }
}

/// Builds the linked list. `ex` is the ADDRINFOEX layout, which has three
/// more fields before the link.
unsafe fn list(v: &[Found], wide_names: bool, ex: bool) -> usize {
    let mut head = 0;
    for f in v.iter().rev() {
        let name: Vec<u8> = match &f.name {
            Some(n) if wide_names => to_wide(n).iter().flat_map(|c| c.to_le_bytes()).collect(),
            Some(n) => n.bytes().chain([0]).collect(),
            None => vec![],
        };
        let p = heap::alloc(72 + 32 + name.len(), true);
        if p == 0 { return head }
        for (i, x) in [f.flags, f.family, f.kind, f.protocol].iter().enumerate() { *((p + 4 * i) as *mut i32) = *x }
        *((p + 16) as *mut usize) = f.addr.len();
        *((p + 24) as *mut usize) = if name.is_empty() { 0 } else { p + 104 };
        *((p + 32) as *mut usize) = p + 72;
        std::ptr::copy_nonoverlapping(f.addr.as_ptr(), (p + 72) as *mut u8, f.addr.len());
        std::ptr::copy_nonoverlapping(name.as_ptr(), (p + 104) as *mut u8, name.len());
        *((p + if ex { 64 } else { 40 }) as *mut usize) = head;
        head = p;
    }
    head
}

unsafe fn unlist(mut p: usize, link: usize) {
    while p != 0 {
        let n = *((p + link) as *const usize);
        heap::free(p);
        p = n;
    }
}

struct Query { node: Option<String>, service: Option<String>, hint: Option<[i32; 4]>, out: usize, ov: usize, routine: usize }

unsafe extern "win64" fn resolve_later(p: usize) -> u32 {
    let q = Box::from_raw(p as *mut Query);
    let r = lookup(q.node.as_deref(), q.service.as_deref(), q.hint);
    let e = match r { Ok(v) => { *(q.out as *mut usize) = list(&v, true, true); 0 } Err(e) => e };
    let ov = q.ov as *mut Overlapped;
    let ev = (*ov).event;
    AtomicUsize::from_ptr(std::ptr::addr_of_mut!((*ov).internal)).store(e as usize, Release);
    if q.routine != 0 {
        abi::call_pe(q.routine, e as usize, 0, q.ov, 0);
    } else if let Some(o) = object::get(ev) {
        set(&o);
    }
    0
}

unsafe fn opt_wide(p: *const u16) -> Option<String> { (!p.is_null()).then(|| wide(p)) }
unsafe fn opt_narrow(p: *const i8) -> Option<String> { (!p.is_null()).then(|| narrow(p)) }

/// Runs poll() over (socket, events) pairs; returns what is ready.
unsafe fn poll(v: &[(usize, i16)], ms: i32) -> Result<Vec<i16>, u32> {
    let mut keep = Vec::new();
    let mut p = Vec::new();
    for (h, e) in v {
        let Some(o) = object::get(*h) else { return Err(10038) };
        let Some(s) = sock(&o) else { return Err(10038) };
        p.push(libc::pollfd { fd: s.fd.as_raw_fd(), events: *e, revents: 0 });
        keep.push(o);
    }
    let until = (ms >= 0).then(|| Instant::now() + Duration::from_millis(ms as u64));
    loop {
        let left = until.map_or(-1, |u| u.saturating_duration_since(Instant::now()).as_millis() as i32);
        let r = libc::poll(p.as_mut_ptr(), p.len() as u32, left);
        if r >= 0 {
            // A connection that failed hangs up, but only the socket's error
            // tells it from one that ended.
            for (p, o) in p.iter_mut().zip(&keep) {
                let s = sock(o).unwrap();
                if p.revents & libc::POLLHUP == 0 { continue }
                if s.connecting.load(SeqCst) && connected(s).is_some() { s.connecting.store(false, SeqCst) }
                if s.failure.load(SeqCst) != 0 { p.revents |= libc::POLLERR }
            }
            return Ok(p.iter().map(|p| p.revents).collect());
        }
        if last() != libc::EINTR { return Err(wsa(last())) }
    }
}

unsafe fn protocol_info(s: &Socket, p: *mut u8) {
    std::ptr::write_bytes(p, 0, 628);
    let w = |o: usize, v: i32| (p.add(o) as *mut i32).write_unaligned(v);
    w(0, if s.kind == 1 { 0x20066 } else { 0x20609 });
    w(40, 1);
    w(76, 2);
    w(80, s.family);
    w(84, if s.family == 23 { 28 } else { 16 });
    w(88, 16);
    w(92, s.kind);
    w(96, if s.protocol != 0 { s.protocol } else if s.kind == 1 { 6 } else { 17 });
}

thread_local! {
    /// Results of the old lookup calls live until the next one.
    static HOSTENT: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// struct hostent for IPv4 addresses.
fn hostent(name: &str, addrs: &[[u8; 4]]) -> usize {
    HOSTENT.with_borrow_mut(|b| {
        let n = addrs.len();
        let words = 4 + 1 + n + 1 + n + name.len() / 8 + 1;
        *b = vec![0; words];
        let p = b.as_mut_ptr() as usize;
        let (alias, table, data) = (p + 32, p + 40, p + 40 + 8 * (n + 1));
        // SAFETY: all offsets are inside the `words` just allocated.
        unsafe {
            *(p as *mut usize) = data + 8 * n;
            *((p + 8) as *mut usize) = alias;
            *((p + 16) as *mut [u16; 2]) = [2, 4];
            *((p + 24) as *mut usize) = table;
            for (i, a) in addrs.iter().enumerate() {
                *((data + 8 * i) as *mut [u8; 4]) = *a;
                *((table + 8 * i) as *mut usize) = data + 8 * i;
            }
            std::ptr::copy_nonoverlapping(name.as_ptr(), (data + 8 * n) as *mut u8, name.len());
        }
        p
    })
}

unsafe fn accept_on(h: usize, a: usize, n: *mut i32) -> Result<usize, u32> {
    let o = object::get(h).ok_or(10038u32)?;
    let s = sock(&o).ok_or(10038u32)?;
    loop {
        let mut from = empty();
        let r = libc::accept4(s.fd.as_raw_fd(), (&mut from.0 as *mut libc::sockaddr_storage).cast(), &mut from.1, libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC);
        rearm(s, FD_ACCEPT);
        if r >= 0 {
            addr_out(&from, a, n);
            let c = adopt(r, s.family, s.kind, s.protocol);
            if s.nonblocking.load(SeqCst) {
                sock(&object::get(c).unwrap()).unwrap().nonblocking.store(true, SeqCst);
            }
            return Ok(c);
        }
        let e = last();
        if e != libc::EAGAIN && e != libc::EINTR { return Err(wsa(e)) }
        if s.nonblocking.load(SeqCst) { return Err(10035) }
        if !block(s, false, None) { return Err(10004) }
    }
}

unsafe fn connect_to(h: usize, a: usize, n: i32) -> i32 {
    open!(h, o, s);
    let Some(to) = addr_in(a, n) else { return bad(10014) };
    trace!("net", "connect {h:#x} to {}", show(&to));
    s.failure.store(0, SeqCst);
    // Before the call: on this machine the answer can be there before it returns.
    s.connecting.store(true, SeqCst);
    let r = libc::connect(s.fd.as_raw_fd(), (&to.0 as *const libc::sockaddr_storage).cast(), to.1);
    let e = if r == 0 { 0 } else { last() };
    // Within one machine the outcome can be there at once. A program that does
    // not wait is still told to, and gets the outcome as an event.
    let early = s.kind == libc::SOCK_STREAM && s.family != libc::AF_UNIX && s.nonblocking.load(SeqCst)
        && matches!(e, 0 | libc::ECONNREFUSED | libc::ECONNRESET);
    if early {
        s.failure.store(e, SeqCst);
    } else if e == 0 {
        s.connecting.store(false, SeqCst);
        rearm(s, u32::MAX);
        return 0;
    } else if e != libc::EINPROGRESS {
        s.connecting.store(false, SeqCst);
        return bad(wsa(e));
    }
    if s.nonblocking.load(SeqCst) {
        rearm(s, u32::MAX);
        // Already armed for FD_CONNECT: ask the kernel now.
        let q = s.queues.lock().unwrap();
        arm(s, &q);
        return bad(10035);
    }
    loop {
        if let Some(r) = connected(s) {
            s.connecting.store(false, SeqCst);
            return match r { Ok(()) => 0, Err(e) => bad(wsa(e)) };
        }
        if !block(s, true, None) { return bad(10004) }
    }
}

unsafe fn ioctl(h: usize, code: u32, input: usize, n: u32, out: usize, cap: u32, got: *mut u32) -> i32 {
    open!(h, o, s);
    if !got.is_null() { *got = 0 }
    let give = |b: &[u8]| -> i32 {
        if (cap as usize) < b.len() { return bad(10014) }
        std::ptr::copy_nonoverlapping(b.as_ptr(), out as *mut u8, b.len());
        if !got.is_null() { *got = b.len() as u32 }
        0
    };
    match code {
        0x8004_667e if n >= 4 => {
            let on = *(input as *const u32) != 0;
            if !on && s.queues.lock().unwrap().watch.mask != 0 { return bad(10022) }
            s.nonblocking.store(on, SeqCst);
            0
        }
        0x4004_667f => {
            let mut v = 0i32;
            if libc::ioctl(s.fd.as_raw_fd(), libc::FIONREAD, &mut v) != 0 { return bad(wsa(last())) }
            give(&v.to_le_bytes())
        }
        0xc800_0006 if n >= 16 => {
            let name = match (*(input as *const Guid)).a {
                0xb536_7df1 => "AcceptEx",
                0xb536_7df2 => "GetAcceptExSockaddrs",
                0x25a2_07b9 => "ConnectEx",
                0x7fda_2e11 => "DisconnectEx",
                0xf689_d7c8 => "WSARecvMsg",
                0xa441_e712 => "WSASendMsg",
                _ => { trace!("probes", "socket extension {} is not there", *(input as *const Guid)); return bad(10045) }
            };
            let dll = if name == "WSASendMsg" { "ws2_32.dll" } else { "mswsock.dll" };
            let t = crate::registry::table();
            give(&t.address(t.find(dll, name).unwrap()).to_le_bytes())
        }
        0x9800_0004 if n >= 12 => {
            let [on, idle, step] = *(input as *const [u32; 3]);
            let set = |l, n, v: u32| libc::setsockopt(s.fd.as_raw_fd(), l, n, (&v as *const u32).cast(), 4);
            set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, (on != 0) as u32);
            if on != 0 {
                set(6, libc::TCP_KEEPIDLE, (idle / 1000).max(1));
                set(6, libc::TCP_KEEPINTVL, (step / 1000).max(1));
            }
            0
        }
        // Whether ICMP errors surface on UDP sockets: unconnected sockets on
        // FreeBSD never see them, which is what callers turn this off for.
        0x9800_000c | 0x9800_000f => 0,
        // SIO_BASE_HANDLE
        0x4800_0022 => give(&h.to_le_bytes()),
        // SIO_IDEAL_SEND_BACKLOG_QUERY
        0x4004_747b => give(&0x10000u32.to_le_bytes()),
        c => { warn_once!("socket control {c:#x} is not supported"); bad(10045) }
    }
}

api! { exports "ws2_32.dll";
    [full] fn WSAStartup(v: u16, p: *mut u8) -> i32 {
        if p.is_null() { return 10014 }
        std::ptr::write_bytes(p, 0, 408);
        let v = if v & 0xff > 2 || v & 0xff == 2 && v >> 8 > 2 { 0x202 } else { v };
        *(p as *mut [u16; 2]) = [v, 0x202];
        0
    }
    [full] fn WSACleanup() -> i32 { 0 }
    [full] fn WSAGetLastError() -> u32 { teb::last_error() }
    [full] fn WSASetLastError(e: u32) { teb::set_last_error(e) }
    [full] fn htonl(v: u32) -> u32 { v.swap_bytes() }
    [full] fn ntohl(v: u32) -> u32 { v.swap_bytes() }
    [full] fn htons(v: u16) -> u16 { v.swap_bytes() }
    [full] fn ntohs(v: u16) -> u16 { v.swap_bytes() }
    [full] fn WSAHtonl(_s: usize, v: u32, out: *mut u32) -> i32 { *out = v.swap_bytes(); 0 }
    [full] fn WSANtohl(_s: usize, v: u32, out: *mut u32) -> i32 { *out = v.swap_bytes(); 0 }
    [full] fn WSANtohs(_s: usize, v: u16, out: *mut u16) -> i32 { *out = v.swap_bytes(); 0 }

    [full] fn socket(f: i32, k: i32, p: i32) -> usize { create(f, k, p) }
    [partial "sockets cannot be received from another process"] fn WSASocketW(f: i32, k: i32, p: i32, info: usize, _g: u32, _fl: u32) -> usize {
        if info != 0 && *((info + 40) as *const u32) == 0x584f_544e {
            // Made by our WSADuplicateSocketW in this process.
            let Some(o) = object::get(*((info + 60) as *const u32) as usize) else { bad(10038); return usize::MAX };
            return object::insert(o);
        }
        create(f, k, p)
    }
    [partial "sockets cannot be received from another process"] fn WSASocketA(f: i32, k: i32, p: i32, info: usize, g: u32, fl: u32) -> usize { WSASocketW(f, k, p, info, g, fl) }
    [partial "only within this process"] fn WSADuplicateSocketW(h: usize, pid: u32, info: *mut u8) -> i32 {
        open!(h, _o, s);
        if pid != libc::getpid() as u32 { return bad(10045) }
        protocol_info(s, info);
        (info.add(40) as *mut u32).write_unaligned(0x584f_544e);
        (info.add(60) as *mut u32).write_unaligned(h as u32);
        0
    }
    [full] fn closesocket(h: usize) -> i32 {
        open!(h, o, s);
        // Operations end when the last handle goes; duplicates are rare
        // enough that the first close ends them here.
        s.closed.store(true, SeqCst);
        let polls = { let mut q = s.queues.lock().unwrap(); q.watch = Watch::default(); afd::closed(&mut q.polls) };
        afd::answer(polls, 0);
        cancel_on(&o, s, 0);
        object::close(h);
        trace!("net", "close {h:#x}");
        0
    }
    [full] fn bind(h: usize, a: usize, n: i32) -> i32 {
        open!(h, _o, s);
        let Some(a) = addr_in(a, n) else { return bad(10014) };
        // Windows gives a port again while finished connections of its last
        // owner linger. Here that takes this option, which still refuses a
        // port somebody listens on.
        if s.kind == libc::SOCK_STREAM && s.family != libc::AF_UNIX {
            let on = 1i32;
            libc::setsockopt(s.fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR, (&on as *const i32).cast(), 4);
        }
        if libc::bind(s.fd.as_raw_fd(), (&a.0 as *const libc::sockaddr_storage).cast(), a.1) != 0 { return bad(wsa(last())) }
        if s.kind == libc::SOCK_DGRAM { rearm(s, FD_READ | FD_WRITE) }
        0
    }
    [full] fn listen(h: usize, n: i32) -> i32 {
        open!(h, _o, s);
        if libc::listen(s.fd.as_raw_fd(), if n == i32::MAX { -1 } else { n }) != 0 { return bad(wsa(last())) }
        s.listening.store(true, SeqCst);
        let mut q = s.queues.lock().unwrap();
        q.watch.armed |= FD_ACCEPT;
        arm(s, &q);
        0
    }
    [full] fn accept(h: usize, a: usize, n: *mut i32) -> usize { accept_on(h, a, n).unwrap_or_else(|e| { bad(e); usize::MAX }) }
    [partial "a condition function is refused"] fn WSAAccept(h: usize, a: usize, n: *mut i32, cond: usize, _d: usize) -> usize {
        no_routine(cond, "WSAAccept");
        accept(h, a, n)
    }
    [full] fn connect(h: usize, a: usize, n: i32) -> i32 { connect_to(h, a, n) }
    [partial "caller data and service quality are ignored, as TCP does"] fn WSAConnect(h: usize, a: usize, n: i32, _d: usize, _e: usize, _q: usize, _g: usize) -> i32 { connect_to(h, a, n) }
    [full] fn shutdown(h: usize, how: i32) -> i32 { open!(h, _o, s); if libc::shutdown(s.fd.as_raw_fd(), how) == 0 { 0 } else { bad(wsa(last())) } }
    [full] fn getsockname(h: usize, p: usize, n: *mut i32) -> i32 {
        open!(h, _o, s);
        let mut a = empty();
        if libc::getsockname(s.fd.as_raw_fd(), (&mut a.0 as *mut libc::sockaddr_storage).cast(), &mut a.1) != 0 { return bad(wsa(last())) }
        // Windows refuses until the socket is bound or connected.
        if addr_bytes(&a)[2..].iter().all(|b| *b == 0) { return bad(10022) }
        if addr_out(&a, p, n) { 0 } else { bad(10014) }
    }
    [full] fn getpeername(h: usize, p: usize, n: *mut i32) -> i32 {
        open!(h, _o, s);
        let mut a = empty();
        if libc::getpeername(s.fd.as_raw_fd(), (&mut a.0 as *mut libc::sockaddr_storage).cast(), &mut a.1) != 0 { return bad(wsa(last())) }
        if addr_out(&a, p, n) { 0 } else { bad(10014) }
    }

    [full] fn send(h: usize, p: usize, n: i32, fl: i32) -> i32 { let mut c = 0; let b = [n as usize, p]; if WSASend(h, b.as_ptr() as usize, 1, &mut c, fl as u32, 0, 0) == 0 { c as i32 } else { -1 } }
    [full] fn sendto(h: usize, p: usize, n: i32, fl: i32, to: usize, tn: i32) -> i32 { let mut c = 0; let b = [n as usize, p]; if WSASendTo(h, b.as_ptr() as usize, 1, &mut c, fl as u32, to, tn, 0, 0) == 0 { c as i32 } else { -1 } }
    [full] fn recv(h: usize, p: usize, n: i32, fl: i32) -> i32 { recvfrom(h, p, n, fl, 0, std::ptr::null_mut()) }
    [full] fn recvfrom(h: usize, p: usize, n: i32, fl: i32, from: usize, fln: *mut i32) -> i32 { let mut c = 0; let b = [n as usize, p]; if WSARecvFrom(h, b.as_ptr() as usize, 1, &mut c, &mut (fl as u32), from, fln, 0, 0) == 0 { c as i32 } else { -1 } }
    [partial "completion routines stop with a report"] fn WSASend(h: usize, b: usize, n: u32, c: *mut u32, fl: u32, ov: usize, f: usize) -> i32 { WSASendTo(h, b, n, c, fl, 0, 0, ov, f) }
    [partial "completion routines stop with a report"] fn WSASendTo(h: usize, b: usize, n: u32, c: *mut u32, _fl: u32, to: usize, tn: i32, ov: usize, f: usize) -> i32 {
        no_routine(f, "WSASendTo");
        open!(h, o, s);
        let to = if to == 0 || s.kind == libc::SOCK_STREAM { None } else { match addr_in(to, tn) { Some(a) => Some(a), None => return bad(10014) } };
        perform(&o, s, Kind::Send { bufs: iov(b, n), to, done: 0 }, ov, c)
    }
    [partial "completion routines stop with a report"] fn WSARecv(h: usize, b: usize, n: u32, c: *mut u32, fl: *mut u32, ov: usize, f: usize) -> i32 { WSARecvFrom(h, b, n, c, fl, 0, std::ptr::null_mut(), ov, f) }
    [partial "completion routines stop with a report"] fn WSARecvFrom(h: usize, b: usize, n: u32, c: *mut u32, fl: *mut u32, from: usize, fln: *mut i32, ov: usize, f: usize) -> i32 {
        no_routine(f, "WSARecvFrom");
        open!(h, o, s);
        let flags = recv_flags(if fl.is_null() { 0 } else { *fl });
        perform(&o, s, Kind::Recv { bufs: iov(b, n), flags, from, len: fln as usize, msg: 0 }, ov, c)
    }
    [partial "control data is refused"] fn WSASendMsg(h: usize, m: usize, _fl: u32, c: *mut u32, ov: usize, f: usize) -> i32 {
        no_routine(f, "WSASendMsg");
        open!(h, o, s);
        if *((m + 32) as *const u32) != 0 { warn_once!("WSASendMsg with control data is not supported"); return bad(10045) }
        let name = *(m as *const usize);
        let to = if name == 0 { None } else { addr_in(name, *((m + 8) as *const i32)) };
        perform(&o, s, Kind::Send { bufs: iov(*((m + 16) as *const usize), *((m + 24) as *const u32)), to, done: 0 }, ov, c)
    }
    [full] fn WSAGetOverlappedResult(h: usize, ov: *const Overlapped, n: *mut u32, wait: i32, fl: *mut u32) -> i32 {
        let st = || AtomicUsize::from_ptr(std::ptr::addr_of!((*ov).internal) as *mut usize).load(Acquire);
        while st() == 0x103 {
            if wait == 0 { bad(996); return 0 }
            let ev = (*ov).event & !1;
            super::sync::WaitForSingleObject(if ev != 0 { ev } else { h }, 50);
        }
        *n = (*ov).high as u32;
        if !fl.is_null() { *fl = 0 }
        let s = st() as u32;
        if s == 0 { 1 } else { bad(status_to_wsa(s)); 0 }
    }

    [full] fn ioctlsocket(h: usize, code: u32, p: usize) -> i32 { ioctl(h, code, p, 4, p, 4, std::ptr::null_mut()) }
    [partial "the codes Studio uses"] fn WSAIoctl(h: usize, code: u32, i: usize, n: u32, o: usize, cap: u32, got: *mut u32, _ov: usize, f: usize) -> i32 { no_routine(f, "WSAIoctl"); ioctl(h, code, i, n, o, cap, got) }
    [partial "the options Studio uses"] fn getsockopt(h: usize, level: i32, name: i32, p: usize, n: *mut i32) -> i32 {
        open!(h, _o, s);
        if level == 0xffff {
            match name {
                0x1005 | 0x1006 if *n >= 4 => { *(p as *mut u32) = s.timeouts[(name == 0x1005) as usize].load(Relaxed); *n = 4; return 0 }
                0x2005 if *n >= 628 => { protocol_info(s, p as *mut u8); *n = 628; return 0 }
                0x80 if *n >= 4 => {
                    let (mut l, mut z) = ([0i32; 2], 8);
                    libc::getsockopt(s.fd.as_raw_fd(), level, name, l.as_mut_ptr().cast(), &mut z);
                    *(p as *mut [u16; 2]) = [(l[0] != 0) as u16, l[1] as u16];
                    *n = 4;
                    return 0;
                }
                0x700c if *n >= 4 => { *(p as *mut i32) = if has_peer(s) { 0 } else { -1 }; return 0 }
                _ => {}
            }
        }
        match option(level, name) {
            Ok(Some((l, k))) => {
                let (mut v, mut z) = (0i32, 4u32);
                if (level, name) == (0xffff, 0x1007) { v = error(s) }
                else if libc::getsockopt(s.fd.as_raw_fd(), l, k, (&mut v as *mut i32).cast(), &mut z) != 0 { return bad(wsa(last())) }
                if (level, name) == (0xffff, 0x1007) { v = if v == 0 { 0 } else { wsa(v) as i32 } }
                else if level == 0xffff && name < 0x1000 { v = (v != 0) as i32 }
                let k = (*n).clamp(0, 4) as usize;
                std::ptr::copy_nonoverlapping(v.to_le_bytes().as_ptr(), p as *mut u8, k);
                *n = k as i32;
                0
            }
            Ok(None) => { *(p as *mut i32) = 0; 0 }
            Err(e) => { warn_once!("socket option {level:#x}/{name:#x} is not supported"); bad(e) }
        }
    }
    [partial "the options Studio uses"] fn setsockopt(h: usize, level: i32, name: i32, p: usize, n: i32) -> i32 {
        open!(h, _o, s);
        if level == 0xffff && matches!(name, 0x1005 | 0x1006) && n >= 4 {
            s.timeouts[(name == 0x1005) as usize].store(*(p as *const u32), Relaxed);
            return 0;
        }
        let fd = s.fd.as_raw_fd();
        let r = match option(level, name) {
            Ok(None) => return 0,
            Err(e) => { warn_once!("socket option {level:#x}/{name:#x} is not supported"); return bad(e) }
            Ok(Some((l, k))) => match (level, name) {
                (0xffff, 0x80) => { let v = *(p as *const [u16; 2]); let v = [v[0] as i32, v[1] as i32]; libc::setsockopt(fd, l, k, v.as_ptr().cast(), 8) }
                // SO_REUSEADDR on Windows lets several sockets share a port.
                (0xffff, 4) => { libc::setsockopt(fd, l, libc::SO_REUSEPORT, p as *const _, 4); libc::setsockopt(fd, l, k, p as *const _, 4) }
                // SO_SNDBUF and SO_RCVBUF. Windows takes any size, FreeBSD
                // refuses what is over kern.ipc.maxsockbuf: give the most.
                (0xffff, 0x1001 | 0x1002) => {
                    let mut v = *(p as *const i32);
                    loop {
                        let r = libc::setsockopt(fd, l, k, (&v as *const i32).cast(), 4);
                        if r == 0 || last() != libc::ENOBUFS || v < 8192 { break r }
                        v -= v / 8;
                    }
                }
                _ if n == 1 => { let v = *(p as *const u8) as i32; libc::setsockopt(fd, l, k, (&v as *const i32).cast(), 4) }
                _ => libc::setsockopt(fd, l, k, p as *const _, n as u32),
            },
        };
        if r == 0 { 0 } else { bad(wsa(last())) }
    }

    [full] fn __WSAFDIsSet(h: usize, set: usize) -> i32 {
        let n = *(set as *const u32) as usize;
        std::slice::from_raw_parts((set + 8) as *const usize, n).contains(&h) as i32
    }
    [full] fn select(_n: i32, r: usize, w: usize, e: usize, t: *const [i32; 2]) -> i32 {
        let sets = [(r, libc::POLLIN), (w, libc::POLLOUT), (e, libc::POLLPRI)];
        let read = |p: usize| if p == 0 { vec![] } else { std::slice::from_raw_parts((p + 8) as *const usize, *(p as *const u32) as usize).to_vec() };
        let v: Vec<(usize, i16)> = sets.iter().flat_map(|(p, f)| read(*p).into_iter().map(|h| (h, *f))).collect();
        if v.is_empty() { return bad(10022) }
        let ms = if t.is_null() { -1 } else { ((*t)[0] as i64 * 1000 + ((*t)[1] as i64 + 999) / 1000).min(i32::MAX as i64) as i32 };
        let got = match poll(&v, ms) { Ok(g) => g, Err(e) => return bad(e) };
        let (mut i, mut total) = (0, 0);
        for (k, (p, f)) in sets.iter().enumerate() {
            if *p == 0 { continue }
            let old = read(*p);
            let mut n = 0;
            for h in old {
                let g = got[i];
                i += 1;
                // A failed connection shows up in the exception set only.
                let failed = g & libc::POLLHUP != 0 && g & libc::POLLERR != 0;
                let hit = match k { 0 => g & (f | libc::POLLHUP | libc::POLLERR) != 0, 1 => g & (f | libc::POLLERR) != 0 && !failed, _ => g & f != 0 || failed };
                if hit { *((*p + 8 + 8 * n) as *mut usize) = h; n += 1 }
            }
            *(*p as *mut u32) = n as u32;
            total += n as i32;
        }
        total
    }
    [full] fn WSAPoll(p: usize, n: u32, ms: i32) -> i32 {
        // POLLRDNORM 0x100, POLLRDBAND 0x200, POLLWRNORM 0x10; errors 1, 2, 4.
        let at = |i: usize| (p + 16 * i) as *mut usize;
        let ev = |i: usize| (p + 16 * i + 8) as *mut [i16; 2];
        let mut idx = Vec::new();
        let mut v = Vec::new();
        for i in 0..n as usize {
            (*ev(i))[1] = 0;
            if *at(i) == usize::MAX { continue }
            let e = (*ev(i))[0];
            let mut f = 0;
            if e & 0x100 != 0 { f |= libc::POLLIN }
            if e & 0x200 != 0 { f |= libc::POLLPRI }
            if e & 0x10 != 0 { f |= libc::POLLOUT }
            if object::get(*at(i)).is_none() { (*ev(i))[1] = 4; continue }
            idx.push(i);
            v.push((*at(i), f));
        }
        let got = match poll(&v, ms) { Ok(g) => g, Err(e) => return bad(e) };
        for (i, g) in idx.into_iter().zip(got) {
            let mut r = 0;
            if g & libc::POLLIN != 0 { r |= 0x100 }
            if g & libc::POLLPRI != 0 { r |= 0x200 }
            if g & libc::POLLOUT != 0 { r |= 0x10 }
            if g & libc::POLLERR != 0 { r |= 1 }
            if g & libc::POLLHUP != 0 { r |= 2 }
            if g & libc::POLLNVAL != 0 { r |= 4 }
            (*ev(i))[1] = r;
        }
        (0..n as usize).filter(|i| (*ev(*i))[1] != 0).count() as i32
    }

    [full] fn WSACreateEvent() -> usize { object::insert(Object::new(State::Event { manual: true, set: false })) }
    [full] fn WSACloseEvent(h: usize) -> i32 { if object::close(h) { 1 } else { bad(6); 0 } }
    [full] fn WSASetEvent(h: usize) -> i32 { super::sync::SetEvent(h) }
    [full] fn WSAResetEvent(h: usize) -> i32 { super::sync::ResetEvent(h) }
    [full cb] fn WSAWaitForMultipleEvents(n: u32, h: *const usize, all: i32, ms: u32, alertable: i32) -> u32 { super::sync::WaitForMultipleObjectsEx(n, h, all, ms, alertable) }
    [full] fn WSAEventSelect(h: usize, ev: usize, mask: u32) -> i32 {
        open!(h, o, s);
        let e = if ev == 0 { None } else { match object::get(ev) { Some(e) => Some(e), None => return bad(10022) } };
        watch(&o, s, h, if e.is_some() { mask } else { 0 }, e, (0, 0));
        0
    }
    [full] fn WSAAsyncSelect(h: usize, wnd: usize, msg: u32, mask: u32) -> i32 { open!(h, o, s); watch(&o, s, h, mask, None, (wnd, msg)); 0 }
    [full] fn WSAEnumNetworkEvents(h: usize, ev: usize, out: *mut u32) -> i32 {
        open!(h, _o, s);
        let mut q = s.queues.lock().unwrap();
        if ev != 0 { super::sync::ResetEvent(ev); }
        *out = std::mem::take(&mut q.watch.seen);
        let e = std::mem::take(&mut q.watch.errors);
        std::ptr::copy_nonoverlapping(e.as_ptr(), out.add(1), 10);
        0
    }

    [full] fn getaddrinfo(n: *const i8, v: *const i8, hint: *const [i32; 4], out: *mut usize) -> i32 {
        *out = 0;
        match lookup(opt_narrow(n).as_deref(), opt_narrow(v).as_deref(), hint.as_ref().copied()) { Ok(l) => { *out = list(&l, false, false); 0 } Err(e) => { bad(e as u32); e } }
    }
    [full] fn GetAddrInfoW(n: *const u16, v: *const u16, hint: *const [i32; 4], out: *mut usize) -> i32 {
        *out = 0;
        match lookup(opt_wide(n).as_deref(), opt_wide(v).as_deref(), hint.as_ref().copied()) { Ok(l) => { *out = list(&l, true, false); 0 } Err(e) => { bad(e as u32); e } }
    }
    [full] fn freeaddrinfo(p: usize) { unlist(p, 40) }
    [full] fn FreeAddrInfoW(p: usize) { unlist(p, 40) }
    [full] fn FreeAddrInfoExW(p: usize) { unlist(p, 64) }
    [partial "always uses the system resolver; the timeout is the resolver's"] fn GetAddrInfoExW(n: *const u16, v: *const u16, _space: u32, _provider: usize, hint: *const [i32; 4], out: *mut usize, _timeout: usize, ov: *mut Overlapped, routine: usize, handle: *mut usize) -> i32 {
        *out = 0;
        let q = Query { node: opt_wide(n), service: opt_wide(v), hint: hint.as_ref().copied(), out: out as usize, ov: ov as usize, routine };
        if ov.is_null() {
            return match lookup(q.node.as_deref(), q.service.as_deref(), q.hint) { Ok(l) => { *out = list(&l, true, true); 0 } Err(e) => { bad(e as u32); e } };
        }
        (*ov).internal = 0x103;
        if !handle.is_null() { *handle = ov as usize }
        if super::thread::spawn(resolve_later as usize, Box::into_raw(Box::new(q)) as usize, 0, false).is_none() { return 8 }
        bad(997);
        997
    }
    [partial "the lookup runs to its end; the caller is told it is too late to cancel"] fn GetAddrInfoExCancel(_h: *mut usize) -> i32 { 6 }
    [full] fn GetAddrInfoExOverlappedResult(ov: *const Overlapped) -> i32 { let s = AtomicUsize::from_ptr(std::ptr::addr_of!((*ov).internal) as *mut usize).load(Acquire) as i32; if s == 0x103 { 10036 } else { s } }
    [partial "numeric unless a name is asked for and found"] fn getnameinfo(a: usize, n: i32, host: *mut u8, hn: u32, serv: *mut u8, sn: u32, fl: i32) -> i32 {
        let Some(a) = addr_in(a, n) else { return bad(10014).max(10014) };
        // NI_NOFQDN 1, NUMERICHOST 2, NAMEREQD 4, NUMERICSERV 8, DGRAM 16 are
        // the same bits on both systems.
        let e = libc::getnameinfo((&a.0 as *const libc::sockaddr_storage).cast(), a.1, host.cast(), hn as _, serv.cast(), sn as _, fl & 31);
        eai(e)
    }
    [full] fn gethostname(p: *mut u8, n: i32) -> i32 {
        let name = super::system::env("COMPUTERNAME").unwrap_or_default();
        if give_narrow(&name, p, n as u32) >= n as u32 { bad(10014) } else { 0 }
    }
    [full] fn gethostbyname(n: *const i8) -> usize {
        let n = narrow(n);
        match lookup(Some(&n), None, Some([0, 2, 1, 0])) {
            Ok(l) => hostent(&n, &l.iter().map(|f| [f.addr[4], f.addr[5], f.addr[6], f.addr[7]]).collect::<Vec<_>>()),
            Err(e) => { bad(e as u32); 0 }
        }
    }
    [full] fn inet_addr(p: *const i8) -> u32 { inet_addr_native(p.cast()) }
    [full] fn inet_ntoa(a: u32) -> usize {
        thread_local! { static T: std::cell::Cell<[u8; 16]> = const { std::cell::Cell::new([0; 16]) } }
        T.with(|t| { let s = std::net::Ipv4Addr::from(a.to_le_bytes()).to_string(); give_narrow(&s, t.as_ptr().cast(), 16); t.as_ptr() as usize })
    }
    [full] fn inet_ntop(f: i32, a: *const u8, out: *mut u8, n: usize) -> usize {
        let s = match f {
            2 => std::net::Ipv4Addr::from(*(a as *const [u8; 4])).to_string(),
            23 => std::net::Ipv6Addr::from(*(a as *const [u8; 16])).to_string(),
            _ => { bad(10047); return 0 }
        };
        if give_narrow(&s, out, n as u32) as usize >= n { bad(87); 0 } else { out as usize }
    }
    [full] fn inet_pton(f: i32, s: *const i8, out: *mut u8) -> i32 {
        let s = narrow(s);
        match f {
            2 => s.parse::<std::net::Ipv4Addr>().map_or(0, |a| { *(out as *mut [u8; 4]) = a.octets(); 1 }),
            23 => s.parse::<std::net::Ipv6Addr>().map_or(0, |a| { *(out as *mut [u8; 16]) = a.octets(); 1 }),
            _ => bad(10047),
        }
    }
    [full] fn WSAAddressToStringW(a: usize, n: u32, _info: usize, out: *mut u16, len: *mut u32) -> i32 {
        let Some(a) = addr_in(a, n as i32) else { return bad(10014) };
        let s = show(&a);
        let need = s.len() as u32 + 1;
        if *len < need { *len = need; return bad(10014) }
        give_wide(&s, out, *len);
        *len = need;
        0
    }
}

pub mod extensions {
    use super::*;

    api! { exports "mswsock.dll";
        [partial "does not wait for the first data"] fn AcceptEx(l: usize, a: usize, buf: usize, data: u32, local: u32, _remote: u32, got: *mut u32, ov: usize) -> i32 {
            let (Some(o), Some(into)) = (object::get(l), object::get(a)) else { bad(10038); return 0 };
            let (Some(s), Some(_)) = (sock(&o), sock(&into)) else { bad(10038); return 0 };
            if data != 0 { warn_once!("AcceptEx completes before the first data arrives") }
            (perform(&o, s, Kind::Accept { into, buf, data, local }, ov, got) == 0) as i32
        }
        [full] fn GetAcceptExSockaddrs(buf: usize, data: u32, local: u32, _remote: u32, l: *mut usize, ln: *mut i32, r: *mut usize, rn: *mut i32) {
            for (at, p, n) in [(data, l, ln), (data + local, r, rn)] {
                let a = buf + at as usize;
                *p = a;
                *n = if *(a as *const u16) == 23 { 28 } else { 16 };
            }
        }
        [full] fn ConnectEx(h: usize, a: usize, n: i32, buf: usize, len: u32, got: *mut u32, ov: usize) -> i32 {
            let Some(o) = object::get(h) else { bad(10038); return 0 };
            let Some(s) = sock(&o) else { bad(10038); return 0 };
            let Some(to) = addr_in(a, n) else { bad(10014); return 0 };
            trace!("net", "connect {h:#x} to {}", show(&to));
            s.connecting.store(true, SeqCst);
            if libc::connect(s.fd.as_raw_fd(), (&to.0 as *const libc::sockaddr_storage).cast(), to.1) != 0 && last() != libc::EINPROGRESS {
                s.connecting.store(false, SeqCst);
                bad(wsa(last()));
                return 0;
            }
            (perform(&o, s, Kind::Connect { buf, len: len as usize }, ov, got) == 0) as i32
        }
        [partial "the socket cannot be used again"] fn DisconnectEx(h: usize, ov: usize, flags: u32, _r: u32) -> i32 {
            let Some(o) = object::get(h) else { bad(10038); return 0 };
            let Some(s) = sock(&o) else { bad(10038); return 0 };
            if flags & 2 != 0 { bad(10045); return 0 }
            libc::shutdown(s.fd.as_raw_fd(), libc::SHUT_RDWR);
            if ov != 0 { finish(&o, ov, Ok(0), true) }
            1
        }
        [partial "control data is dropped"] fn WSARecvMsg(h: usize, m: usize, c: *mut u32, ov: usize, f: usize) -> i32 {
            no_routine(f, "WSARecvMsg");
            open!(h, o, s);
            let flags = recv_flags(*((m + 48) as *const u32));
            perform(&o, s, Kind::Recv { bufs: iov(*((m + 16) as *const usize), *((m + 24) as *const u32)), flags, from: *(m as *const usize), len: m + 8, msg: m }, ov, c)
        }
    }
}
