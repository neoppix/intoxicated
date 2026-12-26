//! Structured exception handling: finding handlers, running them, unwinding.
//!
//! Microsoft's C++ runtime ships with Studio and runs unmodified. It supplies
//! the language handlers (`__C_specific_handler`, `__CxxFrameHandler4`) and
//! expects the system to supply what is in this file.

use crate::abi::{self, Context, Record, RAX, RBP, RBX, RDI, RSI, RSP};
use crate::unwind::{self, RuntimeFunction, EHANDLER, UHANDLER};
use crate::{diag, modules, registry, teb, trace};
use std::sync::RwLock;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExceptionRecord {
    pub code: u32,
    pub flags: u32,
    pub chain: u64,
    pub address: u64,
    pub count: u32,
    pub pad: u32,
    pub info: [u64; 15],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Dispatcher {
    control_pc: u64,
    base: u64,
    function: u64,
    establisher: u64,
    target_ip: u64,
    context: *mut Context,
    handler: u64,
    handler_data: u64,
    history: u64,
    scope: u32,
    fill: u32,
}

const NONCONTINUABLE: u32 = 0x1;
const UNWINDING: u32 = 0x2;
const EXIT_UNWIND: u32 = 0x4;
const STACK_INVALID: u32 = 0x8;
const NESTED_CALL: u32 = 0x10;
const TARGET_UNWIND: u32 = 0x20;
const COLLIDED_UNWIND: u32 = 0x40;

const STATUS_UNWIND: u32 = 0xc000_0027;
pub const STATUS_UNWIND_CONSOLIDATE: u32 = 0x8000_0029;
const STATUS_LONGJUMP: u32 = 0x8000_0026;
const CXX: u32 = 0xe06d_7363;

const CONTINUE_EXECUTION: usize = 0;
const CONTINUE_SEARCH: usize = 1;

/// Function tables registered at run time, for generated code.
pub enum Dynamic {
    Table { base: u64, table: usize, count: usize },
    Callback { id: u64, base: u64, len: u64, f: usize, context: usize },
    Growable { table: usize, count: usize, lo: u64, hi: u64 },
}
pub static DYNAMIC: RwLock<Vec<Dynamic>> = RwLock::new(Vec::new());

pub fn lookup_dynamic(pc: u64) -> Option<(u64, *const RuntimeFunction)> {
    let hit = {
        let d = DYNAMIC.read().ok()?;
        let mut hit = None;
        for e in d.iter() {
            match *e {
                Dynamic::Table { base, table, count } if pc >= base && pc - base <= u32::MAX as u64 => {
                    // SAFETY: the caller of RtlAddFunctionTable promised the table.
                    if let Some(f) = unsafe { unwind::search(table as *const _, count, (pc - base) as u32) } {
                        return Some((base, f));
                    }
                }
                Dynamic::Growable { table, count, lo, hi } if pc >= lo && pc < hi => {
                    // SAFETY: as above, for RtlAddGrowableFunctionTable.
                    if let Some(f) = unsafe { unwind::search(table as *const _, count, (pc - lo) as u32) } {
                        return Some((lo, f));
                    }
                }
                Dynamic::Callback { base, len, f, context, .. } if pc >= base && pc < base + len => {
                    hit = Some((base, f, context));
                }
                _ => {}
            }
        }
        hit
    };
    let (base, f, context) = hit?;
    // SAFETY: registered through RtlInstallFunctionTableCallback.
    let e = unsafe { abi::call_pe(f, pc as usize, context, 0, 0) };
    (e != 0).then_some((base, e as *const RuntimeFunction))
}

enum Step {
    /// A frame with unwind data. `ctx` still describes this frame.
    Function { base: u64, function: *const RuntimeFunction },
    /// No unwind data: a leaf that has not touched its stack.
    Leaf,
    /// We ran into an unwind handler that was still running.
    Collided(*const Dispatcher),
    End,
}

/// Classifies the frame in `ctx`, first crossing any of our own frames.
unsafe fn classify(ctx: &mut Context, first: bool) -> Step {
    for _ in 0..1024 {
        if ctx.rip == abi::call_pe_ret() {
            let fp = ctx.gpr[RBP];
            let disp = *((fp - 16) as *const usize);
            if disp != 0 {
                return Step::Collided(disp as *const Dispatcher);
            }
            let top = *((fp - 8) as *const usize);
            if top <= teb::records().0 {
                return Step::End;
            }
            *ctx = (*(top as *const Record).sub(1)).caller();
            continue;
        }
        if ctx.rip == abi::consolidate_ret() {
            *ctx = **((ctx.gpr[RBP] - 8) as *const *const Context);
            continue;
        }
        if let Some((base, function)) = unwind::lookup(ctx.rip) {
            return Step::Function { base, function };
        }
        // An unknown address is only plausible for the frame that faulted,
        // for instance after a call through a null pointer.
        if first || modules::find_by_address(ctx.rip as usize).is_some() {
            return Step::Leaf;
        }
        return Step::End;
    }
    Step::End
}

fn stack_ok(sp: u64) -> bool {
    let (lo, hi) = teb::stack();
    sp >= lo && sp < hi && sp % 8 == 0
}

unsafe fn leave_leaf(ctx: &mut Context) {
    ctx.rip = *(ctx.rsp() as *const u64);
    ctx.gpr[RSP] += 8;
}

/// Return addresses in Windows code, innermost first.
pub fn addresses(start: &Context, max: usize) -> Vec<u64> {
    let mut ctx = *start;
    let mut out = Vec::new();
    // SAFETY: as in `walk`.
    unsafe {
        while out.len() < max && stack_ok(ctx.rsp()) {
            match classify(&mut ctx, false) {
                Step::Function { base, function } => {
                    out.push(ctx.rip);
                    let pc = ctx.rip;
                    unwind::virtual_unwind(0, base, pc, function, &mut ctx);
                }
                Step::Leaf => {
                    out.push(ctx.rip);
                    leave_leaf(&mut ctx);
                }
                Step::Collided(d) => ctx = *(*d).context,
                Step::End => break,
            }
        }
    }
    out
}

/// Symbolised frames for a report.
pub fn walk(start: &Context, max: usize) -> Vec<String> {
    let mut ctx = *start;
    let mut out = Vec::new();
    // SAFETY: every stack read is preceded by a bounds check against this
    // thread's stack.
    unsafe {
        while out.len() < max {
            if !stack_ok(ctx.rsp()) {
                break;
            }
            if ctx.rip == abi::call_pe_ret() {
                let top = *((ctx.gpr[RBP] - 8) as *const usize);
                if top > teb::records().0 {
                    let id = (*(top as *const Record).sub(1)).id as u32 & !abi::TRACED;
                    out.push(format!("[native: {}]", registry::by_id(id)));
                }
            }
            match classify(&mut ctx, out.is_empty()) {
                Step::Function { base, function } => {
                    out.push(diag::symbolize(ctx.rip));
                    let pc = ctx.rip;
                    unwind::virtual_unwind(0, base, pc, function, &mut ctx);
                }
                Step::Leaf => {
                    out.push(diag::symbolize(ctx.rip));
                    leave_leaf(&mut ctx);
                }
                Step::Collided(d) => {
                    out.push("[unwind handler]".into());
                    ctx = *(*d).context;
                }
                Step::End => break,
            }
        }
    }
    out
}

pub static VECTORED: RwLock<Vec<(usize, usize)>> = RwLock::new(Vec::new());
pub static UNHANDLED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Describes an exception for people.
pub unsafe fn describe(r: &ExceptionRecord) -> String {
    let name = match r.code {
        0xc000_0005 => {
            let what = ["read of", "write to", "", "", "", "", "", "", "execution of"];
            return format!("access violation, {} {:#x}", what.get(r.info[0] as usize).unwrap_or(&"access to"), r.info[1]);
        }
        0xc000_0094 => "integer division by zero",
        0xc000_001d => "illegal instruction",
        0x8000_0003 => "breakpoint",
        0xc000_00fd => "stack overflow",
        0x406d_1388 => "thread naming (old debugger convention)",
        0x4001_0006 | 0x4001_000a => "debug string",
        CXX if r.count >= 4 && r.info[2] != 0 => {
            let (obj, ti, base) = (r.info[1], r.info[2], r.info[3]);
            let arr = base + *((ti + 12) as *const u32) as u64;
            let n = (*(arr as *const u32)).min(16) as u64;
            let mut names = Vec::new();
            for i in 0..n {
                let ct = base + *((arr + 4 + 4 * i) as *const u32) as u64;
                let td = base + *((ct + 4) as *const u32) as u64;
                names.push(std::ffi::CStr::from_ptr((td + 16) as *const _).to_string_lossy().into_owned());
            }
            let mut s = format!("C++ exception {}", names.first().map_or("?", |s| s));
            if names.iter().any(|n| n == ".?AVexception@std@@") {
                // std::exception keeps its text pointer after the vtable.
                let p = *((obj + 8) as *const u64) as usize;
                if let Some(b) = diag::peek(p, 200) {
                    let e = b.iter().position(|c| *c == 0).unwrap_or(b.len());
                    s += &format!(" \"{}\"", String::from_utf8_lossy(&b[..e]));
                }
            }
            return s;
        }
        CXX => "C++ rethrow",
        _ => "exception",
    };
    format!("{name} (code {:#010x})", r.code)
}

/// Offers an exception to the handlers on the stack. Returns only if one of
/// them asked to continue execution.
pub unsafe fn dispatch(rec: &mut ExceptionRecord, ctx0: &mut Context) {
    trace!("exceptions", "{} at {}", describe(rec), diag::symbolize(ctx0.rip));
    let ptrs = [rec as *mut _ as usize, ctx0 as *mut _ as usize];
    let vectored: Vec<usize> = VECTORED.read().map(|v| v.iter().map(|h| h.1).collect()).unwrap_or_default();
    for h in vectored {
        if abi::call_pe(h, ptrs.as_ptr() as usize, 0, 0, 0) as i32 == -1 {
            return;
        }
    }

    let mut ctx = *ctx0;
    let mut first = true;
    let mut scope = 0;
    let mut nested = 0u64;
    loop {
        if !stack_ok(ctx.rsp()) {
            rec.flags |= STACK_INVALID;
            break;
        }
        match classify(&mut ctx, first) {
            Step::End => break,
            Step::Leaf => leave_leaf(&mut ctx),
            Step::Collided(d) => {
                scope = (*d).scope;
                ctx = *(*d).context;
                first = false;
                continue;
            }
            Step::Function { base, function } => {
                let mut here = ctx;
                let pc = ctx.rip;
                let f = unwind::virtual_unwind(EHANDLER, base, pc, function, &mut ctx);
                if f.handler != 0 {
                    if !stack_ok(f.establisher) {
                        rec.flags |= STACK_INVALID;
                        break;
                    }
                    let mut disp = Dispatcher {
                        control_pc: pc,
                        base,
                        function: function as u64,
                        establisher: f.establisher,
                        target_ip: 0,
                        context: &mut here,
                        handler: f.handler,
                        handler_data: f.handler_data,
                        history: 0,
                        scope,
                        fill: 0,
                    };
                    let r = abi::call_pe(
                        f.handler as usize,
                        rec as *mut _ as usize,
                        f.establisher as usize,
                        ctx0 as *mut _ as usize,
                        &mut disp as *mut _ as usize,
                    ) as u32 as usize;
                    if nested != 0 && f.establisher >= nested {
                        rec.flags &= !NESTED_CALL;
                        nested = 0;
                    }
                    match r {
                        CONTINUE_EXECUTION => {
                            if rec.flags & NONCONTINUABLE != 0 {
                                diag::fatal("a handler tried to continue a noncontinuable exception", Some(ctx0));
                            }
                            return;
                        }
                        CONTINUE_SEARCH => {}
                        2 => {
                            rec.flags |= NESTED_CALL;
                            nested = nested.max(disp.establisher);
                        }
                        n => diag::fatal(&format!("exception handler returned {n}"), Some(ctx0)),
                    }
                }
            }
        }
        first = false;
        scope = 0;
    }
    unhandled(rec, ctx0)
}

/// Nothing on the stack wanted the exception.
pub unsafe fn unhandled(rec: &ExceptionRecord, ctx: &Context) -> ! {
    diag::fatal(&format!("unhandled {}", describe(rec)), Some(ctx))
}

pub unsafe fn raise(code: u32, flags: u32, args: &[u64], caller: &Record) {
    let mut ctx = caller.caller();
    let mut rec = ExceptionRecord {
        code,
        flags: flags & NONCONTINUABLE,
        chain: 0,
        address: ctx.rip,
        count: args.len() as u32,
        pad: 0,
        info: [0; 15],
    };
    rec.info[..args.len()].copy_from_slice(args);
    dispatch(&mut rec, &mut ctx);
    restore(&mut ctx, None)
}

/// RtlUnwindEx: runs the unwind handlers of every frame up to `target_frame`,
/// then continues at `target_ip` in that frame.
pub unsafe fn unwind_to(target_frame: u64, target_ip: u64, rec: *mut ExceptionRecord, ret: u64, caller: &Record) -> ! {
    let mut own = ExceptionRecord { code: STATUS_UNWIND, flags: 0, chain: 0, address: caller.ret, count: 0, pad: 0, info: [0; 15] };
    let rec = if rec.is_null() { &mut own } else { &mut *rec };
    rec.flags |= UNWINDING | if target_frame == 0 { EXIT_UNWIND } else { 0 };
    let mut ctx = caller.caller();
    let origin = ctx;
    let mut scope = 0;
    let mut collided = 0;
    loop {
        if !stack_ok(ctx.rsp()) {
            diag::fatal("the stack is damaged; unwinding left its bounds", Some(&origin));
        }
        match classify(&mut ctx, false) {
            Step::End => {
                diag::fatal(&format!("unwinding never reached its target frame {target_frame:#x}"), Some(&origin))
            }
            Step::Leaf => leave_leaf(&mut ctx),
            Step::Collided(d) => {
                // Handlers up to here have run; take over from the older
                // unwind, in the scope after the one that raised.
                scope = (*d).scope;
                collided = COLLIDED_UNWIND;
                ctx = *(*d).context;
                continue;
            }
            Step::Function { base, function } => {
                let pc = ctx.rip;
                let mut up = ctx;
                let f = unwind::virtual_unwind(UHANDLER, base, pc, function, &mut up);
                let at_target = f.establisher == target_frame;
                if target_frame != 0 && f.establisher > target_frame {
                    diag::fatal(
                        &format!("unwinding passed its target frame {target_frame:#x}, now at {:#x}", f.establisher),
                        Some(&origin),
                    );
                }
                if f.handler != 0 {
                    rec.flags |= collided | if at_target { TARGET_UNWIND } else { 0 };
                    ctx.gpr[RAX] = ret;
                    let mut disp = Dispatcher {
                        control_pc: pc,
                        base,
                        function: function as u64,
                        establisher: f.establisher,
                        target_ip,
                        context: &mut ctx,
                        handler: f.handler,
                        handler_data: f.handler_data,
                        history: 0,
                        scope,
                        fill: 0,
                    };
                    let d = &mut disp as *mut Dispatcher as usize;
                    let r = abi::call_unwind_handler(
                        f.handler as usize,
                        rec as *mut _ as usize,
                        f.establisher as usize,
                        &mut ctx as *mut _ as usize,
                        d,
                    ) as u32 as usize;
                    if r != CONTINUE_SEARCH {
                        diag::fatal(&format!("unwind handler returned {r}"), Some(&origin));
                    }
                    rec.flags &= !(COLLIDED_UNWIND | TARGET_UNWIND);
                }
                if at_target {
                    ctx.gpr[RAX] = ret;
                    if rec.code != STATUS_UNWIND_CONSOLIDATE {
                        ctx.rip = target_ip;
                    }
                    trace!("exceptions", "handled in {}", diag::symbolize(ctx.rip));
                    restore(&mut ctx, Some(rec))
                }
                ctx = up;
            }
        }
        scope = 0;
        collided = 0;
    }
}

#[repr(C)]
struct JumpBuffer {
    frame: u64,
    rbx: u64,
    rsp: u64,
    rbp: u64,
    rsi: u64,
    rdi: u64,
    r12_15: [u64; 4],
    rip: u64,
    mxcsr: u32,
    fpcsr: u16,
    spare: u16,
    xmm: [u128; 10],
}

/// RtlRestoreContext, including the two record types that change its meaning.
pub unsafe fn restore(ctx: &mut Context, rec: Option<&mut ExceptionRecord>) -> ! {
    if let Some(r) = rec {
        if r.code == STATUS_UNWIND_CONSOLIDATE && r.count >= 1 {
            teb::trim_records(ctx.rsp());
            let mut at = *ctx;
            at.rip = abi::consolidate(ctx, r as *mut _ as usize, r.info[0] as usize);
            teb::trim_records(at.rsp());
            abi::restore_context(&at)
        }
        if r.code == STATUS_LONGJUMP && r.count >= 1 {
            let j = &*(r.info[0] as *const JumpBuffer);
            for (i, v) in [(RBX, j.rbx), (RSP, j.rsp), (RBP, j.rbp), (RSI, j.rsi), (RDI, j.rdi)] {
                ctx.gpr[i] = v;
            }
            ctx.gpr[12..16].copy_from_slice(&j.r12_15);
            for (i, x) in (6..16).enumerate() {
                ctx.xmm[x] = (std::ptr::addr_of!(j.xmm) as *const u128).add(i).read_unaligned();
            }
            ctx.rip = j.rip;
            ctx.mxcsr = j.mxcsr;
        }
    }
    teb::trim_records(ctx.rsp());
    abi::restore_context(ctx)
}
