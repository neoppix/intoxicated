//! Waiting on a memory word through FreeBSD's `_umtx_op`.

use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

const WAIT_UINT_PRIVATE: i32 = 15;
const WAKE_PRIVATE: i32 = 16;

/// Sleeps while `*word == value`. Returns false only on timeout; true may be
/// spurious, so callers re-check their condition.
pub fn wait(word: &AtomicU32, value: u32, deadline: Option<Instant>) -> bool {
    let ts = match deadline {
        None => None,
        Some(d) => {
            let left = d.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            Some(libc::timespec { tv_sec: left.as_secs() as i64, tv_nsec: left.subsec_nanos() as i64 })
        }
    };
    let p = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
    // SAFETY: the word is live for the call; with uaddr set to the size of a
    // timespec the kernel reads a relative timeout from uaddr2.
    let r = unsafe {
        libc::_umtx_op(
            word.as_ptr().cast(),
            WAIT_UINT_PRIVATE,
            value as libc::c_ulong,
            if p.is_null() { std::ptr::null_mut() } else { std::mem::size_of::<libc::timespec>() as *mut _ },
            p as *mut _,
        )
    };
    !(r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ETIMEDOUT))
}

pub fn wake(word: &AtomicU32, count: i32) {
    // SAFETY: the kernel only uses the address as a key.
    unsafe {
        libc::_umtx_op(word.as_ptr().cast(), WAKE_PRIVATE, count as libc::c_ulong, std::ptr::null_mut(), std::ptr::null_mut())
    };
}

pub fn wake_all(word: &AtomicU32) {
    wake(word, i32::MAX)
}

/// Windows millisecond timeouts, where 0xffffffff means forever.
pub fn deadline(ms: u32) -> Option<Instant> {
    (ms != u32::MAX).then(|| Instant::now() + Duration::from_millis(ms as u64))
}
