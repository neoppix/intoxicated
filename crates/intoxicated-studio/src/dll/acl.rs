//! File ownership and permissions, told as Windows access lists.

use super::security::{ace, describe, sid, sid_at, user};
use super::{file, heap, wide};
use crate::api;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// SID types of the trustee structure we can answer for.
const TRUSTEE_IS_SID: u32 = 0;

/// FILE_GENERIC_* for the three permission bits.
fn rights(bits: u32) -> u32 {
    let mut m = 0;
    if bits & 4 != 0 { m |= 0x12_0089 }
    if bits & 2 != 0 { m |= 0x12_0116 | 0x1_0000 }
    if bits & 1 != 0 { m |= 0x12_00a0 }
    m
}

unsafe fn named(name: &str, kind: u32, what: u32, owner: *mut usize, group: *mut usize, dacl: *mut usize, sd: *mut usize) -> u32 {
    if kind != 1 { crate::warn_once!("security of object type {kind} is not known"); return 87 }
    let Some(m) = file::to_native(name).and_then(|p| std::fs::metadata(p).ok()) else { return 2 };
    // S-1-22 is what Samba uses for the ids of a Unix system.
    let who = if m.uid() == libc::getuid() { user() } else { sid(22, &[1, m.uid()]) };
    let grp = sid(22, &[2, m.gid()]);
    let world = sid(1, &[0]);
    // One block, as Windows returns it: descriptor, SIDs, list.
    let p = heap::alloc(40 + who.len() + grp.len() + 8 + 3 * 8 + who.len() + grp.len() + world.len() + 16, true);
    let (po, pg) = (p + 40, p + 40 + who.len());
    let pa = (pg + grp.len() + 7) & !7;
    std::ptr::copy_nonoverlapping(who.as_ptr(), po as *mut u8, who.len());
    std::ptr::copy_nonoverlapping(grp.as_ptr(), pg as *mut u8, grp.len());
    let size = 8 + 3 * 8 + who.len() + grp.len() + world.len();
    *(pa as *mut [u16; 4]) = [2, size as u16, 0, 0];
    let mode = m.permissions().mode();
    // The owner can always change the permissions themselves.
    ace(pa as *mut u8, rights(mode >> 6) | 0x4_0000, who.as_ptr());
    ace(pa as *mut u8, rights(mode >> 3), grp.as_ptr());
    ace(pa as *mut u8, rights(mode), world.as_ptr());
    *(p as *mut u8) = 1;
    describe(p as *mut u8, 8, po, false, 0);
    describe(p as *mut u8, 16, pg, false, 0);
    describe(p as *mut u8, 32, pa, true, 4);
    let give = |out: *mut usize, bit: u32, v: usize| if !out.is_null() { *out = if what & bit != 0 { v } else { 0 } };
    give(owner, 1, po);
    give(group, 2, pg);
    give(dacl, 4, pa);
    if sd.is_null() { return 87 }
    *sd = p;
    0
}

api! { exports "advapi32.dll";
    [full] fn BuildTrusteeWithSidW(t: *mut [usize; 4], s: usize) { *t = [0, (TRUSTEE_IS_SID as usize) << 32, 0, s] }
    [full] fn BuildExplicitAccessWithNameW(e: *mut [u32; 12], name: usize, mask: u32, mode: u32, inherit: u32) {
        *e = [mask, mode, inherit, 0, 0, 0, 0, 1, 0, 0, name as u32, (name >> 32) as u32];
    }
    [partial "the entries are not kept: what it is used for here is private to the user anyway"] fn BuildSecurityDescriptorW(_o: usize, _g: usize, _n: u32, _e: usize, _an: u32, _a: usize, _old: usize, size: *mut u32, out: *mut usize) -> u32 {
        // Self-relative, with a present but unrestricted access list.
        let p = heap::alloc(20, true);
        *(p as *mut [u8; 4]) = [1, 0, 4, 0x80];
        if !size.is_null() { *size = 20 }
        *out = p;
        0
    }
    [partial "files and directories"] fn GetNamedSecurityInfoW(n: *const u16, kind: u32, what: u32, o: *mut usize, g: *mut usize, d: *mut usize, s: *mut usize, sd: *mut usize) -> u32 { if !s.is_null() { *s = 0 } named(&wide(n), kind, what, o, g, d, sd) }
    [partial "files and directories"] fn GetNamedSecurityInfoA(n: *const i8, kind: u32, what: u32, o: *mut usize, g: *mut usize, d: *mut usize, s: *mut usize, sd: *mut usize) -> u32 { if !s.is_null() { *s = 0 } named(&super::narrow(n), kind, what, o, g, d, sd) }
    [partial "allowing entries of a SID and of everyone"] fn GetEffectiveRightsFromAclW(acl: *const u8, t: *const [usize; 4], out: *mut u32) -> u32 {
        if (*t)[2] as u32 != TRUSTEE_IS_SID && (*t)[1] >> 32 != 0 { return 87 }
        if acl.is_null() { *out = 0x1f_01ff; return 0 }
        let (s, all) = (sid_at((*t)[3] as *const u8), sid(1, &[0]));
        let mut at = 8;
        *out = 0;
        for _ in 0..*(acl.add(4) as *const u16) {
            let e = acl.add(at);
            let x = sid_at(e.add(8));
            if *e == 0 && (x == s || x == all) { *out |= *(e.add(4) as *const u32) }
            at += *(e.add(2) as *const u16) as usize;
        }
        0
    }
}
