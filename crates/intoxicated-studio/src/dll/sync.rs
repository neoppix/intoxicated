//! Locks and waits. The user-space ones live entirely in the caller's memory
//! and use the kernel only when a thread really has to sleep.

use crate::object::{self, Object, State, WAIT_TIMEOUT};
use crate::{abi, api, futex, teb};
use super::{fail, ok, wide};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};
use std::time::{Duration, Instant};

unsafe fn at<'a>(p: usize) -> &'a AtomicU32 {
    &*(p as *const AtomicU32)
}

// SRWLOCK, 8 bytes, all zero when free. Word 0: number of readers, or WRITER;
// WAIT is set while somebody sleeps. Word 1: counts wake-ups.
const WAIT: u32 = 1 << 30;
const WRITER: u32 = WAIT - 1;

unsafe fn srw_try(p: usize, exclusive: bool) -> bool {
    let s = at(p);
    let mut v = s.load(Relaxed);
    loop {
        let held = v & WRITER;
        let new = if exclusive {
            if held != 0 {
                return false;
            }
            v | WRITER
        } else {
            // A waiting writer goes first, or readers could starve it.
            if held >= WRITER - 1 || (v & WAIT != 0 && held != 0) {
                return false;
            }
            v + 1
        };
        match s.compare_exchange_weak(v, new, Acquire, Relaxed) {
            Ok(_) => return true,
            Err(x) => v = x,
        }
    }
}

unsafe fn srw_lock(p: usize, exclusive: bool, deadline: Option<Instant>) -> bool {
    for _ in 0..64 {
        if srw_try(p, exclusive) {
            return true;
        }
        std::hint::spin_loop();
    }
    loop {
        let seq = at(p + 4).load(SeqCst);
        if srw_try(p, exclusive) {
            return true;
        }
        let v = at(p).load(SeqCst);
        if v & WRITER == 0 {
            continue;
        }
        if v & WAIT == 0 && at(p).compare_exchange(v, v | WAIT, SeqCst, Relaxed).is_err() {
            continue;
        }
        if !futex::wait(at(p + 4), seq, deadline) {
            return false;
        }
    }
}

unsafe fn srw_unlock(p: usize, exclusive: bool) {
    let s = at(p);
    let old = s.fetch_sub(if exclusive { WRITER } else { 1 }, SeqCst);
    let left = (old & WRITER) - if exclusive { WRITER } else { 1 };
    if left == 0 && old & WAIT != 0 {
        s.fetch_and(!WAIT, SeqCst);
        at(p + 4).fetch_add(1, SeqCst);
        futex::wake_all(at(p + 4));
    }
}

/// CRITICAL_SECTION. The documented fields keep their meaning; LockSemaphore
/// (offset 24), an opaque handle on Windows, holds the futex word:
/// 0 free, 1 held, 2 held and somebody sleeps.
unsafe fn cs_enter(p: usize) {
    let me = teb::tid() as u64;
    let owner = &*((p + 16) as *const AtomicU64);
    let depth = (p + 12) as *mut i32;
    if owner.load(Relaxed) == me {
        *depth += 1;
        return;
    }
    let w = at(p + 24);
    if w.compare_exchange(0, 1, Acquire, Relaxed).is_err() {
        let mut spin = 100;
        loop {
            if spin > 0 {
                spin -= 1;
                if w.load(Relaxed) == 0 && w.compare_exchange(0, 1, Acquire, Relaxed).is_ok() {
                    break;
                }
                std::hint::spin_loop();
                continue;
            }
            if w.swap(2, Acquire) == 0 {
                break;
            }
            futex::wait(w, 2, None);
        }
    }
    owner.store(me, Relaxed);
    *depth = 1;
    at(p + 8).store(-2i32 as u32, Relaxed);
}

unsafe fn cs_leave(p: usize) {
    let depth = (p + 12) as *mut i32;
    *depth -= 1;
    if *depth > 0 {
        return;
    }
    (*((p + 16) as *const AtomicU64)).store(0, Relaxed);
    at(p + 8).store(u32::MAX, Relaxed);
    if at(p + 24).swap(0, Release) == 2 {
        futex::wake(at(p + 24), 1);
    }
}

unsafe fn cs_init(p: usize) {
    std::ptr::write_bytes(p as *mut u8, 0, 40);
    // DebugInfo = -1 means "no debug info", LockCount = -1 means free.
    *(p as *mut usize) = usize::MAX;
    *((p + 8) as *mut i32) = -1;
}

/// The loader lock is an ordinary critical section: DllMain may load DLLs.
pub struct LoaderLock(());

static LOADER: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub fn loader_lock() -> LoaderLock {
    // SAFETY: LOADER is a zeroed, and so free, critical section.
    unsafe { cs_enter(LOADER.as_ptr() as usize) };
    LoaderLock(())
}

/// Programs compare its owner with themselves through the PEB.
pub fn loader_lock_address() -> usize {
    LOADER.as_ptr() as usize
}

impl Drop for LoaderLock {
    fn drop(&mut self) {
        // SAFETY: held since `loader_lock`.
        unsafe { cs_leave(LOADER.as_ptr() as usize) }
    }
}

unsafe fn cv_sleep(cv: usize, ms: u32, unlock: impl FnOnce(), relock: impl FnOnce()) -> i32 {
    let seq = at(cv).load(SeqCst);
    unlock();
    let r = futex::wait(at(cv), seq, futex::deadline(ms));
    relock();
    if r { 1 } else { fail(1460) }
}

/// WaitOnAddress parks on one of these, chosen by address. Collisions only
/// cause a spurious wake-up, which its contract allows.
struct Bucket {
    seq: AtomicU32,
    waiters: AtomicU32,
}
static BUCKETS: [Bucket; 256] = [const { Bucket { seq: AtomicU32::new(0), waiters: AtomicU32::new(0) } }; 256];

fn bucket(a: usize) -> &'static Bucket {
    &BUCKETS[(a >> 2 ^ a >> 10 ^ a >> 18) & 255]
}

unsafe fn same(a: usize, b: usize, n: usize) -> bool {
    match n {
        1 => (*(a as *const std::sync::atomic::AtomicU8)).load(SeqCst) == *(b as *const u8),
        2 => (*(a as *const std::sync::atomic::AtomicU16)).load(SeqCst) == *(b as *const u16),
        4 => at(a).load(SeqCst) == *(b as *const u32),
        _ => (*(a as *const AtomicU64)).load(SeqCst) == *(b as *const u64),
    }
}

fn wake_address(a: usize) {
    let b = bucket(a);
    std::sync::atomic::fence(SeqCst);
    if b.waiters.load(SeqCst) != 0 {
        b.seq.fetch_add(1, SeqCst);
        futex::wake_all(&b.seq);
    }
}

// INIT_ONCE: 0 untouched, 1 running, otherwise context | 2.
unsafe fn once_begin(p: usize, pending: *mut i32, ctx: *mut usize, check: bool) -> i32 {
    let w = &*(p as *const AtomicU64);
    loop {
        let v = w.load(Acquire);
        if v & 3 == 2 {
            if !pending.is_null() {
                *pending = 0;
            }
            if !ctx.is_null() {
                *ctx = (v & !3) as usize;
            }
            return 1;
        }
        if check {
            if !pending.is_null() {
                *pending = 1;
            }
            return fail(31);
        }
        if v == 0 && w.compare_exchange(0, 1, AcqRel, Relaxed).is_ok() {
            if !pending.is_null() {
                *pending = 1;
            }
            return 1;
        }
        if v & 3 == 1 {
            futex::wait(at(p), 1, None);
        }
    }
}

unsafe fn once_end(p: usize, ctx: usize, good: bool) {
    let w = &*(p as *const AtomicU64);
    w.store(if good { ctx as u64 & !3 | 2 } else { 0 }, Release);
    futex::wake_all(at(p));
}

fn exists(e: bool) {
    teb::set_last_error(if e { 183 } else { 0 });
}

unsafe fn event(name: &str, manual: bool, set: bool) -> usize {
    let (o, old) = object::named(name, || Object::with(State::Event { manual, set }, object::Body::None, name));
    exists(old);
    object::insert(o)
}

unsafe fn semaphore(count: i32, max: i32, name: &str) -> usize {
    if count < 0 || max <= 0 || count > max {
        teb::set_last_error(87);
        return 0;
    }
    let (o, old) = object::named(name, || Object::with(State::Semaphore { count, max }, object::Body::None, name));
    exists(old);
    object::insert(o)
}

unsafe fn mutex(owned: bool, name: &str) -> usize {
    let owner = if owned { teb::tid() } else { 0 };
    let (o, old) = object::named(name, || {
        Object::with(State::Mutex { owner, depth: owned as u32, abandoned: false }, object::Body::None, name)
    });
    exists(old);
    object::insert(o)
}

unsafe fn open(name: *const u16) -> usize {
    match object::open_named(&wide(name)) {
        Some(o) => object::insert(o),
        None => fail(2) as usize,
    }
}

unsafe fn wait_handles(h: &[usize], all: bool, ms: u32, alertable: bool) -> u32 {
    let mut objs = Vec::with_capacity(h.len());
    for x in h {
        match object::get(*x) {
            Some(o) => objs.push(o),
            None => {
                fail(6);
                return u32::MAX;
            }
        }
    }
    object::wait(&objs, all, futex::deadline(ms), alertable)
}

fn set_event(h: usize, to: bool) -> i32 {
    match object::get(h) {
        Some(o) => ok(o.update(|s| match s {
            State::Event { set, .. } => {
                *set = to;
                (true, to)
            }
            _ => (false, false),
        })),
        None => fail(6),
    }
}

/// One thread runs all waitable timers' waits; each arm of a timer is a
/// sleeping closure identified by a generation number.
unsafe fn arm_timer(h: usize, due: i64, period: i32) -> i32 {
    let Some(o) = object::get(h) else { return fail(6) };
    let Some(generation) = o.update(|s| match s {
        State::Timer { set, generation, .. } => {
            *set = false;
            *generation += 1;
            (Some(*generation), false)
        }
        _ => (None, false),
    }) else {
        return fail(6);
    };
    // Negative: relative, in 100 ns units. Otherwise an absolute FILETIME.
    let delay = if due < 0 { -due } else { (due - super::system::filetime_now() as i64).max(0) } as u64;
    let r = std::thread::Builder::new().name("waitable timer".into()).stack_size(64 << 10).spawn(move || {
        std::thread::sleep(Duration::from_nanos(delay * 100));
        loop {
            let live = o.update(|s| match s {
                State::Timer { set, generation: g, .. } if *g == generation => {
                    *set = true;
                    (true, true)
                }
                _ => (false, false),
            });
            if !live || period <= 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(period as u64));
        }
    });
    ok(r.is_ok())
}

api! { exports "kernel32.dll";
    [full] fn InitializeSRWLock(p: usize) { *(p as *mut u64) = 0 }
    [full] fn AcquireSRWLockExclusive(p: usize) { srw_lock(p, true, None); }
    [full] fn AcquireSRWLockShared(p: usize) { srw_lock(p, false, None); }
    [full] fn TryAcquireSRWLockExclusive(p: usize) -> u8 { srw_try(p, true) as u8 }
    [full] fn TryAcquireSRWLockShared(p: usize) -> u8 { srw_try(p, false) as u8 }
    [full] fn ReleaseSRWLockExclusive(p: usize) { srw_unlock(p, true) }
    [full] fn ReleaseSRWLockShared(p: usize) { srw_unlock(p, false) }

    [full] fn InitializeCriticalSection(p: usize) { cs_init(p) }
    [full] fn InitializeCriticalSectionAndSpinCount(p: usize, _spin: u32) -> i32 { cs_init(p); 1 }
    [full] fn InitializeCriticalSectionEx(p: usize, _spin: u32, _flags: u32) -> i32 { cs_init(p); 1 }
    [full] fn EnterCriticalSection(p: usize) { cs_enter(p) }
    [full] fn LeaveCriticalSection(p: usize) { cs_leave(p) }
    [full] fn DeleteCriticalSection(p: usize) { std::ptr::write_bytes(p as *mut u8, 0, 40) }
    [full] fn TryEnterCriticalSection(p: usize) -> i32 {
        if (*((p + 16) as *const AtomicU64)).load(Relaxed) == teb::tid() as u64
            || at(p + 24).compare_exchange(0, 1, Acquire, Relaxed).is_ok()
        {
            (*((p + 16) as *const AtomicU64)).store(teb::tid() as u64, Relaxed);
            *((p + 12) as *mut i32) += 1;
            at(p + 8).store(-2i32 as u32, Relaxed);
            return 1;
        }
        0
    }

    [full] fn InitializeConditionVariable(p: usize) { *(p as *mut u64) = 0 }
    [full] fn WakeConditionVariable(p: usize) { at(p).fetch_add(1, SeqCst); futex::wake(at(p), 1) }
    [full] fn WakeAllConditionVariable(p: usize) { at(p).fetch_add(1, SeqCst); futex::wake_all(at(p)) }
    [full] fn SleepConditionVariableCS(cv: usize, cs: usize, ms: u32) -> i32 {
        cv_sleep(cv, ms, || cs_leave(cs), || cs_enter(cs))
    }
    [full] fn SleepConditionVariableSRW(cv: usize, l: usize, ms: u32, flags: u32) -> i32 {
        let ex = flags & 1 == 0;
        cv_sleep(cv, ms, || srw_unlock(l, ex), || { srw_lock(l, ex, None); })
    }

    [full] fn WaitOnAddress(a: usize, cmp: usize, n: usize, ms: u32) -> i32 {
        if !matches!(n, 1 | 2 | 4 | 8) { return fail(87) }
        let b = bucket(a);
        b.waiters.fetch_add(1, SeqCst);
        let seq = b.seq.load(SeqCst);
        let r = !same(a, cmp, n) || futex::wait(&b.seq, seq, futex::deadline(ms));
        b.waiters.fetch_sub(1, SeqCst);
        if r { 1 } else { fail(1460) }
    }
    [full] fn WakeByAddressSingle(a: usize) { wake_address(a) }
    [full] fn WakeByAddressAll(a: usize) { wake_address(a) }

    [full] fn InitOnceBeginInitialize(p: usize, flags: u32, pending: *mut i32, ctx: *mut usize) -> i32 {
        if flags & 2 != 0 {
            crate::diag::fatal("InitOnceBeginInitialize with INIT_ONCE_ASYNC is not implemented", None);
        }
        once_begin(p, pending, ctx, flags & 1 != 0)
    }
    [full] fn InitOnceComplete(p: usize, flags: u32, ctx: usize) -> i32 { once_end(p, ctx, flags & 4 == 0); 1 }
    [full cb] fn InitOnceExecuteOnce(p: usize, f: usize, arg: usize, ctx: *mut usize) -> i32 {
        let mut pending = 0;
        once_begin(p, &mut pending, ctx, false);
        if pending != 0 {
            let mut c = 0usize;
            let good = abi::call_pe(f, p, arg, &mut c as *mut _ as usize, 0) as i32 != 0;
            once_end(p, c, good);
            if !good { return 0 }
            if !ctx.is_null() { *ctx = c }
        }
        1
    }

    // SLIST_HEADER, 16 bytes. Entries are linked through their first word. A
    // spin bit in the depth word is enough: the operations are a few
    // instructions long and need no double-width compare and swap.
    [full] fn InitializeSListHead(h: usize) { *(h as *mut u128) = 0 }
    [full] fn InterlockedPushEntrySList(h: usize, e: usize) -> usize { slist(h, |first, n| { *(e as *mut usize) = *first; let old = *first; *first = e; *n += 1; old }) }
    [full] fn InterlockedPopEntrySList(h: usize) -> usize { slist(h, |first, n| { let e = *first; if e != 0 { *first = *(e as *const usize); *n -= 1 } e }) }
    [full] fn InterlockedFlushSList(h: usize) -> usize { slist(h, |first, n| { *n = 0; std::mem::take(first) }) }
    [full] fn QueryDepthSList(h: usize) -> u16 { slist(h, |_, n| *n as usize) as u16 }

    [full] fn CreateEventW(_sa: usize, manual: i32, set: i32, name: *const u16) -> usize { event(&wide(name), manual != 0, set != 0) }
    [full] fn CreateEventA(_sa: usize, manual: i32, set: i32, name: *const i8) -> usize { event(&super::narrow(name), manual != 0, set != 0) }
    [full] fn CreateEventExW(_sa: usize, name: *const u16, flags: u32, _access: u32) -> usize { event(&wide(name), flags & 1 != 0, flags & 2 != 0) }
    [full] fn OpenEventW(_access: u32, _inherit: i32, name: *const u16) -> usize { open(name) }
    [full] fn SetEvent(h: usize) -> i32 { set_event(h, true) }
    [full] fn ResetEvent(h: usize) -> i32 { set_event(h, false) }
    [full] fn CreateSemaphoreW(_sa: usize, n: i32, max: i32, name: *const u16) -> usize { semaphore(n, max, &wide(name)) }
    [full] fn CreateSemaphoreA(_sa: usize, n: i32, max: i32, name: *const i8) -> usize { semaphore(n, max, &super::narrow(name)) }
    [full] fn CreateSemaphoreExW(_sa: usize, n: i32, max: i32, name: *const u16, _f: u32, _a: u32) -> usize { semaphore(n, max, &wide(name)) }
    [full] fn OpenSemaphoreW(_access: u32, _inherit: i32, name: *const u16) -> usize { open(name) }
    [full] fn ReleaseSemaphore(h: usize, n: i32, prev: *mut i32) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let r = o.update(|s| match s {
            State::Semaphore { count, max } if n > 0 && *max - *count >= n => {
                let old = *count;
                *count += n;
                (Ok(old), true)
            }
            State::Semaphore { .. } => (Err(298), false),
            _ => (Err(6), false),
        });
        match r {
            Ok(old) => { if !prev.is_null() { *prev = old } 1 }
            Err(e) => fail(e),
        }
    }
    [full] fn CreateMutexW(_sa: usize, owned: i32, name: *const u16) -> usize { mutex(owned != 0, &wide(name)) }
    [full] fn CreateMutexA(_sa: usize, owned: i32, name: *const i8) -> usize { mutex(owned != 0, &super::narrow(name)) }
    [full] fn CreateMutexExW(_sa: usize, name: *const u16, flags: u32, _access: u32) -> usize { mutex(flags & 1 != 0, &wide(name)) }
    [full] fn ReleaseMutex(h: usize) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        let me = teb::tid();
        let good = o.update(|s| match s {
            State::Mutex { owner, depth, .. } if *owner == me => {
                *depth -= 1;
                if *depth == 0 { *owner = 0 }
                (true, *depth == 0)
            }
            _ => (false, false),
        });
        if good { 1 } else { fail(288) }
    }
    [partial "timer completion routines are not delivered"] fn SetWaitableTimer(h: usize, due: *const i64, period: i32, routine: usize, _arg: usize, _resume: i32) -> i32 {
        if routine != 0 { crate::diag::fatal("SetWaitableTimer with a completion routine is not implemented", None) }
        arm_timer(h, *due, period)
    }
    [full] fn CreateWaitableTimerW(_sa: usize, manual: i32, name: *const u16) -> usize {
        let n = wide(name);
        let (o, old) = object::named(&n, || Object::with(State::Timer { manual: manual != 0, set: false, generation: 0 }, object::Body::None, &n));
        exists(old);
        object::insert(o)
    }
    [full] fn CreateWaitableTimerExW(sa: usize, name: *const u16, flags: u32, _access: u32) -> usize { CreateWaitableTimerW(sa, (flags & 1) as i32, name) }

    [full] fn WaitForSingleObject(h: usize, ms: u32) -> u32 { wait_handles(&[h], false, ms, false) }
    [full cb] fn WaitForSingleObjectEx(h: usize, ms: u32, alertable: i32) -> u32 { wait_handles(&[h], false, ms, alertable != 0) }
    [full] fn WaitForMultipleObjects(n: u32, h: *const usize, all: i32, ms: u32) -> u32 {
        if n == 0 || n > 64 { fail(87); return u32::MAX }
        wait_handles(std::slice::from_raw_parts(h, n as usize), all != 0, ms, false)
    }
    [full cb] fn WaitForMultipleObjectsEx(n: u32, h: *const usize, all: i32, ms: u32, alertable: i32) -> u32 {
        if n == 0 || n > 64 { fail(87); return u32::MAX }
        wait_handles(std::slice::from_raw_parts(h, n as usize), all != 0, ms, alertable != 0)
    }
    [full] fn Sleep(ms: u32) {
        if ms == 0 { std::thread::yield_now() } else if ms == u32::MAX { loop { std::thread::park() } }
        else { std::thread::sleep(Duration::from_millis(ms as u64)) }
    }
    [full cb] fn SleepEx(ms: u32, alertable: i32) -> u32 {
        if alertable == 0 { Sleep(ms); return 0 }
        match object::wait(&[], false, futex::deadline(ms), true) { WAIT_TIMEOUT => 0, r => r }
    }
    [full] fn SwitchToThread() -> i32 { std::thread::yield_now(); 1 }
    [partial "only fences the calling core; other cores are not interrupted"] fn FlushProcessWriteBuffers() { std::sync::atomic::fence(SeqCst) }
}

unsafe fn slist(h: usize, f: impl FnOnce(&mut usize, &mut u32) -> usize) -> usize {
    let spin = at(h + 12);
    while spin.compare_exchange_weak(0, 1, Acquire, Relaxed).is_err() {
        std::hint::spin_loop();
    }
    let r = f(&mut *(h as *mut usize), &mut *((h + 8) as *mut u32));
    spin.store(0, Release);
    r
}
