//! Flag overrides: where they come from and which one wins.
//!
//! Layers, lowest precedence first:
//!
//! 1. [`Source::BuiltIn`]: [`BUILT_IN`].
//! 2. [`Source::User`]: the profile's `flags.json` (see [`crate::flag_file`]).
//! 3. [`Source::Launch`]: the optional FPS override for this run.
//!
//! A later layer wins. The values it replaced are kept in reading order so a
//! conflict can be reported. Nothing is cached: [`collect`] rereads
//! `flags.json` on every call, because a launch asks several times (graphics
//! backend, present mode, each settings load) and each answer has to reflect
//! the file as it is now.
//!
//! Keys starting with [`CLIENT_PREFIX`] belong to this client, not to Roblox.
//! They resolve like any other key so the rest of the runtime can read them
//! with their provenance, and [`crate::roblox_settings`] never sends them to
//! the engine.
//!
//! Values are never normalised: `"7"` and `"Verbose"` pass through as written.
//!
//! **Reading `flags.json`.** Absent is no user layer, silently. Text that is
//! not JSON, or JSON that is not an object, is ignored with a line. An object
//! goes through [`crate::flag_file::parse`], the same reader the file's own
//! writer is paired with: strings as they are, numbers and booleans as their
//! JSON text, and a document holding a `null`, an array or an object as a
//! value is refused whole, with a line naming the key, rather than sending
//! that value's JSON text to the engine. Blank text is an empty layer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The prefix of the keys that are this client's own settings.
pub const CLIENT_PREFIX: &str = "Intoxicated";

/// The built-in layer. A user overrides any entry by setting the key in
/// `flags.json`.
///
/// `FFlagUserLaunchedWithBloxstrap` is not an engine flag; it is the marker
/// desktop launchers set. INFERRED that experiences can read it.
///
/// The other four undo what Roblox's server settings hand the Android client
/// for phones (its "mem-savings" experiment), which is wrong for a desktop GPU.
/// Measured in Frontlines on an RTX 4070 Ti, with each depth image the engine
/// created logged from the Vulkan layer:
///
/// - `FFlagRenderShadowResolutionScaling` shrinks the shadow maps of local
///   lights and resizes them as the view changes: with it on they were 114 to
///   210 pixels square and one map scene created 191 of them in 35 s; off, a
///   1042-pixel map appears and they are created a handful of times. It does
///   not change the sun's two 1056-pixel cascades.
/// - `FFlagVulkanAllocatorPoolSmallOnly`, `FIntVulkanAllocatorKeepEmptyPages`
///   and `FFlagVulkanAllocatorEmptyPageBudget` make the engine's own Vulkan
///   allocator pool only small allocations and free every page the moment it
///   empties. Off and 32, the engine made 611 to 639 device allocations in the
///   5 s after deploying instead of 881 to 2260, each a kernel call of about a
///   millisecond on NVIDIA, for 170 to 550 MB more VRAM in game. Whether that
///   shortens the stalls was not established: two pairs of runs gave 248 and
///   365 ms of slow frames after deploying with it against 2660 and 372 ms
///   without.
pub const BUILT_IN: [(&str, &str); 5] = [
    ("FFlagUserLaunchedWithBloxstrap", "True"),
    ("FFlagRenderShadowResolutionScaling", "False"),
    ("FFlagVulkanAllocatorPoolSmallOnly", "False"),
    ("FIntVulkanAllocatorKeepEmptyPages", "32"),
    ("FFlagVulkanAllocatorEmptyPageBudget", "False"),
];

/// Where a value came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    User,
    Launch,
}

impl Source {
    /// The word reports use for this source.
    pub fn describe(&self) -> String {
        match self {
            Source::BuiltIn => "built-in",
            Source::User => "user",
            Source::Launch => "launch",
        }
        .to_string()
    }
}

/// One layer's values, in the order they were read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    pub source: Source,
    pub values: Vec<(String, String)>,
}

/// The value that won for one key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub value: String,
    pub source: Source,
    /// The values this one replaced, oldest first.
    pub overridden: Vec<(Source, String)>,
}

/// Whether `key` is one of this client's own settings rather than a Roblox
/// flag.
pub fn is_client_key(key: &str) -> bool {
    key.starts_with(CLIENT_PREFIX)
}

/// The file the user layer is read from.
pub fn user_file() -> PathBuf {
    crate::flag_file::path_in(&crate::profile::active())
}

/// Every layer, lowest precedence first, read now.
pub fn collect() -> Vec<Layer> {
    launch_layers(&user_file(), std::env::var("INTOXICATED_UNLOCK_FPS").as_deref() == Ok("1"))
}

fn launch_layers(path: &Path, unlock: bool) -> Vec<Layer> {
    let mut layers = collect_from(path);
    if unlock {
        layers.push(Layer {
            source: Source::Launch,
            values: vec![("DFIntTaskSchedulerTargetFps".into(), "9999".into())],
        });
    }
    layers
}

/// [`collect`] against an explicit user file.
pub fn collect_from(user_file: &Path) -> Vec<Layer> {
    let mut layers = vec![Layer {
        source: Source::BuiltIn,
        values: BUILT_IN.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    }];
    if let Some(values) = read_user_file(user_file) {
        layers.push(Layer { source: Source::User, values });
    }
    layers
}

/// Fold the layers into one value per key.
pub fn resolve(layers: Vec<Layer>) -> BTreeMap<String, Resolved> {
    let mut out: BTreeMap<String, Resolved> = BTreeMap::new();
    for layer in layers {
        for (key, value) in layer.values {
            match out.get_mut(&key) {
                Some(entry) => {
                    let old_source = std::mem::replace(&mut entry.source, layer.source.clone());
                    let old_value = std::mem::replace(&mut entry.value, value);
                    entry.overridden.push((old_source, old_value));
                }
                None => {
                    out.insert(key, Resolved { value, source: layer.source.clone(), overridden: Vec::new() });
                }
            }
        }
    }
    out
}

/// The user layer's values, or `None` when there is no usable file.
fn read_user_file(path: &Path) -> Option<Vec<(String, String)>> {
    let text = std::fs::read_to_string(path).ok()?;
    match parse_user_text(&text) {
        Ok(values) => Some(values),
        Err(why) => {
            println!("  flags: {} {why}; ignoring", path.display());
            None
        }
    }
}

/// Parse `flags.json`'s text. The error completes the sentence
/// "flags: <path> ...".
fn parse_user_text(text: &str) -> Result<Vec<(String, String)>, String> {
    if !text.trim().is_empty() {
        match serde_json::from_str::<serde_json::Value>(text) {
            Err(e) => return Err(format!("is not valid JSON ({e})")),
            Ok(v) if !v.is_object() => return Err("is not a JSON object".into()),
            Ok(_) => {}
        }
    }
    crate::flag_file::parse(text)
        .map(|map| map.into_iter().collect())
        .map_err(|e| format!("was refused ({e})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(source: Source, values: &[(&str, &str)]) -> Layer {
        Layer { source, values: values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
    }

    #[test]
    fn the_user_wins_and_what_it_replaced_is_kept() {
        let resolved = resolve(vec![
            layer(Source::BuiltIn, &[("FFlagUserLaunchedWithBloxstrap", "True"), ("A", "1")]),
            layer(Source::User, &[("FFlagUserLaunchedWithBloxstrap", "False"), ("B", "2")]),
        ]);
        let bloxstrap = &resolved["FFlagUserLaunchedWithBloxstrap"];
        assert_eq!(bloxstrap.value, "False");
        assert_eq!(bloxstrap.source, Source::User);
        assert_eq!(bloxstrap.overridden, vec![(Source::BuiltIn, "True".to_string())]);
        assert_eq!(resolved["A"].source, Source::BuiltIn);
        assert!(resolved["A"].overridden.is_empty());
        assert_eq!(resolved["B"].value, "2");
        assert_eq!(resolved.len(), 3);
    }

    #[test]
    fn three_layers_keep_the_losers_in_reading_order() {
        let resolved = resolve(vec![
            layer(Source::BuiltIn, &[("K", "first")]),
            layer(Source::User, &[("K", "second")]),
            layer(Source::User, &[("K", "third")]),
        ]);
        assert_eq!(resolved["K"].value, "third");
        assert_eq!(
            resolved["K"].overridden,
            vec![(Source::BuiltIn, "first".to_string()), (Source::User, "second".to_string())]
        );
    }

    #[test]
    fn the_built_in_layer_is_always_first_and_the_file_is_reread() {
        let dir = std::env::temp_dir().join(format!("intox-flaglayers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("flags.json");

        // Absent: the built-in layer alone.
        let layers = collect_from(&file);
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].source, Source::BuiltIn);
        let built_in: Vec<(String, String)> = BUILT_IN.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(layers[0].values, built_in);

        // The launcher's layout, exactly as it is on disk today.
        std::fs::write(
            &file,
            "{\"DFIntTaskSchedulerTargetFps\":\"9999\",\"FIntRenderForceVideoMemorySize\":\"1610612736\"}\n",
        )
        .unwrap();
        let resolved = resolve(collect_from(&file));
        assert_eq!(resolved["DFIntTaskSchedulerTargetFps"].value, "9999");
        assert_eq!(resolved["DFIntTaskSchedulerTargetFps"].source, Source::User);
        assert_eq!(resolved.len(), 2 + BUILT_IN.len());
        assert_eq!(resolved["FFlagRenderShadowResolutionScaling"].value, "False");
        assert_eq!(resolved["FFlagRenderShadowResolutionScaling"].source, Source::BuiltIn);

        // A user's own value for a built-in key wins.
        std::fs::write(&file, "{\"FFlagRenderShadowResolutionScaling\":\"True\"}").unwrap();
        let resolved = resolve(collect_from(&file));
        assert_eq!(resolved["FFlagRenderShadowResolutionScaling"].value, "True");
        assert_eq!(resolved["FFlagRenderShadowResolutionScaling"].source, Source::User);

        // Edited between two reads: the second read sees the edit.
        std::fs::write(&file, "{\n  \"DFIntTaskSchedulerTargetFps\": 144,\n  \"FFlagX\": true\n}").unwrap();
        let resolved = resolve(collect_from(&file));
        assert_eq!(resolved["DFIntTaskSchedulerTargetFps"].value, "144");
        let unlocked = resolve(launch_layers(&file, true));
        assert_eq!(unlocked["DFIntTaskSchedulerTargetFps"].value, "9999");
        assert_eq!(unlocked["DFIntTaskSchedulerTargetFps"].overridden, [(Source::User, "144".into())]);
        assert_eq!(resolve(launch_layers(&file, false)), resolved);
        assert_eq!(resolved["FFlagX"].value, "true");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_file_drops_the_user_layer_only() {
        assert_eq!(parse_user_text("{not json").unwrap_err().split(" (").next(), Some("is not valid JSON"));
        assert_eq!(parse_user_text("[1,2]").unwrap_err(), "is not a JSON object");
        assert!(parse_user_text(r#"{"A": null}"#).unwrap_err().starts_with("was refused (A:"));
        assert!(parse_user_text("").unwrap().is_empty());
        assert_eq!(parse_user_text(r#"{"FStringX":"Verbose","DFIntY":"7"}"#).unwrap().len(), 2);

        let dir = std::env::temp_dir().join(format!("intox-flaglayers-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("flags.json");
        std::fs::write(&file, "{\"DFIntTaskSchedulerTargetFps\":").unwrap();
        let layers = collect_from(&file);
        assert_eq!(layers.len(), 1, "a malformed file must leave the built-ins in force");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_keys_are_recognised_by_prefix() {
        assert!(is_client_key("IntoxicatedGraphicsBackend"));
        assert!(is_client_key("IntoxicatedPresentMode"));
        assert!(!is_client_key("DFIntTaskSchedulerTargetFps"));
        assert!(!is_client_key("intoxicatedLowercase"));
    }
}
