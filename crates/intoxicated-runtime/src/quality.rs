//! Keeps the saved graphics quality in step with a forced one.
//!
//! `DFIntDebugFRMQualityLevelOverride` is a dynamic flag, so the engine's
//! settings reload drops it every 120 s and the keep-flags loop puts it back
//! about a second later. In between the engine uses the quality saved in
//! `GlobalBasicSettings_13.xml`. A large live jump can crash it: from an
//! override of 1 to a saved 10 it read through a null list on the render path
//! (2.748: 8 of 14 test runs died, each on its first jump; with the saved quality
//! at 1 as well, 20 jumps in two runs did not).
//!
//! So before the engine starts, the saved quality is set to the forced one.
//! What was there is kept in a file beside it and put back on the first start
//! without the override, unless the user has changed the quality since.

use std::path::{Path, PathBuf};

/// The flag that forces the quality.
pub const FLAG: &str = "DFIntDebugFRMQualityLevelOverride";
/// The engine's own scale, 1 to 21.
const LEVEL: &str = "GraphicsQualityLevel";
/// The settings menu's scale, 1 to 10; 0 is automatic.
const SAVED: &str = "SavedQualityLevel";
const LEVEL_MAX: u32 = 21;
const SAVED_MAX: u32 = 10;

/// What [`sync`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to do.
    Unchanged,
    /// The saved quality now matches this forced level.
    Matched(u32),
    /// The user's own quality is back.
    Restored,
}

/// The menu step for an engine level.
fn menu_step(level: u32) -> u32 {
    ((level * SAVED_MAX + LEVEL_MAX / 2) / LEVEL_MAX).clamp(1, SAVED_MAX)
}

/// The byte range of the number in `name="<property>">123<`.
fn span(xml: &str, property: &str) -> Option<std::ops::Range<usize>> {
    let key = format!("name=\"{property}\">");
    let start = xml.find(&key)? + key.len();
    let end = start + xml[start..].find('<')?;
    xml[start..end].parse::<u32>().ok()?;
    Some(start..end)
}

fn read_pair(xml: &str) -> Option<(u32, u32)> {
    Some((xml[span(xml, LEVEL)?].parse().ok()?, xml[span(xml, SAVED)?].parse().ok()?))
}

fn with_pair(xml: &str, (level, saved): (u32, u32)) -> Option<String> {
    let mut out = xml.to_string();
    out.replace_range(span(&out, LEVEL)?, &level.to_string());
    out.replace_range(span(&out, SAVED)?, &saved.to_string());
    Some(out)
}

fn backup_path(settings: &Path) -> PathBuf {
    settings.with_file_name("intoxicated-saved-quality")
}

/// `level saved` as the user had them, then the pair written over them.
fn read_backup(path: &Path) -> Option<((u32, u32), (u32, u32))> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Vec<u32> = text.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
    match v[..] {
        [a, b, c, d] => Some(((a, b), (c, d))),
        _ => None,
    }
}

/// Written beside the target and renamed in, so a crash leaves one whole file.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("intoxicated-new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// Match the quality saved in `settings` to `forced`, the override's value, or
/// put the user's own back when there is none. Runs before the engine reads
/// the file. A file that does not exist yet or does not hold both numbers is
/// left alone.
pub fn sync(settings: &Path, forced: Option<&str>) -> std::io::Result<Outcome> {
    let xml = match std::fs::read_to_string(settings) {
        Ok(xml) => xml,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Outcome::Unchanged),
        Err(e) => return Err(e),
    };
    let Some(now) = read_pair(&xml) else { return Ok(Outcome::Unchanged) };
    let backup = backup_path(settings);
    let kept = read_backup(&backup);
    let forced = forced.and_then(|v| v.trim().parse::<u32>().ok()).filter(|v| (1..=LEVEL_MAX).contains(v));
    let Some(level) = forced else {
        let Some((own, written)) = kept else { return Ok(Outcome::Unchanged) };
        let restore = now == written && now != own;
        if restore {
            replace(settings, &with_pair(&xml, own).unwrap_or(xml))?;
        }
        std::fs::remove_file(&backup)?;
        return Ok(if restore { Outcome::Restored } else { Outcome::Unchanged });
    };
    let want = (level, menu_step(level));
    // What the user had: the kept pair while ours is still in the file, else
    // what the file says now, which they chose since.
    let own = match kept {
        Some((own, written)) if written == now => own,
        _ => now,
    };
    if now == want {
        return Ok(Outcome::Unchanged);
    }
    replace(&backup, &format!("{} {} {} {}\n", own.0, own.1, want.0, want.1))?;
    replace(settings, &with_pair(&xml, want).unwrap_or(xml))?;
    Ok(Outcome::Matched(level))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xml(level: u32, saved: u32) -> String {
        format!(
            "<roblox><Properties>\n<int name=\"GraphicsQualityLevel\">{level}</int>\n<int name=\"QualityResetLevel\">0</int>\n\
             <token name=\"SavedQualityLevel\">{saved}</token>\n</Properties></roblox>"
        )
    }

    fn file(tag: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("intox-quality-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("GlobalBasicSettings_13.xml");
        std::fs::write(&f, text).unwrap();
        f
    }

    fn text(f: &Path) -> String {
        std::fs::read_to_string(f).unwrap()
    }

    #[test]
    fn a_forced_quality_is_saved_and_the_old_one_comes_back() {
        let f = file("round", &xml(21, 10));
        assert_eq!(sync(&f, Some("1")).unwrap(), Outcome::Matched(1));
        assert_eq!(text(&f), xml(1, 1), "nothing else in the file changes");
        assert_eq!(sync(&f, Some("1")).unwrap(), Outcome::Unchanged, "a second start");
        assert_eq!(sync(&f, Some("9")).unwrap(), Outcome::Matched(9), "another preset");
        assert_eq!(text(&f), xml(9, 4));
        assert_eq!(sync(&f, None).unwrap(), Outcome::Restored);
        assert_eq!(text(&f), xml(21, 10), "the user's first value, not the preset before");
        assert_eq!(sync(&f, None).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn a_quality_the_user_chose_since_is_kept() {
        let f = file("chosen", &xml(21, 10));
        sync(&f, Some("1")).unwrap();
        std::fs::write(&f, xml(7, 3)).unwrap();
        assert_eq!(sync(&f, None).unwrap(), Outcome::Unchanged);
        assert_eq!(text(&f), xml(7, 3));
        assert!(!backup_path(&f).exists());

        sync(&f, Some("1")).unwrap();
        std::fs::write(&f, xml(13, 6)).unwrap();
        sync(&f, Some("1")).unwrap();
        assert_eq!(text(&f), xml(1, 1));
        sync(&f, None).unwrap();
        assert_eq!(text(&f), xml(13, 6));
    }

    #[test]
    fn values_that_force_nothing_and_unknown_files_are_left_alone() {
        let f = file("none", &xml(21, 10));
        for v in [None, Some("0"), Some("22"), Some("high"), Some("")] {
            assert_eq!(sync(&f, v).unwrap(), Outcome::Unchanged, "{v:?}");
        }
        assert_eq!(text(&f), xml(21, 10));
        std::fs::write(&f, "<roblox></roblox>").unwrap();
        assert_eq!(sync(&f, Some("1")).unwrap(), Outcome::Unchanged);
        assert_eq!(text(&f), "<roblox></roblox>");
        assert_eq!(sync(&f.with_file_name("absent.xml"), Some("1")).unwrap(), Outcome::Unchanged);
    }

    #[test]
    fn the_two_scales_meet_at_both_ends() {
        assert_eq!((menu_step(1), menu_step(5), menu_step(9), menu_step(21)), (1, 2, 4, 10));
    }
}
