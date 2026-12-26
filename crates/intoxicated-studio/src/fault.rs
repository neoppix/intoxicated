//! Turns FreeBSD signals from Windows code into Windows exceptions, and
//! faults in our own code into a report.

use crate::abi::{self, Context, Record, RSP};
use crate::seh::{self, ExceptionRecord};
use crate::{diag, modules, registry, teb};
use std::sync::atomic::{AtomicBool, Ordering};

// <machine/trap.h>; the libc crate lacks them.
const FPE_INTOVF: i32 = 1;
const FPE_INTDIV: i32 = 2;

#[repr(C)]
struct Block {
    ctx: Context,
    rec: ExceptionRecord,
}

pub fn install() {
    // SAFETY: a zeroed sigaction is valid; the handler has the SA_SIGINFO shape.
    unsafe {
        let mut a: libc::sigaction = std::mem::zeroed();
        a.sa_sigaction = handler as usize;
        a.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut a.sa_mask);
        for s in [libc::SIGSEGV, libc::SIGBUS, libc::SIGFPE, libc::SIGILL, libc::SIGTRAP] {
            libc::sigaction(s, &a, std::ptr::null_mut());
        }
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        a.sa_sigaction = snapshot as usize;
        a.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        libc::sigaction(libc::SIGINFO, &a, std::ptr::null_mut());
        libc::sigaction(libc::SIGUSR2, &a, std::ptr::null_mut());
    }
}

/// Every thread needs its own signal stack: the fault may be a full stack.
pub fn thread_stack() {
    const N: usize = 256 << 10;
    // SAFETY: a fresh allocation handed to the kernel for this thread.
    unsafe {
        let s = libc::stack_t { ss_sp: libc::malloc(N).cast(), ss_size: N, ss_flags: 0 };
        libc::sigaltstack(&s, std::ptr::null_mut());
    }
}

/// SIGINFO (Ctrl+T, or `kill -INFO`) prints what every thread is doing. The
/// thread that gets it passes SIGUSR2 on to all others.
unsafe extern "C" fn snapshot(sig: i32, _si: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    let errno = *libc::__error();
    if sig == libc::SIGINFO {
        for t in teb::pthreads() {
            libc::pthread_kill(t as libc::pthread_t, libc::SIGUSR2);
        }
    } else if teb::attached() {
        let ctx = to_context(&(*(uc as *mut libc::ucontext_t)).uc_mcontext);
        let mut s = format!("in {}\n", diag::symbolize(ctx.rip));
        if native(ctx.rip as usize) {
            s += &caller_hints(&ctx);
        } else {
            s += &diag::backtrace(&ctx);
        }
        diag::line("snapshot", &s);
    }
    *libc::__error() = errno;
}

/// A thread inside our code: the recorded call if there is one, then
/// addresses on the stack that look like callers. The first is reliable.
unsafe fn caller_hints(ctx: &Context) -> String {
    let mut t = String::new();
    let (_, hi) = teb::stack();
    let mut n = 0;
    let mut after = Vec::new();
    for p in (ctx.rsp()..hi.min(ctx.rsp() + 0x3000)).step_by(8) {
        let v = *(p as *const u64);
        if n < 14 && modules::find_by_address(v as usize).is_some_and(|m| m.is_code(v as usize)) {
            t += &format!("  ? {}\n", diag::symbolize(v));
            n += 1;
        }
    }
    let (base, top) = teb::records();
    if top > base {
        let r = teb::current_record();
        after.push(format!("  recorded call: {}\n", registry::by_id(r.id as u32 & !abi::TRACED)));
        after.push(diag::backtrace(&r.caller()));
    }
    t + &after.concat()
}

unsafe fn to_context(m: &libc::mcontext_t) -> Context {
    let mut c = Context::zeroed();
    c.gpr = [
        m.mc_rax, m.mc_rcx, m.mc_rdx, m.mc_rbx, m.mc_rsp, m.mc_rbp, m.mc_rsi, m.mc_rdi, m.mc_r8, m.mc_r9, m.mc_r10,
        m.mc_r11, m.mc_r12, m.mc_r13, m.mc_r14, m.mc_r15,
    ]
    .map(|v| v as u64);
    c.rip = m.mc_rip as u64;
    c.eflags = m.mc_rflags as u32;
    let fx = std::ptr::addr_of!(m.mc_fpstate) as *const u8;
    std::ptr::copy_nonoverlapping(fx, c.fx_head.as_mut_ptr(), 512);
    c.mxcsr = u32::from_le_bytes(c.fx_head[24..28].try_into().unwrap());
    c
}

fn native(a: usize) -> bool {
    if registry::table().arena.contains(a) {
        return true;
    }
    // SAFETY: dladdr only looks the address up.
    unsafe {
        let mut i: libc::Dl_info = std::mem::zeroed();
        modules::find_by_address(a).is_none() && libc::dladdr(a as *const _, &mut i) != 0
    }
}

unsafe extern "C" fn handler(sig: i32, si: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    static DYING: AtomicBool = AtomicBool::new(false);
    let uc = &mut *(uc as *mut libc::ucontext_t);
    let m = &mut uc.uc_mcontext;
    let ctx = to_context(m);
    let addr = (*si).si_addr as u64;
    if !teb::attached() || native(ctx.rip as usize) {
        if DYING.swap(true, Ordering::Relaxed) {
            libc::_exit(71);
        }
        let mut t = format!("signal {sig} in our own code at {}, address {addr:#x}", diag::symbolize(ctx.rip));
        if teb::attached() {
            let (base, top) = teb::records();
            if top > base {
                let r = teb::current_record();
                t += &format!("\n  last recorded call: {}", registry::by_id(r.id as u32 & !abi::TRACED));
                diag::fatal(&t, Some(&r.caller()));
            }
            t += "\n  likely callers:\n";
            t += &caller_hints(&ctx);
        }
        t += &format!("\n{}", diag::registers(&ctx));
        diag::fatal(&t, None);
    }

    let (lo, hi) = teb::stack();
    if ctx.rsp() < lo + 0x4000 || ctx.rsp() > hi {
        diag::fatal(&format!("stack overflow or damaged stack pointer at {}", diag::symbolize(ctx.rip)), None);
    }
    let code = diag::peek(ctx.rip as usize, 2).unwrap_or_default();
    if code == [0xcd, 0x29] {
        diag::fatal(&format!("Studio aborted itself (fast fail {})", ctx.gpr[abi::RCX] as u32), Some(&ctx));
    }

    let mut rec = ExceptionRecord { code: 0, flags: 0, chain: 0, address: ctx.rip, count: 0, pad: 0, info: [0; 15] };
    match sig {
        libc::SIGFPE if (*si).si_code == FPE_INTDIV => rec.code = 0xc000_0094,
        libc::SIGFPE if (*si).si_code == FPE_INTOVF => rec.code = 0xc000_0095,
        libc::SIGFPE => rec.code = 0xc000_02b4,
        libc::SIGILL => rec.code = 0xc000_001d,
        libc::SIGTRAP if ctx.eflags & 0x100 != 0 => rec.code = 0x8000_0004,
        libc::SIGTRAP => {
            rec.code = 0x8000_0003;
            // Windows reports the address of the int3 itself.
            rec.address = ctx.rip - 1;
        }
        _ => {
            rec.code = 0xc000_0005;
            rec.count = 2;
            // Page fault error code: bit 1 is a write, bit 4 an instruction fetch.
            let e = m.mc_err;
            rec.info[0] = if e & 16 != 0 { 8 } else { (e >> 1 & 1) as u64 };
            rec.info[1] = addr;
        }
    }
    let mut ctx = ctx;
    ctx.rip = rec.address;

    // Continue on the thread's own stack, below everything the interrupted
    // code may be using, so handlers run in ordinary context.
    let at = (ctx.rsp() - 256 - std::mem::size_of::<Block>() as u64) & !63;
    (at as *mut Block).write(Block { ctx, rec });
    m.mc_rip = landing as usize as i64;
    m.mc_rdi = at as i64;
    m.mc_rsp = (at - 8) as i64;
    m.mc_rflags &= !0x500;
}

unsafe extern "sysv64" fn landing(b: *mut Block) -> ! {
    let b = &mut *b;
    let g = &b.ctx.gpr;
    // To the unwinder this looks like a call made by the faulting instruction.
    let mut r = Record {
        ret: b.ctx.rip,
        rsp: g[RSP] - 8,
        rbx: g[3],
        rbp: g[5],
        rsi: g[6],
        rdi: g[7],
        r12: g[12],
        r13: g[13],
        r14: g[14],
        r15: g[15],
        id: u32::MAX as u64 >> 1,
        pad: 0,
        xmm: [0; 10],
    };
    r.xmm.copy_from_slice(&b.ctx.xmm[6..16]);
    teb::push_record(r);
    seh::dispatch(&mut b.rec, &mut b.ctx);
    seh::restore(&mut b.ctx, None)
}
