//! Timers and waits of the thread pool. Each has a thread of its own while
//! it is in use: programs have a handful of them.

use super::system::filetime_now;
use super::thread::{event, spawn};
use crate::object::{self, Object, WAIT_TIMEOUT};
use crate::{abi, api, futex};
use std::sync::atomic::{AtomicU32, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Plan { at: Option<Instant>, period: u32, object: Option<Arc<Object>>, timeout: Option<Instant>, started: bool, closed: bool }

struct Item { f: usize, arg: usize, waits: bool, plan: Mutex<Plan>, change: Arc<Object>, busy: AtomicU32 }

fn create(f: usize, arg: usize, waits: bool) -> usize {
    Box::into_raw(Box::new(Item { f, arg, waits, plan: Default::default(), change: event(), busy: 0.into() })) as usize
}
unsafe fn item<'a>(p: usize) -> &'a Item { &*(p as *const Item) }

/// A FILETIME: negative counts from now.
unsafe fn when(p: *const i64) -> Option<Instant> {
    let t = *p.as_ref()?;
    let left = if t <= 0 { -t } else { t - filetime_now() as i64 };
    Some(Instant::now() + Duration::from_nanos(left.max(0) as u64 * 100))
}

fn changed(i: &Item, me: usize) {
    i.change.update(|s| { if let object::State::Event { set, .. } = s { *set = true } ((), true) });
    let mut p = i.plan.lock().unwrap();
    if !p.started && !p.closed {
        p.started = true;
        if spawn(run as usize, me, 0, false).is_none() { crate::diag::fatal("cannot start a pool thread", None) }
    }
}

unsafe extern "win64" fn run(me: usize) -> u32 {
    let i = item(me);
    loop {
        let (at, object, timeout) = {
            let p = i.plan.lock().unwrap();
            if p.closed { drop(p); drop(Box::from_raw(me as *mut Item)); return 0 }
            (p.at, p.object.clone(), p.timeout)
        };
        let mut l = vec![i.change.clone()];
        let armed = object.is_some();
        l.extend(object);
        let r = object::wait(&l, false, if armed { timeout } else { at }, false);
        if r == 0 { continue }
        // Claim it, unless it was changed in the meantime.
        {
            let mut p = i.plan.lock().unwrap();
            if p.closed { continue }
            if i.waits { p.object = None } else {
                if p.at != at { continue }
                p.at = if p.period > 0 { Some(Instant::now() + Duration::from_millis(p.period as u64)) } else { None };
            }
            i.busy.store(1, SeqCst);
        }
        abi::call_pe(i.f, 0, i.arg, me, if r == WAIT_TIMEOUT { WAIT_TIMEOUT as usize } else { 0 });
        i.busy.store(0, SeqCst);
        futex::wake_all(&i.busy);
    }
}

fn settle(i: &Item) { while i.busy.load(SeqCst) != 0 { futex::wait(&i.busy, 1, None); } }

fn close(me: usize) {
    // SAFETY: the caller owns it until now.
    let i = unsafe { item(me) };
    let mut p = i.plan.lock().unwrap();
    p.closed = true;
    let started = p.started;
    drop(p);
    if started { changed(i, me) } else { drop(unsafe { Box::from_raw(me as *mut Item) }) }
}

api! { exports "kernel32.dll";
    [full] fn CreateThreadpoolTimer(f: usize, arg: usize, _env: usize) -> usize { create(f, arg, false) }
    [full] fn SetThreadpoolTimer(t: usize, due: *const i64, period: u32, _w: u32) { let i = item(t); { let mut p = i.plan.lock().unwrap(); p.at = when(due); p.period = period; } changed(i, t) }
    [full] fn WaitForThreadpoolTimerCallbacks(t: usize, _cancel: i32) { settle(item(t)) }
    [full] fn CloseThreadpoolTimer(t: usize) { close(t) }
    [full] fn CreateThreadpoolWait(f: usize, arg: usize, _env: usize) -> usize { create(f, arg, true) }
    [full] fn SetThreadpoolWait(t: usize, h: usize, until: *const i64) { let i = item(t); { let mut p = i.plan.lock().unwrap(); p.object = object::get(h); p.timeout = when(until); } changed(i, t) }
    [full] fn WaitForThreadpoolWaitCallbacks(t: usize, _cancel: i32) { settle(item(t)) }
    [full] fn CloseThreadpoolWait(t: usize) { close(t) }
}
