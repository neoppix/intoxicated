//! Known folders and command lines.

use super::ole::{parse_guid, task_string, Guid};
use super::{fail, file, give_wide, heap, system, to_wide, wide};
use crate::{api, warn_once};

fn known(g: &Guid) -> Option<String> {
    let home = |s: &str| system::env("USERPROFILE").map(|h| h + s);
    let table: [(&str, Option<String>); 19] = [
        ("{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}", system::env("LOCALAPPDATA")),
        ("{3EB685DB-65F9-4CF6-A03A-E3EF65729F3D}", system::env("APPDATA")),
        ("{A520A1A4-1780-4FF6-BD18-167343C5AF16}", home("\\AppData\\LocalLow")),
        ("{62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}", system::env("ProgramData")),
        ("{5E6C858F-0E22-4760-9AFE-EA3317B67173}", home("")),
        ("{FDD39AD0-238F-46AF-ADB4-6C85480369C7}", home("\\Documents")),
        ("{B4BFCC3A-DB2C-424C-B029-7FE99A87C641}", home("\\Desktop")),
        ("{374DE290-123F-4565-9164-39C4925E467B}", home("\\Downloads")),
        ("{33E28130-4E1E-4676-835A-98395C3BC3BB}", home("\\Pictures")),
        ("{4BD8D571-6D19-48D3-BE97-422220080E43}", home("\\Music")),
        ("{18989B1D-99B5-455B-841C-AB7C74E4DDFC}", home("\\Videos")),
        ("{F38BF404-1D43-42F2-9305-67DE0B28FC23}", system::env("SystemRoot")),
        ("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}", system::env("SystemRoot").map(|r| r + "\\System32")),
        ("{905E63B6-C1BF-494E-B29C-65B732D3D21A}", system::env("ProgramFiles")),
        ("{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}", system::env("ProgramFiles")),
        ("{625B53C3-AB48-4EC1-BA1F-A1EF4146FC19}", system::env("APPDATA").map(|a| a + "\\Microsoft\\Windows\\Start Menu")),
        ("{B97D20BB-F46A-4C97-BA10-5E3608430854}", system::env("APPDATA").map(|a| a + "\\Microsoft\\Windows\\Start Menu\\Programs\\Startup")),
        ("{0762D272-C50A-4BB0-A382-697DCD729B80}", system::env("SystemDrive").map(|d| d + "\\Users")),
        ("{FD228CB7-AE11-4AE3-864C-16F3910AB8FE}", system::env("SystemRoot").map(|r| r + "\\Fonts")),
    ];
    table.into_iter().find(|(id, _)| parse_guid(id).as_ref() == Some(g)).and_then(|(_, p)| p)
}

/// The old CSIDL numbers.
fn numbered(id: u32) -> Option<String> {
    let g = match id & 0xff {
        0x00 | 0x10 => "{B4BFCC3A-DB2C-424C-B029-7FE99A87C641}",
        0x05 => "{FDD39AD0-238F-46AF-ADB4-6C85480369C7}",
        0x14 => "{FD228CB7-AE11-4AE3-864C-16F3910AB8FE}",
        0x1a => "{3EB685DB-65F9-4CF6-A03A-E3EF65729F3D}",
        0x1c => "{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}",
        0x23 => "{62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}",
        0x24 => "{F38BF404-1D43-42F2-9305-67DE0B28FC23}",
        0x25 => "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}",
        0x26 => "{905E63B6-C1BF-494E-B29C-65B732D3D21A}",
        0x27 => "{33E28130-4E1E-4676-835A-98395C3BC3BB}",
        0x28 => "{5E6C858F-0E22-4760-9AFE-EA3317B67173}",
        _ => return None,
    };
    known(&parse_guid(g)?)
}

fn create(p: &str) {
    if let Some(n) = file::to_native(p) {
        let _ = std::fs::create_dir_all(n);
    }
}

/// Splits a command line by the rules of the Microsoft C runtime.
pub fn split(line: &str) -> Vec<String> {
    let c: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // The program name knows no escapes.
    let mut first = String::new();
    let mut quoted = false;
    while i < c.len() && (quoted || !matches!(c[i], ' ' | '\t')) {
        if c[i] == '"' { quoted = !quoted } else { first.push(c[i]) }
        i += 1;
    }
    out.push(first);
    loop {
        while i < c.len() && matches!(c[i], ' ' | '\t') {
            i += 1;
        }
        if i >= c.len() {
            return out;
        }
        let mut a = String::new();
        let mut quoted = false;
        while i < c.len() && (quoted || !matches!(c[i], ' ' | '\t')) {
            let n = c[i..].iter().take_while(|c| **c == '\\').count();
            i += n;
            if c.get(i) == Some(&'"') {
                a.extend(std::iter::repeat_n('\\', n / 2));
                if n % 2 == 1 {
                    a.push('"');
                } else if quoted && c.get(i + 1) == Some(&'"') {
                    a.push('"');
                    i += 1;
                } else {
                    quoted = !quoted;
                }
                i += 1;
            } else if n > 0 {
                a.extend(std::iter::repeat_n('\\', n));
            } else {
                a.push(c[i]);
                i += 1;
            }
        }
        out.push(a);
    }
}

api! { exports "shell32.dll";
    [partial "places in the file system only"] fn SHCreateItemFromParsingName(p: *const u16, _bind: usize, id: *const Guid, out: *mut usize) -> u32 { super::dialog::parse_item(p, &*id, out) }
    [full] fn SHGetKnownFolderPath(g: *const Guid, flags: u32, _token: usize, out: *mut usize) -> u32 {
        *out = 0;
        let Some(p) = known(&*g) else { warn_once!("known folder {} is not mapped", *g); return 0x8007_0002 };
        if flags & 0x8000 != 0 { create(&p) }
        *out = task_string(&p);
        0
    }
    [full] fn SHGetFolderPathAndSubDirW(_w: usize, id: u32, _token: usize, _f: u32, sub: *const u16, out: *mut u16) -> u32 {
        let Some(mut p) = numbered(id) else { warn_once!("folder number {id:#x} is not mapped"); return 0x8007_0057 };
        let sub = wide(sub);
        if !sub.is_empty() { p = format!("{p}\\{sub}") }
        if id & 0x8000 != 0 { create(&p) }
        if !file::to_native(&p).is_some_and(|n| n.is_dir()) { return 0x8007_0003 }
        if give_wide(&p, out, 260) >= 260 { return 0x8007_007a }
        0
    }
    [full] fn CommandLineToArgvW(line: *const u16, n: *mut i32) -> usize {
        if n.is_null() { fail(87); return 0 }
        let args: Vec<Vec<u16>> = split(&wide(line)).iter().map(|a| to_wide(a)).collect();
        // One block, because the caller frees it with a single LocalFree.
        let table = (args.len() + 1) * 8;
        let p = heap::alloc(table + args.iter().map(|a| a.len() * 2).sum::<usize>(), true);
        if p == 0 { fail(8); return 0 }
        let mut at = p + table;
        for (i, a) in args.iter().enumerate() {
            *((p + i * 8) as *mut usize) = at;
            std::ptr::copy_nonoverlapping(a.as_ptr(), at as *mut u16, a.len());
            at += a.len() * 2;
        }
        *n = args.len() as i32;
        p
    }
}

#[cfg(test)]
mod tests {
    use super::split;

    #[test]
    fn command_lines_split_like_the_c_runtime() {
        assert_eq!(split(r#""C:\a b\x.exe" -t "c d" e"#), [r"C:\a b\x.exe", "-t", "c d", "e"]);
        assert_eq!(split(r#"x a\\\"b "c\\" d\e"#), ["x", r#"a\"b"#, r"c\", r"d\e"]);
        assert_eq!(split(r#"x "" y"#), ["x", "", "y"]);
    }
}
