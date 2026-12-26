//! The boundary between FreeBSD code (System V ABI) and Windows code (Win64
//! ABI), and the register-level routines neither Rust nor C can express.
//!
//! Most calls need nothing from this file: Rust compiles `extern "win64"`
//! functions directly, so an import is bound to the Rust function itself and a
//! call costs the same as any other call through a pointer.
//!
//! The assembly here exists for four reasons:
//!
//! 1. Exceptions have to walk the stack through our own frames, which have no
//!    Windows unwind data. `transition_entry` records the caller's registers
//!    when Windows code enters an API that may call back or raise, and
//!    `call_pe` marks where we call into Windows code. The unwinder in
//!    `seh.rs` joins the two.
//! 2. Capturing and restoring a complete register set.
//! 3. Leaving a thread from the middle of it (`ExitThread`), and fibers.
//! 4. API tracing without disturbing the traced call.

use std::arch::global_asm;

/// Win64 CONTEXT, 0x4d0 bytes.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Context {
    pub home: [u64; 6],
    pub flags: u32,
    pub mxcsr: u32,
    pub seg: [u16; 6],
    pub eflags: u32,
    pub dr: [u64; 6],
    /// rax rcx rdx rbx rsp rbp rsi rdi r8..r15
    pub gpr: [u64; 16],
    pub rip: u64,
    pub fx_head: [u8; 32],
    pub st: [u128; 8],
    pub xmm: [u128; 16],
    pub fx_tail: [u8; 96],
    pub vector: [u128; 26],
    pub debug: [u64; 6],
}

pub const RAX: usize = 0;
pub const RCX: usize = 1;
pub const RDX: usize = 2;
pub const RBX: usize = 3;
pub const RSP: usize = 4;
pub const RBP: usize = 5;
pub const RSI: usize = 6;
pub const RDI: usize = 7;

pub const CONTEXT_ALL: u32 = 0x10_001f;

impl Context {
    pub fn zeroed() -> Context {
        // SAFETY: every field is plain data for which all-zero is valid.
        let mut c: Context = unsafe { std::mem::zeroed() };
        c.flags = 0x10_000f;
        c.mxcsr = 0x1f80;
        c.eflags = 0x202;
        c.fx_head[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
        c.fx_head[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        c
    }
    pub fn rsp(&self) -> u64 {
        self.gpr[RSP]
    }
}

/// What `transition_entry` saves: enough to resume unwinding in the caller.
#[repr(C, align(16))]
pub struct Record {
    pub ret: u64,
    pub rsp: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub id: u64,
    pub pad: u64,
    pub xmm: [u128; 10],
}

impl Record {
    /// The caller's registers as they are once the API call has returned.
    pub fn caller(&self) -> Context {
        let mut c = Context::zeroed();
        c.rip = self.ret;
        c.gpr[RSP] = self.rsp + 8;
        c.gpr[RBX] = self.rbx;
        c.gpr[RBP] = self.rbp;
        c.gpr[RSI] = self.rsi;
        c.gpr[RDI] = self.rdi;
        c.gpr[12..16].copy_from_slice(&[self.r12, self.r13, self.r14, self.r15]);
        c.xmm[6..16].copy_from_slice(&self.xmm);
        c
    }
}

const _: () = {
    assert!(std::mem::size_of::<Context>() == 0x4d0);
    assert!(std::mem::offset_of!(Context, gpr) == 0x78);
    assert!(std::mem::offset_of!(Context, rip) == 0xf8);
    assert!(std::mem::offset_of!(Context, fx_head) == 0x100);
    assert!(std::mem::offset_of!(Context, xmm) == 0x1a0);
    assert!(std::mem::size_of::<Record>() == 256);
};

/// Set in `Record::id` when the call is being traced.
pub const TRACED: u32 = 1 << 31;

// Offsets into the TEB, past everything Windows defines. See teb.rs.
pub const TEB_HOST: usize = 0x1900;
pub const TEB_REC_TOP: usize = 0x1908;
pub const TEB_REC_END: usize = 0x1910;
pub const TEB_LEAVE_RSP: usize = 0x1918;

global_asm!(
    // ------------------------------------------------------------------
    // transition_entry
    //   Purpose:    first stop of an API call that may call back into
    //               Windows code, raise, or be traced.
    //   Convention: Win64 on entry, reached by a jmp from a generated thunk,
    //               so [rsp] is the caller's return address.
    //   In:         r11 = the Rust function, r10d = API id (bit 31: traced).
    //               rcx rdx r8 r9 xmm0-3 and the stack hold the arguments and
    //               are passed through untouched.
    //   Uses:       rax, r10, r11 (all volatile in Win64).
    //   Effect:     pushes a Record on the thread's record stack (gs based),
    //               swaps the return address for transition_return, then jumps
    //               to the function. No arguments are copied.
    ".p2align 4",
    ".globl intox_transition_entry",
    "intox_transition_entry:",
    "mov rax, gs:[{top}]",
    "cmp rax, gs:[{end}]",
    "jae 9f",
    "mov [rax + 0x10], rbx",
    "mov [rax + 0x18], rbp",
    "mov [rax + 0x20], rsi",
    "mov [rax + 0x28], rdi",
    "mov [rax + 0x30], r12",
    "mov [rax + 0x38], r13",
    "mov [rax + 0x40], r14",
    "mov [rax + 0x48], r15",
    "mov [rax + 0x50], r10",
    "movaps [rax + 0x60], xmm6",
    "movaps [rax + 0x70], xmm7",
    "movaps [rax + 0x80], xmm8",
    "movaps [rax + 0x90], xmm9",
    "movaps [rax + 0xa0], xmm10",
    "movaps [rax + 0xb0], xmm11",
    "movaps [rax + 0xc0], xmm12",
    "movaps [rax + 0xd0], xmm13",
    "movaps [rax + 0xe0], xmm14",
    "movaps [rax + 0xf0], xmm15",
    "mov r10, [rsp]",
    "mov [rax], r10",
    "mov [rax + 8], rsp",
    "add rax, 256",
    "mov gs:[{top}], rax",
    "lea r10, [rip + intox_transition_return]",
    "mov [rsp], r10",
    "test dword ptr [rax - 256 + 0x50], 0x80000000",
    "jnz 5f",
    "jmp r11",
    // Traced: keep the argument registers and the target across the log call.
    // rsp is 8 mod 16 here, as at any function entry.
    "5:",
    "push rcx",
    "push rdx",
    "push r8",
    "push r9",
    "push r11",
    "sub rsp, 0x60",
    "movaps [rsp + 0x20], xmm0",
    "movaps [rsp + 0x30], xmm1",
    "movaps [rsp + 0x40], xmm2",
    "movaps [rsp + 0x50], xmm3",
    "lea rcx, [rax - 256]",   // the Record
    "lea rdx, [rsp + 0x68]",  // r9 r8 rdx rcx, in memory order
    "call {trace_enter}",
    "movaps xmm0, [rsp + 0x20]",
    "movaps xmm1, [rsp + 0x30]",
    "movaps xmm2, [rsp + 0x40]",
    "movaps xmm3, [rsp + 0x50]",
    "add rsp, 0x60",
    "pop r11",
    "pop r9",
    "pop r8",
    "pop rdx",
    "pop rcx",
    "jmp r11",
    "9: ud2", // record stack exhausted: runaway callback recursion
    // ------------------------------------------------------------------
    // transition_return
    //   Purpose:    where the function above returns to.
    //   In:         rax / xmm0 = result, passed through untouched.
    //   Uses:       r10, r11 (volatile).
    //   Effect:     pops the Record and jumps to the real return address.
    ".p2align 4",
    ".globl intox_transition_return",
    "intox_transition_return:",
    "mov r10, gs:[{top}]",
    "sub r10, 256",
    "test dword ptr [r10 + 0x50], 0x80000000",
    "jnz 6f",
    "mov gs:[{top}], r10",
    "jmp [r10]",
    // Traced: rsp is 0 mod 16 here because the return address is popped.
    "6:",
    "sub rsp, 0x40",
    "mov [rsp + 0x30], rax",
    "movaps [rsp + 0x20], xmm0",
    "mov rcx, r10",
    "mov rdx, rax",
    "call {trace_leave}",
    "mov rax, [rsp + 0x30]",
    "movaps xmm0, [rsp + 0x20]",
    "add rsp, 0x40",
    "mov r10, gs:[{top}]",
    "sub r10, 256",
    "mov gs:[{top}], r10",
    "jmp [r10]",
    // ------------------------------------------------------------------
    // unimplemented_entry
    //   Purpose:    target of an import nobody implements. Reached through
    //               transition_entry, so the caller's registers are on record.
    //   Effect:     reports and ends the process; never returns.
    ".p2align 4",
    ".globl intox_unimplemented_entry",
    "intox_unimplemented_entry:",
    "mov rcx, gs:[{top}]",
    "sub rcx, 256",
    "sub rsp, 0x28",
    "call {unimplemented}",
    "ud2",
    // ------------------------------------------------------------------
    // call_pe(f, a, b, c, d, dispatcher) -> u64
    //   Purpose:    call a Windows function from Rust so that the unwinder can
    //               recognise the boundary.
    //   Convention: System V in, Win64 out.
    //   In:         rdi = function, rsi rdx rcx r8 = its arguments,
    //               r9 = DispatcherContext while running an unwind handler,
    //               otherwise 0.
    //   Frame:      [rbp-8] = record stack top at the call, [rbp-16] = r9,
    //               [rbp-0x40] 32 bytes of Win64 home space.
    //   Preserves:  everything System V asks for; Win64 preserves a superset.
    ".p2align 4",
    ".globl intox_call_pe",
    "intox_call_pe:",
    "push rbp",
    "mov rbp, rsp",
    "sub rsp, 0x40",
    "mov rax, gs:[{top}]",
    "mov [rbp - 8], rax",
    "mov [rbp - 16], r9",
    "mov rax, rdi",
    "mov r10, rcx",
    "mov rcx, rsi",
    "mov r9, r8",
    "mov r8, r10",
    "call rax",
    ".globl intox_call_pe_ret",
    "intox_call_pe_ret:",
    "leave",
    "ret",
    // ------------------------------------------------------------------
    // call_pe_n(f, args, n) -> u64
    //   Purpose:    call_pe for functions with more than four arguments.
    //   Convention: System V in, Win64 out.
    //   In:         rdi = function, rsi = array of at least 4 values,
    //               rdx = how many of them there are.
    //   Frame:      as in call_pe, so the unwinder treats both alike; the
    //               fifth argument on go above the home space, which moves
    //               down with rsp. rdx is rounded up to keep it aligned.
    //   Return:     through intox_call_pe_ret, whose `leave` drops it all.
    //   Preserves:  as call_pe. Uses r10 and r11.
    ".p2align 4",
    ".globl intox_call_pe_n",
    "intox_call_pe_n:",
    "push rbp",
    "mov rbp, rsp",
    "sub rsp, 0x40",
    "mov rax, gs:[{top}]",
    "mov [rbp - 8], rax",
    "mov qword ptr [rbp - 16], 0",
    "mov rax, rdi",
    "lea r10, [rdx + 1]",
    "and r10, -2",
    "shl r10, 3",
    "sub rsp, r10",
    "2:",
    "cmp rdx, 4",
    "jbe 3f",
    "mov r11, [rsi + rdx*8 - 8]",
    "mov [rsp + rdx*8 - 8], r11",
    "dec rdx",
    "jmp 2b",
    "3:",
    "mov rcx, [rsi]",
    "mov rdx, [rsi + 8]",
    "mov r8, [rsi + 16]",
    "mov r9, [rsi + 24]",
    "lea r11, [rip + intox_call_pe_ret]",
    "push r11",
    "jmp rax",
    // ------------------------------------------------------------------
    // consolidate(ctx, record, callback) -> u64
    //   Purpose:    run a C++ catch block. The callback executes on the
    //               current stack, but to the unwinder it is called from the
    //               frame described by ctx, so a rethrow keeps walking from
    //               the function that owns the catch block.
    //   Convention: System V in, Win64 out.
    //   In:         rdi = Context, rsi = EXCEPTION_RECORD, rdx = callback.
    //   Out:        rax = address to continue at.
    //   Frame:      [rbp-8] = ctx.
    ".p2align 4",
    ".globl intox_consolidate",
    "intox_consolidate:",
    "push rbp",
    "mov rbp, rsp",
    "sub rsp, 0x40",
    "mov [rbp - 8], rdi",
    "mov rcx, rsi",
    "call rdx",
    ".globl intox_consolidate_ret",
    "intox_consolidate_ret:",
    "leave",
    "ret",
    // ------------------------------------------------------------------
    // restore_context(ctx) -> !
    //   Purpose:    load a complete register set and continue there.
    //   Convention: System V in.
    //   In:         rdi = Context.
    //   Note:       rflags and rip travel through the 16 bytes below the
    //               target stack pointer. Win64 has no red zone, so nothing
    //               lives there.
    ".p2align 4",
    ".globl intox_restore_context",
    "intox_restore_context:",
    "fxrstor [rdi + 0x100]",
    "ldmxcsr [rdi + 0x34]",
    "mov rax, [rdi + 0x98]",
    "sub rax, 16",
    "mov ecx, [rdi + 0x44]",
    "mov [rax], rcx",
    "mov rcx, [rdi + 0xf8]",
    "mov [rax + 8], rcx",
    "mov rcx, [rdi + 0x80]",
    "mov rdx, [rdi + 0x88]",
    "mov rbx, [rdi + 0x90]",
    "mov rbp, [rdi + 0xa0]",
    "mov rsi, [rdi + 0xa8]",
    "mov r8,  [rdi + 0xb8]",
    "mov r9,  [rdi + 0xc0]",
    "mov r10, [rdi + 0xc8]",
    "mov r11, [rdi + 0xd0]",
    "mov r12, [rdi + 0xd8]",
    "mov r13, [rdi + 0xe0]",
    "mov r14, [rdi + 0xe8]",
    "mov r15, [rdi + 0xf0]",
    "mov rsp, rax",
    "mov rax, [rdi + 0x78]",
    "mov rdi, [rdi + 0xb0]",
    "popfq",
    "ret",
    // ------------------------------------------------------------------
    // RtlCaptureContext(ctx)
    //   Purpose:    the Windows API of that name.
    //   Convention: Win64. In: rcx = Context. Changes no register but rax
    //               and the flags, both after saving them.
    //   Result:     rip and rsp describe the caller after the call returns.
    ".p2align 4",
    ".globl intox_capture_context",
    "intox_capture_context:",
    "pushfq",
    "mov [rcx + 0x78], rax",
    "pop rax",
    "mov [rcx + 0x44], eax",
    "mov dword ptr [rcx + 0x30], 0x10000f",
    "stmxcsr [rcx + 0x34]",
    "mov word ptr [rcx + 0x38], cs",
    "mov word ptr [rcx + 0x3a], ds",
    "mov word ptr [rcx + 0x3c], es",
    "mov word ptr [rcx + 0x3e], fs",
    "mov word ptr [rcx + 0x40], gs",
    "mov word ptr [rcx + 0x42], ss",
    "mov [rcx + 0x80], rcx",
    "mov [rcx + 0x88], rdx",
    "mov [rcx + 0x90], rbx",
    "lea rax, [rsp + 8]",
    "mov [rcx + 0x98], rax",
    "mov [rcx + 0xa0], rbp",
    "mov [rcx + 0xa8], rsi",
    "mov [rcx + 0xb0], rdi",
    "mov [rcx + 0xb8], r8",
    "mov [rcx + 0xc0], r9",
    "mov [rcx + 0xc8], r10",
    "mov [rcx + 0xd0], r11",
    "mov [rcx + 0xd8], r12",
    "mov [rcx + 0xe0], r13",
    "mov [rcx + 0xe8], r14",
    "mov [rcx + 0xf0], r15",
    "mov rax, [rsp]",
    "mov [rcx + 0xf8], rax",
    "fxsave [rcx + 0x100]",
    "ret",
    // ------------------------------------------------------------------
    // thread_run(f, a, b, c) -> u64  and  thread_leave(code) -> !
    //   Purpose:    run a thread's body so ExitThread can end it from any
    //               depth by dropping the stack back to here, without
    //               unwinding frames that belong to Windows code.
    //   Convention: System V.
    //   In:         rdi = function, rsi rdx rcx = arguments / rdi = exit code.
    //   Frame:      callee-saved registers, then rsp stored in the TEB.
    ".p2align 4",
    ".globl intox_thread_run",
    "intox_thread_run:",
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "sub rsp, 8",
    "mov gs:[{leave}], rsp",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "call intox_call_pe",
    "7:",
    "add rsp, 8",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    ".globl intox_thread_leave",
    "intox_thread_leave:",
    "mov rax, rdi",
    "mov rsp, gs:[{leave}]",
    "jmp 7b",
    // ------------------------------------------------------------------
    // switch_stack(save, load)
    //   Purpose:    fiber switch.
    //   Convention: System V. rdi = where to store the current rsp,
    //               rsi = rsp to continue on.
    //   Saves:      the System V callee-saved registers. The Win64-only ones
    //               (rsi rdi xmm6-15) are saved by the Rust API function that
    //               calls this, because it is `extern "win64"` itself.
    ".p2align 4",
    ".globl intox_switch_stack",
    "intox_switch_stack:",
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov [rdi], rsp",
    "mov rsp, rsi",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    top = const TEB_REC_TOP,
    end = const TEB_REC_END,
    leave = const TEB_LEAVE_RSP,
    trace_enter = sym crate::diag::trace_enter,
    trace_leave = sym crate::diag::trace_leave,
    unimplemented = sym crate::diag::unimplemented,
);

extern "sysv64" {
    fn intox_transition_entry();
    fn intox_unimplemented_entry();
    fn intox_call_pe(f: usize, a: usize, b: usize, c: usize, d: usize, disp: usize) -> usize;
    fn intox_call_pe_ret();
    fn intox_call_pe_n(f: usize, args: *const usize, n: usize) -> usize;
    fn intox_consolidate(ctx: *mut Context, rec: usize, callback: usize) -> u64;
    fn intox_consolidate_ret();
    fn intox_restore_context(ctx: *const Context) -> !;
    fn intox_capture_context();
    fn intox_thread_run(f: usize, a: usize, b: usize, c: usize) -> usize;
    fn intox_thread_leave(code: usize) -> !;
    fn intox_switch_stack(save: *mut usize, load: usize);
}

pub fn transition_entry() -> usize {
    intox_transition_entry as usize
}
pub fn unimplemented_entry() -> usize {
    intox_unimplemented_entry as usize
}
pub fn call_pe_ret() -> u64 {
    intox_call_pe_ret as usize as u64
}
pub fn consolidate_ret() -> u64 {
    intox_consolidate_ret as usize as u64
}
pub fn capture_context() -> usize {
    intox_capture_context as usize
}

/// Calls a Windows function. An API that uses this must be declared
/// `callback` in its `api!` entry, or exceptions cannot cross it.
///
/// # Safety
/// `f` must be a Win64 function taking at most four integer arguments, and the
/// calling thread must have a TEB.
pub unsafe fn call_pe(f: usize, a: usize, b: usize, c: usize, d: usize) -> usize {
    intox_call_pe(f, a, b, c, d, 0)
}

/// `call_pe` for any number of integer arguments.
///
/// # Safety
/// As `call_pe`.
pub unsafe fn call_pe_n(f: usize, args: &[usize]) -> usize {
    let mut a = [0; 12];
    a[..args.len()].copy_from_slice(args);
    intox_call_pe_n(f, a.as_ptr(), args.len())
}

/// `call_pe` for an unwind handler; `disp` lets a second exception that
/// escapes the handler continue where this one had got to.
///
/// # Safety
/// As `call_pe`; `disp` must stay valid for the duration of the call.
pub unsafe fn call_unwind_handler(f: usize, a: usize, b: usize, c: usize, disp: usize) -> usize {
    intox_call_pe(f, a, b, c, disp, disp)
}

/// # Safety
/// `ctx` must describe a live frame of this thread.
pub unsafe fn restore_context(ctx: &Context) -> ! {
    intox_restore_context(ctx)
}

/// # Safety
/// `ctx` must describe a live frame of this thread and `callback` must be the
/// function the C++ runtime placed in the exception record.
pub unsafe fn consolidate(ctx: &mut Context, rec: usize, callback: usize) -> u64 {
    intox_consolidate(ctx, rec, callback)
}

/// # Safety
/// `f` must be a Win64 function; the thread must have a TEB.
pub unsafe fn thread_run(f: usize, a: usize, b: usize, c: usize) -> usize {
    intox_thread_run(f, a, b, c)
}

/// # Safety
/// Only on a thread inside `thread_run`. No Rust destructor above it runs.
pub unsafe fn thread_leave(code: usize) -> ! {
    intox_thread_leave(code)
}

/// # Safety
/// `load` must have been saved by this function or built by `fiber.rs`.
pub unsafe fn switch_stack(save: *mut usize, load: usize) {
    intox_switch_stack(save, load)
}

/// Memory for generated thunks, mapped twice: one view to write through, one
/// to execute from. No page is ever writable and executable at once.
pub struct ThunkArena {
    write: usize,
    exec: usize,
    used: std::sync::atomic::AtomicUsize,
}

const ARENA: usize = 1 << 20;
const THUNK: usize = 32;

impl ThunkArena {
    pub fn new() -> std::io::Result<ThunkArena> {
        // SAFETY: plain mmap of a fresh anonymous object at addresses the
        // kernel picks.
        unsafe {
            let fd = libc::shm_open(libc::SHM_ANON, libc::O_RDWR | libc::O_CLOEXEC, 0o600);
            if fd < 0 || libc::ftruncate(fd, ARENA as i64) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let null = std::ptr::null_mut();
            let w = libc::mmap(null, ARENA, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            let x = libc::mmap(null, ARENA, libc::PROT_READ | libc::PROT_EXEC, libc::MAP_SHARED, fd, 0);
            libc::close(fd);
            if w == libc::MAP_FAILED || x == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            Ok(ThunkArena { write: w as usize, exec: x as usize, used: 0.into() })
        }
    }

    /// Emits `mov r11, target; mov r10d, id; mov rax, transition_entry; jmp rax`.
    pub fn transition(&self, target: usize, id: u32) -> usize {
        let at = self.used.fetch_add(THUNK, std::sync::atomic::Ordering::Relaxed);
        assert!(at + THUNK <= ARENA, "thunk arena is full");
        let mut c = [0xccu8; THUNK];
        c[0..2].copy_from_slice(&[0x49, 0xbb]);
        c[2..10].copy_from_slice(&(target as u64).to_le_bytes());
        c[10..12].copy_from_slice(&[0x41, 0xba]);
        c[12..16].copy_from_slice(&id.to_le_bytes());
        c[16..18].copy_from_slice(&[0x48, 0xb8]);
        c[18..26].copy_from_slice(&(transition_entry() as u64).to_le_bytes());
        c[26..28].copy_from_slice(&[0xff, 0xe0]);
        // SAFETY: `at` was reserved for this call alone.
        unsafe { std::ptr::copy_nonoverlapping(c.as_ptr(), (self.write + at) as *mut u8, THUNK) };
        self.exec + at
    }

    pub fn contains(&self, a: usize) -> bool {
        (self.exec..self.exec + ARENA).contains(&a)
    }
}
