//! Heaps on top of FreeBSD's allocator. Each block carries its exact size,
//! because HeapSize must return what was asked for: the C runtime relies on
//! it to zero the part of a block that grew.

use super::fail;
use crate::api;

pub const PROCESS_HEAP: usize = 0x15_0000;
const MAGIC: u64 = 0x6869_6768_6b6f_6f6c;
const ZERO: u32 = 8;

#[repr(C)]
struct Head {
    size: usize,
    magic: u64,
}

unsafe fn head(p: usize, what: &str) -> *mut Head {
    let h = (p - 16) as *mut Head;
    if (*h).magic != MAGIC ^ p as u64 {
        crate::diag::fatal(&format!("heap corruption: {what} of {p:#x}, which is not a live heap block"), None);
    }
    h
}

pub unsafe fn alloc(n: usize, zero: bool) -> usize {
    let Some(total) = n.checked_add(16) else { return 0 };
    let p = if zero { libc::calloc(1, total) } else { libc::malloc(total) } as usize;
    if p == 0 {
        return 0;
    }
    *(p as *mut Head) = Head { size: n, magic: MAGIC ^ (p + 16) as u64 };
    p + 16
}

pub unsafe fn free(p: usize) {
    if p != 0 {
        let h = head(p, "free");
        (*h).magic = 0;
        libc::free(h.cast());
    }
}

unsafe fn realloc(p: usize, n: usize, flags: u32) -> usize {
    if p == 0 {
        return 0;
    }
    let old = (*head(p, "reallocation")).size;
    if flags & 0x10 != 0 {
        // In place only.
        if n > old {
            return 0;
        }
        (*head(p, "reallocation")).size = n;
        return p;
    }
    let q = alloc(n, false);
    if q == 0 {
        return 0;
    }
    std::ptr::copy_nonoverlapping(p as *const u8, q as *mut u8, old.min(n));
    if flags & ZERO != 0 && n > old {
        std::ptr::write_bytes((q + old) as *mut u8, 0, n - old);
    }
    free(p);
    q
}

unsafe fn or_nomem(p: usize) -> usize {
    if p == 0 {
        fail(8);
    }
    p
}

api! { exports "kernel32.dll";
    [full] fn GetProcessHeap() -> usize { PROCESS_HEAP }
    [partial "all heaps share one allocator; HeapDestroy does not free leftover blocks"] fn HeapCreate(_o: u32, _i: usize, _m: usize) -> usize {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(PROCESS_HEAP + 0x1_0000);
        NEXT.fetch_add(0x1_0000, std::sync::atomic::Ordering::Relaxed)
    }
    [partial "leftover blocks are not freed"] fn HeapDestroy(_h: usize) -> i32 { 1 }
    [full] fn HeapAlloc(_h: usize, flags: u32, n: usize) -> usize { alloc(n, flags & ZERO != 0) }
    [full] fn HeapReAlloc(_h: usize, flags: u32, p: usize, n: usize) -> usize { realloc(p, n, flags) }
    [full] fn HeapFree(_h: usize, _f: u32, p: usize) -> i32 { free(p); 1 }
    [full] fn HeapSize(_h: usize, _f: u32, p: usize) -> usize { (*head(p, "size query")).size }
    [full] fn HeapValidate(_h: usize, _f: u32, p: usize) -> i32 { if p != 0 { head(p, "validation"); } 1 }
    [optional "the allocator trims itself"] fn HeapCompact(_h: usize, _f: u32) -> usize { 1 << 20 }
    [optional "tuning only"] fn HeapSetInformation(_h: usize, _c: u32, _p: usize, _n: usize) -> i32 { 1 }

    [full] fn LocalAlloc(flags: u32, n: usize) -> usize { or_nomem(alloc(n, flags & 0x40 != 0)) }
    [full] fn LocalReAlloc(p: usize, n: usize, flags: u32) -> usize { or_nomem(realloc(p, n, if flags & 0x40 != 0 { ZERO } else { 0 })) }
    [full] fn LocalFree(p: usize) -> usize { free(p); 0 }
    // Movable blocks do not move here, so handle and pointer are the same.
    [full] fn GlobalAlloc(flags: u32, n: usize) -> usize { or_nomem(alloc(n, flags & 0x40 != 0)) }
    [full] fn GlobalReAlloc(p: usize, n: usize, flags: u32) -> usize { or_nomem(realloc(p, n, if flags & 0x40 != 0 { ZERO } else { 0 })) }
    [full] fn GlobalFree(p: usize) -> usize { free(p); 0 }
    [full] fn GlobalLock(p: usize) -> usize { p }
    [full] fn GlobalUnlock(_p: usize) -> i32 { fail(0) }
    [full] fn GlobalHandle(p: usize) -> usize { p }
    [full] fn GlobalSize(p: usize) -> usize { if p == 0 { 0 } else { (*head(p, "size query")).size } }
}
