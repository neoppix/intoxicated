//! crypt32: the system's root certificates as a Windows certificate store.

use super::{fail, narrow, wide};
use crate::api;
use std::sync::OnceLock;

/// CERT_CONTEXT, followed by what it points to. Lives as long as the process.
#[repr(C)]
struct Context { encoding: u32, data: *const u8, len: u32, info: *const [usize; 26], store: usize }

struct Certificate { context: Context, _der: Vec<u8>, _info: Box<[usize; 26]> }
// SAFETY: never changed after it was built.
unsafe impl Send for Certificate {}
unsafe impl Sync for Certificate {}

const ROOT: usize = 0x524f_4f54;
const EMPTY: usize = 0x454d_5054;

fn base64(s: &str) -> Vec<u8> {
    let (mut out, mut acc, mut n) = (Vec::new(), 0u32, 0);
    for c in s.bytes() {
        let v = match c { b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' => 62, b'/' => 63, _ => continue };
        acc = acc << 6 | v as u32;
        n += 6;
        if n >= 8 { n -= 8; out.push((acc >> n) as u8) }
    }
    out
}

/// One DER element at `at`: tag, start and end of its content.
fn element(d: &[u8], at: usize) -> Option<(u8, usize, usize)> {
    let (t, l) = (*d.get(at)?, *d.get(at + 1)? as usize);
    let (s, n) = if l < 128 { (at + 2, l) } else { (at + 2 + l - 128, d.get(at + 2..at + 2 + l - 128)?.iter().fold(0, |a, b| a << 8 | *b as usize)) };
    (s.checked_add(n)? <= d.len()).then_some((t, s, s + n))
}

fn time(tag: u8, s: &[u8]) -> Option<u64> {
    let t = std::str::from_utf8(s).ok()?;
    let (y, r) = if tag == 0x17 { let y: i64 = t.get(..2)?.parse().ok()?; (if y < 50 { 2000 + y } else { 1900 + y }, &t[2..]) } else { (t.get(..4)?.parse().ok()?, &t[4..]) };
    let f = |i: usize| r.get(i..i + 2)?.parse::<i64>().ok();
    let (mo, d, h, mi, sec) = (f(0)?, f(2)?, f(4)?, f(6)?, f(8)?);
    // Days from the civil calendar.
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m2 + 2) / 5 + d - 1 - 719_468;
    Some(super::system::filetime(days * 86400 + h * 3600 + mi * 60 + sec, 0))
}

fn certificate(der: Vec<u8>) -> Option<Certificate> {
    let (_, tbs, _) = element(&der, 0)?;
    let (_, mut at, _) = element(&der, tbs)?;
    let mut info = Box::new([0usize; 26]);
    let blob = |a: usize, b: usize| (b - a, der.as_ptr() as usize + a);
    // Version (optional), serial number, algorithm, issuer, validity, subject.
    let (t, s, e) = element(&der, at)?;
    if t == 0xa0 { info[0] = *der.get(e - 1)? as usize; at = e; let _ = s; }
    let (_, s, e) = element(&der, at)?;
    (info[1], info[2]) = blob(s, e);
    let (_, _, e) = element(&der, e)?;
    let issuer = e;
    let (_, _, e) = element(&der, issuer)?;
    (info[6], info[7]) = blob(issuer, e);
    let (_, v, e) = element(&der, e)?;
    let (t1, a1, b1) = element(&der, v)?;
    let (t2, a2, b2) = element(&der, b1)?;
    (info[8], info[9]) = (time(t1, &der[a1..b1])? as usize, time(t2, &der[a2..b2])? as usize);
    let (_, _, e2) = element(&der, e)?;
    (info[10], info[11]) = blob(e, e2);
    let context = Context { encoding: 1, data: der.as_ptr(), len: der.len() as u32, info: &*info, store: ROOT };
    Some(Certificate { context, _der: der, _info: info })
}

fn roots() -> &'static [Certificate] {
    static R: OnceLock<Vec<Certificate>> = OnceLock::new();
    R.get_or_init(|| {
        let t = ["/usr/local/share/certs/ca-root-nss.crt", "/etc/ssl/cert.pem", "/usr/local/etc/ssl/cert.pem"].iter().find_map(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
        let mut v: Vec<Vec<u8>> = t.split("-----BEGIN CERTIFICATE-----").skip(1).filter_map(|p| p.split("-----END").next()).map(base64).collect();
        if v.is_empty() {
            // The base system keeps one file per certificate.
            v = std::fs::read_dir("/usr/share/certs/trusted").into_iter().flatten().flatten().filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .filter_map(|t| Some(base64(t.split("-----BEGIN CERTIFICATE-----").nth(1)?.split("-----END").next()?))).collect();
        }
        v.into_iter().filter_map(certificate).collect()
    })
}

fn store(name: &str) -> usize { if name.eq_ignore_ascii_case("root") { ROOT } else { EMPTY } }

api! { exports "crypt32.dll";
    [partial "ROOT has the system's certificates, other stores are empty"] fn CertOpenSystemStoreA(_p: usize, n: *const i8) -> usize { store(&narrow(n)) }
    [partial "ROOT has the system's certificates, other stores are empty"] fn CertOpenSystemStoreW(_p: usize, n: *const u16) -> usize { store(&wide(n)) }
    [partial "system stores by name"] fn CertOpenStore(kind: usize, _e: u32, _p: usize, _f: u32, name: usize) -> usize { match kind { 10 | 13 => store(&wide(name as *const u16)), 9 | 12 => store(&narrow(name as *const i8)), 2 => EMPTY, _ => { crate::warn_once!("certificate store of kind {kind:#x} is not supported"); fail(2) as usize } } }
    [full] fn CertCloseStore(_s: usize, _f: u32) -> i32 { 1 }
    [full] fn CertEnumCertificatesInStore(s: usize, prev: *const u8) -> usize {
        let r = roots();
        let i = if prev.is_null() { 0 } else { r.iter().position(|c| std::ptr::eq(std::ptr::addr_of!(c.context).cast(), prev)).map_or(r.len(), |i| i + 1) };
        match r.get(i) { Some(c) if s == ROOT => &c.context as *const _ as usize, _ => fail(0x8009_2004) as usize }
    }
    [full] fn CertDuplicateCertificateContext(c: usize) -> usize { c }
    [full] fn CertFreeCertificateContext(_c: usize) -> i32 { 1 }
    [full] fn CertVerifyTimeValidity(t: *const u64, info: *const [usize; 26]) -> i32 {
        let now = t.as_ref().copied().unwrap_or_else(super::system::filetime_now);
        if now < (*info)[8] as u64 { -1 } else if now > (*info)[9] as u64 { 1 } else { 0 }
    }
    [partial "roots here are good for every use"] fn CertGetEnhancedKeyUsage(_c: usize, _f: u32, u: *mut [usize; 2], n: *mut u32) -> i32 { if !u.is_null() && *n >= 16 { *u = [0, 0] } *n = 16; crate::teb::set_last_error(0x8009_2004); 1 }
    [partial "not restricted"] fn CertGetIntendedKeyUsage(_e: u32, _i: usize, _u: usize, _n: u32) -> i32 { crate::teb::set_last_error(0); 0 }
    [optional "contexts carry no extra properties"] fn CertGetCertificateContextProperty(_c: usize, _p: u32, _d: usize, _n: usize) -> i32 { fail(0x8009_2004) }
    // Whoever asks here wants to know whether to trust a server. Nothing
    // checks signatures yet, so the answer is always no, never yes.
    [optional "chains are not verified: every certificate is refused"] fn CertCreateCertificateChainEngine(_c: usize, out: *mut usize) -> i32 { *out = 0; crate::warn_once!("a certificate chain was refused: chains cannot be verified yet"); fail(0x8009_2004) }
    [full] fn CertFreeCertificateChainEngine(_e: usize) {}
    [optional "chains are not verified: every certificate is refused"] fn CertGetCertificateChain(_e: usize, _c: usize, _t: usize, _s: usize, _p: usize, _f: u32, _r: usize, out: *mut usize) -> i32 { *out = 0; crate::warn_once!("a certificate chain was refused: chains cannot be verified yet"); fail(0x8009_2004) }
    [full] fn CertFreeCertificateChain(_c: usize) {}
    [optional "chains are not verified: every certificate is refused"] fn CertVerifyCertificateChainPolicy(_p: usize, _c: usize, _i: usize, _s: usize) -> i32 { fail(0x8009_2004) }
    [optional "only the system's stores exist"] fn CertAddEncodedCertificateToStore(_s: usize, _e: u32, _d: usize, _n: u32, _a: u32, out: *mut usize) -> i32 { if !out.is_null() { *out = 0 } fail(5) }
    [optional "contexts carry no extra properties"] fn CertSetCertificateContextProperty(_c: usize, _p: u32, _f: u32, _d: usize) -> i32 { fail(5) }
    [full] fn CryptUnprotectData(_in: usize, _d: usize, _e: usize, _r: usize, _p: usize, _f: u32, _out: usize) -> i32 { fail(13) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn system_roots_parse() {
        let r = super::roots();
        assert!(r.len() > 50, "{}", r.len());
        let now = super::super::system::filetime_now();
        assert!(r.iter().filter(|c| (c._info[8] as u64) < now && c._info[9] as u64 > now).count() > 50);
    }
}
