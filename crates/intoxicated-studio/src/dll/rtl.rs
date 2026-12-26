//! The exception and unwinding API.

use crate::abi::{self, Context};
use crate::seh::{self, Dynamic, ExceptionRecord, DYNAMIC, UNHANDLED, VECTORED};
use crate::unwind::{self, RuntimeFunction};
use crate::{api, modules, teb};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(1);

fn add_vectored(first: u32, f: usize) -> usize {
    let id = NEXT.fetch_add(1, Ordering::Relaxed) * 16;
    let mut v = VECTORED.write().unwrap();
    let at = if first != 0 { 0 } else { v.len() };
    v.insert(at, (id, f));
    id
}

fn frames(skip: usize, max: usize, start: Context) -> Vec<u64> {
    seh::addresses(&start, skip + max).into_iter().skip(skip).collect()
}

api! { exports "kernel32.dll";
    [full cb] fn RaiseException(code: u32, flags: u32, n: u32, args: *const u64) {
        let a = if args.is_null() { &[][..] } else { std::slice::from_raw_parts(args, n.min(15) as usize) };
        seh::raise(code, flags, a, teb::current_record())
    }
    [full cb] fn RtlRaiseException(rec: *mut ExceptionRecord) {
        let mut ctx = teb::current_record().caller();
        (*rec).address = ctx.rip;
        seh::dispatch(&mut *rec, &mut ctx);
        seh::restore(&mut ctx, None)
    }
    [full cb] fn RtlUnwindEx(frame: u64, ip: u64, rec: *mut ExceptionRecord, ret: u64, _ctx: usize, _hist: usize) {
        seh::unwind_to(frame, ip, rec, ret, teb::current_record())
    }
    [full cb] fn RtlUnwind(frame: u64, ip: u64, rec: *mut ExceptionRecord, ret: u64) {
        seh::unwind_to(frame, ip, rec, ret, teb::current_record())
    }
    [full cb] fn RtlRestoreContext(ctx: *mut Context, rec: *mut ExceptionRecord) {
        let mut c = *ctx;
        seh::restore(&mut c, rec.as_mut())
    }
    [full] fn RtlLookupFunctionEntry(pc: u64, base: *mut u64, _hist: usize) -> *const RuntimeFunction {
        match unwind::lookup(pc) {
            Some((b, f)) => { *base = b; f }
            None => {
                if let Some(m) = modules::find_by_address(pc as usize) { *base = m.base as u64 }
                std::ptr::null()
            }
        }
    }
    [full] fn RtlVirtualUnwind(kind: u32, base: u64, pc: u64, f: *const RuntimeFunction, ctx: *mut Context, data: *mut u64, frame: *mut u64, _ptrs: usize) -> u64 {
        let r = unwind::virtual_unwind(kind as u8, base, pc, f, &mut *ctx);
        *data = r.handler_data;
        *frame = r.establisher;
        r.handler
    }
    [full] fn RtlPcToFileHeader(pc: usize, base: *mut usize) -> usize {
        let b = modules::find_by_address(pc).map_or(0, |m| m.base);
        *base = b;
        b
    }
    [full cb] fn RtlCaptureStackBackTrace(skip: u32, n: u32, out: *mut u64, hash: *mut u32) -> u16 {
        let mut f = frames(skip as usize, n as usize, teb::current_record().caller());
        f.truncate(n as usize);
        std::ptr::copy_nonoverlapping(f.as_ptr(), out, f.len());
        if !hash.is_null() { *hash = f.iter().fold(0u32, |a, x| a.wrapping_add(*x as u32)) }
        f.len() as u16
    }
    [full] fn RtlAddFunctionTable(table: usize, count: u32, base: u64) -> u8 {
        DYNAMIC.write().unwrap().push(Dynamic::Table { base, table, count: count as usize });
        1
    }
    [full] fn RtlDeleteFunctionTable(table: usize) -> u8 {
        let mut d = DYNAMIC.write().unwrap();
        let n = d.len();
        d.retain(|e| match e { Dynamic::Table { table: t, .. } => *t != table, Dynamic::Callback { id, .. } => *id as usize != table, _ => true });
        (d.len() != n) as u8
    }
    [full] fn RtlInstallFunctionTableCallback(id: u64, base: u64, len: u32, f: usize, context: usize, _dll: usize) -> u8 {
        DYNAMIC.write().unwrap().push(Dynamic::Callback { id, base, len: len as u64, f, context });
        1
    }
    [full] fn RtlAddGrowableFunctionTable(out: *mut usize, table: usize, count: u32, _max: u32, lo: u64, hi: u64) -> u32 {
        DYNAMIC.write().unwrap().push(Dynamic::Growable { table, count: count as usize, lo, hi });
        *out = table;
        0
    }
    [full] fn RtlGrowFunctionTable(h: usize, n: u32) {
        for e in DYNAMIC.write().unwrap().iter_mut() {
            if let Dynamic::Growable { table, count, .. } = e { if *table == h { *count = n as usize } }
        }
    }
    [full] fn RtlDeleteGrowableFunctionTable(h: usize) {
        DYNAMIC.write().unwrap().retain(|e| !matches!(e, Dynamic::Growable { table, .. } if *table == h));
    }
    [full] fn AddVectoredExceptionHandler(first: u32, f: usize) -> usize { add_vectored(first, f) }
    [full] fn RemoveVectoredExceptionHandler(h: usize) -> u32 {
        let mut v = VECTORED.write().unwrap();
        let n = v.len();
        v.retain(|x| x.0 != h);
        (v.len() != n) as u32
    }
    [partial "remembered, but our own report is printed instead of calling it"] fn SetUnhandledExceptionFilter(f: usize) -> usize { UNHANDLED.swap(f, Ordering::AcqRel) }
    [full cb] fn UnhandledExceptionFilter(p: *const [usize; 2]) -> i32 {
        let [r, c] = *p;
        seh::unhandled(&*(r as *const ExceptionRecord), &*(c as *const Context))
    }
    [optional "there is no debugger"] fn OutputDebugStringA(p: *const i8) { crate::trace!("debug", "{}", super::narrow(p).trim_end()) }
    [optional "there is no debugger"] fn OutputDebugStringW(p: *const u16) { crate::trace!("debug", "{}", super::wide(p).trim_end()) }
    [full] fn IsDebuggerPresent() -> i32 { 0 }
    [full] fn CheckRemoteDebuggerPresent(_p: usize, out: *mut i32) -> i32 { *out = 0; 1 }
    [full cb] fn DebugBreak() { seh::raise(0x8000_0003, 0, &[], teb::current_record()) }
}

/// Capturing registers cannot go through a compiled function.
pub fn capture() -> crate::registry::Export {
    crate::registry::Export {
        dll: "kernel32.dll",
        name: "RtlCaptureContext",
        addr: abi::capture_context(),
        fidelity: crate::registry::Fidelity::Full,
        callback: false,
    }
}
