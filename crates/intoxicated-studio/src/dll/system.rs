//! Time, environment, processes and facts about the machine.

use super::{fail, give_narrow, give_wide, narrow, to_wide, wide};
use crate::object::{self, Object, State};
use crate::{api, modules, teb};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

/// 100 ns units since 1601, from Unix seconds and nanoseconds.
pub fn filetime(s: i64, ns: i64) -> u64 {
    (s * 10_000_000 + ns / 100 + 116_444_736_000_000_000) as u64
}

fn clock(id: libc::clockid_t) -> libc::timespec {
    // SAFETY: fills a local.
    unsafe {
        let mut t = std::mem::zeroed();
        libc::clock_gettime(id, &mut t);
        t
    }
}

pub fn filetime_now() -> u64 {
    let t = clock(libc::CLOCK_REALTIME);
    filetime(t.tv_sec, t.tv_nsec)
}

type SystemTime = [u16; 8];

fn from_tm(t: &libc::tm, ms: u16) -> SystemTime {
    [t.tm_year as u16 + 1900, t.tm_mon as u16 + 1, t.tm_wday as u16, t.tm_mday as u16, t.tm_hour as u16, t.tm_min as u16, t.tm_sec as u16, ms]
}

fn system_time(ft: u64, local: bool) -> SystemTime {
    let u = ft as i64 - 116_444_736_000_000_000;
    let s = u.div_euclid(10_000_000);
    // SAFETY: both conversions only touch the locals passed in.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        if local { libc::localtime_r(&s, &mut t) } else { libc::gmtime_r(&s, &mut t) };
        t
    };
    from_tm(&t, (u.rem_euclid(10_000_000) / 10_000) as u16)
}

fn to_filetime(t: &SystemTime, local: bool) -> Option<u64> {
    if t[1] == 0 || t[1] > 12 || t[3] == 0 || t[3] > 31 || t[4] > 23 || t[5] > 59 || t[6] > 59 || t[7] > 999 || t[0] < 1601 {
        return None;
    }
    // SAFETY: as above.
    let s = unsafe {
        let mut m: libc::tm = std::mem::zeroed();
        (m.tm_year, m.tm_mon, m.tm_mday) = (t[0] as i32 - 1900, t[1] as i32 - 1, t[3] as i32);
        (m.tm_hour, m.tm_min, m.tm_sec, m.tm_isdst) = (t[4] as i32, t[5] as i32, t[6] as i32, -1);
        if local { libc::mktime(&mut m) } else { libc::timegm(&mut m) }
    };
    Some(filetime(s, t[7] as i64 * 1_000_000))
}

/// (minutes west of UTC without daylight saving, in daylight saving now, names)
fn zone() -> (i32, bool, String, String) {
    let now = clock(libc::CLOCK_REALTIME).tv_sec;
    // SAFETY: localtime_r fills the local; tm_zone is a static string.
    unsafe {
        let mut n: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut n);
        let mut std = n;
        let mut dst_name = String::new();
        for m in 0..12 {
            let t = now + m * 30 * 86400;
            let mut x: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut x);
            if x.tm_isdst == 0 { std = x } else { dst_name = std::ffi::CStr::from_ptr(x.tm_zone).to_string_lossy().into_owned() }
        }
        (-(std.tm_gmtoff / 60) as i32, n.tm_isdst > 0, std::ffi::CStr::from_ptr(std.tm_zone).to_string_lossy().into_owned(), dst_name)
    }
}

unsafe fn time_zone(out: *mut u8) -> u32 {
    let (bias, dst, a, b) = zone();
    std::ptr::write_bytes(out, 0, 172);
    (out as *mut i32).write_unaligned(bias);
    let put = |at: usize, s: &str| for (i, c) in s.encode_utf16().take(31).enumerate() { (out.add(at + 2 * i) as *mut u16).write_unaligned(c) };
    put(4, &a);
    put(88, if b.is_empty() { &a } else { &b });
    (out.add(168) as *mut i32).write_unaligned(if b.is_empty() { 0 } else { -60 });
    if b.is_empty() { 0 } else if dst { 2 } else { 1 }
}

static ENV: Mutex<BTreeMap<String, (String, String)>> = Mutex::new(BTreeMap::new());

/// Variable names compare without case, so they are keyed in upper case.
pub fn set_env(k: &str, v: Option<&str>) {
    let mut e = ENV.lock().unwrap();
    match v {
        Some(v) => { e.insert(k.to_uppercase(), (k.into(), v.into())); }
        None => { e.remove(&k.to_uppercase()); }
    }
}

pub fn env(k: &str) -> Option<String> {
    ENV.lock().unwrap().get(&k.to_uppercase()).map(|v| v.1.clone())
}

fn expand(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out += &rest[..i];
        let tail = &rest[i + 1..];
        match tail.find('%').map(|j| (&tail[..j], &tail[j + 1..])) {
            Some((n, after)) if env(n).is_some() => { out += &env(n).unwrap(); rest = after }
            _ => { out.push('%'); rest = tail }
        }
    }
    out + rest
}

static COMMAND: OnceLock<(Vec<u16>, Vec<u8>)> = OnceLock::new();

pub fn set_command_line(s: &str) {
    let _ = COMMAND.set((to_wide(s), s.bytes().chain([0]).collect()));
}

fn command() -> &'static (Vec<u16>, Vec<u8>) {
    COMMAND.get_or_init(|| (to_wide("studio"), b"studio\0".to_vec()))
}

fn sysctl(name: &str) -> u64 {
    let n = std::ffi::CString::new(name).unwrap();
    let mut v = 0u64;
    let mut l = 8usize;
    // SAFETY: at most 8 bytes are written to `v`.
    unsafe { libc::sysctlbyname(n.as_ptr(), (&mut v as *mut u64).cast(), &mut l, std::ptr::null(), 0) };
    v
}

unsafe fn system_info(p: *mut u8) {
    std::ptr::write_bytes(p, 0, 48);
    let w32 = |o: usize, v: u32| (p.add(o) as *mut u32).write_unaligned(v);
    let w64 = |o: usize, v: u64| (p.add(o) as *mut u64).write_unaligned(v);
    w32(0, 9);
    w32(4, 4096);
    w64(8, 0x1_0000);
    w64(16, 0x7fff_fffe_ffff);
    w64(24, (1u64 << (teb::cpus() - 1) << 1).wrapping_sub(1));
    w32(32, teb::cpus() as u32);
    w32(36, 8664);
    w32(40, 0x1_0000);
    w32(44, 0x1700_0000 | 6);
}

/// Records of SYSTEM_LOGICAL_PROCESSOR_INFORMATION(_EX): cores, L3, package.
fn topology() -> (usize, usize) {
    let c = teb::cpus();
    let smt = (sysctl("kern.smp.threads_per_core") as u32 as usize).clamp(1, 2);
    (c, smt)
}

fn mask(from: usize, n: usize) -> u64 {
    (0..n).fold(0, |m, i| m | 1 << (from + i))
}

unsafe fn topology_ex(kind: u32, out: *mut u8, len: *mut u32) -> i32 {
    let (cpus, smt) = topology();
    let mut b: Vec<u8> = Vec::new();
    let mut processor = |rel: u32, m: u64, smt: bool| {
        let mut r = vec![0u8; 48];
        r[0..4].copy_from_slice(&rel.to_le_bytes());
        r[4..8].copy_from_slice(&48u32.to_le_bytes());
        r[8] = smt as u8;
        r[30..32].copy_from_slice(&1u16.to_le_bytes());
        r[32..40].copy_from_slice(&m.to_le_bytes());
        b.extend(r);
    };
    if matches!(kind, 0 | 0xffff) {
        for c in (0..cpus).step_by(smt) { processor(0, mask(c, smt), smt > 1) }
    }
    if matches!(kind, 3 | 0xffff) { processor(3, mask(0, cpus), false) }
    if matches!(kind, 1 | 0xffff) {
        let mut r = vec![0u8; 48];
        r[0..4].copy_from_slice(&1u32.to_le_bytes());
        r[4..8].copy_from_slice(&48u32.to_le_bytes());
        r[32..40].copy_from_slice(&mask(0, cpus).to_le_bytes());
        b.extend(r);
    }
    if matches!(kind, 4 | 0xffff) {
        let mut r = vec![0u8; 80];
        r[0..4].copy_from_slice(&4u32.to_le_bytes());
        r[4..8].copy_from_slice(&80u32.to_le_bytes());
        r[8..10].copy_from_slice(&1u16.to_le_bytes());
        r[10..12].copy_from_slice(&1u16.to_le_bytes());
        r[32] = cpus as u8;
        r[33] = cpus as u8;
        r[72..80].copy_from_slice(&mask(0, cpus).to_le_bytes());
        b.extend(r);
    }
    if b.is_empty() { return fail(87) }
    let have = *len;
    *len = b.len() as u32;
    if have < *len { return fail(122) }
    std::ptr::copy_nonoverlapping(b.as_ptr(), out, b.len());
    1
}

unsafe fn version(p: *mut u32, wide: bool) -> i32 {
    let n = *p;
    std::ptr::write_bytes((p as *mut u8).add(4), 0, n as usize - 4);
    (*p.add(1), *p.add(2), *p.add(3), *p.add(4)) = (10, 0, teb::WINDOWS_BUILD, 2);
    let tail = if wide { 276 } else { 148 };
    // The extended structure ends with the product type: 1 is a workstation.
    if n as usize >= tail + 8 { *(p as *mut u8).add(tail + 6) = 1 }
    1
}

unsafe fn verify_version(p: *const u32, kinds: u32, cond: u64) -> i32 {
    let v = |t: u32| -> (u32, u32) { match t {
        0 => (0, *p.add(2)), 1 => (10, *p.add(1)), 2 => (teb::WINDOWS_BUILD, *p.add(3)), 3 => (2, *p.add(4)), _ => (0, 0),
    } };
    // Major, minor, service pack are compared as one number, most significant first.
    for t in [1u32, 0, 2, 3, 5, 4, 7] {
        if kinds & 1 << t == 0 { continue }
        let (have, want) = if t == 7 { (1, 1) } else { v(t) };
        let c = cond >> (3 * t) & 7;
        if matches!(t, 0 | 1) && have != want && matches!(c, 2..=5) {
            return if (matches!(c, 2 | 3) && have > want) || (matches!(c, 4 | 5) && have < want) { 1 } else { fail(1150) };
        }
        let good = match c { 1 => have == want, 2 => have > want, 3 => have >= want, 4 => have < want, 5 => have <= want, _ => false };
        if !good { return fail(1150) }
    }
    1
}

fn message(code: u32) -> Option<&'static str> {
    Some(match code & if code >> 16 == 0x8007 { 0xffff } else { u32::MAX } {
        0 => "The operation completed successfully.",
        1 => "Incorrect function.",
        2 => "The system cannot find the file specified.",
        3 => "The system cannot find the path specified.",
        5 => "Access is denied.",
        6 => "The handle is invalid.",
        8 => "Not enough memory resources are available to process this command.",
        31 => "A device attached to the system is not functioning.",
        32 => "The process cannot access the file because it is being used by another process.",
        87 => "The parameter is incorrect.",
        109 => "The pipe has been ended.",
        112 => "There is not enough space on the disk.",
        126 => "The specified module could not be found.",
        127 => "The specified procedure could not be found.",
        183 => "Cannot create a file when that file already exists.",
        10035 => "A non-blocking socket operation could not be completed immediately.",
        10054 => "An existing connection was forcibly closed by the remote host.",
        10060 => "A connection attempt failed because the connected party did not respond.",
        10061 => "No connection could be made because the target machine actively refused it.",
        11001 => "No such host is known.",
        _ => return None,
    })
}

unsafe fn format_message(flags: u32, code: u32) -> Result<String, u32> {
    if flags & 0x400 != 0 {
        crate::warn_once!("FormatMessage from a string is not supported");
        return Err(87);
    }
    if flags & 0x1000 == 0 { return Err(317) }
    message(code).map(|m| format!("{m}\r\n")).ok_or(317)
}

api! { exports "kernel32.dll";
    [full] fn GetLastError() -> u32 { teb::last_error() }
    [full] fn SetLastError(e: u32) { teb::set_last_error(e) }
    [full] fn GetSystemTimeAsFileTime(p: *mut u64) { p.write_unaligned(filetime_now()) }
    [full] fn GetSystemTimePreciseAsFileTime(p: *mut u64) { p.write_unaligned(filetime_now()) }
    [full] fn QueryPerformanceCounter(p: *mut i64) -> i32 { let t = clock(libc::CLOCK_MONOTONIC); *p = t.tv_sec * 10_000_000 + t.tv_nsec / 100; 1 }
    [full] fn QueryPerformanceFrequency(p: *mut i64) -> i32 { *p = 10_000_000; 1 }
    [full] fn GetTickCount64() -> u64 { let t = clock(libc::CLOCK_MONOTONIC); (t.tv_sec * 1000 + t.tv_nsec / 1_000_000) as u64 }
    [full] fn GetTickCount() -> u32 { GetTickCount64() as u32 }
    [full] fn GetSystemTime(p: *mut SystemTime) { *p = system_time(filetime_now(), false) }
    [full] fn GetLocalTime(p: *mut SystemTime) { *p = system_time(filetime_now(), true) }
    [full] fn FileTimeToSystemTime(f: *const u64, p: *mut SystemTime) -> i32 { *p = system_time(f.read_unaligned(), false); 1 }
    [full] fn SystemTimeToFileTime(p: *const SystemTime, f: *mut u64) -> i32 { match to_filetime(&*p, false) { Some(v) => { f.write_unaligned(v); 1 } None => fail(87) } }
    [full] fn SystemTimeToTzSpecificLocalTime(_z: usize, u: *const SystemTime, l: *mut SystemTime) -> i32 { match to_filetime(&*u, false) { Some(v) => { *l = system_time(v, true); 1 } None => fail(87) } }
    [partial "always the local zone"] fn TzSpecificLocalTimeToSystemTime(_z: usize, l: *const SystemTime, u: *mut SystemTime) -> i32 { match to_filetime(&*l, true) { Some(v) => { *u = system_time(v, false); 1 } None => fail(87) } }
    [full] fn CompareFileTime(a: *const u64, b: *const u64) -> i32 { a.read_unaligned().cmp(&b.read_unaligned()) as i32 }
    [partial "without the dates daylight saving changes"] fn GetTimeZoneInformation(p: *mut u8) -> u32 { time_zone(p) }
    [partial "without the dates daylight saving changes"] fn GetDynamicTimeZoneInformation(p: *mut u8) -> u32 { std::ptr::write_bytes(p.add(172), 0, 260); time_zone(p) }

    [full] fn GetCommandLineW() -> *const u16 { command().0.as_ptr() }
    [full] fn GetCommandLineA() -> *const u8 { command().1.as_ptr() }
    [full] fn GetEnvironmentStringsW() -> usize {
        let mut v: Vec<u16> = Vec::new();
        for (k, x) in ENV.lock().unwrap().values() { v.extend(format!("{k}={x}").encode_utf16()); v.push(0) }
        v.push(0);
        let p = super::heap::alloc(v.len() * 2 + 2, true);
        std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut u16, v.len());
        p
    }
    [full] fn FreeEnvironmentStringsW(p: usize) -> i32 { super::heap::free(p); 1 }
    [full] fn GetEnvironmentVariableW(n: *const u16, out: *mut u16, cap: u32) -> u32 { match env(&wide(n)) { Some(v) => { teb::set_last_error(0); give_wide(&v, out, cap) } None => fail(203) as u32 } }
    [full] fn GetEnvironmentVariableA(n: *const i8, out: *mut u8, cap: u32) -> u32 { match env(&narrow(n)) { Some(v) => { teb::set_last_error(0); give_narrow(&v, out, cap) } None => fail(203) as u32 } }
    [full] fn SetEnvironmentVariableW(n: *const u16, v: *const u16) -> i32 { let x = wide(v); set_env(&wide(n), (!v.is_null()).then_some(&x)); 1 }
    [full] fn SetEnvironmentVariableA(n: *const i8, v: *const i8) -> i32 { let x = narrow(v); set_env(&narrow(n), (!v.is_null()).then_some(&x)); 1 }
    [full] fn ExpandEnvironmentStringsW(s: *const u16, out: *mut u16, cap: u32) -> u32 { let r = expand(&wide(s)); let n = give_wide(&r, out, cap); if n < cap { n + 1 } else { n } }
    [full] fn ExpandEnvironmentStringsA(s: *const i8, out: *mut u8, cap: u32) -> u32 { let r = expand(&narrow(s)); let n = give_narrow(&r, out, cap); if n < cap { n + 1 } else { n } }

    [full] fn GetCurrentProcess() -> usize { object::CURRENT_PROCESS }
    [full] fn GetCurrentProcessId() -> u32 { std::process::id() }
    [full] fn GetProcessId(h: usize) -> u32 { if h == object::CURRENT_PROCESS { std::process::id() } else { fail(6) as u32 } }
    [partial "DLLs are not told"] fn ExitProcess(code: u32) { crate::trace!("threads", "ExitProcess({code:#x})"); libc::_exit(code as i32) }
    [full cb] fn TerminateProcess(h: usize, code: u32) -> i32 {
        if h != object::CURRENT_PROCESS { return fail(5) }
        let c = teb::current_record().caller();
        crate::diag::fatal(&format!("TerminateProcess on itself with code {code:#x}"), Some(&c))
    }
    [full] fn OpenProcess(_a: u32, _i: i32, id: u32) -> usize {
        if id == std::process::id() { object::insert(Object::new(State::Process { pid: id as i32, code: None })) } else if crate::shared::instances().iter().any(|i| i.0 == id) { object::insert(super::process::watch(id)) } else { fail(87) as usize }
    }
    [full] fn GetExitCodeProcess(h: usize, out: *mut u32) -> i32 {
        if h == object::CURRENT_PROCESS { *out = 0x103; return 1 }
        let Some(o) = object::get(h) else { return fail(6) };
        match o.update(|s| (if let State::Process { code, .. } = s { Some(code.unwrap_or(0x103)) } else { None }, false)) { Some(c) => { *out = c; 1 } None => fail(6) }
    }
    [full] fn GetProcessTimes(h: usize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32 {
        if h != object::CURRENT_PROCESS { return fail(5) }
        static START: OnceLock<u64> = OnceLock::new();
        let mut r: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut r);
        let t = |t: libc::timeval| (t.tv_sec * 10_000_000 + t.tv_usec * 10) as u64;
        (*c, *e, *k, *u) = (*START.get_or_init(filetime_now), 0, t(r.ru_stime), t(r.ru_utime));
        1
    }
    [full] fn GetProcessAffinityMask(_h: usize, p: *mut u64, s: *mut u64) -> i32 { let m = mask(0, teb::cpus()); (*p, *s) = (m, m); 1 }
    [optional "a hint"] fn SetPriorityClass(_h: usize, _c: u32) -> i32 { 1 }
    [full] fn GetPriorityClass(_h: usize) -> u32 { 0x20 }
    [full] fn K32GetProcessMemoryInfo(_h: usize, out: *mut u64, n: u32) -> i32 {
        let mut r: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut r);
        std::ptr::write_bytes(out as *mut u8, 0, n as usize);
        *(out as *mut u32) = n;
        let peak = r.ru_maxrss as u64 * 1024;
        *out.add(1) = peak;
        *out.add(2) = peak;
        *out.add(7) = peak;
        *out.add(8) = peak;
        if n >= 80 { *out.add(9) = peak }
        1
    }
    [full] fn GetStartupInfoW(p: *mut u32) { std::ptr::write_bytes(p as *mut u8, 0, 104); *p = 104 }
    [optional "errors never open a dialog here"] fn SetErrorMode(_m: u32) -> u32 { 0 }
    [optional "console signals stay with FreeBSD"] fn SetConsoleCtrlHandler(_f: usize, _a: i32) -> i32 { 1 }
    [optional "there is no parent console"] fn AttachConsole(_p: u32) -> i32 { fail(6) }
    [optional "there is no console window"] fn GetConsoleWindow() -> usize { 0 }
    [optional "there is no Windows console"] fn GetConsoleMode(_h: usize, _m: *mut u32) -> i32 { fail(6) }
    [optional "there is no Windows console"] fn SetConsoleMode(_h: usize, _m: u32) -> i32 { fail(6) }
    [full] fn GetConsoleOutputCP() -> u32 { 65001 }
    [full] fn WTSGetActiveConsoleSessionId() -> u32 { 1 }
    [full] fn ProcessIdToSessionId(_p: u32, s: *mut u32) -> i32 { *s = 1; 1 }

    [full] fn GetSystemInfo(p: *mut u8) { system_info(p) }
    [full] fn GetNativeSystemInfo(p: *mut u8) { system_info(p) }
    [full] fn GetActiveProcessorCount(_g: u16) -> u32 { teb::cpus() as u32 }
    [full] fn GetLogicalProcessorInformation(out: *mut u64, len: *mut u32) -> i32 {
        let (cpus, smt) = topology();
        let mut v: Vec<[u64; 4]> = (0..cpus).step_by(smt).map(|c| [mask(c, smt), 0, (smt > 1) as u64, 0]).collect();
        v.push([mask(0, cpus), 3, 0, 0]);
        let have = *len;
        *len = v.len() as u32 * 32;
        if have < *len { return fail(122) }
        std::ptr::copy_nonoverlapping(v.as_ptr().cast(), out, v.len() * 4);
        1
    }
    [full] fn GetLogicalProcessorInformationEx(kind: u32, out: *mut u8, len: *mut u32) -> i32 { topology_ex(kind, out, len) }
    [full] fn IsProcessorFeaturePresent(f: u32) -> i32 {
        let d = std::arch::is_x86_feature_detected!("avx2");
        match f { 3 | 6 | 8 | 10 | 12 | 13 | 14 | 17 | 23 => 1, 36..=38 => 1, 39 => std::arch::is_x86_feature_detected!("avx") as i32, 40 => d as i32, _ => 0 }
    }
    [full] fn GlobalMemoryStatusEx(p: *mut u64) -> i32 {
        let page = 4096;
        let total = sysctl("hw.physmem");
        let free = ["v_free_count", "v_inactive_count", "v_laundry_count"].iter().map(|n| sysctl(&format!("vm.stats.vm.{n}")) as u32 as u64 * page).sum::<u64>();
        *(p as *mut u32).add(1) = (100 - free * 100 / total.max(1)) as u32;
        for (i, v) in [total, free, total, free, 0x7fff_fffe_0000, 0x7fff_0000_0000, 0].into_iter().enumerate() { *p.add(1 + i) = v }
        1
    }
    [full] fn GetPhysicallyInstalledSystemMemory(p: *mut u64) -> i32 { *p = sysctl("hw.physmem") / 1024; 1 }
    [full] fn GetVersion() -> u32 { teb::WINDOWS_BUILD << 16 | 10 }
    [full] fn GetVersionExA(p: *mut u32) -> i32 { version(p, false) }
    [full] fn GetVersionExW(p: *mut u32) -> i32 { version(p, true) }
    [full] fn VerSetConditionMask(m: u64, t: u32, c: u8) -> u64 { if t == 0 { m } else { m | (c as u64 & 7) << (3 * t.trailing_zeros()) } }
    [full] fn VerifyVersionInfoW(p: *const u32, t: u32, c: u64) -> i32 { verify_version(p, t, c) }
    [full] fn VerifyVersionInfoA(p: *const u32, t: u32, c: u64) -> i32 { verify_version(p, t, c) }
    [full] fn GetSystemDirectoryW(out: *mut u16, cap: u32) -> u32 { give_wide("C:\\Windows\\System32", out, cap) }
    [full] fn GetSystemDirectoryA(out: *mut u8, cap: u32) -> u32 { give_narrow("C:\\Windows\\System32", out, cap) }
    [full] fn GetWindowsDirectoryA(out: *mut u8, cap: u32) -> u32 { give_narrow("C:\\Windows", out, cap) }
    [full] fn GetWindowsDirectoryW(out: *mut u16, cap: u32) -> u32 { give_wide("C:\\Windows", out, cap) }
    [full] fn GetComputerNameA(out: *mut u8, n: *mut u32) -> i32 { let r = give_narrow("FREEBSD", out, *n); let good = r < *n; *n = r; if good { 1 } else { fail(111) } }
    [partial "the same name for every kind; there is no domain"] fn GetComputerNameExW(kind: u32, out: *mut u16, n: *mut u32) -> i32 {
        let r = give_wide(if matches!(kind, 2 | 6) { "" } else { "FREEBSD" }, out, *n);
        let good = r < *n;
        *n = r;
        if good { 1 } else { fail(234) }
    }
    [full] fn GetComputerNameW(out: *mut u16, n: *mut u32) -> i32 { let r = give_wide("FREEBSD", out, *n); let good = r < *n; *n = r; if good { 1 } else { fail(111) } }
    [partial "reports mains power"] fn GetSystemPowerStatus(p: *mut u8) -> i32 { std::ptr::copy_nonoverlapping([1u8, 128, 255, 0, 255, 255, 255, 255, 255, 255, 255, 255].as_ptr(), p, 12); 1 }
    [full] fn EncodePointer(p: usize) -> usize { p.rotate_left(17) ^ 0x5a5a_1234_9876_a5a5 }
    [full] fn DecodePointer(p: usize) -> usize { (p ^ 0x5a5a_1234_9876_a5a5).rotate_right(17) }
    [full] fn MulDiv(a: i32, b: i32, c: i32) -> i32 {
        if c == 0 { return -1 }
        let (p, c) = (a as i64 * b as i64, c as i64);
        let r = (p.abs() + c.abs() / 2) / c.abs() * if (p < 0) != (c < 0) { -1 } else { 1 };
        i32::try_from(r).unwrap_or(-1)
    }
    [partial "system messages only, a short English list"] fn FormatMessageW(f: u32, _src: usize, code: u32, _l: u32, out: usize, cap: u32, _a: usize) -> u32 {
        match format_message(f, code) {
            Ok(s) => {
                let v = to_wide(&s);
                if f & 0x100 != 0 {
                    let p = super::heap::alloc(v.len() * 2, false);
                    std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut u16, v.len());
                    *(out as *mut usize) = p;
                    return v.len() as u32 - 1;
                }
                let r = give_wide(&s, out as *mut u16, cap);
                if r < cap { r } else { fail(122) as u32 }
            }
            Err(e) => fail(e) as u32,
        }
    }
    [partial "system messages only, a short English list"] fn FormatMessageA(f: u32, _src: usize, code: u32, _l: u32, out: usize, cap: u32, _a: usize) -> u32 {
        match format_message(f, code) {
            Ok(s) => {
                if f & 0x100 != 0 {
                    let p = super::heap::alloc(s.len() + 1, true);
                    std::ptr::copy_nonoverlapping(s.as_ptr(), p as *mut u8, s.len());
                    *(out as *mut usize) = p;
                    return s.len() as u32;
                }
                let r = give_narrow(&s, out as *mut u8, cap);
                if r < cap { r } else { fail(122) as u32 }
            }
            Err(e) => fail(e) as u32,
        }
    }
}

/// Stack reserve the program asks for.
pub fn main_stack() -> usize {
    modules::main_module().map_or(8 << 20, |m| m.stack_reserve).max(8 << 20)
}
