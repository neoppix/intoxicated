//! Tokens, SIDs, access lists and the old CryptoAPI hashes.
//!
//! The program runs as one ordinary, unelevated user. Access lists can be
//! built and read back, but FreeBSD's own permissions are what is enforced.

use super::{fail, give_narrow, give_wide, heap, narrow, wide};
use crate::object::{self, Body, Object, State};
use crate::{api, warn_once};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// S-1-5-21-a-b-c-1001: made from the FreeBSD user id, stable across runs.
pub fn user() -> Vec<u8> {
    // SAFETY: no preconditions.
    sid(5, &[21, 0x4652_4545, 0x4253_4400, unsafe { libc::getuid() }, 1001])
}

pub fn sid(authority: u8, subs: &[u32]) -> Vec<u8> {
    let mut v = vec![1, subs.len() as u8, 0, 0, 0, 0, 0, authority];
    subs.iter().for_each(|s| v.extend(s.to_le_bytes()));
    v
}

unsafe fn sid_len(p: *const u8) -> usize {
    8 + 4 * *p.add(1) as usize
}

pub unsafe fn sid_at<'a>(p: *const u8) -> &'a [u8] {
    std::slice::from_raw_parts(p, sid_len(p))
}

/// Names of the SIDs a program may ask about.
fn account(s: &[u8]) -> Option<(&'static str, &'static str, u32)> {
    if s == user() { return Some(("studio", "FREEBSD", 1)) }
    [
        (sid(1, &[0]), "Everyone", "", 5), (sid(5, &[18]), "SYSTEM", "NT AUTHORITY", 5),
        (sid(5, &[32, 544]), "Administrators", "BUILTIN", 4), (sid(5, &[32, 545]), "Users", "BUILTIN", 4),
    ].into_iter().find(|(x, ..)| x == s).map(|(_, a, b, c)| (a, b, c))
}

fn token(h: usize) -> bool {
    object::get(h).is_some_and(|o| matches!(o.body, Body::Token))
}

unsafe fn token_info(h: usize, class: u32, out: *mut u8, cap: u32, need: *mut u32) -> i32 {
    // GetCurrentProcessToken and its thread variants are the constants -4..-6.
    if !token(h) && !(-6..=-4).contains(&(h as isize)) { return fail(6) }
    // SID_AND_ATTRIBUTES structures point into the same buffer.
    let with_sid = |attr: u32, s: &[u8]| { let mut v = (out as u64 + 16).to_le_bytes().to_vec(); v.extend((attr as u64).to_le_bytes()); v.extend(s); v };
    let v = match class {
        1 => with_sid(0, &user()),
        // Groups: Users and Everyone, enabled.
        2 => {
            let g = [sid(5, &[32, 545]), sid(1, &[0])];
            let mut v = 2u64.to_le_bytes().to_vec();
            let mut at = out as u64 + 8 + 32;
            for s in &g { v.extend(at.to_le_bytes()); v.extend(7u64.to_le_bytes()); at += s.len() as u64 }
            g.iter().for_each(|s| v.extend(s));
            v
        }
        // An owner or a primary group is a pointer to a SID.
        4 | 5 => { let mut v = (out as u64 + 8).to_le_bytes().to_vec(); v.extend(user()); v }
        8 => 1u32.to_le_bytes().to_vec(),
        12 => 1u32.to_le_bytes().to_vec(),
        // Elevation type default, not elevated, no app container.
        18 => 1u32.to_le_bytes().to_vec(),
        20 | 29 | 21 | 23 | 24 => 0u32.to_le_bytes().to_vec(),
        // Medium integrity.
        25 => with_sid(0x60, &sid(16, &[0x2000])),
        c => { warn_once!("token information class {c} is not supported"); return fail(87) }
    };
    if !need.is_null() { *need = v.len() as u32 }
    if (cap as usize) < v.len() || out.is_null() { return fail(122) }
    std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
    1
}

extern "C" {
    fn MD5Init(c: *mut c_void);
    fn MD5Update(c: *mut c_void, p: *const u8, n: u32);
    fn MD5Final(out: *mut u8, c: *mut c_void);
    fn SHA1_Init(c: *mut c_void);
    fn SHA1_Update(c: *mut c_void, p: *const u8, n: usize);
    fn SHA1_Final(out: *mut u8, c: *mut c_void);
    fn SHA256_Init(c: *mut c_void);
    fn SHA256_Update(c: *mut c_void, p: *const u8, n: usize);
    fn SHA256_Final(out: *mut u8, c: *mut c_void);
}
#[link(name = "md")]
extern "C" {}

struct Hash {
    alg: u32,
    /// Larger than any context of libmd.
    ctx: Box<[u64; 64]>,
    done: Option<Vec<u8>>,
}

const PROVIDER: usize = 0x4352_5950;
const HASH_MAGIC: u64 = 0x4841_5348_4841_5348;

#[repr(C)]
struct HashHandle { magic: u64, h: Mutex<Hash> }

unsafe fn hash<'a>(h: usize) -> Option<&'a HashHandle> {
    if h == 0 || h % 8 != 0 { return None }
    let p = h as *const HashHandle;
    ((*p).magic == HASH_MAGIC).then(|| &*p)
}

impl Hash {
    unsafe fn finish(&mut self) -> Vec<u8> {
        if self.done.is_none() {
            let mut b = vec![0u8; 32];
            let c = self.ctx.as_mut_ptr().cast();
            match self.alg {
                0x8003 => { MD5Final(b.as_mut_ptr(), c); b.truncate(16) }
                0x8004 => { SHA1_Final(b.as_mut_ptr(), c); b.truncate(20) }
                _ => SHA256_Final(b.as_mut_ptr(), c),
            }
            self.done = Some(b);
        }
        self.done.clone().unwrap()
    }
}

/// Saved credentials: what Windows keeps in the Credential Manager. The file
/// is readable by the user alone.
#[derive(Clone)]
struct Credential { target: String, kind: u32, user: String, persist: u32, blob: Vec<u8>, written: u64 }

static STORE: OnceLock<(PathBuf, Mutex<BTreeMap<(String, u32), Credential>>)> = OnceLock::new();

fn hex(b: &[u8]) -> String { b.iter().map(|b| format!("{b:02x}")).collect() }
fn unhex(s: &str) -> Option<Vec<u8>> { (0..s.len() / 2).map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()).collect() }

pub fn open(path: PathBuf) {
    let mut m = BTreeMap::new();
    for l in std::fs::read_to_string(&path).unwrap_or_default().lines() {
        let f: Vec<&str> = l.split(' ').collect();
        let [t, k, u, p, b, w] = f[..] else { continue };
        let text = |s: &str| unhex(s).and_then(|b| String::from_utf8(b).ok());
        if let (Some(target), Ok(kind), Some(user), Ok(persist), Some(blob), Ok(written)) = (text(t), k.parse(), text(u), p.parse(), unhex(b), w.parse()) {
            m.insert((target.to_lowercase(), kind), Credential { target, kind, user, persist, blob, written });
        }
    }
    let _ = STORE.set((path, Mutex::new(m)));
}

fn save(path: &PathBuf, m: &BTreeMap<(String, u32), Credential>) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    // Session credentials (persist 1) are not written out.
    for c in m.values().filter(|c| c.persist != 1) {
        writeln!(f, "{} {} {} {} {} {}", hex(c.target.as_bytes()), c.kind, hex(c.user.as_bytes()), c.persist, hex(&c.blob), c.written)?;
    }
    std::fs::rename(tmp, path)
}

pub unsafe fn ace(acl: *mut u8, mask: u32, s: *const u8) -> i32 {
    let (size, count) = (*(acl.add(2) as *const u16) as usize, *(acl.add(4) as *const u16));
    let mut at = 8;
    for _ in 0..count { at += *(acl.add(at + 2) as *const u16) as usize }
    let n = 8 + sid_len(s);
    if at + n > size { return fail(1344) }
    *(acl.add(at) as *mut [u16; 2]) = [0, n as u16];
    *(acl.add(at + 4) as *mut u32) = mask;
    std::ptr::copy_nonoverlapping(s, acl.add(at + 8), n - 8);
    *(acl.add(4) as *mut u16) = count + 1;
    1
}

/// Fields of an absolute SECURITY_DESCRIPTOR: owner 8, group 16, access list 32.
pub unsafe fn describe(sd: *mut u8, at: usize, p: usize, present: bool, flag: u16) -> i32 {
    if *sd != 1 { return fail(1305) }
    let c = sd.add(2) as *mut u16;
    *c = if present { *c | flag } else { *c & !flag };
    *(sd.add(at) as *mut usize) = p;
    1
}

unsafe fn lookup(s: *const u8, give: impl Fn(&str, bool) -> bool, kind: *mut u32) -> i32 {
    let Some((n, d, k)) = account(sid_at(s)) else { return fail(1332) };
    *kind = k;
    let a = give(n, false);
    let b = give(d, true);
    if a && b { 1 } else { fail(122) }
}

api! { exports "advapi32.dll";
    [full] fn OpenProcessToken(p: usize, _a: u32, out: *mut usize) -> i32 {
        if p != object::CURRENT_PROCESS { return fail(5) }
        *out = object::insert(Object::with(State::Ready, Body::Token, ""));
        1
    }
    [full] fn DuplicateToken(h: usize, _l: u32, out: *mut usize) -> i32 {
        match object::get(h) { Some(o) if matches!(o.body, Body::Token) => { *out = object::insert(o); 1 } _ => fail(6) }
    }
    [partial "the common classes"] fn GetTokenInformation(h: usize, class: u32, out: *mut u8, cap: u32, need: *mut u32) -> i32 { token_info(h, class, out, cap, need) }
    [full] fn LookupPrivilegeValueA(_s: usize, n: *const i8, out: *mut u64) -> i32 {
        *out = match narrow(n).as_str() { "SeShutdownPrivilege" => 19, "SeDebugPrivilege" => 20, "SeChangeNotifyPrivilege" => 23, _ => return fail(1313) };
        1
    }
    [full] fn AdjustTokenPrivileges(h: usize, _d: i32, _n: usize, _l: u32, _o: usize, _r: usize) -> i32 {
        if !token(h) { return fail(6) }
        // Success with "not all assigned" is how Windows says no.
        fail(1300);
        1
    }

    [full] fn IsValidSid(s: *const u8) -> i32 { (!s.is_null() && *s == 1 && *s.add(1) <= 15) as i32 }
    [full] fn GetLengthSid(s: *const u8) -> u32 { sid_len(s) as u32 }
    [full] fn EqualSid(a: *const u8, b: *const u8) -> i32 { crate::teb::set_last_error(0); (sid_at(a) == sid_at(b)) as i32 }
    [full] fn CopySid(n: u32, to: *mut u8, s: *const u8) -> i32 {
        if (n as usize) < sid_len(s) { return fail(122) }
        std::ptr::copy_nonoverlapping(s, to, sid_len(s));
        1
    }
    [full] fn GetSidSubAuthority(s: *const u8, i: u32) -> usize { s as usize + 8 + 4 * i as usize }
    [full] fn GetSidSubAuthorityCount(s: *const u8) -> usize { s as usize + 1 }
    [full] fn AllocateAndInitializeSid(auth: *const u8, n: u8, a: u32, b: u32, c: u32, d: u32, e: u32, f: u32, g: u32, h: u32, out: *mut usize) -> i32 {
        if n > 8 { return fail(87) }
        let mut v = sid(0, &[a, b, c, d, e, f, g, h][..n as usize]);
        std::ptr::copy_nonoverlapping(auth, v.as_mut_ptr().add(2), 6);
        let p = heap::alloc(v.len(), false);
        std::ptr::copy_nonoverlapping(v.as_ptr(), p as *mut u8, v.len());
        *out = p;
        1
    }
    [full] fn FreeSid(p: usize) -> usize { heap::free(p); 0 }
    [full] fn LookupAccountSidW(_s: usize, s: *const u8, n: *mut u16, nn: *mut u32, d: *mut u16, dn: *mut u32, kind: *mut u32) -> i32 {
        lookup(s, |t, dom| { let (o, c) = if dom { (d, dn) } else { (n, nn) }; let had = *c; *c = give_wide(t, o, had); *c < had }, kind)
    }
    [full] fn LookupAccountSidA(_s: usize, s: *const u8, n: *mut u8, nn: *mut u32, d: *mut u8, dn: *mut u32, kind: *mut u32) -> i32 {
        lookup(s, |t, dom| { let (o, c) = if dom { (d, dn) } else { (n, nn) }; let had = *c; *c = give_narrow(t, o, had); *c < had }, kind)
    }

    [full] fn InitializeAcl(p: *mut u8, n: u32, rev: u32) -> i32 {
        if n < 8 || n > 0xffff { return fail(87) }
        *(p as *mut [u16; 4]) = [rev as u16, n as u16, 0, 0];
        1
    }
    [full] fn AddAccessAllowedAce(acl: *mut u8, _rev: u32, mask: u32, s: *const u8) -> i32 { ace(acl, mask, s) }
    [full] fn InitializeSecurityDescriptor(p: *mut u8, rev: u32) -> i32 {
        if rev != 1 { return fail(1305) }
        std::ptr::write_bytes(p, 0, 40);
        *p = 1;
        1
    }
    [full] fn SetSecurityDescriptorDacl(p: *mut u8, present: i32, acl: usize, _d: i32) -> i32 { describe(p, 32, acl, present != 0, 4) }
    [full] fn SetSecurityDescriptorOwner(p: *mut u8, s: usize, _d: i32) -> i32 { describe(p, 8, s, false, 0) }
    [full] fn SetSecurityDescriptorGroup(p: *mut u8, s: usize, _d: i32) -> i32 { describe(p, 16, s, false, 0) }
    [partial "the text is not read; the result allows everything, and FreeBSD permissions decide"] fn ConvertStringSecurityDescriptorToSecurityDescriptorW(_t: usize, _r: u32, out: *mut usize, n: *mut u32) -> i32 {
        let p = heap::alloc(40, true);
        InitializeSecurityDescriptor(p as *mut u8, 1);
        describe(p as *mut u8, 32, 0, true, 4);
        *out = p;
        if !n.is_null() { *n = 40 }
        1
    }
    [full] fn MapGenericMask(m: *mut u32, g: *const [u32; 4]) {
        for (bit, v) in [0x8000_0000, 0x4000_0000, 0x2000_0000, 0x1000_0000u32].into_iter().zip(*g) { if *m & bit != 0 { *m = *m & !bit | v } }
    }

    [partial "hashes and random numbers only"] fn CryptAcquireContextW(out: *mut usize, _c: usize, _p: usize, _t: u32, flags: u32) -> i32 { *out = if flags & 0x10 != 0 { 0 } else { PROVIDER }; 1 }
    [partial "hashes and random numbers only"] fn CryptAcquireContextA(out: *mut usize, _c: usize, _p: usize, _t: u32, flags: u32) -> i32 { *out = if flags & 0x10 != 0 { 0 } else { PROVIDER }; 1 }
    [full] fn CryptReleaseContext(h: usize, _f: u32) -> i32 { if h == PROVIDER { 1 } else { fail(87) } }
    [full] fn CryptGenRandom(h: usize, n: u32, p: *mut u8) -> i32 {
        if h != PROVIDER { return fail(87) }
        libc::arc4random_buf(p.cast(), n as usize);
        1
    }
    [partial "MD5, SHA-1 and SHA-256 without a key"] fn CryptCreateHash(h: usize, alg: u32, key: usize, _f: u32, out: *mut usize) -> i32 {
        if h != PROVIDER { return fail(87) }
        let mut ctx = Box::new([0u64; 64]);
        let c = ctx.as_mut_ptr().cast();
        match alg {
            0x8003 if key == 0 => MD5Init(c),
            0x8004 if key == 0 => SHA1_Init(c),
            0x800c if key == 0 => SHA256_Init(c),
            _ => { warn_once!("CryptoAPI hash {alg:#x} is not supported"); return fail(0x8009_0008) }
        }
        *out = Box::into_raw(Box::new(HashHandle { magic: HASH_MAGIC, h: Mutex::new(Hash { alg, ctx, done: None }) })) as usize;
        1
    }
    [full] fn CryptHashData(h: usize, p: *const u8, n: u32, _f: u32) -> i32 {
        let Some(h) = hash(h) else { return fail(6) };
        let mut h = h.h.lock().unwrap();
        if h.done.is_some() { return fail(0x8009_000c) }
        let c = h.ctx.as_mut_ptr().cast();
        match h.alg { 0x8003 => MD5Update(c, p, n), 0x8004 => SHA1_Update(c, p, n as usize), _ => SHA256_Update(c, p, n as usize) }
        1
    }
    [full] fn CryptGetHashParam(h: usize, what: u32, out: *mut u8, n: *mut u32, _f: u32) -> i32 {
        let Some(h) = hash(h) else { return fail(6) };
        let mut h = h.h.lock().unwrap();
        let v = match what {
            1 => h.alg.to_le_bytes().to_vec(),
            2 => h.finish(),
            4 => match h.alg { 0x8003 => 16u32, 0x8004 => 20, _ => 32 }.to_le_bytes().to_vec(),
            _ => return fail(0x8009_000a),
        };
        let had = *n as usize;
        *n = v.len() as u32;
        if out.is_null() { return 1 }
        if had < v.len() { return fail(234) }
        std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
        1
    }
    [full] fn CryptDestroyHash(h: usize) -> i32 {
        if hash(h).is_none() { return fail(6) }
        (*(h as *mut HashHandle)).magic = 0;
        drop(Box::from_raw(h as *mut HashHandle));
        1
    }

    [full] fn CredReadW(t: *const u16, kind: u32, _f: u32, out: *mut usize) -> i32 {
        *out = 0;
        let Some((_, m)) = STORE.get() else { return fail(1168) };
        let Some(c) = m.lock().unwrap().get(&(wide(t).to_lowercase(), kind)).cloned() else { return fail(1168) };
        let (target, user) = (super::to_wide(&c.target), super::to_wide(&c.user));
        let p = heap::alloc(80 + target.len() * 2 + user.len() * 2 + c.blob.len(), true);
        if p == 0 { return fail(8) }
        let (tp, up) = (p + 80, p + 80 + target.len() * 2);
        let bp = up + user.len() * 2;
        std::ptr::copy_nonoverlapping(target.as_ptr(), tp as *mut u16, target.len());
        std::ptr::copy_nonoverlapping(user.as_ptr(), up as *mut u16, user.len());
        std::ptr::copy_nonoverlapping(c.blob.as_ptr(), bp as *mut u8, c.blob.len());
        *((p + 4) as *mut u32) = c.kind;
        *((p + 8) as *mut usize) = tp;
        *((p + 24) as *mut u64) = c.written;
        *((p + 32) as *mut u32) = c.blob.len() as u32;
        *((p + 40) as *mut usize) = bp;
        *((p + 48) as *mut u32) = c.persist;
        *((p + 72) as *mut usize) = up;
        *out = p;
        1
    }
    [partial "comments and attributes are not kept"] fn CredWriteW(p: *const u8, _f: u32) -> i32 {
        let Some((path, m)) = STORE.get() else { return fail(1312) };
        let p = p as usize;
        let n = *((p + 32) as *const u32) as usize;
        if n > 2560 { return fail(87) }
        let b = *((p + 40) as *const usize) as *const u8;
        let c = Credential {
            target: wide(*((p + 8) as *const usize) as *const u16), kind: *((p + 4) as *const u32), user: wide(*((p + 72) as *const usize) as *const u16),
            persist: *((p + 48) as *const u32), blob: if n == 0 { vec![] } else { std::slice::from_raw_parts(b, n).to_vec() }, written: super::system::filetime_now(),
        };
        let mut m = m.lock().unwrap();
        m.insert((c.target.to_lowercase(), c.kind), c);
        if save(path, &m).is_ok() { 1 } else { fail(5) }
    }
    [full] fn CredDeleteW(t: *const u16, kind: u32, _f: u32) -> i32 {
        let Some((path, m)) = STORE.get() else { return fail(1168) };
        let mut m = m.lock().unwrap();
        if m.remove(&(wide(t).to_lowercase(), kind)).is_none() { return fail(1168) }
        if save(path, &m).is_ok() { 1 } else { fail(5) }
    }
    [full] fn CredFree(p: usize) { heap::free(p) }

    [optional "there is no event log; Windows also lets this fail"] fn RegisterEventSourceW(_s: usize, _n: usize) -> usize { fail(1722) as usize }
    [optional "there is no event log"] fn DeregisterEventSource(_h: usize) -> i32 { fail(6) }
    [optional "there is no event log"] fn ReportEventW(_h: usize, _t: u16, _c: u16, _id: u32, _s: usize, _n: u16, _d: u32, _st: usize, _p: usize) -> i32 { fail(6) }
}
