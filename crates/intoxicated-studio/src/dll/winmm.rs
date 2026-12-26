//! Multimedia timers. Sound is not implemented yet: no devices are reported.

use super::{sync, thread};
use crate::{abi, api, futex, warn_once};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Timer {
    id: u32,
    period: Duration,
    f: usize,
    user: usize,
    flags: u32,
    /// 0 running, 1 cancelled, 2 finished
    state: AtomicU32,
    thread: AtomicU32,
}

static TIMERS: Mutex<BTreeMap<u32, Arc<Timer>>> = Mutex::new(BTreeMap::new());
static NEXT: AtomicU32 = AtomicU32::new(1);

/// The body of a timer's own thread.
unsafe extern "win64" fn run(p: usize) -> u32 {
    let t = Arc::from_raw(p as *const Timer);
    t.thread.store(crate::teb::tid(), SeqCst);
    let mut due = Instant::now() + t.period;
    loop {
        while t.state.load(SeqCst) == 0 && Instant::now() < due {
            futex::wait(&t.state, 0, Some(due));
        }
        if t.state.load(SeqCst) != 0 {
            break;
        }
        if t.flags & 0x10 != 0 {
            sync::SetEvent(t.f);
        } else {
            // The two arguments after `user` are reserved and unused.
            abi::call_pe(t.f, t.id as usize, 0, t.user, 0);
        }
        if t.flags & 1 == 0 {
            break;
        }
        // Absolute deadlines do not drift. After a long pause (a debugger,
        // a suspended machine) the missed calls are dropped.
        due += t.period;
        let now = Instant::now();
        if now > due + Duration::from_millis(500) {
            due = now + t.period;
        }
    }
    TIMERS.lock().unwrap().remove(&t.id);
    t.state.store(2, SeqCst);
    futex::wake_all(&t.state);
    0
}

/// MMSYSERR_BADDEVICEID
const NO_DEVICE: u32 = 2;

unsafe fn no_sound() -> u32 {
    warn_once!("sound devices are not implemented yet; the program is told there are none");
    0
}

api! { exports "winmm.dll";
    [full] fn timeGetTime() -> u32 {
        let mut t: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_UPTIME, &mut t);
        (t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000) as u32
    }
    [full] fn timeGetDevCaps(p: *mut u32, n: u32) -> u32 {
        if p.is_null() || n < 8 { return 97 }
        *p = 1;
        *p.add(1) = 1_000_000;
        0
    }
    [optional "FreeBSD sleeps are already finer than a millisecond"] fn timeBeginPeriod(ms: u32) -> u32 { if ms == 0 { 97 } else { 0 } }
    [optional "FreeBSD sleeps are already finer than a millisecond"] fn timeEndPeriod(ms: u32) -> u32 { if ms == 0 { 97 } else { 0 } }
    [partial "TIME_CALLBACK_EVENT_PULSE is refused"] fn timeSetEvent(ms: u32, _resolution: u32, f: usize, user: usize, flags: u32) -> u32 {
        if f == 0 || ms > 1_000_000 || flags & 0x20 != 0 { return 0 }
        let id = NEXT.fetch_add(1, SeqCst);
        let t = Arc::new(Timer {
            id, period: Duration::from_millis(ms.max(1) as u64), f, user, flags, state: 0.into(), thread: 0.into(),
        });
        TIMERS.lock().unwrap().insert(id, t.clone());
        if thread::spawn(run as usize, Arc::into_raw(t) as usize, 0, false).is_none() {
            TIMERS.lock().unwrap().remove(&id);
            return 0;
        }
        id
    }
    [full] fn timeKillEvent(id: u32) -> u32 {
        let Some(t) = TIMERS.lock().unwrap().get(&id).cloned() else { return 97 };
        let _ = t.state.compare_exchange(0, 1, SeqCst, SeqCst);
        futex::wake_all(&t.state);
        // TIME_KILL_SYNCHRONOUS; a callback killing its own timer cannot wait.
        if t.flags & 0x100 != 0 && t.thread.load(SeqCst) != crate::teb::tid() {
            while t.state.load(SeqCst) == 1 { futex::wait(&t.state, 1, None); }
        }
        0
    }
    [partial "sound is not implemented; no devices are reported"] fn waveOutGetNumDevs() -> u32 { no_sound() }
    [partial "sound is not implemented; no devices are reported"] fn waveInGetNumDevs() -> u32 { no_sound() }
    [partial "sound is not implemented; no devices are reported"] fn waveOutGetDevCapsW(_i: usize, _p: usize, _n: u32) -> u32 { NO_DEVICE }
    [partial "sound is not implemented; no devices are reported"] fn waveInGetDevCapsW(_i: usize, _p: usize, _n: u32) -> u32 { NO_DEVICE }
    [partial "sound is not implemented; no devices are reported"] fn waveOutOpen(_o: usize, _i: u32, _f: usize, _c: usize, _d: usize, _fl: u32) -> u32 { NO_DEVICE }
    [partial "sound is not implemented; no devices are reported"] fn waveInOpen(_o: usize, _i: u32, _f: usize, _c: usize, _d: usize, _fl: u32) -> u32 { NO_DEVICE }
}
