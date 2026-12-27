//! The model files there are to choose from: those in the models folder
//! beside the profiles and those in Downloads, the newest first.

use std::path::{Path, PathBuf};

const KINDS: [&str; 3] = ["glb", "obj", "stl"];
const MOST: usize = 200;

/// Where models can be put.
pub(crate) fn folder() -> PathBuf {
    let profiles = crate::profile::root();
    profiles.parent().unwrap_or(&profiles).join("models")
}

fn downloads() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(std::env::var_os("XDG_DOWNLOAD_DIR").map_or(home.join("Downloads"), PathBuf::from))
}

fn in_folder(dir: &Path) -> Vec<(std::time::SystemTime, PathBuf)> {
    let of_ours = |p: &Path| p.extension().and_then(|e| e.to_str()).is_some_and(|e| KINDS.contains(&e.to_ascii_lowercase().as_str()));
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| of_ours(p))
        .filter_map(|p| {
            let m = std::fs::metadata(&p).ok().filter(|m| m.is_file())?;
            Some((m.modified().ok()?, p))
        })
        .collect()
}

pub(crate) fn list() -> Vec<PathBuf> {
    let _ = std::fs::create_dir_all(folder());
    let mut all = in_folder(&folder());
    all.extend(downloads().map(|d| in_folder(&d)).unwrap_or_default());
    all.sort_by(|a, b| b.cmp(a));
    all.truncate(MOST);
    all.into_iter().map(|(_, p)| p).collect()
}
