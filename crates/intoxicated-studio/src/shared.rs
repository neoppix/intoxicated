//! Named objects that several processes see, as Studio instances do.
//!
//! The state of a named event, semaphore or mutex lives in a small file in
//! this user's private directory. One gate, also a file lock, guards all of
//! them. Every process with a handle keeps a shared lock on the file, so the
//! first one to come after all others have gone, even by crashing, notices
//! and starts afresh. Named objects are rare and slow paths; unnamed ones
//! never come here.

use crate::dll::file::to_native;
use crate::dll::net::pipe::private_dir;
use crate::object::State;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Owner of a mutex held by a thread of another process.
const FOREIGN: u32 = u32::MAX;

fn flock(f: &File, how: i32) -> bool {
    loop {
        // SAFETY: the descriptor is open.
        if unsafe { libc::flock(f.as_raw_fd(), how) } == 0 { return true }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) { return false }
    }
}

fn open(p: &std::path::Path) -> Option<File> {
    File::options().read(true).write(true).create(true).truncate(false).mode(0o600).open(p).ok()
}

/// Instances with different data directories do not see each other.
fn hash(name: &str) -> Option<u64> {
    let home = to_native("C:\\")?;
    let name = name.strip_prefix("Local\\").or_else(|| name.strip_prefix("Global\\")).unwrap_or(name);
    let h = |s: u64| home.as_os_str().as_encoded_bytes().iter().chain(b"|").chain(name.as_bytes()).fold(s, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3));
    Some(h(0xcbf2_9ce4_8422_2325))
}

fn place(kind: &str, name: &str) -> Option<PathBuf> { Some(private_dir()?.join(format!("{kind}-{:016x}", hash(name)?))) }

/// Held while looking at or changing any shared state.
pub struct Gate(&'static File);
impl Drop for Gate { fn drop(&mut self) { flock(self.0, libc::LOCK_UN); } }

/// Only `object::gated` and the object lock's holders may call this: threads
/// of one process share the descriptor and would not exclude each other.
pub fn gate() -> Option<Gate> {
    static G: OnceLock<Option<File>> = OnceLock::new();
    let f = G.get_or_init(|| open(&private_dir()?.join("gate"))).as_ref()?;
    flock(f, libc::LOCK_EX).then_some(Gate(f))
}

/// The file behind a name, and whether another process has it already.
/// Call with the gate closed.
fn join(kind: &str, name: &str, create: bool) -> Option<(File, bool)> {
    let p = place(kind, name)?;
    let f = if create { open(&p)? } else { File::options().read(true).write(true).open(&p).ok()? };
    if !flock(&f, libc::LOCK_EX | libc::LOCK_NB) { return flock(&f, libc::LOCK_SH).then_some((f, true)) }
    // Nobody is left. A new file, because an old view may still be mapped.
    let _ = std::fs::remove_file(&p);
    if !create { return None }
    let f = open(&p)?;
    flock(&f, libc::LOCK_SH).then_some((f, false))
}

pub struct Shared(File);

impl Shared {
    /// Joins an object of this name or starts it with `state`.
    pub fn new(name: &str, state: &State) -> Option<(Shared, bool)> {
        let (f, old) = join("obj", name, true)?;
        let s = Shared(f);
        if !old { s.store(state) }
        Some((s, old))
    }
    pub fn open(name: &str) -> Option<(Shared, State)> {
        let s = Shared(join("obj", name, false)?.0);
        let mut st = State::Ready;
        s.load(&mut st);
        Some((s, st))
    }
    #[cfg(test)]
    pub fn pretend_owner(&self, pid: u32) { self.0.write_all_at(&[3, pid, 4, 1, 0].iter().flat_map(|v: &u32| v.to_le_bytes()).collect::<Vec<_>>(), 0).unwrap() }
    pub fn load(&self, to: &mut State) {
        let mut b = [0u8; 20];
        if self.0.read_exact_at(&mut b, 0).is_err() { return }
        let w = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
        *to = match w(0) {
            1 => State::Event { manual: w(1) != 0, set: w(2) != 0 },
            2 => State::Semaphore { count: w(1) as i32, max: w(2) as i32 },
            3 => {
                let (pid, me) = (w(1), std::process::id());
                // SAFETY: signal 0 only asks whether the process exists.
                let dead = pid != 0 && pid != me && unsafe { libc::kill(pid as i32, 0) } != 0;
                if dead { State::Mutex { owner: 0, depth: 0, abandoned: true } }
                else { State::Mutex { owner: if pid == 0 { 0 } else if pid == me { w(2) } else { FOREIGN }, depth: w(3), abandoned: w(4) != 0 } }
            }
            _ => return,
        };
    }
    pub fn store(&self, s: &State) {
        let v = match s {
            State::Event { manual, set } => [1, *manual as u32, *set as u32, 0, 0],
            State::Semaphore { count, max } => [2, *count as u32, *max as u32, 0, 0],
            // Nobody here can change what another process owns.
            State::Mutex { owner: FOREIGN, .. } => return,
            State::Mutex { owner, depth, abandoned } => [3, if *owner != 0 { std::process::id() } else { 0 }, *owner, *depth, *abandoned as u32],
            _ => return,
        };
        let b: Vec<u8> = v.iter().flat_map(|v| v.to_le_bytes()).collect();
        let _ = self.0.write_all_at(&b, 0);
    }
}

/// The memory behind a named mapping: its file, size, and whether it was
/// there. Size 0 only opens. Call with the gate closed.
pub fn memory(name: &str, size: u64) -> Option<(File, u64, bool)> {
    let (f, old) = join("map", name, size != 0)?;
    if !old { f.set_len(size).ok()?; }
    let n = f.metadata().ok()?.len();
    Some((f, n, old))
}

// ---- processes ---------------------------------------------------------------

/// Tells other instances about this one. The lock lasts as long as we do.
pub fn announce(path: &str) {
    static ME: OnceLock<Option<File>> = OnceLock::new();
    ME.get_or_init(|| {
        let f = open(&private_dir()?.join(format!("run-{:016x}-{}", hash("")?, std::process::id())))?;
        f.set_len(0).ok()?;
        f.write_all_at(path.as_bytes(), 0).ok()?;
        flock(&f, libc::LOCK_SH).then_some(f)
    });
}

/// Process ids and program paths of the running instances, this one first.
pub fn instances() -> Vec<(u32, String)> {
    let me = std::process::id();
    let mut v = vec![(me, crate::dll::library::path_of(0).unwrap_or_default())];
    let Some((dir, h)) = private_dir().zip(hash("")) else { return v };
    let start = format!("run-{h:016x}-");
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = e.file_name();
        let Some(pid) = n.to_str().and_then(|n| n.strip_prefix(&start)).and_then(|n| n.parse::<u32>().ok()).filter(|p| *p != me) else { continue };
        let Ok(f) = File::open(e.path()) else { continue };
        if flock(&f, libc::LOCK_EX | libc::LOCK_NB) { let _ = std::fs::remove_file(e.path()); continue }
        if let Ok(t) = std::fs::read_to_string(e.path()) { v.push((pid, t)) }
    }
    v
}
