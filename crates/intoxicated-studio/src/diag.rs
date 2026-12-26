//! Diagnostics: tracing, crash reports, and the stop for missing functions.
//!
//! `INTOXICATED_STUDIO_TRACE` takes a comma separated list:
//!   modules     every module mapped, bound and initialised
//!   imports     imports nobody implements, listed at load time
//!   probes      GetProcAddress / LoadLibrary lookups that found nothing
//!   exceptions  every exception raised and where it was handled
//!   threads     thread start and exit
//!   files       path translation and file opens
//!   api         every implemented call with arguments and result
//!   api:PREFIX  the same for functions starting with PREFIX
//!   all         everything except api
//! `INTOXICATED_STUDIO_LOG` names a file to write to instead of stderr.

use crate::abi::{Context, Record, RSP, TRACED};
use crate::{abi, modules, registry, seh, teb};
use std::fmt::Write as _;
use std::sync::OnceLock;

struct Config {
    cats: Vec<String>,
    api: Vec<String>,
    fd: i32,
    start: std::time::Instant,
}

fn config() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
        let mut c = Config { cats: vec![], api: vec![], fd: 2, start: std::time::Instant::now() };
        for t in std::env::var("INTOXICATED_STUDIO_TRACE").unwrap_or_default().split(',') {
            match t.trim() {
                "" => {}
                "api" => c.api.push(String::new()),
                t => match t.strip_prefix("api:") {
                    Some(p) => c.api.push(p.to_string()),
                    None => c.cats.push(t.to_string()),
                },
            }
        }
        if let Some(p) = std::env::var_os("INTOXICATED_STUDIO_LOG") {
            use std::os::fd::IntoRawFd;
            match std::fs::File::create(&p) {
                Ok(f) => c.fd = f.into_raw_fd(),
                Err(e) => eprintln!("cannot write the log to {}: {e}", p.to_string_lossy()),
            }
        }
        c
    })
}

pub fn on(cat: &str) -> bool {
    config().cats.iter().any(|c| c == cat || c == "all")
}

pub fn traces_api(name: &str) -> bool {
    config().api.iter().any(|p| name.starts_with(p.as_str()))
}

pub fn line(cat: &str, msg: &str) {
    let c = config();
    let t = c.start.elapsed();
    let s = format!("[{:>4}.{:03} t{} {cat}] {msg}\n", t.as_secs(), t.subsec_millis(), teb::try_tid());
    // SAFETY: writes a live buffer to a descriptor we own.
    unsafe { libc::write(c.fd, s.as_ptr().cast(), s.len()) };
}

#[macro_export]
macro_rules! trace {
    ($cat:literal, $($a:tt)*) => {
        if $crate::diag::on($cat) { $crate::diag::line($cat, &format!($($a)*)) }
    };
}

/// Always printed: something is wrong or being papered over.
#[macro_export]
macro_rules! warn_once {
    ($($a:tt)*) => {{
        static SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SEEN.swap(true, std::sync::atomic::Ordering::Relaxed) {
            $crate::diag::line("warning", &format!($($a)*));
        }
    }};
}

/// `module+offset (nearest export)` for an address.
pub fn symbolize(a: u64) -> String {
    if let Some(m) = modules::find_by_address(a as usize) {
        let rva = a as usize - m.base;
        let mut s = format!("{}+{rva:#x}", m.name);
        if let Some((n, d)) = m.nearest_export(rva) {
            let _ = write!(s, " ({n}+{d:#x})");
        }
        return s;
    }
    if a == abi::call_pe_ret() {
        return "[native frames]".into();
    }
    // SAFETY: dladdr only reads the address value and fills in `i`.
    unsafe {
        let mut i: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(a as *const _, &mut i) != 0 && !i.dli_fname.is_null() {
            let f = std::ffi::CStr::from_ptr(i.dli_fname).to_string_lossy();
            let f = f.rsplit('/').next().unwrap_or("").to_string();
            let mut s = format!("{f}+{:#x}", a - i.dli_fbase as u64);
            if !i.dli_sname.is_null() {
                let _ = write!(s, " ({})", std::ffi::CStr::from_ptr(i.dli_sname).to_string_lossy());
            }
            return s;
        }
    }
    format!("{a:#x} (no module)")
}

pub fn backtrace(ctx: &Context) -> String {
    let mut s = String::new();
    for (i, f) in seh::walk(ctx, 48).into_iter().enumerate() {
        let _ = writeln!(s, "  #{i:<2} {}", f);
    }
    s
}

pub fn registers(c: &Context) -> String {
    const N: [&str; 16] = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15",
    ];
    let mut s = format!("  rip {:016x}  flags {:08x}\n", c.rip, c.eflags);
    for (i, n) in N.iter().enumerate() {
        let _ = write!(s, "  {n:<3} {:016x}{}", c.gpr[i], if i % 4 == 3 { "\n" } else { "" });
    }
    s
}

/// Final report, then the end of the process. Exit status 70 marks it.
pub fn fatal(title: &str, ctx: Option<&Context>) -> ! {
    let mut s = format!("\n==== Studio stopped: {title}\n");
    if let Some(c) = ctx {
        s += &registers(c);
        s += "  stack:\n";
        s += &backtrace(c);
    }
    s += &modules::unresolved_summary();
    line("fatal", &s);
    // SAFETY: immediate exit; nothing after this may run.
    unsafe { libc::_exit(70) }
}

pub unsafe extern "win64" fn unimplemented(rec: *const Record) -> ! {
    let r = &*rec;
    let api = registry::by_id(r.id as u32 & !TRACED);
    let ctx = r.caller();
    fatal(&format!("{api} is not implemented"), Some(&ctx))
}

pub unsafe extern "win64" fn trace_enter(rec: *const Record, args: *const u64) {
    let r = &*rec;
    let e = teb::last_error();
    let a = |i: usize| describe(*args.add(3 - i));
    line(
        "api",
        &format!(
            "{}({}, {}, {}, {}) from {}",
            registry::by_id(r.id as u32 & !TRACED),
            a(0),
            a(1),
            a(2),
            a(3),
            symbolize(r.ret)
        ),
    );
    teb::set_last_error(e);
}

pub unsafe extern "win64" fn trace_leave(rec: *const Record, result: u64) {
    let e = teb::last_error();
    let id = (*rec).id as u32 & !TRACED;
    line("api", &format!("{} = {result:#x} (error {e})", registry::by_id(id)));
    teb::set_last_error(e);
}

/// Shows a value as text when it points at a readable ASCII or UTF-16 string.
fn describe(v: u64) -> String {
    if v < 0x10000 {
        return format!("{v:#x}");
    }
    let Some(b) = peek(v as usize, 128) else { return format!("{v:#x}") };
    let wide: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    let ok = |c: u32| (0x20..0x7f).contains(&c);
    if wide.len() >= 2 && wide.iter().all(|c| ok(*c as u32)) {
        return format!("L\"{}\"", String::from_utf16_lossy(&wide));
    }
    let n = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    if n >= 3 && b[..n].iter().all(|c| ok(*c as u32)) {
        return format!("\"{}\"", String::from_utf8_lossy(&b[..n]));
    }
    format!("{v:#x}")
}

/// Reads memory that may not be mapped, by letting the kernel do the access.
pub fn peek(a: usize, n: usize) -> Option<Vec<u8>> {
    static PIPE: OnceLock<std::sync::Mutex<[i32; 2]>> = OnceLock::new();
    let p = PIPE
        .get_or_init(|| {
            let mut fd = [0; 2];
            // SAFETY: `fd` is a valid out array.
            unsafe { libc::pipe2(fd.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
            std::sync::Mutex::new(fd)
        })
        .lock()
        .ok()?;
    // Stay inside the page if the full length crosses into the next one.
    for len in [n, (4096 - a % 4096).min(n)] {
        let mut out = vec![0u8; len];
        // SAFETY: write() validates the source range itself and fails with
        // EFAULT; `out` is ours.
        unsafe {
            let w = libc::write(p[1], a as *const _, len);
            if w > 0 {
                let r = libc::read(p[0], out.as_mut_ptr().cast(), w as usize);
                if r == len as isize {
                    return Some(out);
                }
            }
        }
    }
    None
}

pub fn stack_note(ctx: &Context) -> String {
    format!("rsp {:#x}", ctx.gpr[RSP])
}
