//! Byte range locks on files.
//!
//! Windows locks belong to a file handle and may cover bytes past the end.
//! POSIX locks belong to the process and vanish when it closes any descriptor
//! of the file. So conflicts inside this process are decided by a table, and
//! other processes are kept out by POSIX locks on a separate file per inode
//! that stays open until exit.

use super::net::pipe::private_dir;
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq)]
struct Range { owner: usize, start: u64, end: u64, exclusive: bool }

struct Inode { shared: Option<File>, held: Vec<Range> }

static TABLE: Mutex<Option<HashMap<(u64, u64), Inode>>> = Mutex::new(None);

/// Sets or clears the lock other processes see.
fn outside(f: &Option<File>, start: u64, end: u64, kind: i32) -> bool {
    let Some(f) = f else { return true };
    let start = start.min(i64::MAX as u64) as i64;
    // A length of 0 means "to the end".
    let len = if end >= i64::MAX as u64 { 0 } else { end as i64 - start };
    // SAFETY: a zeroed flock is valid; the descriptor is ours.
    unsafe {
        let mut l: libc::flock = std::mem::zeroed();
        l.l_type = kind as _;
        l.l_whence = libc::SEEK_SET as _;
        l.l_start = start;
        l.l_len = len;
        libc::fcntl(f.as_raw_fd(), libc::F_SETLK, &l) == 0
    }
}

/// Makes the outside locks of a range match what is still held inside.
fn settle(i: &Inode, start: u64, end: u64) {
    let mut cuts = vec![start, end];
    for r in &i.held { cuts.extend([r.start, r.end].into_iter().filter(|c| *c > start && *c < end)); }
    cuts.sort_unstable();
    cuts.dedup();
    for w in cuts.windows(2) {
        let on: Vec<_> = i.held.iter().filter(|r| r.start < w[1] && r.end > w[0]).collect();
        let kind = if on.iter().any(|r| r.exclusive) { libc::F_WRLCK } else if on.is_empty() { libc::F_UNLCK } else { libc::F_RDLCK };
        outside(&i.shared, w[0], w[1], kind as i32);
    }
}

/// Takes a lock if nobody is in the way.
pub fn lock(id: (u64, u64), owner: usize, start: u64, len: u64, exclusive: bool) -> bool {
    let end = start.saturating_add(len);
    let mut t = TABLE.lock().unwrap();
    let i = t.get_or_insert_with(HashMap::new).entry(id).or_insert_with(|| {
        let shared = private_dir().and_then(|d| File::options().read(true).write(true).create(true).truncate(false).mode(0o600)
            .open(d.join(format!("lock-{:x}-{:x}", id.0, id.1))).ok());
        if shared.is_none() { crate::warn_once!("file locks are not seen by other processes") }
        Inode { shared, held: vec![] }
    });
    // A handle may add a shared lock to its own exclusive one, nothing else.
    if i.held.iter().any(|r| r.start < end && start < r.end && (exclusive || r.exclusive && r.owner != owner)) { return false }
    let covered = !exclusive && i.held.iter().any(|r| r.exclusive && r.start < end && start < r.end);
    if !covered && start < end && !outside(&i.shared, start, end, if exclusive { libc::F_WRLCK as i32 } else { libc::F_RDLCK as i32 }) {
        settle(i, start, end);
        return false;
    }
    i.held.push(Range { owner, start, end, exclusive });
    true
}

/// Undoes one lock of exactly this range, an exclusive one first.
pub fn unlock(id: (u64, u64), owner: usize, start: u64, len: u64) -> bool {
    let end = start.saturating_add(len);
    let mut t = TABLE.lock().unwrap();
    let Some(i) = t.as_mut().and_then(|t| t.get_mut(&id)) else { return false };
    let same = |r: &Range| r.owner == owner && r.start == start && r.end == end;
    let Some(n) = i.held.iter().position(|r| same(r) && r.exclusive).or_else(|| i.held.iter().position(same)) else { return false };
    i.held.swap_remove(n);
    settle(i, start, end);
    true
}

/// Closing a handle gives up its locks.
pub fn release(owner: usize) {
    let mut t = TABLE.lock().unwrap();
    for i in t.iter_mut().flat_map(|t| t.values_mut()) {
        let gone: Vec<Range> = i.held.iter().copied().filter(|r| r.owner == owner).collect();
        if gone.is_empty() { continue }
        i.held.retain(|r| r.owner != owner);
        gone.iter().for_each(|r| settle(i, r.start, r.end));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_conflict_like_on_windows() {
        let id = (u64::MAX, std::process::id() as u64);
        assert!(lock(id, 1, 0, 10, true));
        assert!(lock(id, 2, 10, 5, true), "neighbours do not touch");
        assert!(!lock(id, 2, 9, 1, false));
        assert!(!lock(id, 1, 0, 10, true), "exclusive locks do not nest");
        assert!(lock(id, 1, 0, 10, false));
        assert!(unlock(id, 1, 0, 10));
        assert!(lock(id, 2, 0, 10, false), "the exclusive one went first");
        assert!(!unlock(id, 1, 0, 9), "ranges must match");
        release(1);
        release(2);
        assert!(lock(id, 3, 0, 100, true));
        release(3);
        if let Some(d) = private_dir() { let _ = std::fs::remove_file(d.join(format!("lock-{:x}-{:x}", id.0, id.1))); }
    }
}
