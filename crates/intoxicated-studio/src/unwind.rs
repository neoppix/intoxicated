//! x64 unwind data: finds a function's entry in .pdata and undoes its frame.
//! Written from Microsoft's published "x64 exception handling" description.

use crate::abi::{Context, RSP};
use crate::modules::{self, Module};

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeFunction {
    pub begin: u32,
    pub end: u32,
    pub unwind: u32,
}

pub const EHANDLER: u8 = 1;
pub const UHANDLER: u8 = 2;
const CHAININFO: u8 = 4;

unsafe fn rd<T: Copy>(a: u64) -> T {
    (a as *const T).read_unaligned()
}

/// Binary search of a sorted function table.
///
/// # Safety
/// `table` must point at `n` readable entries.
pub unsafe fn search(table: *const RuntimeFunction, n: usize, rva: u32) -> Option<*const RuntimeFunction> {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let e = table.add(mid);
        if rva < (*e).begin {
            hi = mid;
        } else if rva >= (*e).end {
            lo = mid + 1;
        } else {
            return Some(e);
        }
    }
    None
}

/// Image base and function entry for an address, or None for a leaf function
/// or an address outside every module.
pub fn lookup(pc: u64) -> Option<(u64, *const RuntimeFunction)> {
    if let Some(m) = modules::find_by_address(pc as usize) {
        return lookup_in(m, pc);
    }
    crate::seh::lookup_dynamic(pc)
}

fn lookup_in(m: &Module, pc: u64) -> Option<(u64, *const RuntimeFunction)> {
    let base = m.base as u64;
    // SAFETY: the loader checked that the exception directory is inside the
    // mapped image.
    unsafe {
        let e = search(m.pdata.0 as *const RuntimeFunction, m.pdata.1, (pc - base) as u32)?;
        // Low bit set: the entry points at another entry.
        if (*e).unwind & 1 != 0 {
            return Some((base, (base + ((*e).unwind & !1) as u64) as *const RuntimeFunction));
        }
        Some((base, e))
    }
}

/// Result of undoing one frame.
pub struct Frame {
    /// Address of the language handler, if the frame has one of the kind asked for.
    pub handler: u64,
    pub handler_data: u64,
    pub establisher: u64,
}

/// Undoes the frame of the function containing `pc`, updating `ctx` to the
/// caller's registers.
///
/// # Safety
/// `ctx` must describe a live stack, and `func` must belong to `base`.
pub unsafe fn virtual_unwind(kind: u8, base: u64, pc: u64, func: *const RuntimeFunction, ctx: &mut Context) -> Frame {
    let mut info = base + (*func).unwind as u64;
    let off = pc.wrapping_sub(base + (*func).begin as u64);
    let prolog = rd::<u8>(info + 1) as u64;
    let in_prolog = off < prolog;

    let freg = (rd::<u8>(info + 3) & 15) as usize;
    let foff = (rd::<u8>(info + 3) >> 4) as u64 * 16;
    let mut establisher = ctx.rsp();
    if freg != 0 {
        let set = !in_prolog || rd::<u8>(info) >> 3 & CHAININFO != 0 || {
            let n = rd::<u8>(info + 2) as u64;
            let mut i = 0;
            let mut hit = false;
            while i < n {
                let at = rd::<u8>(info + 4 + 2 * i) as u64;
                let op = rd::<u8>(info + 5 + 2 * i);
                if op & 15 == 3 {
                    hit = off >= at;
                    break;
                }
                i += slots(op);
            }
            hit
        };
        if set {
            establisher = ctx.gpr[freg] - foff;
        }
    }

    if !in_prolog && epilog(pc, base, func, ctx, freg) {
        return Frame { handler: 0, handler_data: 0, establisher };
    }

    let mut first = true;
    let mut machine_frame = false;
    loop {
        let flags = rd::<u8>(info) >> 3;
        let n = rd::<u8>(info + 2) as u64;
        let freg = (rd::<u8>(info + 3) & 15) as usize;
        let foff = (rd::<u8>(info + 3) >> 4) as u64 * 16;
        let mut i = 0;
        while i < n {
            let at = rd::<u8>(info + 4 + 2 * i) as u64;
            let op = rd::<u8>(info + 5 + 2 * i);
            let arg = (op >> 4) as usize;
            let w16 = |k: u64| rd::<u16>(info + 4 + 2 * (i + k)) as u64;
            let w32 = |k: u64| rd::<u32>(info + 4 + 2 * (i + k)) as u64;
            // Inside the prologue only the part already executed is undone.
            if !(first && in_prolog && off < at) {
                match op & 15 {
                    0 => {
                        ctx.gpr[arg] = rd(ctx.rsp());
                        ctx.gpr[RSP] += 8;
                    }
                    1 if arg == 0 => ctx.gpr[RSP] += w16(1) * 8,
                    1 => ctx.gpr[RSP] += w32(1),
                    2 => ctx.gpr[RSP] += arg as u64 * 8 + 8,
                    3 => ctx.gpr[RSP] = ctx.gpr[freg] - foff,
                    4 => ctx.gpr[arg] = rd(establisher + w16(1) * 8),
                    5 => ctx.gpr[arg] = rd(establisher + w32(1)),
                    8 => ctx.xmm[arg] = rd(establisher + w16(1) * 16),
                    9 => ctx.xmm[arg] = rd(establisher + w32(1)),
                    10 => {
                        let f = ctx.rsp() + arg as u64 * 8;
                        ctx.rip = rd(f);
                        ctx.gpr[RSP] = rd(f + 24);
                        machine_frame = true;
                    }
                    _ => {}
                }
            }
            i += slots(op);
        }
        let tail = info + 4 + 2 * ((n + 1) & !1);
        if flags & CHAININFO != 0 {
            info = base + rd::<RuntimeFunction>(tail).unwind as u64;
            first = false;
            continue;
        }
        if !machine_frame {
            ctx.rip = rd(ctx.rsp());
            ctx.gpr[RSP] += 8;
        }
        if flags & kind != 0 && !(first && in_prolog) {
            return Frame { handler: base + rd::<u32>(tail) as u64, handler_data: tail + 4, establisher };
        }
        return Frame { handler: 0, handler_data: 0, establisher };
    }
}

fn slots(op: u8) -> u64 {
    match op & 15 {
        1 if op >> 4 == 0 => 2,
        1 => 3,
        4 | 8 => 2,
        5 | 9 => 3,
        _ => 1,
    }
}

/// If `pc` is inside an epilogue, finishes it and returns true. Epilogues have
/// a fixed shape: an optional stack adjustment, pops, then ret or a tail jump.
unsafe fn epilog(pc: u64, base: u64, func: *const RuntimeFunction, ctx: &mut Context, freg: usize) -> bool {
    let end = base + (*func).end as u64;
    let b = |a: u64| if a < end { rd::<u8>(a) } else { 0xcc };
    let mut p = pc;
    let mut rsp = ctx.rsp();
    if b(p) == 0x48 && b(p + 1) == 0x83 && b(p + 2) == 0xc4 {
        rsp = rsp.wrapping_add(rd::<i8>(p + 3) as u64);
        p += 4;
    } else if b(p) == 0x48 && b(p + 1) == 0x81 && b(p + 2) == 0xc4 {
        rsp = rsp.wrapping_add(rd::<i32>(p + 3) as u64);
        p += 7;
    } else if b(p) & 0xfe == 0x48 && b(p + 1) == 0x8d && b(p + 2) & 0x38 == 0x20 && freg != 0 {
        // lea rsp, [frame + disp]
        let rm = (b(p + 2) & 7) as usize | ((b(p) & 1) as usize) << 3;
        if rm != freg || rm & 7 == 4 {
            return false;
        }
        match b(p + 2) >> 6 {
            1 => {
                rsp = ctx.gpr[rm].wrapping_add(rd::<i8>(p + 3) as u64);
                p += 4;
            }
            2 => {
                rsp = ctx.gpr[rm].wrapping_add(rd::<i32>(p + 3) as u64);
                p += 7;
            }
            _ => return false,
        }
    }
    let mut pops = [0usize; 16];
    let mut n = 0;
    loop {
        let (r, len) = match (b(p), b(p + 1)) {
            (o @ 0x58..=0x5f, _) => ((o & 7) as usize, 1),
            (0x41, o @ 0x58..=0x5f) => ((o & 7) as usize + 8, 2),
            _ => break,
        };
        if n == 16 {
            return false;
        }
        pops[n] = r;
        n += 1;
        p += len;
    }
    let done = match (b(p), b(p + 1)) {
        (0xc3, _) | (0xc2, _) | (0xf3, 0xc3) => true,
        // A jmp is only an epilogue when it leaves the function.
        (0xeb, _) => {
            let t = (p + 2).wrapping_add(rd::<i8>(p + 1) as u64);
            t < base + (*func).begin as u64 || t >= end
        }
        (0xe9, _) => {
            let t = (p + 5).wrapping_add(rd::<i32>(p + 1) as u64);
            t < base + (*func).begin as u64 || t >= end
        }
        // jmp [rip+x] and rex.w jmp r/m, the tail call forms.
        (0xff, 0x25) => true,
        (0x48, 0xff) => b(p + 2) & 0x38 == 0x20,
        _ => false,
    };
    if !done {
        return false;
    }
    for r in &pops[..n] {
        ctx.gpr[*r] = rd(rsp);
        rsp += 8;
    }
    ctx.rip = rd(rsp);
    ctx.gpr[RSP] = rsp + 8;
    true
}
