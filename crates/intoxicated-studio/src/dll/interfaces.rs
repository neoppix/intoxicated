//! iphlpapi: network interfaces, from getifaddrs and the routing table.

use super::{fail, give_wide, narrow, to_wide, wide};
use crate::api;
use std::collections::BTreeMap;
use std::ffi::CStr;

#[derive(Default)]
struct Interface { name: String, flags: u32, mtu: u32, mac: Vec<u8>, loopback: bool, speed: u64, addresses: Vec<(Vec<u8>, u8)> }

/// A socket address as Windows lays it out: a 16-bit family, no length.
unsafe fn address(p: *const libc::sockaddr) -> Option<Vec<u8>> {
    let (n, f) = match (*p).sa_family as i32 { libc::AF_INET => (16, 2u16), libc::AF_INET6 => (28, 23), _ => return None };
    let mut v = std::slice::from_raw_parts(p as *const u8, n).to_vec();
    v[..2].copy_from_slice(&f.to_le_bytes());
    // The kernel keeps the scope of link-local addresses inside them.
    if n == 28 && v[8] == 0xfe && v[9] & 0xc0 == 0x80 { (v[10], v[11]) = (0, 0) }
    Some(v)
}

fn interfaces() -> BTreeMap<u32, Interface> {
    let mut m: BTreeMap<u32, Interface> = BTreeMap::new();
    // SAFETY: the list is walked as documented and freed once.
    unsafe {
        let mut l = std::ptr::null_mut();
        if libc::getifaddrs(&mut l) != 0 { return m }
        let mut p = l;
        while let Some(a) = p.as_ref() {
            p = a.ifa_next;
            let i = libc::if_nametoindex(a.ifa_name);
            if i == 0 || a.ifa_addr.is_null() { continue }
            let e = m.entry(i).or_default();
            e.name = CStr::from_ptr(a.ifa_name).to_string_lossy().into_owned();
            e.flags = a.ifa_flags;
            e.loopback = a.ifa_flags & libc::IFF_LOOPBACK as u32 != 0;
            if (*a.ifa_addr).sa_family as i32 == libc::AF_LINK {
                let d = &*(a.ifa_addr as *const libc::sockaddr_dl);
                let at = std::ptr::addr_of!(d.sdl_data) as *const u8;
                e.mac = std::slice::from_raw_parts(at.add(d.sdl_nlen as usize), d.sdl_alen.min(8) as usize).to_vec();
                if let Some(d) = (a.ifa_data as *const libc::if_data).as_ref() { (e.mtu, e.speed) = (d.ifi_mtu as u32, d.ifi_baudrate) }
            } else if let Some(v) = address(a.ifa_addr) {
                let n = v.len();
                let mask = if a.ifa_netmask.is_null() { vec![] } else { std::slice::from_raw_parts(a.ifa_netmask as *const u8, n).to_vec() };
                let bits = mask.get(if n == 16 { 4..8 } else { 8..24 }).map_or(0, |b| b.iter().map(|b| b.count_ones()).sum::<u32>());
                e.addresses.push((v, bits as u8));
            }
        }
        libc::freeifaddrs(l);
    }
    m
}

fn name_servers() -> Vec<Vec<u8>> {
    std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default().lines()
        .filter_map(|l| l.strip_prefix("nameserver")?.trim().split('%').next()?.parse::<std::net::IpAddr>().ok())
        .map(|a| match a {
            std::net::IpAddr::V4(a) => { let mut v = vec![2, 0, 0, 0]; v.extend(a.octets()); v.resize(16, 0); v }
            std::net::IpAddr::V6(a) => { let mut v = vec![23, 0, 0, 0, 0, 0, 0, 0]; v.extend(a.octets()); v.resize(28, 0); v }
        }).collect()
}

fn luid(i: u32, loopback: bool) -> u64 { (if loopback { 24u64 } else { 6 }) << 48 | (i as u64) << 24 }

/// The interface a packet to `to` would leave through.
fn best(to: std::net::IpAddr) -> Option<u32> {
    let any: std::net::IpAddr = if to.is_ipv4() { std::net::Ipv4Addr::UNSPECIFIED.into() } else { std::net::Ipv6Addr::UNSPECIFIED.into() };
    let s = std::net::UdpSocket::bind((any, 0)).ok()?;
    // Connecting a datagram socket only looks up the route.
    s.connect((to, 9)).ok()?;
    let me = match s.local_addr().ok()?.ip() { std::net::IpAddr::V4(a) => a.octets().to_vec(), std::net::IpAddr::V6(a) => a.octets().to_vec() };
    interfaces().into_iter().find(|(_, i)| i.addresses.iter().any(|(a, _)| a.get(if me.len() == 4 { 4..8 } else { 8..24 }) == Some(&me[..]))).map(|x| x.0)
}

/// Builds structures that point into one another inside a caller's buffer.
struct Build { v: Vec<u8>, base: usize }
impl Build {
    fn add(&mut self, b: &[u8]) -> usize { self.v.resize(self.v.len().next_multiple_of(8), 0); let at = self.v.len(); self.v.extend(b); at }
    fn text(&mut self, s: &str) -> usize { let b: Vec<u8> = to_wide(s).iter().flat_map(|c| c.to_le_bytes()).collect(); self.add(&b) }
    fn point(&mut self, at: usize, to: usize) { let p = self.base + to; self.v[at..at + 8].copy_from_slice(&p.to_le_bytes()) }
    fn u32(&mut self, at: usize, x: u32) { self.v[at..at + 4].copy_from_slice(&x.to_le_bytes()) }
    fn u64(&mut self, at: usize, x: u64) { self.v[at..at + 8].copy_from_slice(&x.to_le_bytes()) }
}

fn adapters(family: u32, flags: u32, base: usize) -> Vec<u8> {
    let mut b = Build { v: vec![], base };
    let mut prev = None;
    for (i, f) in interfaces() {
        let a: Vec<_> = f.addresses.iter().filter(|(a, _)| family == 0 || a[0] as u32 == family).collect();
        if a.is_empty() { continue }
        let at = b.add(&[0; 448]);
        if let Some(p) = prev { b.point(p + 8, at) }
        prev = Some(at);
        let up = f.flags & (libc::IFF_UP | libc::IFF_RUNNING) as u32 == (libc::IFF_UP | libc::IFF_RUNNING) as u32;
        for (o, x) in [(0, 448), (4, i), (88, f.mac.len() as u32), (92, 0x180), (96, f.mtu), (100, if f.loopback { 24 } else { 6 }), (104, if up { 1 } else { 2 }), (108, i), (216, 25), (220, 25), (248, 1), (268, 1)] { b.u32(at + o, x) }
        b.v[at + 80..at + 80 + f.mac.len()].copy_from_slice(&f.mac);
        for (o, x) in [(184, f.speed), (192, f.speed), (224, luid(i, f.loopback))] { b.u64(at + o, x) }
        let mut id = f.name.clone().into_bytes();
        id.push(0);
        let id = b.add(&id);
        b.point(at + 16, id);
        for (o, s) in [(56, ""), (64, &f.name), (72, &f.name)] { let t = b.text(s); b.point(at + o, t) }
        let mut link = at + 24;
        if flags & 1 == 0 {
            for (a, bits) in a {
                let u = b.add(&[0; 64]);
                b.point(link, u);
                link = u + 8;
                let s = b.add(a);
                b.point(u + 16, s);
                for (o, x) in [(0, 64), (24, a.len() as u32), (32, 1), (36, 1), (40, 4), (44, u32::MAX), (48, u32::MAX), (52, u32::MAX)] { b.u32(u + o, x) }
                b.v[u + 56] = *bits;
            }
        }
        let mut link = at + 48;
        if flags & 8 == 0 && !f.loopback {
            for s in name_servers() {
                let d = b.add(&[0; 32]);
                b.point(link, d);
                link = d + 8;
                let a = b.add(&s);
                b.point(d + 16, a);
                b.u32(d, 32);
                b.u32(d + 24, s.len() as u32);
            }
        }
    }
    b.v
}

fn quiet(out: *mut usize) -> u32 { if !out.is_null() { unsafe { *out = 0x4e6f_7400 } } 0 }

api! { exports "iphlpapi.dll";
    [partial "no gateways or prefixes"] fn GetAdaptersAddresses(family: u32, flags: u32, _r: usize, out: *mut u8, n: *mut u32) -> u32 {
        let v = adapters(family, flags, out as usize);
        if v.is_empty() { return 232 }
        let have = *n;
        *n = v.len() as u32;
        if out.is_null() || (have as usize) < v.len() { return 111 }
        std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
        0
    }
    [full] fn GetBestInterface(a: u32, out: *mut u32) -> u32 { match best(std::net::Ipv4Addr::from(a.to_ne_bytes()).into()) { Some(i) => { *out = i; 0 } None => 1231 } }
    [full] fn GetBestInterfaceEx(a: *const u8, out: *mut u32) -> u32 {
        let ip = match *(a as *const u16) { 2 => std::net::IpAddr::from(*(a.add(4) as *const [u8; 4])), 23 => std::net::IpAddr::from(*(a.add(8) as *const [u8; 16])), _ => return 87 };
        match best(ip) { Some(i) => { *out = i; 0 } None => 1231 }
    }
    [full] fn GetNetworkParams(out: *mut u8, n: *mut u32) -> u32 {
        // FIXED_INFO: host 0, domain 132, servers 272 (next, address 16, mask
        // 16, context), node type 320. More servers follow behind it.
        let s: Vec<String> = name_servers().iter().filter(|s| s[0] == 2).map(|s| format!("{}.{}.{}.{}", s[4], s[5], s[6], s[7])).collect();
        let need = 592 + 48 * s.len().saturating_sub(1);
        let have = *n as usize;
        *n = need as u32;
        if out.is_null() || have < need { return 111 }
        std::ptr::write_bytes(out, 0, need);
        super::give_narrow(&super::system::env("COMPUTERNAME").unwrap_or_default(), out, 132);
        let mut at = out.add(272);
        for (i, s) in s.iter().enumerate() {
            if i > 0 { let next = out.add(592 + 48 * (i - 1)); *(at as *mut usize) = next as usize; at = next }
            super::give_narrow(s, at.add(8), 16);
        }
        *(out.add(320) as *mut u32) = 1;
        0
    }
    [full] fn ConvertInterfaceIndexToLuid(i: u32, out: *mut u64) -> u32 { match interfaces().get(&i) { Some(f) => { *out = luid(i, f.loopback); 0 } None => 2 } }
    [full] fn ConvertInterfaceLuidToIndex(l: *const u64, out: *mut u32) -> u32 { *out = (*l >> 24) as u32 & 0xff_ffff; 0 }
    [full] fn ConvertInterfaceLuidToNameW(l: *const u64, out: *mut u16, n: usize) -> u32 { match interfaces().get(&((*l >> 24) as u32 & 0xff_ffff)) { Some(f) => if give_wide(&f.name, out, n as u32) < n as u32 { 0 } else { 111 }, None => 2 } }
    [full] fn ConvertInterfaceNameToLuidW(s: *const u16, out: *mut u64) -> u32 { let s = wide(s); match interfaces().iter().find(|(_, f)| f.name == s) { Some((i, f)) => { *out = luid(*i, f.loopback); 0 } None => 123 } }
    [full] fn ConvertInterfaceLuidToGuid(l: *const u64, out: *mut [u64; 2]) -> u32 { *out = [0x4000_5342_4545_5246, *l]; 0 }
    [full] fn if_nametoindex(s: *const i8) -> u32 { let s = narrow(s); interfaces().iter().find(|(_, f)| f.name == s).map_or(0, |x| *x.0) }
    [optional "network changes are not announced"] fn NotifyIpInterfaceChange(_f: u32, _c: usize, _a: usize, _i: i32, h: *mut usize) -> u32 { quiet(h) }
    [optional "network changes are not announced"] fn NotifyUnicastIpAddressChange(_f: u32, _c: usize, _a: usize, _i: i32, h: *mut usize) -> u32 { quiet(h) }
    [optional "network changes are not announced"] fn NotifyRouteChange2(_f: u32, _c: usize, _a: usize, _i: i32, h: *mut usize) -> u32 { quiet(h) }
    [optional "network changes are not announced"] fn CancelMibChangeNotify2(_h: usize) -> u32 { 0 }
    [optional "echo requests need a privileged socket"] fn IcmpCreateFile() -> usize { fail(5); usize::MAX }
    [full] fn IcmpCloseHandle(_h: usize) -> i32 { fail(6) }
}
