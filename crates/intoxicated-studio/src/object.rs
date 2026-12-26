//! Kernel objects and handles: events, semaphores, mutexes, threads, timers
//! and files, and waiting on any combination of them.
//!
//! One lock guards the signal state of all objects. That is what makes
//! waiting for several objects at once atomic, and it is held only for a few
//! instructions. The locks games actually contend on (critical sections, SRW
//! locks, condition variables, WaitOnAddress) never come here; see dll/sync.rs.

use crate::shared::{self, Shared};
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
    /// Where the state really is, if other processes see it.
    shared: Option<Shared>,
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
    Afd(crate::dll::net::afd::Device),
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
        Arc::new(Object { name: name.into(), state: state.into(), waiters: Vec::new().into(), body, shared: None })
    }
    /// An event, semaphore or mutex that other processes can open by name.
    /// The flag says one of them has it already.
    pub fn everywhere(state: State, name: &str) -> (Arc<Object>, bool) {
        let _g = lock();
        let gate = shared::gate();
        let s = gate.as_ref().and_then(|_| Shared::new(name, &state));
        if s.is_none() { crate::warn_once!("named objects are not shared with other instances") }
        let (shared, old) = s.map_or((None, false), |(s, old)| (Some(s), old));
        (Arc::new(Object { name: name.into(), state: state.into(), waiters: Vec::new().into(), body: Body::None, shared }), old)
    }
    /// Reads or changes the state; `f` returns whether waiters should look.
    pub fn update<R>(&self, f: impl FnOnce(&mut State) -> (R, bool)) -> R {
        let _g = lock();
        // SAFETY: LOCK is held.
        let state = unsafe { &mut *self.state.get() };
        let gate = self.shared.as_ref().and_then(|s| { let g = shared::gate(); s.load(state); g });
        let (r, signal) = f(state);
        if let Some(s) = &self.shared { s.store(state) }
        drop(gate);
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

/// Tries to end a wait, with the state of shared objects fetched and put
/// back around it.
fn attempt(objs: &[Arc<Object>], all: bool, tid: u32) -> Option<u32> {
    if objs.iter().all(|o| o.shared.is_none()) { return attempt_here(objs, all, tid) }
    let _gate = shared::gate();
    // SAFETY: the caller holds LOCK.
    let each = |f: &dyn Fn(&Shared, &mut State)| for o in objs { if let Some(s) = &o.shared { f(s, unsafe { &mut *o.state.get() }) } };
    each(&|s, st| s.load(st));
    let r = attempt_here(objs, all, tid);
    if r.is_some() { each(&|s, st| s.store(st)) }
    r
}

fn attempt_here(objs: &[Arc<Object>], all: bool, tid: u32) -> Option<u32> {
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
        // Other processes cannot wake us; look again every few milliseconds.
        let look = objs.iter().any(|o| o.shared.is_some()).then(|| Instant::now() + std::time::Duration::from_millis(4));
        let until = match (deadline, look) { (Some(d), Some(l)) => Some(d.min(l)), (d, l) => d.or(l) };
        let in_time = futex::wait(&word, 0, until) || until != deadline;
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

fn known(n: &mut Vec<std::sync::Weak<Object>>, name: &str) -> Option<Arc<Object>> {
    n.retain(|w| w.strong_count() > 0);
    n.iter().filter_map(|w| w.upgrade()).find(|o| o.name == name)
}

/// Opens or creates a named object. The flag says it existed already; `make`
/// reports whether another process had it.
pub fn named(name: &str, make: impl FnOnce() -> Option<(Arc<Object>, bool)>) -> Option<(Arc<Object>, bool)> {
    let mut n = NAMED.lock().unwrap();
    if let Some(o) = known(&mut n, name) { return Some((o, true)) }
    let (o, old) = make()?;
    n.push(Arc::downgrade(&o));
    Some((o, old))
}

/// An event, semaphore or mutex, shared between processes if it has a name.
pub fn signal(name: &str, state: State) -> (Arc<Object>, bool) {
    if name.is_empty() { return (Object::new(state), false) }
    named(name, || Some(Object::everywhere(state, name))).unwrap()
}

pub fn open_named(name: &str) -> Option<Arc<Object>> {
    named(name, || {
        let (s, state) = gated(|| Shared::open(name))?;
        Some((Arc::new(Object { name: name.into(), state: state.into(), waiters: Vec::new().into(), body: Body::None, shared: Some(s) }), true))
    }).map(|r| r.0)
}

/// Runs `f` while no other process or thread changes shared objects.
pub fn gated<R>(f: impl FnOnce() -> Option<R>) -> Option<R> {
    let _l = lock();
    let _g = shared::gate()?;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two objects of one name, as two processes would hold them.
    #[test]
    fn shared_state_travels() {
        crate::dll::file::mount("C:", &std::env::temp_dir());
        let name = format!("intox test {}", std::process::id());
        let (a, old) = Object::everywhere(State::Semaphore { count: 1, max: 2 }, &name);
        assert!(!old);
        let (b, old) = Object::everywhere(State::Semaphore { count: 2, max: 2 }, &name);
        assert!(old);
        assert_eq!(attempt(&[b.clone()], false, 4), Some(0));
        assert_eq!(attempt(&[a.clone()], false, 4), None, "taken through the other");
        a.update(|s| { if let State::Semaphore { count, .. } = s { *count += 1 } ((), true) });
        assert_eq!(attempt(&[b.clone()], false, 4), Some(0));
        drop((a, b));
        let (c, old) = Object::everywhere(State::Mutex { owner: 0, depth: 0, abandoned: false }, &name);
        assert!(!old, "all handles were gone");
        // A process that cannot exist holds it.
        c.shared.as_ref().unwrap().pretend_owner(i32::MAX as u32);
        assert_eq!(attempt(&[c], false, 4), Some(WAIT_ABANDONED));
    }
}
