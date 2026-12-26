//! The loader: maps PE images, binds them to each other and to our own
//! functions, sets up their thread-local storage and runs their initialisers.

use crate::pe::{self, Symbol, Target};
use crate::{abi, registry, teb, trace};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

pub struct Tls {
    pub index: usize,
    template: (usize, usize),
    size: usize,
    align: usize,
    callbacks: usize,
}

pub struct Module {
    /// Lower case file name.
    pub name: String,
    pub path: PathBuf,
    pub base: usize,
    pub size: usize,
    pub entry: usize,
    pub is_dll: bool,
    pub stack_reserve: usize,
    /// Address and entry count of the function table.
    pub pdata: (usize, usize),
    pub tls: Option<Tls>,
    pub exports: pe::Exports,
    pub dirs: [(usize, usize); 16],
    pub notify_threads: AtomicBool,
    pub unresolved: OnceLock<Vec<String>>,
    initialised: AtomicBool,
    /// Export RVAs in order, for naming addresses in reports.
    sorted: Vec<(usize, String)>,
}

impl Module {
    pub fn image(&self) -> &'static [u8] {
        // SAFETY: the whole image stays mapped for the life of the process.
        unsafe { std::slice::from_raw_parts(self.base as *const u8, self.size) }
    }
    /// Whether an address lies in a function that has unwind data, which is
    /// what a genuine return address does.
    pub fn is_code(&self, a: usize) -> bool {
        // SAFETY: the table was checked when the module was loaded.
        unsafe { crate::unwind::search(self.pdata.0 as *const _, self.pdata.1, (a - self.base) as u32) }.is_some()
    }
    pub fn nearest_export(&self, rva: usize) -> Option<(&str, usize)> {
        let i = self.sorted.partition_point(|e| e.0 <= rva).checked_sub(1)?;
        let (at, n) = &self.sorted[i];
        // Further away than this and the name would only mislead.
        (rva - at < 0x4000).then(|| (n.as_str(), rva - at))
    }
}

type List = Vec<&'static Module>;

/// Sorted by base. Replaced as a whole and never freed, so exception handling
/// can read it at any moment without a lock.
static MODULES: AtomicPtr<List> = AtomicPtr::new(std::ptr::null_mut());
static DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static BUILTIN: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
static TLS_COUNT: AtomicUsize = AtomicUsize::new(0);
static MAIN: OnceLock<&'static Module> = OnceLock::new();

pub fn list() -> &'static [&'static Module] {
    let p = MODULES.load(Ordering::Acquire);
    // SAFETY: published lists are never freed.
    if p.is_null() { &[] } else { unsafe { &*p } }
}

fn publish(m: &'static Module) {
    let mut l = list().to_vec();
    let at = l.partition_point(|x| x.base < m.base);
    l.insert(at, m);
    MODULES.store(Box::into_raw(Box::new(l)), Ordering::Release);
    crate::dll::ntdll::link(m.base, m.base + m.entry, m.size, &crate::dll::file::to_windows(&m.path), &m.name);
    if m.is_dll {
        return;
    }
    // On Windows these two are always the next ones after the program.
    for n in ["ntdll.dll", "kernel32.dll"] {
        builtin_handle(n);
    }
}

pub fn find_by_address(a: usize) -> Option<&'static Module> {
    let l = list();
    let m = l[..l.partition_point(|m| m.base <= a)].last()?;
    (a < m.base + m.size).then_some(*m)
}

pub fn main_module() -> Option<&'static Module> {
    MAIN.get().copied()
}

pub fn add_dir(p: &Path) {
    DIRS.lock().unwrap().push(p.to_path_buf());
}

#[derive(Debug)]
pub enum LoadError {
    NotFound(String),
    Bad(String, pe::Error),
    Init(String),
    Io(String, std::io::Error),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::NotFound(n) => write!(f, "{n} was not found"),
            LoadError::Bad(n, e) => write!(f, "{n} is not usable: {e}"),
            LoadError::Init(n) => write!(f, "{n} refused to initialise"),
            LoadError::Io(n, e) => write!(f, "{n}: {e}"),
        }
    }
}

/// `C:\x\Foo` and `foo.DLL` both become `foo.dll`.
pub fn canonical(name: &str) -> String {
    let n = name.rsplit(['\\', '/']).next().unwrap_or(name).to_ascii_lowercase();
    if n.ends_with('.') {
        n.trim_end_matches('.').to_string()
    } else if n.contains('.') {
        n
    } else {
        n + ".dll"
    }
}

/// Which DLL really serves a name. API sets are indirections, not files.
fn redirect(dll: &str) -> Option<&str> {
    if dll.starts_with("api-ms-win-crt-") {
        return Some("ucrtbase.dll");
    }
    if dll.starts_with("api-ms-") || dll.starts_with("ext-ms-") {
        return None;
    }
    Some(if dll == "kernelbase.dll" { "kernel32.dll" } else { dll })
}

fn find_file(name: &str) -> Option<PathBuf> {
    for d in DIRS.lock().unwrap().iter() {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
                return Some(e.path());
            }
        }
    }
    None
}

pub fn find(name: &str) -> Option<&'static Module> {
    let n = canonical(name);
    list().iter().find(|m| m.name == n).copied()
}

/// A handle for one of our own DLLs: a page with a valid header
/// and nothing in it.
pub fn builtin_handle(name: &str) -> Option<usize> {
    let c = canonical(name);
    // An API set keeps its name: its functions may be in any of our DLLs.
    let n = redirect(&c).unwrap_or(&c).to_string();
    if redirect(&c).is_some() && !registry::table().has_dll(&n) {
        return None;
    }
    let mut b = BUILTIN.lock().unwrap();
    Some(*b.get_or_insert_with(HashMap::new).entry(n).or_insert_with_key(|n| {
        // SAFETY: fresh anonymous page, 64 KB aligned like any module.
        unsafe {
            let p = libc::mmap(std::ptr::null_mut(), 4096, 3, libc::MAP_PRIVATE | libc::MAP_ANON | (16 << 24), -1, 0);
            assert!(p != libc::MAP_FAILED);
            let p = p as *mut u8;
            std::ptr::copy_nonoverlapping(b"MZ".as_ptr(), p, 2);
            *p.add(0x3c) = 0x40;
            std::ptr::copy_nonoverlapping(b"PE\0\0\x64\x86".as_ptr(), p.add(0x40), 6);
            // No sections, and an optional header with empty directories.
            let w = |o: usize, v: u32| (p.add(0x40 + o) as *mut u32).write_unaligned(v);
            w(20, 0x2022_00f0);
            w(24, 0x20b);
            w(24 + 24, p as usize as u32);
            w(24 + 28, (p as usize >> 32) as u32);
            w(24 + 32, 4096);
            w(24 + 36, 512);
            w(24 + 56, 4096);
            w(24 + 60, 512);
            w(24 + 108, 16);
            crate::dll::ntdll::link(p as usize, 0, 4096, &format!("C:\\Windows\\System32\\{n}"), n);
            p as usize
        }
    }))
}

pub fn builtin_name(handle: usize) -> Option<String> {
    let b = BUILTIN.lock().unwrap();
    b.as_ref()?.iter().find(|(_, h)| **h == handle).map(|(n, _)| n.clone())
}

/// Finds an export for GetProcAddress and for import binding.
pub fn resolve(dll: &str, sym: &Symbol, depth: usize) -> Option<usize> {
    if depth > 8 {
        return None;
    }
    let t = registry::table();
    let Some(real) = redirect(dll) else {
        let Symbol::Name(n) = sym else { return None };
        return t.find_any(n).map(|i| t.address(i));
    };
    if t.has_dll(real) {
        let i = match sym {
            Symbol::Name(n) => t.find(real, n),
            Symbol::Ordinal(o) => t.find(real, crate::dll::ordinal(real, *o)?),
        };
        return i.map(|i| t.address(i));
    }
    let m = load(real).ok()?;
    match m.exports.get(sym)? {
        Target::Rva(r) => Some(m.base + r),
        Target::Forward(f) => {
            let (d, n) = f.split_once('.')?;
            let s = match n.strip_prefix('#') {
                Some(o) => Symbol::Ordinal(o.parse().ok()?),
                None => Symbol::Name(n.into()),
            };
            resolve(&canonical(d), &s, depth + 1)
        }
    }
}

fn map(path: &Path, name: &str) -> Result<(usize, pe::Headers), LoadError> {
    use std::os::unix::fs::FileExt;
    let io = |e| LoadError::Io(name.into(), e);
    let bad = |e| LoadError::Bad(name.into(), e);
    let f = std::fs::File::open(path).map_err(io)?;
    let len = f.metadata().map_err(io)?.len() as usize;
    // SAFETY: a private read-only view of the file, used for the headers.
    // Studio does not rewrite its own files while running.
    let file = unsafe {
        use std::os::fd::AsRawFd;
        let p = libc::mmap(std::ptr::null_mut(), len.max(1), libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0);
        if p == libc::MAP_FAILED {
            return Err(io(std::io::Error::last_os_error()));
        }
        std::slice::from_raw_parts(p as *const u8, len)
    };
    let h = pe::headers(file);
    // SAFETY: `file` is not used after this.
    unsafe { libc::munmap(file.as_ptr() as *mut _, len.max(1)) };
    let h = h.map_err(bad)?;
    let size = (h.size + 4095) & !4095;
    // SAFETY: fresh mapping, 64 KB aligned as Windows guarantees.
    let img = unsafe {
        let p = libc::mmap(std::ptr::null_mut(), size, 3, libc::MAP_PRIVATE | libc::MAP_ANON | (16 << 24), -1, 0);
        if p == libc::MAP_FAILED {
            return Err(io(std::io::Error::last_os_error()));
        }
        std::slice::from_raw_parts_mut(p as *mut u8, size)
    };
    f.read_exact_at(&mut img[..h.headers_size], 0).map_err(io)?;
    for s in &h.sections {
        let n = s.raw_size.min(s.vsize.max(1));
        f.read_exact_at(&mut img[s.rva..s.rva + n], s.raw as u64).map_err(io)?;
    }
    let base = img.as_ptr() as usize;
    let delta = (base as u64).wrapping_sub(h.preferred_base);
    for r in pe::relocations(img, h.dirs[pe::DIR_RELOC]).map_err(bad)? {
        let v = pe::u64_at(img, r).map_err(bad)?.wrapping_add(delta);
        img[r..r + 8].copy_from_slice(&v.to_le_bytes());
    }
    Ok((base, h))
}

fn protect(base: usize, h: &pe::Headers) {
    for s in &h.sections {
        let p = libc::PROT_READ
            | if s.writable() { libc::PROT_WRITE } else { 0 }
            | if s.executable() { libc::PROT_EXEC } else { 0 };
        // SAFETY: the section was checked to be inside this image.
        unsafe { libc::mprotect((base + s.rva) as *mut _, (s.vsize.max(1) + 4095) & !4095, p) };
    }
    // SAFETY: as above, for the headers.
    unsafe { libc::mprotect(base as *mut _, (h.headers_size + 4095) & !4095, libc::PROT_READ) };
}

/// Fills one thread's block for one module.
fn fill_tls(t: &Tls, h: &teb::Host) {
    // SAFETY: the template was checked at load; the block has `size` bytes and
    // the index is below TLS_MODULES.
    unsafe {
        let p = libc::aligned_alloc(t.align, (t.size.max(16) + t.align - 1) & !(t.align - 1)) as *mut u8;
        assert!(!p.is_null(), "out of memory for thread-local data");
        std::ptr::write_bytes(p, 0, t.size);
        std::ptr::copy_nonoverlapping(t.template.0 as *const u8, p, t.template.1);
        ((h.tls + 8 * t.index) as *mut usize).write(p as usize);
    }
}

fn read_tls(img: &mut [u8], base: usize, dir: (usize, usize)) -> pe::Result<Option<Tls>> {
    if dir.1 == 0 {
        return Ok(None);
    }
    let start = pe::u64_at(img, dir.0)? as usize;
    let end = pe::u64_at(img, dir.0 + 8)? as usize;
    let index_at = (pe::u64_at(img, dir.0 + 16)? as usize).wrapping_sub(base);
    let callbacks = pe::u64_at(img, dir.0 + 24)? as usize;
    let zero = pe::u32_at(img, dir.0 + 32)? as usize;
    let align = 1usize << ((pe::u32_at(img, dir.0 + 36)? >> 20 & 15).max(1) - 1);
    let len = end.checked_sub(start).ok_or(pe::Error("TLS template ends before it starts".into()))?;
    pe::bytes(img, start.wrapping_sub(base), len)?;
    pe::bytes(img, index_at, 4)?;
    let index = TLS_COUNT.fetch_add(1, Ordering::SeqCst);
    if index >= teb::TLS_MODULES {
        return Err(pe::Error("too many modules with thread-local data".into()));
    }
    img[index_at..index_at + 4].copy_from_slice(&(index as u32).to_le_bytes());
    Ok(Some(Tls { index, template: (start, len), size: len + zero, align: align.max(16), callbacks }))
}

/// Loads a DLL and everything it needs, and initialises it.
pub fn load(name: &str) -> Result<&'static Module, LoadError> {
    let _l = crate::dll::sync::loader_lock();
    let m = map_and_bind(name, None)?;
    init(m, &mut Vec::new())?;
    Ok(m)
}

/// The same for a file named by its full path.
pub fn load_file(path: PathBuf) -> Result<&'static Module, LoadError> {
    let _l = crate::dll::sync::loader_lock();
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let m = map_and_bind(&name, Some(path))?;
    init(m, &mut Vec::new())?;
    Ok(m)
}

/// Loads the program itself without starting it.
pub fn load_main(name: &str) -> Result<&'static Module, LoadError> {
    let _l = crate::dll::sync::loader_lock();
    let m = map_and_bind(name, None)?;
    let _ = MAIN.set(m);
    // SAFETY: the PEB is ours; 0x10 is ImageBaseAddress.
    unsafe { ((teb::peb() + 0x10) as *mut usize).write(m.base) };
    let mut seen = vec![m.base];
    for d in deps(m) {
        init(d, &mut seen)?;
    }
    Ok(m)
}

fn map_and_bind(name: &str, path: Option<PathBuf>) -> Result<&'static Module, LoadError> {
    let name = canonical(name);
    if let Some(m) = find(&name) {
        return Ok(m);
    }
    let path = path.or_else(|| find_file(&name)).ok_or_else(|| LoadError::NotFound(name.clone()))?;
    let bad = |e| LoadError::Bad(name.clone(), e);
    let (base, h) = map(&path, &name)?;
    // SAFETY: still writable and not yet visible to anyone else.
    let img = unsafe { std::slice::from_raw_parts_mut(base as *mut u8, (h.size + 4095) & !4095) };
    let exports = pe::exports(img, h.dirs[pe::DIR_EXPORT]).map_err(bad)?;
    let mut sorted: Vec<(usize, String)> = exports
        .names
        .iter()
        .filter_map(|(n, i)| match exports.table.get(*i as usize)? {
            Some(Target::Rva(r)) => Some((*r, n.clone())),
            _ => None,
        })
        .collect();
    sorted.sort();
    let tls = read_tls(img, base, h.dirs[pe::DIR_TLS]).map_err(bad)?;
    let x = h.dirs[pe::DIR_EXCEPTION];
    pe::bytes(img, x.0, x.1).map_err(bad)?;
    let imports = pe::imports(img, h.dirs[pe::DIR_IMPORT]).map_err(bad)?;
    let m: &'static Module = Box::leak(Box::new(Module {
        name: name.clone(),
        path,
        base,
        size: img.len(),
        entry: h.entry,
        is_dll: h.is_dll,
        stack_reserve: h.stack_reserve,
        pdata: (base + x.0, x.1 / 12),
        tls,
        exports,
        dirs: h.dirs,
        notify_threads: AtomicBool::new(true),
        unresolved: OnceLock::new(),
        initialised: AtomicBool::new(false),
        sorted,
    }));
    if let Some(t) = &m.tls {
        teb::each(|h| fill_tls(t, h));
    }
    // Visible before binding, so that circular imports find it.
    publish(m);

    let mut missing = Vec::new();
    let total = imports.len();
    for i in imports {
        // Bring the providing module in without running its initialiser yet:
        // order is decided afterwards, from the dependency graph.
        if let Some(d) = redirect(&i.dll) {
            if !registry::table().has_dll(d) {
                match map_and_bind(d, None) {
                    Ok(_) | Err(LoadError::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let a = bound_address(&i.dll, &i.symbol).unwrap_or_else(|| {
            let label = format!("{}!{}", i.dll, i.symbol);
            missing.push(label.clone());
            registry::table().missing(format!("{label} (imported by {name})"))
        });
        img[i.slot..i.slot + 8].copy_from_slice(&(a as u64).to_le_bytes());
    }
    protect(base, &h);
    trace!("modules", "{name} at {base:#x}, {} KB, {total} imports, {} missing", m.size >> 10, missing.len());
    for x in &missing {
        trace!("imports", "{name} wants {x}");
    }
    let _ = m.unresolved.set(missing);
    Ok(m)
}

/// Looks an export up without initialising anything: import binding happens
/// before initialisers run, and GetProcAddress is called from inside them.
pub fn bound_address(dll: &str, sym: &Symbol) -> Option<usize> {
    if let Some(m) = redirect(dll).and_then(find) {
        match m.exports.get(sym)? {
            Target::Rva(r) => return Some(m.base + r),
            Target::Forward(f) => {
                let (d, n) = f.split_once('.')?;
                return bound_address(&canonical(d), &Symbol::Name(n.into()));
            }
        }
    }
    let real = redirect(dll);
    if real.is_some_and(|r| !registry::table().has_dll(r)) {
        return None;
    }
    resolve(dll, sym, 0)
}

fn deps(m: &Module) -> Vec<&'static Module> {
    let mut out: Vec<&'static Module> = Vec::new();
    for i in pe::imports(m.image(), m.dirs[pe::DIR_IMPORT]).unwrap_or_default() {
        if let Some(d) = redirect(&i.dll).and_then(find) {
            if !out.iter().any(|o| o.base == d.base) {
                out.push(d);
            }
        }
    }
    out
}

fn init(m: &'static Module, seen: &mut Vec<usize>) -> Result<(), LoadError> {
    if seen.contains(&m.base) || m.initialised.load(Ordering::Acquire) {
        return Ok(());
    }
    seen.push(m.base);
    for d in deps(m) {
        init(d, seen)?;
    }
    m.initialised.store(true, Ordering::Release);
    run_tls_callbacks(m, 1);
    if m.is_dll && m.entry != 0 {
        trace!("modules", "initialising {}", m.name);
        // SAFETY: DllMain(module, DLL_PROCESS_ATTACH, NULL).
        let ok = unsafe { abi::call_pe(m.base + m.entry, m.base, 1, 0, 0) } as u32;
        if ok == 0 {
            return Err(LoadError::Init(m.name.clone()));
        }
    }
    Ok(())
}

pub fn run_tls_callbacks(m: &Module, reason: usize) {
    let Some(t) = &m.tls else { return };
    if t.callbacks == 0 {
        return;
    }
    let mut p = t.callbacks as *const usize;
    // SAFETY: a null-terminated array inside the image.
    unsafe {
        while p.read() != 0 {
            abi::call_pe(p.read(), m.base, reason, 0, 0);
            p = p.add(1);
        }
    }
}

/// Gives a new thread its thread-local data.
pub fn thread_tls(h: &teb::Host) {
    for m in list() {
        if let Some(t) = &m.tls {
            fill_tls(t, h);
        }
    }
}

/// DLL_THREAD_ATTACH (2) or DLL_THREAD_DETACH (3) for every module.
pub fn notify(reason: usize) {
    let _l = crate::dll::sync::loader_lock();
    for m in list() {
        if !m.initialised.load(Ordering::Acquire) && m.is_dll {
            continue;
        }
        run_tls_callbacks(m, reason);
        if m.is_dll && m.entry != 0 && m.notify_threads.load(Ordering::Relaxed) {
            // SAFETY: DllMain with a thread notification.
            unsafe { abi::call_pe(m.base + m.entry, m.base, reason, 0, 0) };
        }
    }
}

pub fn unresolved_summary() -> String {
    let mut all: Vec<&str> = list().iter().filter_map(|m| m.unresolved.get()).flatten().map(|s| s.as_str()).collect();
    all.sort();
    all.dedup();
    let names = if crate::diag::on("missing") { all.join("\n    ") } else { String::new() };
    format!("  {} modules loaded, {} different imports still missing\n    {names}\n", list().len(), all.len())
}
