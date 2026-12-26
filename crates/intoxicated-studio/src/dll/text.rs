//! Character sets, comparison and locale data. The ANSI code page is UTF-8.

use super::{fail, give_wide, wide};
use crate::{api, teb};
use std::cmp::Ordering;

unsafe fn units<'a>(p: *const u16, n: i32) -> &'a [u16] {
    let n = if n < 0 { (0..).take_while(|i| *p.add(*i) != 0).count() } else { n as usize };
    std::slice::from_raw_parts(p, n)
}

unsafe fn put<T: Copy>(v: &[T], out: *mut T, cap: i32) -> i32 {
    if cap == 0 {
        return v.len() as i32;
    }
    if v.len() > cap as usize {
        return fail(122);
    }
    std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
    v.len() as i32
}

const CP1252: [u16; 32] = [
    0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039, 0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018,
    0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178,
];

fn single_byte(cp: u32) -> Option<fn(u8) -> u16> {
    match cp {
        1252 => Some(|b| if (0x80..0xa0).contains(&b) { CP1252[b as usize - 0x80] } else { b as u16 }),
        28591 => Some(|b| b as u16),
        20127 => Some(|b| if b < 128 { b as u16 } else { b'?' as u16 }),
        _ => None,
    }
}

fn is_utf8(cp: u32) -> bool {
    matches!(cp, 0 | 1 | 2 | 3 | 65001)
}

fn upper(c: u16) -> u16 {
    char::from_u32(c as u32).map_or(c, |x| {
        let mut u = x.to_uppercase();
        match (u.next(), u.next()) { (Some(y), None) if (y as u32) < 0x10000 => y as u16, _ => c }
    })
}

fn lower(c: u16) -> u16 {
    char::from_u32(c as u32).map_or(c, |x| {
        let mut u = x.to_lowercase();
        match (u.next(), u.next()) { (Some(y), None) if (y as u32) < 0x10000 => y as u16, _ => c }
    })
}

/// Sort weight: punctuation, digits, letters, with case as a tie-break.
fn weight(c: u16) -> (u8, u16) {
    let l = lower(c);
    let ch = char::from_u32(l as u32).unwrap_or('\u{fffd}');
    (if ch.is_alphabetic() { 2 } else if ch.is_numeric() { 1 } else { 0 }, l)
}

fn compare(a: &[u16], b: &[u16], flags: u32) -> i32 {
    let ignore = flags & (1 | 0x10 | 0x1000_0000 | 0x0800_0000) != 0;
    let k = |s: &[u16]| s.iter().map(|c| weight(*c)).collect::<Vec<_>>();
    let mut o = k(a).cmp(&k(b));
    if o == Ordering::Equal && !ignore {
        // Lower case sorts before upper case.
        let c = |s: &[u16]| s.iter().map(|c| *c != lower(*c)).collect::<Vec<_>>();
        o = c(a).cmp(&c(b));
    }
    o as i32 + 2
}

unsafe fn map_string(flags: u32, s: *const u16, n: i32, out: *mut u16, cap: i32) -> i32 {
    // Counting the terminator when the length is implied.
    let src = if n < 0 { let u = units(s, -1); std::slice::from_raw_parts(s, u.len() + 1) } else { units(s, n) };
    if flags & 0x400 != 0 {
        // A sort key: bytes that memcmp in the same order as `compare`.
        let mut k: Vec<u8> = Vec::new();
        for c in src.iter().filter(|c| **c != 0) { let (a, b) = weight(*c); k.push(a + 2); k.extend(b.to_be_bytes()) }
        k.push(1);
        if flags & 1 == 0 { k.extend(src.iter().filter(|c| **c != 0).map(|c| 2 + (*c != lower(*c)) as u8)) }
        k.extend([1, 1, 1, 0]);
        return put(&k, out as *mut u8, cap);
    }
    let v: Vec<u16> = if flags & 0x100 != 0 { src.iter().map(|c| lower(*c)).collect() } else if flags & 0x200 != 0 { src.iter().map(|c| upper(*c)).collect() } else { src.to_vec() };
    put(&v, out, cap)
}

unsafe fn string_type(kind: u32, s: *const u16, n: i32, out: *mut u16) -> i32 {
    let src = if n < 0 { let u = units(s, -1); std::slice::from_raw_parts(s, u.len() + 1) } else { units(s, n) };
    for (i, c) in src.iter().enumerate() {
        let ch = char::from_u32(*c as u32).unwrap_or('\u{fffd}');
        *out.add(i) = match kind {
            1 => {
                let mut t = 0x200;
                if ch.is_uppercase() { t |= 1 }
                if ch.is_lowercase() { t |= 2 }
                if ch.is_ascii_digit() { t |= 4 }
                if ch.is_whitespace() { t |= 8 }
                if ch.is_ascii_punctuation() || (*c > 127 && !ch.is_alphanumeric() && !ch.is_control() && !ch.is_whitespace()) { t |= 0x10 }
                if ch.is_control() { t |= 0x20 }
                if ch == ' ' || ch == '\t' || ch == '\u{a0}' { t |= 0x40 }
                if ch.is_ascii_hexdigit() { t |= 0x80 }
                if ch.is_alphabetic() { t |= 0x100 }
                t
            }
            2 => if ch.is_alphabetic() { 1 } else if ch.is_ascii_digit() { 3 } else if ch.is_whitespace() { 10 } else { 11 },
            3 => (if ch.is_alphabetic() { 0x8000 } else { 0 }) | if ch.is_ascii_punctuation() { 8 } else { 0 },
            _ => return fail(1004),
        };
    }
    1
}

const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// Locale facts for English (United States), the one locale we present.
fn locale(kind: u32) -> Option<String> {
    let s = |s: &str| Some(s.to_string());
    match kind & 0xffff {
        0x01 => s("0409"),
        0x02 => s("English (United States)"),
        0x03 => s("ENU"),
        0x04 => s("English"),
        0x05 | 0x0a => s("1"),
        0x06 | 0x08 => s("United States"),
        0x07 => s("USA"),
        0x0b => s("437"),
        0x0c => s(","),
        0x0d => s("1"),
        0x0e | 0x16 => s("."),
        0x0f | 0x17 => s(","),
        0x10 | 0x18 => s("3;0"),
        0x11 | 0x19 | 0x1a => s("2"),
        0x12 => s("1"),
        0x13 => s("0123456789"),
        0x14 => s("$"),
        0x15 => s("USD"),
        0x1b => s("0"),
        0x1c => s("0"),
        0x1d => s("/"),
        0x1e => s(":"),
        0x1f => s("M/d/yyyy"),
        0x20 => s("dddd, MMMM d, yyyy"),
        0x21 => s("0"),
        0x23 => s("0"),
        0x28 => s("AM"),
        0x29 => s("PM"),
        k @ 0x2a..=0x30 => s(DAYS[k as usize - 0x2a]),
        k @ 0x31..=0x37 => s(&DAYS[k as usize - 0x31][..3]),
        k @ 0x38..=0x43 => s(MONTHS[k as usize - 0x38]),
        k @ 0x44..=0x4f => s(&MONTHS[k as usize - 0x44][..3]),
        0x50 => s(""),
        0x51 => s("-"),
        0x59 => s("en"),
        0x5a => s("US"),
        0x5c => s("en-US"),
        0x6d => s("en-US"),
        0x79 => s("h:mm tt"),
        0x1001 => s("English"),
        0x1002 => s("United States"),
        0x1003 => s("h:mm:ss tt"),
        0x1004 => s("1252"),
        0x1005 => s("0"),
        0x1006 => s("MMMM yyyy"),
        0x1009 => s("1"),
        0x100c => s("6"),
        0x100d => s("0"),
        0x100e => s("0"),
        0x1010 => s("0"),
        _ => None,
    }
}

unsafe fn locale_info(kind: u32, out: *mut u16, cap: i32) -> i32 {
    let Some(v) = locale(kind) else {
        crate::warn_once!("locale information {:#x} is not known", kind & 0xffff);
        return fail(87);
    };
    if kind & 0x2000_0000 != 0 {
        // As a number, two units.
        let n: u32 = if kind & 0xffff == 1 { 0x409 } else { v.parse().unwrap_or(0) };
        return put(&[n as u16, (n >> 16) as u16], out, cap);
    }
    let v: Vec<u16> = v.encode_utf16().chain([0]).collect();
    put(&v, out, cap)
}

fn picture(fmt: &str, t: &[u16; 8]) -> String {
    let mut out = String::new();
    let c: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '\'' {
            i += 1;
            while i < c.len() && c[i] != '\'' { out.push(c[i]); i += 1 }
            i += 1;
            continue;
        }
        let n = c[i..].iter().take_while(|x| **x == c[i]).count();
        let day = DAYS[(t[2] as usize + 6) % 7];
        let mon = MONTHS[(t[1].clamp(1, 12) - 1) as usize];
        let h12 = if t[4] % 12 == 0 { 12 } else { t[4] % 12 };
        let num = |v: u16| if n >= 2 { format!("{v:02}") } else { v.to_string() };
        out += &match c[i] {
            'd' => match n { 1 | 2 => num(t[3]), 3 => day[..3].into(), _ => day.into() },
            'M' => match n { 1 | 2 => num(t[1]), 3 => mon[..3].into(), _ => mon.into() },
            'y' => if n <= 2 { format!("{:02}", t[0] % 100) } else { t[0].to_string() },
            'h' => num(h12),
            'H' => num(t[4]),
            'm' => num(t[5]),
            's' => num(t[6]),
            't' => if n == 1 { if t[4] < 12 { "A" } else { "P" } } else if t[4] < 12 { "AM" } else { "PM" }.into(),
            x => x.to_string().repeat(n),
        };
        i += n;
    }
    out
}

unsafe fn date_time(t: *const [u16; 8], fmt: *const u16, default: &str, out: *mut u16, cap: i32) -> i32 {
    let mut now = [0; 8];
    if t.is_null() { super::system::GetLocalTime(&mut now) } else { now = *t }
    let f = if fmt.is_null() { default.to_string() } else { wide(fmt) };
    let v: Vec<u16> = picture(&f, &now).encode_utf16().chain([0]).collect();
    put(&v, out, cap)
}

api! { exports "kernel32.dll";
    [full] fn AreFileApisANSI() -> i32 { 1 }
    [full] fn GetACP() -> u32 { 65001 }
    [full] fn GetOEMCP() -> u32 { 65001 }
    [full] fn IsValidCodePage(c: u32) -> i32 { (c == 65001 || single_byte(c).is_some()) as i32 }
    [full] fn GetCPInfo(c: u32, p: *mut u8) -> i32 {
        if !is_utf8(c) && single_byte(c).is_none() { return fail(87) }
        std::ptr::write_bytes(p, 0, 20);
        *(p as *mut u32) = if is_utf8(c) { 4 } else { 1 };
        *p.add(4) = b'?';
        1
    }
    [partial "UTF-8 and the Latin code pages"] fn MultiByteToWideChar(cp: u32, flags: u32, s: *const u8, n: i32, out: *mut u16, cap: i32) -> i32 {
        if s.is_null() || n == 0 || cap < 0 { return fail(87) }
        let len = if n < 0 { libc::strlen(s as *const _) + 1 } else { n as usize };
        let b = std::slice::from_raw_parts(s, len);
        if let Some(f) = single_byte(cp) { return put(&b.iter().map(|x| f(*x)).collect::<Vec<_>>(), out, cap) }
        if !is_utf8(cp) { crate::warn_once!("code page {cp} is not supported"); return fail(87) }
        if flags & 8 != 0 && std::str::from_utf8(b).is_err() { return fail(1113) }
        put(&String::from_utf8_lossy(b).encode_utf16().collect::<Vec<_>>(), out, cap)
    }
    [partial "UTF-8 and the Latin code pages"] fn WideCharToMultiByte(cp: u32, flags: u32, s: *const u16, n: i32, out: *mut u8, cap: i32, sub: *const u8, used: *mut i32) -> i32 {
        if s.is_null() || n == 0 || cap < 0 { return fail(87) }
        let src = if n < 0 { let u = units(s, -1); std::slice::from_raw_parts(s, u.len() + 1) } else { units(s, n) };
        if !used.is_null() { *used = 0 }
        if let Some(f) = single_byte(cp) {
            let d = if sub.is_null() { b'?' } else { *sub };
            let v: Vec<u8> = src.iter().map(|c| (0..=255u8).find(|b| f(*b) == *c).unwrap_or_else(|| { if !used.is_null() { *used = 1 } d })).collect();
            return put(&v, out, cap);
        }
        if !is_utf8(cp) { crate::warn_once!("code page {cp} is not supported"); return fail(87) }
        if flags & 0x80 != 0 && String::from_utf16(src).is_err() { return fail(1113) }
        put(String::from_utf16_lossy(src).as_bytes(), out, cap)
    }
    [full] fn GetStringTypeW(kind: u32, s: *const u16, n: i32, out: *mut u16) -> i32 { string_type(kind, s, n, out) }
    [full] fn GetStringTypeExW(_l: u32, kind: u32, s: *const u16, n: i32, out: *mut u16) -> i32 { string_type(kind, s, n, out) }
    [partial "case mapping and sort keys"] fn LCMapStringW(_l: u32, f: u32, s: *const u16, n: i32, out: *mut u16, cap: i32) -> i32 { map_string(f, s, n, out, cap) }
    [partial "case mapping and sort keys"] fn LCMapStringEx(_l: usize, f: u32, s: *const u16, n: i32, out: *mut u16, cap: i32, _v: usize, _r: usize, _h: usize) -> i32 { map_string(f, s, n, out, cap) }
    [partial "one collation for all languages"] fn CompareStringW(_l: u32, f: u32, a: *const u16, an: i32, b: *const u16, bn: i32) -> i32 { compare(units(a, an), units(b, bn), f) }
    [partial "one collation for all languages"] fn CompareStringEx(_l: usize, f: u32, a: *const u16, an: i32, b: *const u16, bn: i32, _v: usize, _r: usize, _p: usize) -> i32 { compare(units(a, an), units(b, bn), f) }
    [full] fn CompareStringOrdinal(a: *const u16, an: i32, b: *const u16, bn: i32, ic: i32) -> i32 {
        let k = |s: &[u16]| s.iter().map(|c| if ic != 0 { upper(*c) } else { *c }).collect::<Vec<_>>();
        k(units(a, an)).cmp(&k(units(b, bn))) as i32 + 2
    }
    [partial "one collation for all languages"] fn FindNLSStringEx(_l: usize, f: u32, a: *const u16, an: i32, b: *const u16, bn: i32, found: *mut i32, _v: usize, _r: usize, _h: usize) -> i32 {
        let (a, b) = (units(a, an), units(b, bn));
        if b.len() > a.len() { fail(0); return -1 }
        let mut at: Vec<usize> = (0..=a.len() - b.len()).collect();
        if f & 0x0080_0000 != 0 { at.reverse() }
        if f & 0x0010_0000 != 0 { at = vec![0] }
        if f & 0x0020_0000 != 0 { at = vec![a.len() - b.len()] }
        for i in at { if compare(&a[i..i + b.len()], b, f) == 2 { if !found.is_null() { *found = b.len() as i32 } return i as i32 } }
        teb::set_last_error(0);
        -1
    }
    [partial "English (United States) only"] fn GetLocaleInfoW(_l: u32, k: u32, out: *mut u16, cap: i32) -> i32 { locale_info(k, out, cap) }
    [partial "English (United States) only"] fn GetLocaleInfoEx(_l: usize, k: u32, out: *mut u16, cap: i32) -> i32 { locale_info(k, out, cap) }
    [full] fn GetUserDefaultLCID() -> u32 { 0x409 }
    [full] fn GetUserDefaultLangID() -> u16 { 0x409 }
    [full] fn GetSystemDefaultLangID() -> u16 { 0x409 }
    [full] fn GetUserDefaultLocaleName(out: *mut u16, cap: i32) -> i32 { let r = give_wide("en-US", out, cap as u32); if (r as i32) < cap { r as i32 + 1 } else { fail(122) } }
    [full] fn GetUserGeoID(_c: u32) -> i32 { 244 }
    [full] fn GetGeoInfoW(_g: i32, k: u32, out: *mut u16, cap: i32, _l: u16) -> i32 {
        let v = match k { 4 => "US", 5 => "USA", 8 => "United States", _ => return fail(87) };
        put(&v.encode_utf16().chain([0]).collect::<Vec<_>>(), out, cap)
    }
    [full] fn GetUserPreferredUILanguages(_f: u32, n: *mut u32, out: *mut u16, cap: *mut u32) -> i32 {
        let v: Vec<u16> = "en-US\0\0".encode_utf16().collect();
        *n = 1;
        let have = *cap;
        *cap = v.len() as u32;
        if out.is_null() { return 1 }
        if have < *cap { return fail(122) }
        std::ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
        1
    }
    [partial "English (United States) only"] fn GetDateFormatW(_l: u32, f: u32, t: *const [u16; 8], fmt: *const u16, out: *mut u16, cap: i32) -> i32 { date_time(t, fmt, if f & 2 != 0 { "dddd, MMMM d, yyyy" } else { "M/d/yyyy" }, out, cap) }
    [partial "English (United States) only"] fn GetTimeFormatW(_l: u32, f: u32, t: *const [u16; 8], fmt: *const u16, out: *mut u16, cap: i32) -> i32 { date_time(t, fmt, if f & 2 != 0 { "h:mm tt" } else { "h:mm:ss tt" }, out, cap) }
    [full] fn lstrlenW(s: *const u16) -> i32 { if s.is_null() { 0 } else { units(s, -1).len() as i32 } }
    [full] fn lstrlenA(s: *const i8) -> i32 { if s.is_null() { 0 } else { libc::strlen(s.cast()) as i32 } }
    [full] fn lstrcpyW(d: *mut u16, s: *const u16) -> *mut u16 { let n = units(s, -1).len() + 1; std::ptr::copy(s, d, n); d }
    [full] fn lstrcpynW(d: *mut u16, s: *const u16, cap: i32) -> *mut u16 {
        if cap > 0 { let n = units(s, -1).len().min(cap as usize - 1); std::ptr::copy(s, d, n); *d.add(n) = 0 }
        d
    }
    [full] fn lstrcmpiW(a: *const u16, b: *const u16) -> i32 { compare(units(a, -1), units(b, -1), 1) - 2 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_and_pictures() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(compare(&w("abc"), &w("ABD"), 0), 1);
        assert_eq!(compare(&w("abc"), &w("ABC"), 1), 2);
        assert_eq!(compare(&w("abc"), &w("ABC"), 0), 1);
        let t = [2026, 12, 6, 26, 15, 4, 5, 0];
        assert_eq!(picture("dddd, MMMM d, yyyy", &t), "Saturday, December 26, 2026");
        assert_eq!(picture("h:mm:ss tt", &t), "3:04:05 PM");
    }
}
