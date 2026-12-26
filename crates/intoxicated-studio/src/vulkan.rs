//! `vulkan-1.dll`: the system's Vulkan loader behind the Windows calling
//! convention.
//!
//! Vulkan structures are laid out alike on both systems, so a call only needs
//! its arguments moved to other registers. Each command gets a stub of a few
//! instructions that names its target and jumps to `intox_vulkan_call`. What
//! really differs is handled by hand: window surfaces, extension names and
//! the five commands that take floats.

use crate::vulkan_table::TABLE;
use crate::win::{user, x11};
use crate::{api, trace, warn_once};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, OnceLock};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;

std::arch::global_asm!(
    // ------------------------------------------------------------------
    // intox_vulkan_call
    //   Purpose:    carry a Win64 call over to a System V function with
    //               integer and pointer arguments only.
    //   In:         rax = target, r10 = how many arguments lie beyond the
    //               sixth; the rest as the Win64 caller left it: rcx rdx r8 r9
    //               and, above its home space, the fifth argument on.
    //   Frame:      [rbp-8] rsi, [rbp-16] rdi, [rbp-0xb0..-0x10] xmm15..xmm6.
    //               These belong to the caller in Win64 but not in System V.
    //   Stack args: from [rbp+0x30] (the fifth). Copied down so that the
    //               seventh is at rsp, with rsp kept 16 byte aligned.
    //   Out:        rax as the target returned it.
    ".p2align 4",
    ".globl intox_vulkan_call",
    "intox_vulkan_call:",
    "push rbp",
    "mov rbp, rsp",
    "sub rsp, 0xb0",
    "mov [rbp - 8], rsi",
    "mov [rbp - 16], rdi",
    "movaps [rbp - 0x20], xmm6",
    "movaps [rbp - 0x30], xmm7",
    "movaps [rbp - 0x40], xmm8",
    "movaps [rbp - 0x50], xmm9",
    "movaps [rbp - 0x60], xmm10",
    "movaps [rbp - 0x70], xmm11",
    "movaps [rbp - 0x80], xmm12",
    "movaps [rbp - 0x90], xmm13",
    "movaps [rbp - 0xa0], xmm14",
    "movaps [rbp - 0xb0], xmm15",
    "test r10, r10",
    "jz 3f",
    "lea r11, [r10 + 1]",
    "and r11, -2",
    "shl r11, 3",
    "sub rsp, r11",
    "2:",
    "mov r11, [rbp + r10*8 + 0x38]",
    "mov [rsp + r10*8 - 8], r11",
    "dec r10",
    "jnz 2b",
    "3:",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rdx, r8",
    "mov rcx, r9",
    "mov r8, [rbp + 0x30]",
    "mov r9, [rbp + 0x38]",
    "call rax",
    "movaps xmm6, [rbp - 0x20]",
    "movaps xmm7, [rbp - 0x30]",
    "movaps xmm8, [rbp - 0x40]",
    "movaps xmm9, [rbp - 0x50]",
    "movaps xmm10, [rbp - 0x60]",
    "movaps xmm11, [rbp - 0x70]",
    "movaps xmm12, [rbp - 0x80]",
    "movaps xmm13, [rbp - 0x90]",
    "movaps xmm14, [rbp - 0xa0]",
    "movaps xmm15, [rbp - 0xb0]",
    "mov rsi, [rbp - 8]",
    "mov rdi, [rbp - 16]",
    "leave",
    "ret",
);
extern "C" { fn intox_vulkan_call(); }

type Get = unsafe extern "C" fn(usize, *const c_char) -> usize;

/// The loader's vkGetInstanceProcAddr.
fn loader() -> Option<Get> {
    static L: OnceLock<Option<Get>> = OnceLock::new();
    *L.get_or_init(|| {
        // SAFETY: a library that every Vulkan program loads.
        let p = unsafe {
            let h = libc::dlopen(c"libvulkan.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if h.is_null() { std::ptr::null_mut() } else { libc::dlsym(h, c"vkGetInstanceProcAddr".as_ptr()) }
        };
        if p.is_null() { warn_once!("there is no Vulkan loader; install vulkan-loader"); return None }
        // SAFETY: the function has this type by specification.
        Some(unsafe { std::mem::transmute::<*mut c_void, Get>(p) })
    })
}

/// LoadLibrary finds the DLL only when the system has Vulkan.
pub fn available() -> bool { loader().is_some() }

unsafe fn native<F: Copy>(inst: usize, name: &CStr) -> Option<F> {
    let p = loader()?(inst, name.as_ptr());
    (p != 0).then(|| std::mem::transmute_copy::<usize, F>(&p))
}

/// Memory for stubs: written once, then only executed.
struct Stubs { at: usize, end: usize, made: HashMap<(usize, u32, Option<u32>), usize> }
static STUBS: Mutex<Option<Stubs>> = Mutex::new(None);
const STUB: usize = 48;

fn stub(name: &str, target: usize) -> usize {
    let (extra, alloc) = TABLE.binary_search_by(|t| t.0.cmp(name)).map_or((0, None), |i| (TABLE[i].1, TABLE[i].2));
    let mut g = STUBS.lock().unwrap();
    let s = g.get_or_insert_with(|| Stubs { at: 0, end: 0, made: HashMap::new() });
    if let Some(a) = s.made.get(&(target, extra, alloc)) { return *a }
    // Allocation callbacks would be called with the wrong convention. They
    // are optional, so the driver uses its own allocator.
    let mut c: Vec<u8> = match alloc {
        Some(1) => vec![0x31, 0xd2],
        Some(2) => vec![0x45, 0x31, 0xc0],
        Some(3) => vec![0x45, 0x31, 0xc9],
        // mov qword ptr [rsp + 0x28 + 8 * (n - 4)], 0
        Some(n) => vec![0x48, 0xc7, 0x44, 0x24, 0x28 + 8 * (n as u8 - 4), 0, 0, 0, 0],
        None => vec![],
    };
    c.extend([0x48, 0xb8]);
    c.extend((target as u64).to_le_bytes());
    c.extend([0x41, 0xba]);
    c.extend(extra.to_le_bytes());
    c.extend([0xff, 0x25, 0, 0, 0, 0]);
    c.extend((intox_vulkan_call as *const () as usize as u64).to_le_bytes());
    assert!(c.len() <= STUB);
    // SAFETY: the page is ours. Two views of it, so that no page is ever
    // writable and executable at once.
    unsafe {
        if s.at == s.end {
            let fd = libc::shm_open(libc::SHM_ANON, libc::O_RDWR, 0o600);
            let n = 64 << 10;
            libc::ftruncate(fd, n as i64);
            let w = libc::mmap(std::ptr::null_mut(), n, 3, libc::MAP_SHARED, fd, 0);
            let x = libc::mmap(std::ptr::null_mut(), n, libc::PROT_READ | libc::PROT_EXEC, libc::MAP_SHARED, fd, 0);
            libc::close(fd);
            assert!(w != libc::MAP_FAILED && x != libc::MAP_FAILED, "no memory for Vulkan stubs");
            WRITE.store(w as usize, Relaxed);
            BASE.store(x as usize, Relaxed);
            (s.at, s.end) = (x as usize, x as usize + n / STUB * STUB);
        }
        let w = WRITE.load(Relaxed) + (s.at - BASE.load(Relaxed));
        std::ptr::copy_nonoverlapping(c.as_ptr(), w as *mut u8, c.len());
    }
    let a = s.at;
    s.at += STUB;
    s.made.insert((target, extra, alloc), a);
    a
}
static WRITE: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);

/// Extensions that only make sense with Windows callbacks or handles.
const HIDDEN: [&CStr; 8] = [
    c"VK_EXT_debug_report", c"VK_EXT_debug_utils", c"VK_KHR_xlib_surface", c"VK_KHR_wayland_surface",
    c"VK_KHR_display", c"VK_EXT_direct_mode_display", c"VK_EXT_acquire_xlib_display", c"VK_EXT_acquire_drm_display",
];

const INCOMPLETE: i32 = 5;
const FAILED: i32 = -3;

unsafe extern "win64" fn instance_extensions(layer: *const c_char, n: *mut u32, out: *mut [u8; 260]) -> i32 {
    let Some(f) = native::<unsafe extern "C" fn(*const c_char, *mut u32, *mut [u8; 260]) -> i32>(0, c"vkEnumerateInstanceExtensionProperties") else { return FAILED };
    let mut c = 0;
    let r = f(layer, &mut c, std::ptr::null_mut());
    if r != 0 { return r }
    let mut v = vec![[0u8; 260]; c as usize];
    let r = f(layer, &mut c, v.as_mut_ptr());
    if r < 0 { return r }
    v.truncate(c as usize);
    v.retain(|e| !HIDDEN.iter().any(|h| e.starts_with(h.to_bytes_with_nul())));
    for e in &mut v {
        let x = c"VK_KHR_xcb_surface".to_bytes_with_nul();
        if e.starts_with(x) { let w = c"VK_KHR_win32_surface".to_bytes_with_nul(); e[..w.len()].copy_from_slice(w); e[256..].copy_from_slice(&6u32.to_le_bytes()) }
    }
    if out.is_null() { *n = v.len() as u32; return 0 }
    let k = v.len().min(*n as usize);
    std::ptr::copy_nonoverlapping(v.as_ptr(), out, k);
    *n = k as u32;
    if k < v.len() { INCOMPLETE } else { 0 }
}

unsafe extern "win64" fn create_instance(info: *const [usize; 8], _alloc: usize, out: *mut usize) -> i32 {
    let Some(f) = native::<unsafe extern "C" fn(*const [usize; 8], usize, *mut usize) -> i32>(0, c"vkCreateInstance") else { return FAILED };
    // VkInstanceCreateInfo: extension count and names are the last two.
    let mut i = *info;
    let names: Vec<*const c_char> = (0..i[6] as u32 as usize).map(|k| {
        let p = *(i[7] as *const *const c_char).add(k);
        if CStr::from_ptr(p) == c"VK_KHR_win32_surface" { c"VK_KHR_xcb_surface".as_ptr() } else { p }
    }).collect();
    i[7] = names.as_ptr() as usize;
    let r = f(&i, 0, out);
    trace!("vulkan", "vkCreateInstance with {:?}: {r}", names.iter().map(|p| CStr::from_ptr(*p)).collect::<Vec<_>>());
    r
}

/// The driver gets a connection of its own: it reads replies and events at
/// its own pace, and window ids are valid on every connection.
fn connection() -> Option<&'static XCBConnection> {
    static C: OnceLock<Option<XCBConnection>> = OnceLock::new();
    C.get_or_init(|| XCBConnection::connect(None).ok().map(|c| c.0)).as_ref()
}

unsafe extern "win64" fn create_surface(inst: usize, info: *const [usize; 5], _alloc: usize, out: *mut u64) -> i32 {
    // VkWin32SurfaceCreateInfoKHR: the window is the last field.
    let h = (*info)[4];
    let (Some(w), Some(c)) = (user::with(h, |w| w.xid), connection()) else { return FAILED };
    // The window must exist before another connection can use it.
    let _ = x11::x().c.sync();
    #[repr(C)]
    struct Info { kind: u32, next: usize, flags: u32, connection: *mut c_void, window: u32 }
    let i = Info { kind: 1_000_005_000, next: 0, flags: 0, connection: c.get_raw_xcb_connection(), window: w };
    let Some(f) = native::<unsafe extern "C" fn(usize, *const Info, usize, *mut u64) -> i32>(inst, c"vkCreateXcbSurfaceKHR") else { return FAILED };
    let r = f(inst, &i, 0, out);
    // A handle may come back after its surface is gone.
    if r == 0 { let s = &mut CLEAR.lock().unwrap().surfaces; if user::transparent(h) { s.insert(*out, (h, 0)); } else { s.remove(&*out); } }
    trace!("vulkan", "surface for window {h:#x}: {r}");
    r
}

unsafe extern "win64" fn presentation_support(dev: usize, family: u32) -> u32 {
    let (Some(f), Some(c)) = (INSTANCE.get().and_then(|i| native::<unsafe extern "C" fn(usize, u32, *mut c_void, u32) -> u32>(*i, c"vkGetPhysicalDeviceXcbPresentationSupportKHR")), connection()) else { return 0 };
    f(dev, family, c.get_raw_xcb_connection(), x11::x().visual)
}
static INSTANCE: OnceLock<usize> = OnceLock::new();

/// Surfaces and swapchains of transparent windows. A surface has its window
/// and the ways its alpha can be used.
#[derive(Default)]
struct Clear { surfaces: HashMap<u64, (usize, u32)>, swapchains: HashMap<u64, usize> }
static CLEAR: LazyLock<Mutex<Clear>> = LazyLock::new(Mutex::default);

/// The commands that put pictures on the screen.
unsafe extern "win64" fn create_swapchain(dev: usize, info: *const u8, _alloc: usize, out: *mut u64) -> i32 {
    // VkSwapchainCreateInfoKHR: images 32, format 36, extent 44, mode 88.
    let g = |o: usize| *(info.add(o) as *const u32);
    // The surface is at 24, the use of alpha at 84.
    let mut i = *(info as *const [u64; 13]);
    let clear = CLEAR.lock().unwrap().surfaces.get(&i[3]).copied();
    if let Some((_, ways)) = clear {
        // Premultiplied, or as the window has it, which X takes the same way.
        if let Some(way) = [2u32, 8].into_iter().find(|w| ways & w != 0) { *(i.as_mut_ptr() as *mut u32).add(21) = way }
    }
    let r = std::mem::transmute::<usize, unsafe extern "C" fn(usize, *const u64, usize, *mut u64) -> i32>(CREATE.load(Relaxed))(dev, i.as_ptr(), 0, out);
    if r == 0 { CLEAR.lock().unwrap().swapchains.remove(&*out); }
    if let (0, Some((h, ways))) = (r, clear) {
        trace!("vulkan", "window {h:#x} is transparent, alpha can be used in ways {ways:#x}");
        CLEAR.lock().unwrap().swapchains.insert(*out, h);
    }
    trace!("vulkan", "swapchain {}x{}, {} images, format {}, mode {}: {r}", g(44), g(48), g(32), g(36), g(88));
    r
}
unsafe extern "win64" fn present(q: usize, info: *const usize) -> i32 {
    let r = std::mem::transmute::<usize, unsafe extern "C" fn(usize, *const usize) -> i32>(PRESENT.load(Relaxed))(q, info);
    // VkPresentInfoKHR: count 32, swapchains 40. 1000001003 is suboptimal.
    if r == 0 || r == 1_000_001_003 {
        let c = CLEAR.lock().unwrap();
        if !c.swapchains.is_empty() {
            for i in 0..*(info.add(4) as *const u32) as usize { if let Some(h) = c.swapchains.get(&*(*info.add(5) as *const u64).add(i)) { user::presented(*h) } }
        }
    }
    let n = FRAMES.fetch_add(1, Relaxed);
    if r != 0 || n % 600 == 0 { trace!("vulkan", "frame {n} presented: {r}") }
    r
}
unsafe extern "win64" fn capabilities(dev: usize, surface: u64, out: *mut u32) -> i32 {
    let r = std::mem::transmute::<usize, unsafe extern "C" fn(usize, u64, *mut u32) -> i32>(CAPS.load(Relaxed))(dev, surface, out);
    let c = std::slice::from_raw_parts(out, 12);
    if let Some(s) = CLEAR.lock().unwrap().surfaces.get_mut(&surface) { s.1 = c[11] }
    trace!("vulkan", "surface is {}x{}, {} to {} images: {r}", c[2], c[3], c[0], c[1]);
    r
}
static CREATE: AtomicUsize = AtomicUsize::new(0);
static PRESENT: AtomicUsize = AtomicUsize::new(0);
static CAPS: AtomicUsize = AtomicUsize::new(0);
static FRAMES: AtomicUsize = AtomicUsize::new(0);

fn watched(n: &CStr, p: usize) -> Option<usize> {
    let (at, f) = match n.to_bytes() {
        b"vkCreateSwapchainKHR" => (&CREATE, create_swapchain as *const () as usize),
        b"vkQueuePresentKHR" => (&PRESENT, present as *const () as usize),
        b"vkGetPhysicalDeviceSurfaceCapabilitiesKHR" => (&CAPS, capabilities as *const () as usize),
        _ => return None,
    };
    at.store(p, Relaxed);
    Some(f)
}

/// Commands with floats, which sit in other registers. Resolved for the
/// instance; the loader dispatches them by command buffer.
macro_rules! floats { ($($id:ident $name:literal ($($a:ident: $t:ty),*);)*) => {
    $(unsafe extern "win64" fn $id($($a: $t),*) {
        static F: OnceLock<usize> = OnceLock::new();
        let f = *F.get_or_init(|| INSTANCE.get().and_then(|i| native::<usize>(*i, $name)).unwrap_or(0));
        if f != 0 { std::mem::transmute::<usize, unsafe extern "C" fn($($t),*)>(f)($($a),*) }
    })*
    fn by_hand(n: &CStr) -> Option<usize> { $(if n == $name { return Some($id as *const () as usize) })* None }
} }
floats! {
    line_width c"vkCmdSetLineWidth" (c: usize, a: f32);
    depth_bias c"vkCmdSetDepthBias" (c: usize, a: f32, b: f32, d: f32);
    depth_bounds c"vkCmdSetDepthBounds" (c: usize, a: f32, b: f32);
    overestimation c"vkCmdSetExtraPrimitiveOverestimationSizeEXT" (c: usize, a: f32);
    memory_priority c"vkSetDeviceMemoryPriorityEXT" (d: usize, m: u64, p: f32);
}

unsafe fn special(n: &CStr) -> Option<usize> {
    Some(match n.to_bytes() {
        b"vkGetInstanceProcAddr" => { let t = crate::registry::table(); t.address(t.find("vulkan-1.dll", "vkGetInstanceProcAddr")?) }
        b"vkGetDeviceProcAddr" => { let t = crate::registry::table(); t.address(t.find("vulkan-1.dll", "vkGetDeviceProcAddr")?) }
        b"vkEnumerateInstanceExtensionProperties" => instance_extensions as *const () as usize,
        b"vkCreateInstance" => create_instance as *const () as usize,
        b"vkCreateWin32SurfaceKHR" => create_surface as *const () as usize,
        b"vkGetPhysicalDeviceWin32PresentationSupportKHR" => presentation_support as *const () as usize,
        _ => return by_hand(n),
    })
}

api! { exports "vulkan-1.dll";
    [full] fn vkGetInstanceProcAddr(inst: usize, name: *const c_char) -> usize {
        let n = CStr::from_ptr(name);
        if inst != 0 { let _ = INSTANCE.set(inst); }
        if let Some(a) = special(n) { return a }
        let Some(p) = native::<usize>(inst, n) else { return 0 };
        watched(n, p).unwrap_or_else(|| stub(&n.to_string_lossy(), p))
    }
    [full] fn vkGetDeviceProcAddr(dev: usize, name: *const c_char) -> usize {
        let n = CStr::from_ptr(name);
        let Some(f) = INSTANCE.get().and_then(|i| native::<unsafe extern "C" fn(usize, *const c_char) -> usize>(*i, c"vkGetDeviceProcAddr")) else { return 0 };
        let p = f(dev, name);
        if p == 0 { return 0 }
        special(n).or_else(|| watched(n, p)).unwrap_or_else(|| stub(&n.to_string_lossy(), p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn nine(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64, h: u64, i: u64) -> u64 {
        [a, b, c, d, e, f, g, h, i].iter().fold(0, |x, y| x * 10 + y)
    }
    extern "C" fn third(a: u64, b: u64, c: u64, d: u64) -> u64 { a * 1000 + b * 100 + c * 10 + d }

    #[test]
    fn arguments_arrive() {
        // vkCmdBlitImage has eight arguments, vkCmdResolveImage seven.
        assert!(TABLE.windows(2).all(|w| w[0].0 < w[1].0));
        let name = TABLE.iter().find(|t| t.1 == 3).unwrap().0;
        let f: extern "win64" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(stub(name, nine as *const () as usize)) };
        assert_eq!(f(1, 2, 3, 4, 5, 6, 7, 8, 9), 123_456_789);
        // The allocator, here the third argument, is taken away.
        let f: extern "win64" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(stub("vkCreateBuffer", third as *const () as usize)) };
        assert_eq!(f(1, 2, 3, 4), 1204);
    }
}
