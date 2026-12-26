//! Kernel objects and handles: events, semaphores, mutexes, threads, timers
//! and files, and waiting on any combination of them.
//!
//! One lock guards the signal state of all objects. That is what makes
//! waiting for several objects at once atomic, and it is held only for a few
//! instructions. The locks games actually contend on (critical sections, SRW
//! locks, condition variables, WaitOnAddress) never come here; see dll/sync.rs.

use crate::{abi, futex, teb};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

pub enum State {
    Event { manual: bool, set: bool },
    Semaphore { count: i32, max: i32 },
    Mutex { owner: u32, depth: u32, abandoned: bool },
    Thread { tid: u32, done: bool, code: u32 },
    Timer { manual: bool, set: bool, generation: u64 },
    Process { pid: i32, code: Option<u32> },
    /// Always ready: files opened for blocking use.
    Ready,
}

pub struct Object {
    pub name: String,
    state: UnsafeCell<State>,
    waiters: UnsafeCell<Vec<*const AtomicU32>>,
    pub body: Body,
}

pub enum Body {
    None,
    /// The access token of this process.
    Token,
    File(crate::dll::file::File),
    Mapping(crate::dll::file::Mapping),
    Find(Mutex<crate::dll::file::Find>),
    Port(crate::dll::file::Port),
    Socket(crate::dll::net::Socket),
    Thread(crate::dll::thread::Control),
    /// A list of processes or a watched directory.
    Other(Box<dyn std::any::Any + Send + Sync>),
}

// SAFETY: `state` and `waiters` are only touched with LOCK held.
unsafe impl Send for Object {}
unsafe impl Sync for Object {}

static LOCK: Mutex<()> = Mutex::new(());

type Guard = MutexGuard<'static, ()>;

fn lock() -> Guard {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Object {
    pub fn new(state: State) -> Arc<Object> {
        Self::with(state, Body::None, "")
    }
    pub fn with(state: State, body: Body, name: &str) -> Arc<Object> {
        Arc::new(Object { name: name.into(), state: state.into(), waiters: Vec::new().into(), body })
    }
    /// Reads or changes the state; `f` returns whether waiters should look.
    pub fn update<R>(&self, f: impl FnOnce(&mut State) -> (R, bool)) -> R {
        let _g = lock();
        // SAFETY: LOCK is held.
        let (r, signal) = f(unsafe { &mut *self.state.get() });
        if signal {
            // SAFETY: LOCK is held; a waiter unregisters under it before its
            // word goes out of scope.
            for w in unsafe { &*self.waiters.get() } {
                unsafe { &**w }.store(1, Ordering::Release);
                futex::wake(unsafe { &**w }, 1);
            }
        }
        r
    }
    pub fn is_thread(&self) -> bool {
        self.update(|s| (matches!(s, State::Thread { .. }), false))
    }
}

/// Tries to take one object for `tid`. With `commit` false, only tests.
fn take(s: &mut State, tid: u32, commit: bool) -> Option<bool> {
    match s {
        State::Event { manual, set } | State::Timer { manual, set, .. } => {
            if !*set {
                return None;
            }
            if commit && !*manual {
                *set = false;
            }
        }
        State::Semaphore { count, .. } => {
            if *count == 0 {
                return None;
            }
            if commit {
                *count -= 1;
            }
        }
        State::Mutex { owner, depth, abandoned } => {
            if *owner != 0 && *owner != tid {
                return None;
            }
            if commit {
                *owner = tid;
                *depth += 1;
                return Some(std::mem::take(abandoned));
            }
        }
        State::Thread { done, .. } => {
            if !*done {
                return None;
            }
        }
        State::Process { code, .. } => {
            (*code)?;
        }
        State::Ready => {}
    }
    Some(false)
}

pub const WAIT_ABANDONED: u32 = 0x80;
pub const WAIT_IO_COMPLETION: u32 = 0xc0;
pub const WAIT_TIMEOUT: u32 = 0x102;

fn attempt(objs: &[Arc<Object>], all: bool, tid: u32) -> Option<u32> {
    // SAFETY: the caller holds LOCK.
    let st = |o: &Arc<Object>| unsafe { &mut *o.state.get() };
    if all {
        if !objs.iter().all(|o| take(st(o), tid, false).is_some()) {
            return None;
        }
        let mut r = 0;
        for o in objs {
            if take(st(o), tid, true) == Some(true) {
                r = WAIT_ABANDONED;
            }
        }
        return Some(r);
    }
    for (i, o) in objs.iter().enumerate() {
        if let Some(ab) = take(st(o), tid, true) {
            return Some(i as u32 + if ab { WAIT_ABANDONED } else { 0 });
        }
    }
    None
}

/// Runs queued APCs. Returns whether there were any.
///
/// # Safety
/// Calls into Windows code; the API doing so must be declared `cb`.
pub unsafe fn run_apcs() -> bool {
    let mut any = false;
    loop {
        let next = teb::host().apcs.lock().unwrap().pop_front();
        let Some((f, arg)) = next else { return any };
        abi::call_pe(f, arg[0], arg[1], arg[2], 0);
        any = true;
    }
}

/// # Safety
/// With `alertable`, as `run_apcs`.
pub unsafe fn wait(objs: &[Arc<Object>], all: bool, deadline: Option<Instant>, alertable: bool) -> u32 {
    let tid = teb::tid();
    let word = AtomicU32::new(0);
    let host = teb::host();
    if alertable {
        host.alert.store(&word as *const _ as usize, Ordering::SeqCst);
    }
    let mut g = lock();
    let done = |r: u32| {
        if alertable {
            // Whoever pokes the word holds the queue lock while doing so.
            let _q = host.apcs.lock().unwrap();
            host.alert.store(0, Ordering::SeqCst);
        }
        r
    };
    if let Some(r) = attempt(objs, all, tid) {
        drop(g);
        return done(r);
    }
    for o in objs {
        (*o.waiters.get()).push(&word);
    }
    let r = loop {
        if alertable && !host.apcs.lock().unwrap().is_empty() {
            break WAIT_IO_COMPLETION;
        }
        drop(g);
        let in_time = futex::wait(&word, 0, deadline);
        g = lock();
        word.store(0, Ordering::Relaxed);
        if let Some(r) = attempt(objs, all, tid) {
            break r;
        }
        if !in_time {
            break WAIT_TIMEOUT;
        }
    };
    for o in objs {
        (*o.waiters.get()).retain(|w| !std::ptr::eq(*w, &word));
    }
    drop(g);
    let r = done(r);
    if r == WAIT_IO_COMPLETION {
        run_apcs();
    }
    r
}

/// Marks mutexes of a dead thread as abandoned.
pub fn abandon(tid: u32) {
    let all: Vec<_> = HANDLES.lock().unwrap().iter().flatten().cloned().collect();
    for o in all {
        o.update(|s| match s {
            State::Mutex { owner, depth, abandoned } if *owner == tid => {
                (*owner, *depth, *abandoned) = (0, 0, true);
                ((), true)
            }
            _ => ((), false),
        });
    }
}

static HANDLES: Mutex<Vec<Option<Arc<Object>>>> = Mutex::new(Vec::new());
static NAMED: Mutex<Vec<std::sync::Weak<Object>>> = Mutex::new(Vec::new());

pub const CURRENT_PROCESS: usize = usize::MAX;
pub const CURRENT_THREAD: usize = usize::MAX - 1;

/// Handles are multiples of four, as on Windows, and never 0.
pub fn insert(o: Arc<Object>) -> usize {
    let mut h = HANDLES.lock().unwrap();
    // The first slots stay free for the three standard handles.
    if h.len() < 8 {
        h.resize(8, None);
    }
    let i = match h.iter().skip(8).position(|s| s.is_none()) {
        Some(i) => i + 8,
        None => {
            h.push(None);
            h.len() - 1
        }
    };
    h[i] = Some(o);
    (i + 1) * 4
}

pub fn insert_at(handle: usize, o: Arc<Object>) {
    let mut h = HANDLES.lock().unwrap();
    if h.len() < 8 {
        h.resize(8, None);
    }
    h[handle / 4 - 1] = Some(o);
}

pub fn get(handle: usize) -> Option<Arc<Object>> {
    if handle == CURRENT_THREAD {
        return teb::host().object.get().cloned();
    }
    if handle == 0 || handle % 4 != 0 {
        return None;
    }
    HANDLES.lock().unwrap().get(handle / 4 - 1)?.clone()
}

pub fn close(handle: usize) -> bool {
    if handle == CURRENT_PROCESS || handle == CURRENT_THREAD {
        return true;
    }
    if handle == 0 || handle % 4 != 0 {
        return false;
    }
    // Dropped after the table lock is released: a file may take time to close.
    let old = HANDLES.lock().unwrap().get_mut(handle / 4 - 1).and_then(|s| s.take());
    old.is_some()
}

/// Opens or creates a named object. The flag says it existed already.
pub fn named(name: &str, make: impl FnOnce() -> Arc<Object>) -> (Arc<Object>, bool) {
    if name.is_empty() {
        return (make(), false);
    }
    let mut n = NAMED.lock().unwrap();
    n.retain(|w| w.strong_count() > 0);
    if let Some(o) = n.iter().filter_map(|w| w.upgrade()).find(|o| o.name == name) {
        return (o, true);
    }
    let o = make();
    n.push(Arc::downgrade(&o));
    (o, false)
}

pub fn open_named(name: &str) -> Option<Arc<Object>> {
    NAMED.lock().unwrap().iter().filter_map(|w| w.upgrade()).find(|o| o.name == name)
}
