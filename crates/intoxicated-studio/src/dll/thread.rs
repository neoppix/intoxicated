//! Threads, thread-local storage, fibers and the thread pool.

use super::{fail, ok, wide};
use crate::object::{self, Body, Object, State};
use crate::{abi, api, fault, futex, modules, teb, trace};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};

pub struct Control {
    /// Suspend count before the thread has started; the thread waits for 0.
    gate: AtomicU32,
    started: AtomicU32,
    priority: AtomicI32,
    pthread: AtomicUsize,
}

struct Start {
    f: usize,
    arg: usize,
    object: Arc<Object>,
    tid: Arc<AtomicU32>,
}

fn own_stack() -> (usize, usize) {
    // SAFETY: queries the calling thread into a local attribute object.
    unsafe {
        let mut a: libc::pthread_attr_t = std::mem::zeroed();
        libc::pthread_attr_init(&mut a);
        libc::pthread_attr_get_np(libc::pthread_self(), &mut a);
        let (mut p, mut n) = (std::ptr::null_mut(), 0);
        libc::pthread_attr_getstack(&a, &mut p, &mut n);
        libc::pthread_attr_destroy(&mut a);
        (p as usize, p as usize + n)
    }
}

fn thread_object() -> Arc<Object> {
    let c = Control { gate: 0.into(), started: 0.into(), priority: 0.into(), pthread: 0.into() };
    Object::with(State::Thread { tid: 0, done: false, code: 0x103 }, Body::Thread(c), "")
}

fn control(o: &Object) -> Option<&Control> {
    match &o.body {
        Body::Thread(c) => Some(c),
        _ => None,
    }
}

/// Makes the calling thread usable for Windows code.
fn adopt(o: &Arc<Object>) -> &'static teb::Host {
    let (lo, hi) = own_stack();
    let h = teb::attach(lo, hi);
    let _ = h.object.set(o.clone());
    o.update(|s| {
        if let State::Thread { tid, .. } = s {
            *tid = h.tid;
        }
        ((), false)
    });
    // SAFETY: pthread_self has no preconditions.
    control(o).unwrap().pthread.store(unsafe { libc::pthread_self() } as usize, Release);
    fault::thread_stack();
    modules::thread_tls(h);
    h
}

fn finish(o: &Arc<Object>, code: u32) {
    // SAFETY: on the exiting thread, outside any lock.
    unsafe { run_fls_callbacks() };
    modules::notify(3);
    object::abandon(teb::tid());
    trace!("threads", "exit with {code:#x}");
    teb::detach();
    o.update(|s| {
        if let State::Thread { done, code: c, .. } = s {
            (*done, *c) = (true, code);
        }
        ((), true)
    });
}

extern "C" fn body(p: *mut libc::c_void) -> *mut libc::c_void {
    // SAFETY: `spawn` passed a leaked box to this thread alone.
    let s = unsafe { Box::from_raw(p as *mut Start) };
    let h = adopt(&s.object);
    s.tid.store(h.tid, Release);
    futex::wake_all(&s.tid);
    let c = control(&s.object).unwrap();
    loop {
        let g = c.gate.load(Acquire);
        if g == 0 {
            break;
        }
        futex::wait(&c.gate, g, None);
    }
    c.started.store(1, Release);
    trace!("threads", "start {}", crate::diag::symbolize(s.f as u64));
    modules::notify(2);
    // SAFETY: the start routine was given to CreateThread for this purpose.
    let code = unsafe { abi::thread_run(s.f, s.arg, 0, 0) } as u32;
    finish(&s.object, code);
    std::ptr::null_mut()
}

/// Starts a thread; returns its object and id.
pub fn spawn(f: usize, arg: usize, stack: usize, suspended: bool) -> Option<(Arc<Object>, u32)> {
    let object = thread_object();
    control(&object).unwrap().gate.store(suspended as u32, Release);
    let tid = Arc::new(AtomicU32::new(0));
    let s = Box::into_raw(Box::new(Start { f, arg, object: object.clone(), tid: tid.clone() }));
    let reserve = modules::main_module().map_or(1 << 20, |m| m.stack_reserve);
    // Our own frames and signal delivery need some room on top.
    let size = (if stack == 0 { reserve } else { stack }.max(1 << 20) + (256 << 10) + 0xffff) & !0xffff;
    // SAFETY: standard pthread creation; `body` takes ownership of `s`.
    unsafe {
        let mut a: libc::pthread_attr_t = std::mem::zeroed();
        libc::pthread_attr_init(&mut a);
        libc::pthread_attr_setstacksize(&mut a, size);
        libc::pthread_attr_setdetachstate(&mut a, libc::PTHREAD_CREATE_DETACHED);
        let mut t = std::mem::zeroed();
        let r = libc::pthread_create(&mut t, &a, body, s.cast());
        libc::pthread_attr_destroy(&mut a);
        if r != 0 {
            drop(Box::from_raw(s));
            return None;
        }
    }
    while tid.load(Acquire) == 0 {
        futex::wait(&tid, 0, None);
    }
    let id = tid.load(Acquire);
    Some((object, id))
}

/// Runs `f` on a thread that has a TEB and a stack of at least `stack` bytes,
/// and waits for it. Used for the main thread and by tests.
pub fn with_thread<R: Send>(stack: usize, f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn_scoped(s, || {
                let o = thread_object();
                adopt(&o);
                let r = f();
                teb::detach();
                r
            })
            .expect("cannot start a thread")
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))
    })
}

static TLS_USED: Mutex<[bool; 1088]> = Mutex::new([false; 1088]);
/// Callback per FLS slot; 0 = free, 1 = used without a callback.
static FLS_USED: Mutex<[usize; teb::FLS_SLOTS]> = Mutex::new([0; teb::FLS_SLOTS]);

unsafe fn tls_slot(i: u32) -> Option<*mut usize> {
    let t = teb::host().teb;
    match i as usize {
        i @ 0..=63 => Some((t + 0x1480 + 8 * i) as *mut usize),
        i @ 64..=1087 => {
            let x = (t + 0x1780) as *mut usize;
            if *x == 0 {
                *x = libc::calloc(1024, 8) as usize;
            }
            Some((*x + 8 * (i - 64)) as *mut usize)
        }
        _ => None,
    }
}

unsafe fn run_fls_callbacks() {
    let v = &mut *teb::host().fls.get();
    // A callback may set other slots again; Windows also gives up eventually.
    for _ in 0..4 {
        let mut any = false;
        for i in 0..v.len() {
            let x = std::mem::take(&mut v[i]);
            let cb = FLS_USED.lock().unwrap()[i];
            if x != 0 && cb > 1 {
                any = true;
                abi::call_pe(cb, x, 0, 0, 0);
            }
        }
        if !any {
            break;
        }
    }
}

#[repr(C)]
struct Fiber {
    /// GetFiberData reads this field directly, so it comes first.
    data: usize,
    rsp: usize,
    start: usize,
    stack: (usize, usize),
    records: (usize, usize),
    fls: Vec<usize>,
    owned: usize,
}

unsafe extern "sysv64" fn fiber_main() -> ! {
    let f = &*(teb::fiber() as *const Fiber);
    abi::call_pe(f.start, f.data, 0, 0, 0);
    // Returning from a fiber ends the thread.
    abi::thread_leave(0)
}

unsafe fn to_fiber(data: usize) -> usize {
    if teb::fiber() != 0 {
        return fail(1280) as usize;
    }
    let (lo, hi) = teb::stack();
    let f = Box::into_raw(Box::new(Fiber {
        data,
        rsp: 0,
        start: 0,
        stack: (lo as usize, hi as usize),
        records: teb::records(),
        fls: Vec::new(),
        owned: 0,
    })) as usize;
    teb::set_fiber(f);
    f
}

struct PoolWork {
    f: usize,
    arg: usize,
    pending: AtomicU32,
}

unsafe extern "win64" fn pool_once(p: usize) -> u32 {
    let (f, arg) = *Box::from_raw(p as *mut (usize, usize));
    abi::call_pe(f, arg, 0, 0, 0);
    0
}

/// PTP_WORK callbacks take (instance, context, work).
unsafe extern "win64" fn pool_work(p: usize) -> u32 {
    let w = &*(p as *const PoolWork);
    let instance = [0usize; 8];
    abi::call_pe(w.f, instance.as_ptr() as usize, w.arg, p, 0);
    w.pending.fetch_sub(1, SeqCst);
    futex::wake_all(&w.pending);
    0
}

struct RegisteredWait {
    object: Arc<Object>,
    f: usize,
    arg: usize,
    ms: u32,
    once: bool,
    cancel: Arc<Object>,
    done: Arc<Object>,
}

unsafe extern "win64" fn registered_wait(p: usize) -> u32 {
    let w = &*(p as *const RegisteredWait);
    loop {
        let r = object::wait(&[w.cancel.clone(), w.object.clone()], false, futex::deadline(w.ms), false);
        if r == 0 {
            break;
        }
        abi::call_pe(w.f, w.arg, (r == object::WAIT_TIMEOUT) as usize, 0, 0);
        if w.once {
            break;
        }
    }
    w.done.update(|s| {
        if let State::Event { set, .. } = s {
            *set = true;
        }
        ((), true)
    });
    0
}

unsafe fn unregister(h: usize, wait: bool) -> i32 {
    if h == 0 {
        return fail(6);
    }
    let w = &*(h as *const RegisteredWait);
    w.cancel.update(|s| {
        if let State::Event { set, .. } = s {
            *set = true;
        }
        ((), true)
    });
    if wait {
        object::wait(&[w.done.clone()], false, None, false);
    }
    1
}

pub fn event() -> Arc<Object> {
    Object::new(State::Event { manual: true, set: false })
}

/// Has a thread call `f` the next time it waits alertably. Any thread may ask.
pub fn queue_apc(o: &Arc<Object>, f: usize, args: [usize; 3]) -> bool {
    let mut hit = false;
    teb::each(|t| if t.object.get().is_some_and(|x| Arc::ptr_eq(x, o)) {
        let mut q = t.apcs.lock().unwrap();
        q.push_back((f, args));
        let w = t.alert.load(SeqCst);
        if w != 0 {
            // SAFETY: the waiter clears `alert` under the lock held here.
            let w = unsafe { &*(w as *const AtomicU32) };
            w.store(1, SeqCst);
            futex::wake(w, 1)
        }
        hit = true;
    });
    hit
}

api! { exports "kernel32.dll";
    [full] fn CreateThread(_sa: usize, stack: usize, f: usize, arg: usize, flags: u32, tid: *mut u32) -> usize {
        match spawn(f, arg, stack, flags & 4 != 0) {
            Some((o, id)) => {
                if !tid.is_null() { *tid = id }
                object::insert(o)
            }
            None => fail(8) as usize,
        }
    }
    [full cb] fn ExitThread(code: u32) { abi::thread_leave(code as usize) }
    [full cb] fn FreeLibraryAndExitThread(_m: usize, code: u32) { abi::thread_leave(code as usize) }
    [full] fn ResumeThread(h: usize) -> u32 {
        let Some(o) = object::get(h) else { fail(6); return u32::MAX };
        let Some(c) = control(&o) else { fail(6); return u32::MAX };
        let old = c.gate.fetch_update(SeqCst, SeqCst, |g| g.checked_sub(1)).unwrap_or(0);
        futex::wake_all(&c.gate);
        old
    }
    [partial "only a thread that has not started yet can be suspended"] fn SuspendThread(h: usize) -> u32 {
        let Some(o) = object::get(h) else { fail(6); return u32::MAX };
        match control(&o) {
            Some(c) if c.started.load(Acquire) == 0 => c.gate.fetch_add(1, SeqCst),
            _ => { crate::warn_once!("SuspendThread on a running thread was refused"); fail(5); u32::MAX }
        }
    }
    [full] fn GetExitCodeThread(h: usize, out: *mut u32) -> i32 {
        let Some(o) = object::get(h) else { return fail(6) };
        match o.update(|s| (if let State::Thread { code, .. } = s { Some(*code) } else { None }, false)) {
            Some(c) => { *out = c; 1 }
            None => fail(6),
        }
    }
    [full] fn GetThreadId(h: usize) -> u32 {
        object::get(h).and_then(|o| o.update(|s| (if let State::Thread { tid, .. } = s { Some(*tid) } else { None }, false)))
            .unwrap_or_else(|| fail(6) as u32)
    }
    [full] fn OpenThread(_access: u32, _inherit: i32, id: u32) -> usize {
        let mut o = None;
        teb::each(|h| if h.tid == id { o = h.object.get().cloned() });
        o.map_or_else(|| fail(87) as usize, object::insert)
    }
    [full] fn GetCurrentThread() -> usize { object::CURRENT_THREAD }
    [full] fn GetCurrentThreadId() -> u32 { teb::tid() }
    [full] fn GetCurrentThreadStackLimits(lo: *mut u64, hi: *mut u64) { let s = teb::stack(); *lo = s.0; *hi = s.1 }
    [optional "the scheduler ignores it, as Windows may"] fn SetThreadPriority(h: usize, p: i32) -> i32 {
        match object::get(h) { Some(o) => { if let Some(c) = control(&o) { c.priority.store(p, Relaxed) } 1 } None => fail(6) }
    }
    [full] fn GetThreadPriority(h: usize) -> i32 { object::get(h).and_then(|o| control(&o).map(|c| c.priority.load(Relaxed))).unwrap_or(0) }
    [optional "a hint"] fn SetThreadPriorityBoost(_h: usize, _off: i32) -> i32 { 1 }
    [optional "a hint; the kernel schedules freely"] fn SetThreadAffinityMask(_h: usize, _m: usize) -> usize { (1usize << (teb::cpus() - 1) << 1).wrapping_sub(1) }
    [optional "stacks have room to spare for fault handling"] fn SetThreadStackGuarantee(p: *mut u32) -> i32 { *p = 0; 1 }
    [full] fn SetThreadDescription(h: usize, name: *const u16) -> i32 {
        let n = wide(name);
        let Some(o) = object::get(h) else { return 0x8007_0006u32 as i32 };
        if let (Some(c), Ok(n)) = (control(&o), std::ffi::CString::new(n)) {
            trace!("threads", "named {}", n.to_string_lossy());
            let t = c.pthread.load(Acquire);
            if t != 0 && !o.update(|s| (matches!(s, State::Thread { done: true, .. }), false)) {
                libc::pthread_set_name_np(t as libc::pthread_t, n.as_ptr());
            }
        }
        0
    }
    [full] fn GetCurrentProcessorNumber() -> u32 { libc::sched_getcpu().max(0) as u32 }
    [full] fn GetThreadTimes(h: usize, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32 {
        // CPU time of another thread is not split into kernel and user here.
        let Some(o) = object::get(h) else { return fail(6) };
        let mut clock = libc::CLOCK_THREAD_CPUTIME_ID;
        if h != object::CURRENT_THREAD {
            let t = control(&o).map_or(0, |c| c.pthread.load(Acquire));
            if t == 0 || o.update(|s| (matches!(s, State::Thread { done: true, .. }), false)) || libc::pthread_getcpuclockid(t as libc::pthread_t, &mut clock) != 0 { return fail(6) }
        }
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(clock, &mut ts);
        (*created, *exited, *kernel) = (0, 0, 0);
        *user = ts.tv_sec as u64 * 10_000_000 + ts.tv_nsec as u64 / 100;
        1
    }

    [full] fn TlsAlloc() -> u32 {
        let mut u = TLS_USED.lock().unwrap();
        match u.iter().position(|x| !x) {
            Some(i) => { u[i] = true; if let Some(p) = tls_slot(i as u32) { *p = 0 } i as u32 }
            None => { fail(259); u32::MAX }
        }
    }
    [full] fn TlsFree(i: u32) -> i32 {
        let was = TLS_USED.lock().unwrap().get_mut(i as usize).map(std::mem::take) == Some(true);
        if !was { return fail(87) }
        // The slot must read as zero everywhere when it is handed out again.
        teb::each(|h| {
            if i < 64 { *((h.teb + 0x1480 + 8 * i as usize) as *mut usize) = 0 }
            else { let x = *((h.teb + 0x1780) as *const usize); if x != 0 { *((x + 8 * (i as usize - 64)) as *mut usize) = 0 } }
        });
        1
    }
    [full] fn TlsGetValue(i: u32) -> usize {
        match tls_slot(i) { Some(p) => { teb::set_last_error(0); *p } None => fail(87) as usize }
    }
    [full] fn TlsSetValue(i: u32, v: usize) -> i32 { match tls_slot(i) { Some(p) => { *p = v; 1 } None => fail(87) } }

    [full] fn FlsAlloc(cb: usize) -> u32 {
        let mut u = FLS_USED.lock().unwrap();
        match u.iter().skip(1).position(|x| *x == 0) {
            Some(i) => { u[i + 1] = cb.max(1); (i + 1) as u32 }
            None => { fail(8); u32::MAX }
        }
    }
    [partial "the callback runs for the calling thread's value only"] fn FlsFree(i: u32) -> i32 {
        match FLS_USED.lock().unwrap().get_mut(i as usize) { Some(s) if *s != 0 => *s = 0, _ => return fail(87) }
        teb::each(|h| if let Some(v) = (&mut *h.fls.get()).get_mut(i as usize) { *v = 0 });
        1
    }
    [full] fn FlsGetValue(i: u32) -> usize {
        match (&*teb::host().fls.get()).get(i as usize) { Some(v) => { teb::set_last_error(0); *v } None => fail(87) as usize }
    }
    [full] fn FlsSetValue(i: u32, v: usize) -> i32 {
        match (&mut *teb::host().fls.get()).get_mut(i as usize) { Some(s) => { *s = v; 1 } None => fail(87) }
    }

    [full] fn IsThreadAFiber() -> i32 { (teb::fiber() != 0) as i32 }
    [full] fn ConvertThreadToFiberEx(data: usize, _flags: u32) -> usize { to_fiber(data) }
    [full] fn ConvertThreadToFiber(data: usize) -> usize { to_fiber(data) }
    [full] fn ConvertFiberToThread() -> i32 {
        let f = teb::fiber();
        if f == 0 { return fail(1281) }
        teb::set_fiber(0);
        drop(Box::from_raw(f as *mut Fiber));
        1
    }
    [full] fn CreateFiberEx(_commit: usize, reserve: usize, _flags: u32, start: usize, data: usize) -> usize {
        let size = (if reserve == 0 { 1 << 20 } else { reserve }.max(256 << 10) + (128 << 10) + 0xffff) & !0xffff;
        let p = libc::mmap(std::ptr::null_mut(), size, 3, libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0);
        if p == libc::MAP_FAILED { return fail(8) as usize }
        let lo = p as usize;
        libc::mprotect(p, 4096, libc::PROT_NONE);
        // Laid out for switch_stack: six registers, then the address to
        // return to, leaving rsp 8 off a 16 byte boundary as after a call.
        let sp = lo + size - 8 - 7 * 8;
        *((sp + 48) as *mut usize) = fiber_main as usize;
        let r = teb::new_records();
        Box::into_raw(Box::new(Fiber {
            data, rsp: sp, start, stack: (lo + 4096, lo + size), records: (r, r), fls: vec![0; teb::FLS_SLOTS], owned: lo,
        })) as usize
    }
    [full] fn CreateFiber(size: usize, start: usize, data: usize) -> usize { CreateFiberEx(0, size, 0, start, data) }
    [full] fn DeleteFiber(f: usize) {
        if f == teb::fiber() { abi::thread_leave(1) }
        let b = Box::from_raw(f as *mut Fiber);
        if b.owned != 0 { libc::munmap(b.owned as *mut _, b.stack.1 - b.owned); libc::free(b.records.0 as *mut _); }
    }
    [full] fn SwitchToFiber(to: usize) {
        let from = &mut *(teb::fiber() as *mut Fiber);
        let next = &mut *(to as *mut Fiber);
        from.records = teb::records();
        std::mem::swap(&mut from.fls, &mut *teb::host().fls.get());
        std::mem::swap(&mut next.fls, &mut *teb::host().fls.get());
        teb::set_records(next.records.0, next.records.1);
        teb::set_stack(next.stack.0, next.stack.1);
        teb::set_fiber(to);
        abi::switch_stack(&mut from.rsp, next.rsp);
    }

    [full] fn QueueUserAPC(f: usize, h: usize, arg: usize) -> u32 {
        let Some(o) = object::get(h) else { return fail(6) as u32 };
        queue_apc(&o, f, [arg, 0, 0]) as u32
    }

    [full] fn QueueUserWorkItem(f: usize, arg: usize, _flags: u32) -> i32 {
        ok(spawn(pool_once as usize, Box::into_raw(Box::new((f, arg))) as usize, 0, false).is_some())
    }
    [full] fn CreateThreadpoolWork(f: usize, arg: usize, _env: usize) -> usize {
        Box::into_raw(Box::new(PoolWork { f, arg, pending: 0.into() })) as usize
    }
    [full] fn SubmitThreadpoolWork(w: usize) {
        (*(w as *const PoolWork)).pending.fetch_add(1, SeqCst);
        if spawn(pool_work as usize, w, 0, false).is_none() { crate::diag::fatal("cannot start a pool thread", None) }
    }
    [full] fn WaitForThreadpoolWorkCallbacks(w: usize, _cancel: i32) {
        let p = &(*(w as *const PoolWork)).pending;
        loop { let v = p.load(SeqCst); if v == 0 { break } futex::wait(p, v, None); }
    }
    [optional "a few bytes are kept because a callback may still be running"] fn CloseThreadpoolWork(_w: usize) {}

    [full] fn RegisterWaitForSingleObject(out: *mut usize, h: usize, f: usize, arg: usize, ms: u32, flags: u32) -> i32 {
        let Some(object) = object::get(h) else { return fail(6) };
        let w = Box::into_raw(Box::new(RegisteredWait { object, f, arg, ms, once: flags & 8 != 0, cancel: event(), done: event() })) as usize;
        *out = w;
        ok(spawn(registered_wait as usize, w, 0, false).is_some())
    }
    [full] fn UnregisterWait(h: usize) -> i32 { unregister(h, false) }
    [partial "a completion event is set only after the callback has finished"] fn UnregisterWaitEx(h: usize, ev: usize) -> i32 {
        let r = unregister(h, ev != 0);
        if ev != 0 && ev != usize::MAX { super::sync::SetEvent(ev); }
        r
    }
}
