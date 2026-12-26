//! Thread and process blocks. Windows code reaches the TEB through gs, which
//! FreeBSD leaves to the application (its own thread pointer is fs), so
//! thread-local storage in Studio runs at full native speed.

use crate::abi::{Record, TEB_HOST, TEB_REC_END, TEB_REC_TOP};
use std::arch::asm;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

macro_rules! gs {
    ($off:expr) => {{
        let v: usize;
        // SAFETY: gs points at a TEB on every thread that runs Windows code.
        unsafe { asm!("mov {}, gs:[{o}]", out(reg) v, o = const $off, options(nostack, readonly, preserves_flags)) };
        v
    }};
}

const TEB_SIZE: usize = 0x2000;
const RECORDS: usize = 512;
pub const TLS_MODULES: usize = 256;
pub const FLS_SLOTS: usize = 1024;

const AMD64_SET_GSBASE: i32 = 131;

extern "C" {
    fn sysarch(number: i32, args: *mut libc::c_void) -> i32;
}

/// Our own per-thread data, reached through the TEB.
pub struct Host {
    pub teb: usize,
    pub tid: u32,
    pub pthread: usize,
    pub object: std::sync::OnceLock<std::sync::Arc<crate::object::Object>>,
    /// Queued user APCs, and the futex word to poke while the thread waits
    /// alertably.
    pub apcs: Mutex<std::collections::VecDeque<(usize, [usize; 3])>>,
    pub alert: AtomicUsize,
    /// Bottom of the record stack in use; each fiber has its own.
    pub records: std::cell::Cell<usize>,
    pub tls: usize,
    pub fls: std::cell::UnsafeCell<Vec<usize>>,
    pub description: Mutex<String>,
}

static THREADS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static NEXT_TID: AtomicU32 = AtomicU32::new(1);
static PEB: AtomicUsize = AtomicUsize::new(0);

fn zeroed(n: usize) -> usize {
    // SAFETY: a fresh allocation; page alignment suits every user.
    let p = unsafe { libc::aligned_alloc(4096, (n + 4095) & !4095) };
    assert!(!p.is_null(), "out of memory for a thread block");
    // SAFETY: `p` has at least `n` bytes.
    unsafe { std::ptr::write_bytes(p.cast::<u8>(), 0, n) };
    p as usize
}

unsafe fn put<T>(a: usize, v: T) {
    (a as *mut T).write_unaligned(v)
}

pub fn peb() -> usize {
    let p = PEB.load(Ordering::Acquire);
    if p != 0 {
        return p;
    }
    let p = zeroed(0x1000);
    // SAFETY: `p` is a zeroed page and every offset below is inside it.
    unsafe {
        let params = zeroed(0x1000);
        let ldr = zeroed(0x1000);
        put(ldr, 0x58u32);
        put(ldr + 4, 1u8);
        for l in [0x10, 0x20, 0x30] {
            put(ldr + l, ldr + l);
            put(ldr + l + 8, ldr + l);
        }
        put(p + 0x18, ldr);
        put(p + 0x20, params);
        put(p + 0x30, crate::dll::heap::PROCESS_HEAP);
        put(p + 0xb8, cpus() as u32);
        put(p + 0x110, crate::dll::sync::loader_lock_address());
        put(p + 0x118, 10u32);
        put(p + 0x11c, 0u32);
        put(p + 0x120, WINDOWS_BUILD as u16);
        put(p + 0x124, 2u32);
    }
    match PEB.compare_exchange(0, p, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => p,
        Err(old) => old,
    }
}

/// The version we answer with: Windows 10 22H2.
pub const WINDOWS_BUILD: u32 = 19045;

pub fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(64)
}

/// Gives the calling thread a TEB. `lo..hi` is its stack.
pub fn attach(lo: usize, hi: usize) -> &'static Host {
    let teb = zeroed(TEB_SIZE);
    let records = zeroed(RECORDS * std::mem::size_of::<Record>());
    let tls = zeroed(TLS_MODULES * 8);
    let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed) * 4;
    let host: &'static Host = Box::leak(Box::new(Host {
        teb,
        tid,
        // SAFETY: no preconditions.
        pthread: unsafe { libc::pthread_self() } as usize,
        object: Default::default(),
        apcs: Default::default(),
        alert: 0.into(),
        records: records.into(),
        tls,
        fls: std::cell::UnsafeCell::new(vec![0; FLS_SLOTS]),
        description: Mutex::new(String::new()),
    }));
    // SAFETY: offsets are inside the fresh TEB; sysarch reads the pointer we
    // pass and sets this thread's gs base, which nothing else uses.
    unsafe {
        put(teb + 0x08, hi);
        put(teb + 0x10, lo);
        put(teb + 0x30, teb);
        put(teb + 0x40, std::process::id() as u64);
        put(teb + 0x48, tid as u64);
        put(teb + 0x58, tls);
        put(teb + 0x60, peb());
        put(teb + 0x1478, lo);
        put(teb + TEB_HOST, host as *const Host as usize);
        put(teb + TEB_REC_TOP, records);
        put(teb + TEB_REC_END, records + RECORDS * std::mem::size_of::<Record>());
        let mut base = teb;
        let r = sysarch(AMD64_SET_GSBASE, (&mut base as *mut usize).cast());
        assert_eq!(r, 0, "cannot set the gs base");
    }
    THREADS.lock().unwrap().push(host as *const Host as usize);
    host
}

/// Forgets the calling thread. Its blocks are freed by `free` later, because
/// the thread is still running on them.
pub fn detach() {
    let h = host() as *const Host as usize;
    THREADS.lock().unwrap().retain(|t| *t != h);
}

/// Switches the record stack, for fibers. Returns nothing: the caller keeps
/// the old (base, top) from `records()`.
pub fn set_records(base: usize, top: usize) {
    let h = host();
    h.records.set(base);
    // SAFETY: our own TEB.
    unsafe {
        put(h.teb + TEB_REC_TOP, top);
        put(h.teb + TEB_REC_END, base + RECORDS * std::mem::size_of::<Record>());
    }
}

pub fn new_records() -> usize {
    zeroed(RECORDS * std::mem::size_of::<Record>())
}

/// The TEB field Windows code reads for GetCurrentFiber.
pub fn set_fiber(f: usize) {
    // SAFETY: our own TEB.
    unsafe { put(host().teb + 0x20, f) }
}

pub fn fiber() -> usize {
    gs!(0x20)
}

/// For signal handlers: never waits for the list.
pub fn pthreads() -> Vec<usize> {
    // SAFETY: as in `each`.
    THREADS.try_lock().map(|l| l.iter().map(|t| unsafe { (*(*t as *const Host)).pthread }).collect()).unwrap_or_default()
}

/// Runs `f` for every thread that has a TEB.
pub fn each(mut f: impl FnMut(&'static Host)) {
    for t in THREADS.lock().unwrap().iter() {
        // SAFETY: hosts are leaked boxes and stay valid.
        f(unsafe { &*(*t as *const Host) })
    }
}

fn gs_base() -> usize {
    let mut b = 0usize;
    // SAFETY: 130 is AMD64_GET_GSBASE, which writes one pointer.
    unsafe { sysarch(130, (&mut b as *mut usize).cast()) };
    b
}

pub fn host() -> &'static Host {
    // SAFETY: set in `attach` and never freed.
    let h = gs!(TEB_HOST);
    // SAFETY: as above.
    unsafe { &*(h as *const Host) }
}

/// Thread id, or 0 on a thread without a TEB.
pub fn try_tid() -> u32 {
    if gs_base() == 0 {
        0
    } else {
        tid()
    }
}

pub fn attached() -> bool {
    gs_base() != 0
}

#[inline(always)]
pub fn tid() -> u32 {
    gs!(0x48) as u32
}

#[inline(always)]
pub fn last_error() -> u32 {
    gs!(0x68) as u32
}

#[inline(always)]
pub fn set_last_error(e: u32) {
    // SAFETY: as in `gs!`.
    unsafe { asm!("mov gs:[0x68], {:e}", in(reg) e, options(nostack, preserves_flags)) };
}

pub fn stack() -> (u64, u64) {
    (gs!(0x10) as u64, gs!(0x08) as u64)
}

pub fn set_stack(lo: usize, hi: usize) {
    let t = host().teb;
    // SAFETY: our own TEB.
    unsafe {
        put(t + 0x08, hi);
        put(t + 0x10, lo);
        put(t + 0x1478, lo);
    }
}

pub fn records() -> (usize, usize) {
    (host().records.get(), gs!(TEB_REC_TOP))
}

pub fn set_record_top(top: usize) {
    // SAFETY: our own TEB.
    unsafe { put(host().teb + TEB_REC_TOP, top) }
}

/// The record of the API call being executed. Only for `cb` functions.
pub fn current_record() -> &'static Record {
    let (base, top) = records();
    assert!(top > base, "no API call is on record; is the function declared `cb`?");
    // SAFETY: the slot below the top was filled by transition_entry.
    unsafe { &*((top as *const Record).sub(1)) }
}

/// Drops records of calls whose frames lie below `rsp`: they were abandoned.
pub fn trim_records(rsp: u64) {
    let (base, mut top) = records();
    let n = std::mem::size_of::<Record>();
    // SAFETY: slots between base and top are initialised.
    while top > base && unsafe { (*((top - n) as *const Record)).rsp } < rsp {
        top -= n;
    }
    set_record_top(top);
}

/// Pushes a record by hand, for code that was interrupted instead of calling.
pub fn push_record(r: Record) {
    let (_, top) = records();
    assert!(top < gs!(TEB_REC_END), "record stack exhausted");
    // SAFETY: `top` is a free slot, checked above.
    unsafe { (top as *mut Record).write(r) };
    set_record_top(top + std::mem::size_of::<Record>());
}
