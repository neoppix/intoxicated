//! Resolve automatic capture before the engine or its audio threads start.
//! Only the process environment changes. The next launch checks again.

use std::process::Command;

const KEY: &str = "INTOXICATED_MICROPHONE";

fn select(sndstat: &str, source: Option<&str>) -> Option<u32> {
    let mut inputs = Vec::new();
    let mut default = None;
    for line in sndstat.lines() {
        let Some((unit, desc)) = line.trim().strip_prefix("pcm").and_then(|s| s.split_once(": ")) else { continue };
        let Ok(unit) = unit.parse::<u32>() else { continue };
        let Some((modes, flags)) = desc.rsplit_once("> (").and_then(|(_, s)| s.split_once(')')) else { continue };
        if modes.split('/').any(|m| m == "rec") {
            inputs.push(unit);
            if flags.split_whitespace().any(|f| f == "default") {
                default = Some(unit);
            }
        }
    }
    // Never substitute a physical microphone for a monitor or virtual input.
    if let Some(name) = source {
        let unit = name.strip_prefix("oss_input.dsp")?.parse().ok()?;
        return inputs.contains(&unit).then_some(unit);
    }
    default.or_else(|| match inputs.as_slice() {
        [only] => Some(*only),
        _ => None,
    })
}

pub fn resolve_auto() {
    if std::env::var(KEY).as_deref() != Ok("auto") {
        return;
    }
    let sndstat = std::fs::read_to_string("/dev/sndstat").unwrap_or_default();
    let source = Command::new("/usr/bin/timeout")
        .args(["1", "/usr/local/bin/pactl", "get-default-source"])
        .output().ok().filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok());
    match select(&sndstat, source.as_deref().map(str::trim)) {
        Some(unit) => {
            let path = format!("/dev/dsp{unit}");
            eprintln!("[audio] automatic microphone selected {path}");
            std::env::set_var(KEY, path);
        }
        None => {
            eprintln!("[audio] no matching microphone, select a recording device in Client settings");
            std::env::remove_var(KEY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICES: &str = "pcm0: <HDMI> (play) default\npcm5: <Headset> (play/rec)\npcm6: <USB> (rec)";

    #[test]
    fn desktop_input_wins_over_oss_default() {
        let both = DEVICES.replace("(play/rec)", "(play/rec) default");
        assert_eq!(select(&both, Some("oss_input.dsp6")), Some(6));
        assert_eq!(select(&both, None), Some(5));
    }

    #[test]
    fn playback_default_only_falls_back_to_an_unambiguous_input() {
        assert_eq!(select(DEVICES, None), None);
        assert_eq!(select("pcm0: <HDMI> (play) default\npcm5: <USB> (rec)", None), Some(5));
        assert_eq!(select("pcm0: <HDMI> (play) default", None), None);
    }

    #[test]
    fn no_substitution_for_an_unavailable_or_virtual_source() {
        for source in ["oss_input.dsp0", "oss_input.dsp9", "oss_output.dsp5.monitor", "virtual"] {
            assert_eq!(select("pcm5: <USB> (rec) default", Some(source)), None);
        }
    }
}
