//! The device behind Windows sockets, as far as programs written in Rust use
//! it: they open `\Device\Afd` and ask it to post to a completion port once a
//! socket is readable or writable. Nothing documents this, but every such
//! program does it the same way.

use super::*;
use crate::dll::file::{self, Overlapped};
use crate::dll::ntdll::UnicodeString;
use crate::object::Body;
use crate::warn_once;

const RECEIVE: u32 = 1;
const SEND: u32 = 4;
const DISCONNECT: u32 = 8;
const ABORT: u32 = 0x10;
const LOCAL_CLOSE: u32 = 0x20;
const ACCEPT: u32 = 0x80;
const CONNECT_FAIL: u32 = 0x100;

const PENDING: u32 = 0x103;
const CANCELLED: u32 = 0xc000_0120;

/// An open handle of the device.
#[derive(Default)]
pub struct Device { pub link: Link }

/// A request that waits for its socket. The addresses are the program's and
/// stay valid until the request is answered.
pub struct Poll { device: Arc<Object>, status: usize, context: usize, out: usize, handle: usize, events: u32 }

/// Which kernel events the waiting requests need: readable, writable.
pub fn wanted(v: &[Poll]) -> (bool, bool) {
    let all = v.iter().fold(0, |a, p| a | p.events);
    (all & (RECEIVE | ACCEPT | DISCONNECT) != 0, all & SEND != 0)
}

/// What is true of a socket now, in the device's terms.
fn state(s: &Socket) -> u32 {
    let mut p = libc::pollfd { fd: s.fd.as_raw_fd(), events: libc::POLLIN | libc::POLLOUT | libc::POLLRDHUP, revents: 0 };
    // SAFETY: one entry, and no waiting.
    if unsafe { libc::poll(&mut p, 1, 0) } <= 0 { return 0 }
    let has = |f: i16| p.revents & f != 0;
    if s.connecting.load(SeqCst) {
        // The error stays with the socket: the program asks for it.
        if has(libc::POLLHUP | libc::POLLERR) { s.connecting.store(false, SeqCst); return CONNECT_FAIL | ABORT }
        if !has(libc::POLLOUT) { return 0 }
        s.connecting.store(false, SeqCst);
    }
    let mut e = 0;
    if has(libc::POLLIN) { e |= if s.listening.load(SeqCst) { ACCEPT } else { RECEIVE } }
    if has(libc::POLLOUT) { e |= SEND }
    if has(libc::POLLRDHUP | libc::POLLHUP) { e |= DISCONNECT }
    if has(libc::POLLERR) { e |= ABORT }
    e
}

/// Takes the requests that can be answered now off the list.
pub fn due(s: &Socket, v: &mut Vec<Poll>) -> Vec<(Poll, u32)> {
    if v.is_empty() { return vec![] }
    let now = state(s);
    take(v, |p| p.events & now)
}

/// The socket was closed.
pub fn closed(v: &mut Vec<Poll>) -> Vec<(Poll, u32)> { take(v, |p| p.events & LOCAL_CLOSE | LOCAL_CLOSE) }

fn take(v: &mut Vec<Poll>, f: impl Fn(&Poll) -> u32) -> Vec<(Poll, u32)> {
    let mut out = Vec::new();
    for i in (0..v.len()).rev() { let e = f(&v[i]); if e != 0 { out.push((v.remove(i), e)) } }
    out
}

/// Answers requests. Not to be called with the socket's queues locked.
pub unsafe fn answer(v: Vec<(Poll, u32)>, status: u32) {
    for (p, events) in v {
        // AFD_POLL_INFO: timeout, count at 8, handle at 16, events, status.
        if status == 0 {
            *((p.out + 8) as *mut u32) = 1;
            *((p.out + 16) as *mut usize) = p.handle;
            *((p.out + 24) as *mut [u32; 2]) = [events, 0];
        }
        *((p.status + 8) as *mut usize) = 32;
        AtomicUsize::from_ptr(p.status as *mut usize).store(status as usize, Release);
        if let Body::Afd(d) = &p.device.body {
            let none = Overlapped { internal: 0, high: 0, offset: 0, event: 0 };
            if p.context != 0 { d.link.deliver_as(&none, p.context, 32, status) }
        }
    }
}

unsafe fn submit(device: &Arc<Object>, status: usize, context: usize, input: usize, out: usize) -> u32 {
    if *((input + 8) as *const u32) != 1 { warn_once!("a request for several sockets at once is not supported"); return 0xc000_0002 }
    let handle = *((input + 16) as *const usize);
    let events = *((input + 24) as *const u32);
    let Some(o) = object::get(handle) else { return 0xc000_0008 };
    let Some(s) = sock(&o) else { return 0xc000_0008 };
    AtomicUsize::from_ptr(status as *mut usize).store(PENDING as usize, Release);
    let now = {
        let mut q = s.queues.lock().unwrap();
        q.polls.push(Poll { device: device.clone(), status, context, out, handle, events });
        let now = due(s, &mut q.polls);
        arm(s, &q);
        now
    };
    answer(now, 0);
    // The port hears of it even if the answer was there at once.
    PENDING
}

unsafe fn cancel(device: &Arc<Object>, status: usize) -> bool {
    let all: Vec<Arc<Object>> = SOCKETS.lock().unwrap().iter().flat_map(|m| m.values()).filter_map(|w| w.upgrade()).collect();
    for o in all {
        let hit = take(&mut sock(&o).unwrap().queues.lock().unwrap().polls, |p| (Arc::ptr_eq(&p.device, device) && (status == 0 || p.status == status)) as u32);
        if !hit.is_empty() { answer(hit, CANCELLED); return true }
    }
    false
}

unsafe fn transfer(h: usize, status: *mut [usize; 2], buf: usize, n: u32, at: *const i64, write: bool) -> u32 {
    let mut got = 0u32;
    // Negative places mean the end of the file or where it is now.
    let place = at.as_ref().copied().filter(|a| *a >= 0);
    let mut ov = Overlapped { internal: 0, high: 0, offset: place.unwrap_or(0) as u64, event: 1 };
    let p = if place.is_some() { &mut ov as *mut Overlapped } else { std::ptr::null_mut() };
    let good = if write { file::WriteFile(h, buf, n, &mut got, p) } else { file::ReadFile(h, buf, n, &mut got, p) } != 0;
    let st = match (good, crate::teb::last_error()) {
        (true, _) if !write && n > 0 && got == 0 => 0xc000_0011,
        (true, _) => 0,
        (_, 6) => 0xc000_0008,
        (_, 38) => 0xc000_0011,
        (_, 109 | 232) => 0xc000_014b,
        (_, 5) => 0xc000_0022,
        _ => 0xc000_0185,
    };
    *status = [st as usize, got as usize];
    st
}

api! { exports "ntdll.dll";
    [partial "the socket device only"] fn NtCreateFile(out: *mut usize, _access: u32, attributes: *const [usize; 6], status: *mut [usize; 2], _size: usize, _a: u32, _share: u32, _d: u32, _o: u32, _ea: usize, _n: u32) -> u32 {
        // OBJECT_ATTRIBUTES: the name is the third field.
        let u = &*((*attributes)[2] as *const UnicodeString);
        let name = String::from_utf16_lossy(std::slice::from_raw_parts(u.ptr, u.bytes as usize / 2));
        if !name.to_lowercase().starts_with("\\device\\afd") {
            warn_once!("NtCreateFile opens the socket device only");
            return 0xc000_0002;
        }
        *out = object::insert(Object::with(State::Ready, Body::Afd(Device::default()), ""));
        if !status.is_null() { *status = [0, 1] }
        0
    }
    [partial "waiting for sockets only"] fn NtDeviceIoControlFile(h: usize, _event: usize, _apc: usize, context: usize, status: usize, code: u32, input: usize, n: u32, out: usize, cap: u32) -> u32 {
        let Some(o) = object::get(h) else { return 0xc000_0008 };
        if !matches!(o.body, Body::Afd(_)) || code != 0x1_2024 || n < 32 || cap < 32 { warn_once!("device request {code:#x} is not supported"); return 0xc000_0010 }
        submit(&o, status, context, input, out)
    }
    [full] fn NtCancelIoFileEx(h: usize, request: usize, status: *mut [usize; 2]) -> u32 {
        let Some(o) = object::get(h) else { return 0xc000_0008 };
        let hit = if matches!(o.body, Body::Afd(_)) { cancel(&o, request) } else { file::CancelIoEx(h, request) != 0 };
        let r = if hit { 0 } else { 0xc000_0225 };
        if !status.is_null() { *status = [r as usize, 0] }
        r
    }
    [partial "finishes before it returns"] fn NtReadFile(h: usize, _event: usize, _apc: usize, _context: usize, status: *mut [usize; 2], buf: usize, n: u32, at: *const i64, _key: usize) -> u32 { transfer(h, status, buf, n, at, false) }
    [partial "finishes before it returns"] fn NtWriteFile(h: usize, _event: usize, _apc: usize, _context: usize, status: *mut [usize; 2], buf: usize, n: u32, at: *const i64, _key: usize) -> u32 { transfer(h, status, buf, n, at, true) }
}
