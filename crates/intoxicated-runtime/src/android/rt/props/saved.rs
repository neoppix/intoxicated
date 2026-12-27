//! What was built in a game, kept for the next time it is joined: a file for
//! each place in the profile, `builds/<place>.json`, written shortly after a
//! change. Only the player's own objects are in it, nothing of the game.

use super::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long the scene has to rest before it is written.
const REST: Duration = Duration::from_millis(500);
/// More than 64 objects take; a longer file is none of ours.
const LONGEST: u64 = 1 << 20;

struct Kept {
    file: PathBuf,
    place: u64,
    /// The scene's version the file holds.
    version: u64,
    /// Entries that could not be shown (a model's file is gone): written back
    /// as they were.
    lost: Vec<Value>,
}

/// Locked before the scene where both are.
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

fn entry(o: &Object) -> Value {
    json!({ "model": o.from, "at": o.at, "size": o.size, "turn": o.turn, "colour": o.colour, "metal": o.metal, "rough": o.rough, "name": o.name, "hidden": o.hidden })
}

fn number(v: &Value, least: f32, most: f32) -> Option<f32> {
    let x = v.as_f64()? as f32;
    x.is_finite().then(|| x.clamp(least, most))
}

fn three(v: &Value, least: f32, most: f32) -> Option<[f32; 3]> {
    let a = v.as_array().filter(|a| a.len() == 3)?;
    Some([number(&a[0], least, most)?, number(&a[1], least, most)?, number(&a[2], least, most)?])
}

fn object(v: &Value) -> Option<Object> {
    let from = v["model"].as_str()?;
    Some(Object {
        name: v["name"].as_str().map(edit::tidy_name).filter(|n| !n.is_empty()).unwrap_or_else(|| edit::first_name(from)),
        model: Arc::new(model(from).map_err(|e| println!("[android] build tools: {e}")).ok()?),
        from: from.to_string(),
        at: three(&v["at"], -1.0e6, 1.0e6)?,
        size: three(&v["size"], 0.01, 2048.0)?,
        turn: three(&v["turn"], -1.0e6, 1.0e6)?,
        colour: three(&v["colour"], 0.0, 1.0)?,
        metal: number(&v["metal"], 0.0, 1.0)?,
        rough: number(&v["rough"], 0.0, 1.0)?,
        hidden: v["hidden"].as_bool().unwrap_or(false),
    })
}

/// The objects of a file's text and what of it cannot be shown.
fn read(text: &str) -> Result<(Vec<Object>, Vec<Value>), String> {
    let whole: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let list = whole["objects"].as_array().ok_or("no list of objects in it")?;
    let (mut objects, mut lost, mut triangles) = (Vec::new(), Vec::new(), 0);
    for v in list {
        match object(v) {
            Some(o) if objects.len() < MOST_OBJECTS && triangles + o.model.len() <= MOST_IN_ALL => {
                triangles += o.model.len();
                objects.push(o);
            }
            _ => lost.push(v.clone()),
        }
    }
    Ok((objects, lost))
}

fn text(objects: &[Object], lost: &[Value]) -> String {
    let all: Vec<Value> = objects.iter().map(entry).chain(lost.iter().cloned()).collect();
    format!("{:#}\n", json!({ "version": 1, "objects": all }))
}

fn write(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let new = file.with_extension("json.new");
    std::fs::write(&new, text)?;
    std::fs::rename(new, file)
}

/// Writes the scene when it changed since. `rested`: only this version.
fn save(k: &mut Kept, rested: Option<u64>) {
    let (version, objects) = {
        let s = scene();
        if s.version == k.version || rested.is_some_and(|r| r != s.version) || s.edit.dragging() {
            return;
        }
        (s.version, s.objects.clone())
    };
    // Tried once a change: a full disk is not asked twice a second.
    k.version = version;
    if objects.is_empty() && k.lost.is_empty() && !k.file.exists() {
        return;
    }
    if let Err(e) = write(&k.file, &text(&objects, &k.lost)) {
        println!("[android] build tools: {} was not saved: {e}", k.file.display());
    }
}

/// What the file holds; nothing where there is none. One that cannot be read
/// is put aside, or the next change would write over it.
fn load(file: &Path) -> (Vec<Object>, Vec<Value>) {
    let read = match std::fs::metadata(file) {
        Err(_) => return Default::default(),
        Ok(m) if m.len() > LONGEST => Err("too long".to_string()),
        Ok(_) => std::fs::read_to_string(file).map_err(|e| e.to_string()).and_then(|t| read(&t)),
    };
    read.unwrap_or_else(|e| {
        let aside = file.with_extension("json.unreadable");
        println!("[android] build tools: {} cannot be read ({e}), kept as {}", file.display(), aside.display());
        let _ = std::fs::rename(file, aside);
        Default::default()
    })
}

fn enter(kept: &mut Option<Kept>, dir: &Path, place: u64) {
    if let Some(k) = kept.as_mut() {
        if k.place == place {
            return;
        }
        save(k, None);
    }
    let file = dir.join(format!("{place}.json"));
    let (objects, lost) = load(&file);
    let mut s = scene();
    if !objects.is_empty() {
        println!("[android] build tools: {} objects from {}", objects.len(), file.display());
    }
    s.objects = objects;
    s.edit.forget();
    s.changed();
    *kept = Some(Kept { file, place, version: s.version, lost });
}

/// The player is in `place` now.
pub(crate) fn joined(place: u64) {
    static WATCH: std::sync::Once = std::sync::Once::new();
    let dir = crate::profile::active().join("builds");
    let work = move || {
        enter(&mut KEPT.lock().unwrap_or_else(|e| e.into_inner()), &dir, place);
        WATCH.call_once(|| {
            let watch = || {
                let mut before = 0;
                loop {
                    std::thread::sleep(REST);
                    let now = scene().version;
                    if now == before {
                        if let Some(k) = KEPT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            save(k, Some(now));
                        }
                    }
                    before = now;
                }
            };
            if let Err(e) = std::thread::Builder::new().name("builds".into()).spawn(watch) {
                println!("[android] build tools: nothing will be saved: {e}");
            }
        });
    };
    // Reading models takes a moment: not on the thread that draws.
    if let Err(e) = std::thread::Builder::new().name("builds-load".into()).spawn(work) {
        println!("[android] build tools: nothing was loaded: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scene_comes_back_as_it_was() {
        let v = json!({ "model": "ball", "at": [1.5, -2.0, 9035.25], "size": [4.0, 5.0, 6.0], "turn": [0.0, 45.0, 0.0], "colour": [1.0, 0.5, 0.0], "metal": 1.0, "rough": 0.25 });
        let o = object(&v).unwrap();
        let (back, lost) = read(&text(&[o.clone()], &[])).unwrap();
        assert!(lost.is_empty());
        let b = &back[0];
        assert_eq!((&b.name, b.at, b.size, b.turn, b.colour, b.metal, b.rough), (&o.name, o.at, o.size, o.turn, o.colour, o.metal, o.rough));
        assert_eq!(b.model.len(), o.model.len());
    }

    #[test]
    fn what_cannot_be_shown_is_kept_in_the_file() {
        let gone = json!({ "model": "/nowhere/chair.obj", "at": [0, 0, 0], "size": [1, 1, 1], "turn": [0, 0, 0], "colour": [1, 1, 1], "metal": 0, "rough": 0 });
        let (objects, lost) = read(&json!({ "objects": [gone] }).to_string()).unwrap();
        assert!(objects.is_empty());
        assert!(text(&objects, &lost).contains("/nowhere/chair.obj"));
        for bad in ["", "[]", "{}", "{\"objects\": 3}"] {
            assert!(read(bad).is_err(), "{bad}");
        }
        assert!(object(&json!({ "model": "ball", "at": [1, 2] })).is_none());
    }

    #[test]
    fn an_unreadable_file_is_put_aside() {
        let dir = std::env::temp_dir().join(format!("intoxicated-builds-{}", std::process::id()));
        let file = dir.join("1.json");
        write(&file, "not json").unwrap();
        assert!(load(&file).0.is_empty());
        assert!(!file.exists());
        assert_eq!(std::fs::read_to_string(dir.join("1.json.unreadable")).unwrap(), "not json");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
