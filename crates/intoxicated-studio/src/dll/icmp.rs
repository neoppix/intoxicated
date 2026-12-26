//! Echo requests. Only root may open the socket they need, so the system's
//! own /sbin/ping, which may, sends them.

use super::{fail, thread};
use crate::object::{self, State};
use crate::{api, trace};
use std::net::Ipv4Addr;
use std::process::{Command, Stdio};

const TIMED_OUT: u32 = 11010;
const FAILURE: u32 = 11050;

/// The answer to one request, with a status as Windows has it.
#[derive(Debug, PartialEq)]
struct Answer { from: Ipv4Addr, status: u32, ms: u32, ttl: u8 }

/// Reads what ping prints with -n.
fn parse(text: &str) -> Option<Answer> {
    text.lines().find_map(|l| {
        let (n, rest) = l.split_once(" bytes from ")?;
        n.parse::<u32>().ok()?;
        let (from, rest) = rest.split_once(": ")?;
        let from = from.parse().ok()?;
        let field = |k: &str| rest.split(' ').find_map(|w| w.strip_prefix(k));
        if let Some(ms) = field("time=") {
            return Some(Answer { from, status: 0, ms: ms.parse::<f64>().ok()?.round() as u32, ttl: field("ttl=").and_then(|t| t.parse().ok()).unwrap_or(0) });
        }
        let status = match rest {
            r if r.starts_with("Time to live exceeded") => 11013,
            r if r.starts_with("Destination Net Unreachable") => 11002,
            r if r.starts_with("Destination Host Unreachable") => 11003,
            r if r.starts_with("Destination Port Unreachable") => 11005,
            r if r.starts_with("frag needed") => 11009,
            _ => return None,
        };
        Some(Answer { from, status, ms: 0, ttl: 0 })
    })
}

fn ping(to: Ipv4Addr, size: usize, ttl: u8, whole: bool, ms: u32) -> Answer {
    let mut c = Command::new("/sbin/ping");
    // With less than 16 bytes it has no room for the time, and prints none.
    c.args(["-n", "-c1", "-W"]).arg(ms.max(1).to_string()).arg("-s").arg(size.clamp(16, 1472).to_string()).arg("-m").arg(ttl.max(1).to_string());
    if whole { c.arg("-D"); }
    let a = match c.arg(to.to_string()).stdin(Stdio::null()).output() {
        Ok(o) => {
            let t = String::from_utf8_lossy(&o.stdout);
            parse(&t).unwrap_or_else(|| {
                trace!("sockets", "ping to {to} within {ms} ms, {}: {t} {}", o.status, String::from_utf8_lossy(&o.stderr));
                Answer { from: to, status: TIMED_OUT, ms: 0, ttl: 0 }
            })
        }
        Err(_) => Answer { from: to, status: FAILURE, ms: 0, ttl: 0 },
    };
    trace!("sockets", "ping with a limit of {ttl} hops: status {}, {} ms", a.status, a.ms);
    a
}

/// Fills an ICMP_ECHO_REPLY: address, status, time, size, data, options.
unsafe fn write(out: *mut u8, room: usize, a: &Answer, data: &[u8]) -> u32 {
    if room < 40 { return 0 }
    std::ptr::write_bytes(out, 0, 40);
    *(out as *mut [u8; 4]) = a.from.octets();
    *(out.add(4) as *mut u32) = a.status;
    *(out.add(8) as *mut u32) = a.ms;
    if a.status == 0 {
        // The contents came back as they were sent.
        let n = data.len().min(room - 40);
        *(out.add(12) as *mut u16) = n as u16;
        *(out.add(16) as *mut usize) = out as usize + 40;
        std::ptr::copy_nonoverlapping(data.as_ptr(), out.add(40), n);
    }
    *out.add(24) = a.ttl;
    (a.status != TIMED_OUT && a.status != FAILURE) as u32
}

unsafe fn send(event: usize, apc: usize, context: usize, to: u32, data: *const u8, n: u16, options: *const u8, out: *mut u8, room: u32, ms: u32) -> u32 {
    if out.is_null() || room < 40 { return fail(87) as u32 }
    let data = if data.is_null() { vec![] } else { std::slice::from_raw_parts(data, n as usize).to_vec() };
    // IP_OPTION_INFORMATION: time to live, service, flags (2 is unfragmented).
    let (ttl, whole) = if options.is_null() { (128, false) } else { (*options, *options.add(2) & 2 != 0) };
    let to = Ipv4Addr::from(to.to_ne_bytes());
    if event == 0 && apc == 0 {
        let a = ping(to, data.len(), ttl, whole, ms);
        let r = write(out, room as usize, &a, &data);
        if r == 0 { fail(a.status); }
        return r;
    }
    let signal = if event != 0 { match object::get(event) { Some(o) => Some(o), None => return fail(6) as u32 } } else { None };
    let me = object::get(object::CURRENT_THREAD);
    let (out, room) = (out as usize, room as usize);
    // A thread without a TEB: it only writes the answer and tells of it.
    std::thread::spawn(move || {
        let a = ping(to, data.len(), ttl, whole, ms);
        // SAFETY: the buffer stays the request's until it is answered.
        unsafe { write(out as *mut u8, room, &a, &data) };
        // IO_STATUS_BLOCK is not used by callers; the status is in the reply.
        if let Some(o) = signal { o.update(|s| { if let State::Event { set, .. } = s { *set = true } ((), true) }) }
        if apc != 0 { if let Some(t) = me { thread::queue_apc(&t, apc, [context, 0, 0]); } }
    });
    fail(997) as u32
}

api! { exports "iphlpapi.dll";
    [partial "for IPv4, sent by /sbin/ping"] fn IcmpCreateFile() -> usize {
        // A handle that waits for nothing.
        object::insert(object::Object::new(State::Event { manual: true, set: false }))
    }
    [full] fn IcmpCloseHandle(h: usize) -> i32 { if object::close(h) { 1 } else { fail(6) } }
    [partial "for IPv4, sent by /sbin/ping; replies take the time of a new process longer"]
    fn IcmpSendEcho(_h: usize, to: u32, data: *const u8, n: u16, options: *const u8, out: *mut u8, room: u32, ms: u32) -> u32 { send(0, 0, 0, to, data, n, options, out, room, ms) }
    [partial "for IPv4, sent by /sbin/ping; replies take the time of a new process longer"]
    fn IcmpSendEcho2(_h: usize, event: usize, apc: usize, context: usize, to: u32, data: *const u8, n: u16, options: *const u8, out: *mut u8, room: u32, ms: u32) -> u32 { send(event, apc, context, to, data, n, options, out, room, ms) }
    [full] fn IcmpParseReplies(out: *const u8, room: u32) -> u32 {
        if out.is_null() || room < 40 { return fail(87) as u32 }
        let s = *(out.add(4) as *const u32);
        if s == TIMED_OUT || s == FAILURE { fail(s) as u32 } else { 1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read() {
        let a = |t| parse(t);
        let ip = Ipv4Addr::new(10, 0, 0, 1);
        assert_eq!(a("PING 10.0.0.1 (10.0.0.1): 32 data bytes\n40 bytes from 10.0.0.1: icmp_seq=0 ttl=57 time=12.623 ms\n"), Some(Answer { from: ip, status: 0, ms: 13, ttl: 57 }));
        assert_eq!(a("36 bytes from 10.0.0.1: Time to live exceeded\nVr HL"), Some(Answer { from: ip, status: 11013, ms: 0, ttl: 0 }));
        assert_eq!(a("PING 10.0.0.1 (10.0.0.1): 32 data bytes\n\n--- 10.0.0.1 ping statistics ---\n"), None);
    }

    /// Goes out through the loopback interface only.
    #[test]
    fn this_machine_answers() {
        let mut b = [0u8; 80];
        let to = u32::from_ne_bytes([127, 0, 0, 1]);
        // SAFETY: the buffers are as long as said.
        unsafe {
            assert_eq!(send(0, 0, 0, to, b"hello".as_ptr(), 5, std::ptr::null(), b.as_mut_ptr(), 80, 1000), 1);
        }
        assert_eq!((&b[..8], &b[40..45]), (&[127, 0, 0, 1, 0, 0, 0, 0][..], &b"hello"[..]));
    }
}
