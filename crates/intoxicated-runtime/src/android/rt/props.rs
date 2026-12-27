//! The owner's own objects in the scene (the build tools): their shapes, and
//! models read from files. Only triangles are made here; nothing of the game
//! is read or changed.
//!
//! Files come from anywhere, so every count and index in them is checked, and
//! a model over [`MOST_TRIANGLES`] is refused.

pub(crate) mod edit;
pub(crate) mod files;
mod glb;
pub(crate) mod saved;

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};

/// The most triangles a file may have. More than [`MOST_IN_MODEL`] are made
/// fewer.
pub(crate) const MOST_TRIANGLES: usize = 4_000_000;
const MOST_IN_MODEL: usize = 20_000;
const WHITE: [f32; 3] = [1.0; 3];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Vertex {
    pub at: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
    /// Times the object's.
    pub colour: [f32; 3],
}

pub(crate) type Triangle = [Vertex; 3];

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// `None` for a vector too short to have a direction, or not finite.
fn unit(a: [f32; 3]) -> Option<[f32; 3]> {
    let l = dot(a, a).sqrt();
    (l.is_finite() && l > 1e-20).then(|| a.map(|x| x / l))
}

fn face_normal(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> Option<[f32; 3]> {
    unit(cross(sub(b, a), sub(c, a)))
}

/// A ball one stud across, its middle at the origin.
pub(crate) fn ball(rings: usize, sides: usize) -> Vec<Triangle> {
    let (rings, sides) = (rings.clamp(3, 128), sides.clamp(3, 256));
    let point = |r: usize, s: usize| {
        let (v, u) = (r as f32 / rings as f32, s as f32 / sides as f32);
        let (sv, cv) = (v * std::f32::consts::PI).sin_cos();
        // The seam's two edges are the same points, bit for bit.
        let (su, cu) = ((s % sides) as f32 / sides as f32 * std::f32::consts::TAU).sin_cos();
        let sv = if r == 0 || r == rings { 0.0 } else { sv };
        let n = [sv * cu, cv, sv * su];
        Vertex { at: n.map(|x| 0.5 * x), normal: n, uv: [u, v], colour: WHITE }
    };
    let mut out = Vec::with_capacity(2 * sides * (rings - 1));
    for r in 0..rings {
        for s in 0..sides {
            let (a, b, c, d) = (point(r, s), point(r, s + 1), point(r + 1, s + 1), point(r + 1, s));
            if r > 0 {
                out.push([a, b, c]);
            }
            if r + 1 < rings {
                out.push([a, c, d]);
            }
        }
    }
    out
}

/// A block one stud a side.
pub(crate) fn block() -> Vec<Triangle> {
    let mut out = Vec::with_capacity(12);
    for axis in 0..3 {
        for sign in [-1.0f32, 1.0] {
            let mut n = [0.0; 3];
            n[axis] = sign;
            let mut u = [0.0; 3];
            u[(axis + 1) % 3] = 1.0;
            let v = cross(n, u);
            let corner = |a: f32, b: f32| Vertex {
                at: std::array::from_fn(|i| 0.5 * (n[i] + a * u[i] + b * v[i])),
                normal: n,
                uv: [0.5 + 0.5 * a, 0.5 - 0.5 * b], colour: WHITE,
            };
            let (a, b, c, d) = (corner(-1.0, -1.0), corner(1.0, -1.0), corner(1.0, 1.0), corner(-1.0, 1.0));
            out.push([a, b, c]);
            out.push([a, c, d]);
        }
    }
    out
}

/// A cylinder one stud across and one high, standing.
pub(crate) fn cylinder(sides: usize) -> Vec<Triangle> {
    let sides = sides.clamp(3, 256);
    let mut out = Vec::with_capacity(4 * sides);
    for s in 0..sides {
        let round = |s: usize| {
            let (z, x) = ((s % sides) as f32 / sides as f32 * std::f32::consts::TAU).sin_cos();
            [x, z]
        };
        let (p, q) = (round(s), round(s + 1));
        let side = |c: [f32; 2], y: f32, u: usize| Vertex {
            at: [0.5 * c[0], y, 0.5 * c[1]],
            normal: [c[0], 0.0, c[1]],
            uv: [u as f32 / sides as f32, 0.5 - y], colour: WHITE,
        };
        let (a, b, c, d) = (side(p, 0.5, s), side(q, 0.5, s + 1), side(q, -0.5, s + 1), side(p, -0.5, s));
        out.push([a, b, c]);
        out.push([a, c, d]);
        for y in [0.5f32, -0.5] {
            let cap = |c: [f32; 2]| Vertex {
                at: [0.5 * c[0], y, 0.5 * c[1]],
                normal: [0.0, 2.0 * y, 0.0],
                uv: [0.5 + 0.5 * c[0], 0.5 + 0.5 * c[1]], colour: WHITE,
            };
            let (m, p, q) = (cap([0.0, 0.0]), cap(p), cap(q));
            out.push(if y > 0.0 { [m, q, p] } else { [m, p, q] });
        }
    }
    out
}

fn room(out: &[Triangle], more: usize) -> Result<(), String> {
    if out.len().saturating_add(more) > MOST_TRIANGLES {
        return Err(format!("more than {MOST_TRIANGLES} triangles"));
    }
    Ok(())
}

/// Adds a triangle with its own normals where it has them, else its face's;
/// one without a face is left out.
fn add(out: &mut Vec<Triangle>, at: [[f32; 3]; 3], normals: [Option<[f32; 3]>; 3], uv: [[f32; 2]; 3]) -> Result<(), String> {
    add_coloured(out, at, normals, uv, [WHITE; 3])
}

fn add_coloured(out: &mut Vec<Triangle>, at: [[f32; 3]; 3], normals: [Option<[f32; 3]>; 3], uv: [[f32; 2]; 3], colour: [[f32; 3]; 3]) -> Result<(), String> {
    if at.iter().flatten().chain(uv.iter().flatten()).chain(colour.iter().flatten()).any(|x| !x.is_finite()) {
        return Err("a number in it is not finite".into());
    }
    let Some(face) = face_normal(at[0], at[1], at[2]) else { return Ok(()) };
    room(out, 1)?;
    out.push(std::array::from_fn(|k| Vertex { at: at[k], normal: normals[k].and_then(unit).unwrap_or(face), uv: uv[k], colour: colour[k] }));
    Ok(())
}

/// A Wavefront OBJ's faces. Its materials are not read.
pub(crate) fn obj(text: &str) -> Result<Vec<Triangle>, String> {
    let (mut at, mut uvs, mut normals) = (Vec::<[f32; 3]>::new(), Vec::<[f32; 2]>::new(), Vec::<[f32; 3]>::new());
    let mut out = Vec::new();
    fn floats<const N: usize>(words: &mut std::str::SplitWhitespace) -> Option<[f32; N]> {
        let mut v = [0.0; N];
        for x in &mut v {
            *x = words.next()?.parse().ok()?;
        }
        Some(v)
    }
    /// An index from 1, or from the end when below 0.
    fn pick<T: Copy>(from: &[T], word: &str) -> Option<T> {
        let i: i64 = word.parse().ok()?;
        let i = if i < 0 { (from.len() as i64).checked_add(i)? } else { i - 1 };
        from.get(usize::try_from(i).ok()?).copied()
    }
    for (k, line) in text.lines().enumerate() {
        let bad = || format!("line {} is not readable", k + 1);
        let mut words = line.split('#').next().unwrap_or("").split_whitespace();
        match words.next() {
            Some("v") => at.push(floats(&mut words).ok_or_else(bad)?),
            Some("vt") => {
                // The second one may be missing; pictures start at the top.
                let u = floats::<1>(&mut words).ok_or_else(bad)?[0];
                let v = words.next().map_or(Some(0.0), |w| w.parse().ok()).ok_or_else(bad)?;
                uvs.push([u, 1.0 - v]);
            }
            Some("vn") => normals.push(floats(&mut words).ok_or_else(bad)?),
            Some("f") => {
                let mut corners = Vec::new();
                for w in words {
                    let mut parts = w.split('/');
                    let p = pick(&at, parts.next().unwrap_or("")).ok_or_else(bad)?;
                    let uv = match parts.next() {
                        None | Some("") => [0.0; 2],
                        Some(w) => pick(&uvs, w).ok_or_else(bad)?,
                    };
                    let n = match parts.next() {
                        None | Some("") => None,
                        Some(w) => Some(pick(&normals, w).ok_or_else(bad)?),
                    };
                    corners.push((p, n, uv));
                }
                if corners.len() < 3 {
                    return Err(bad());
                }
                for i in 1..corners.len() - 1 {
                    let c = [corners[0], corners[i], corners[i + 1]];
                    add(&mut out, c.map(|c| c.0), c.map(|c| c.1), c.map(|c| c.2))?;
                }
            }
            _ => {}
        }
    }
    if out.is_empty() { Err("no faces in it".into()) } else { Ok(out) }
}

/// An STL's faces, of either kind. A binary one may begin with "solid" too,
/// so its length decides.
pub(crate) fn stl(bytes: &[u8]) -> Result<Vec<Triangle>, String> {
    let mut out = Vec::new();
    let count = bytes.get(80..84).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64);
    if let Some(n) = count.filter(|n| 84 + 50 * n == bytes.len() as u64) {
        room(&out, n as usize)?;
        for face in bytes[84..].chunks_exact(50) {
            let f = |i: usize| f32::from_le_bytes([face[4 * i], face[4 * i + 1], face[4 * i + 2], face[4 * i + 3]]);
            // The file's own normal is often wrong or 0: the corners' is used.
            add(&mut out, std::array::from_fn(|k| std::array::from_fn(|i| f(3 + 3 * k + i))), [None; 3], [[0.0; 2]; 3])?;
        }
    } else {
        let text = std::str::from_utf8(bytes).map_err(|_| "neither a whole binary STL nor text")?;
        let mut corners = Vec::<[f32; 3]>::new();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            match words.next() {
                Some("vertex") => {
                    let v: Vec<f32> = words.map_while(|w| w.parse().ok()).collect();
                    corners.push(<[f32; 3]>::try_from(v).map_err(|_| "a corner is not readable")?);
                }
                Some("endfacet") => {
                    let at = <[[f32; 3]; 3]>::try_from(std::mem::take(&mut corners)).map_err(|_| "a face without three corners")?;
                    add(&mut out, at, [None; 3], [[0.0; 2]; 3])?;
                }
                _ => {}
            }
        }
    }
    if out.is_empty() { Err("no faces in it".into()) } else { Ok(out) }
}

/// Makes a fitted model of at most `most` triangles: corners that share a cell
/// of a grid become one, on the finest grid that does. Coarse, but of any
/// model.
fn fewer(model: Vec<Triangle>, most: usize) -> Vec<Triangle> {
    if model.len() <= most {
        return model;
    }
    let cell = |v: &Vertex, n: f32| v.at.map(|x| ((x + 0.5) * n).floor() as i32);
    let kept = |t: &Triangle, n: f32| {
        let [a, b, c] = [0, 1, 2].map(|k| cell(&t[k], n));
        (a != b && b != c && c != a).then(|| {
            let mut s = [a, b, c];
            s.sort_unstable();
            (s, [a, b, c])
        })
    };
    let count = |n: u32| model.iter().filter_map(|t| kept(t, n as f32)).map(|k| k.0).collect::<std::collections::HashSet<_>>().len();
    let (mut lo, mut hi) = (2, 2048);
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if count(mid) <= most { lo = mid } else { hi = mid }
    }
    let n = lo as f32;
    // Each cell's corner: the middle of those in it.
    let mut middles = std::collections::HashMap::<[i32; 3], ([f32; 3], f32)>::new();
    for v in model.iter().flatten() {
        let m = middles.entry(cell(v, n)).or_default();
        m.0 = std::array::from_fn(|i| m.0[i] + v.at[i]);
        m.1 += 1.0;
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for t in &model {
        let Some((key, cells)) = kept(t, n) else { continue };
        if !seen.insert(key) {
            continue;
        }
        let at = cells.map(|c| middles[&c]).map(|(p, w)| p.map(|x| x / w));
        let _ = add_coloured(&mut out, at, t.map(|v| Some(v.normal)), t.map(|v| v.uv), t.map(|v| v.colour));
    }
    out
}

/// Moves a model's middle to the origin and makes its longest side one stud,
/// so one of any unit comes in at a size that can be seen.
pub(crate) fn fit(model: &mut [Triangle]) {
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for v in model.iter().flatten() {
        for i in 0..3 {
            lo[i] = lo[i].min(v.at[i]);
            hi[i] = hi[i].max(v.at[i]);
        }
    }
    let size = (0..3).map(|i| hi[i] - lo[i]).fold(0.0, f32::max);
    if !size.is_finite() || size <= 0.0 {
        return;
    }
    for v in model.iter_mut().flatten() {
        v.at = std::array::from_fn(|i| (v.at[i] - 0.5 * lo[i] - 0.5 * hi[i]) / size);
    }
}

/// The most triangles and objects a scene may have in all.
pub(crate) const MOST_IN_ALL: usize = 60_000;
pub(crate) const MOST_OBJECTS: usize = 64;
/// The header, the handles and a sphere for each object (`ssr.comp` `Props`).
pub(crate) const BOUNDS_BYTES: u64 = 16 * (9 + MOST_OBJECTS as u64);

#[derive(Clone, Debug)]
struct Object {
    name: String,
    /// The shape's word or the model's file (`model`).
    from: String,
    model: Arc<Vec<Triangle>>,
    at: [f32; 3],
    size: [f32; 3],
    /// Degrees around the world's x, y and z, in that order.
    turn: [f32; 3],
    colour: [f32; 3],
    metal: f32,
    rough: f32,
    hidden: bool,
}

struct Scene {
    objects: Vec<Object>,
    /// Up by one with every change; 0 is never used.
    version: u64,
    edit: edit::Edit,
}

static SCENE: Mutex<Scene> = Mutex::new(Scene { objects: Vec::new(), version: 1, edit: edit::Edit::NEW });
static COUNT: AtomicUsize = AtomicUsize::new(0);

fn scene() -> MutexGuard<'static, Scene> {
    SCENE.lock().unwrap_or_else(|e| e.into_inner())
}

/// How many objects there are.
pub(crate) fn count() -> usize {
    COUNT.load(Relaxed)
}

/// What a frame draws of them: how many triangles, at most `room`, and which
/// version of the scene; `None` when there is nothing.
pub(crate) struct Own {
    pub triangles: usize,
    pub version: u64,
}

pub(crate) fn frame(room: usize) -> Option<Own> {
    if count() == 0 {
        return None;
    }
    let s = scene();
    let all: usize = s.objects.iter().filter(|o| !o.hidden).map(|o| o.model.len()).sum();
    (all > 0 && all <= room).then_some(Own { triangles: all, version: s.version })
}

/// A direction or a point turned by `o`'s three angles.
fn turned(o: &Object, v: [f32; 3]) -> [f32; 3] {
    let mut v = v;
    for (axis, angle) in o.turn.iter().enumerate() {
        let (s, c) = angle.to_radians().sin_cos();
        let (a, b) = ((axis + 1) % 3, (axis + 2) % 3);
        (v[a], v[b]) = (v[a] * c - v[b] * s, v[a] * s + v[b] * c);
    }
    v
}

fn placed(o: &Object, v: &Vertex) -> ([f32; 3], [f32; 3]) {
    let p = turned(o, std::array::from_fn(|i| v.at[i] * o.size[i]));
    // A normal goes by the inverse of the size.
    let n = turned(o, std::array::from_fn(|i| v.normal[i] / o.size[i]));
    (std::array::from_fn(|i| p[i] + o.at[i]), unit(n).unwrap_or([0.0, 1.0, 0.0]))
}

/// Every object's vertices as the capture writes the engine's: six vec4
/// each (`rt/build.comp` INSERT): the clip position (none), the colour and the
/// metal, the way to the camera (none) and the roughness, the place and that
/// it has a normal and moves, the texture's place, the normal.
pub(crate) fn vertices() -> Vec<f32> {
    let s = scene();
    let mut out = Vec::new();
    for o in s.objects.iter().filter(|o| !o.hidden) {
        for v in o.model.iter().flatten() {
            let (p, n) = placed(o, v);
            out.extend([0.0; 4]);
            out.extend([o.colour[0] * v.colour[0], o.colour[1] * v.colour[1], o.colour[2] * v.colour[2], o.metal]);
            out.extend([0.0, 0.0, 0.0, o.rough]);
            out.extend([p[0], p[1], p[2], 2.0]);
            out.extend([v.uv[0], v.uv[1], 0.0, 0.0]);
            out.extend([n[0], n[1], n[2], 0.0]);
        }
    }
    out
}

/// The first triangle, the number of objects and what is drawn around the
/// selected one, its handles, then a sphere around each.
pub(crate) fn bounds(first: u32, camera: Option<edit::Camera>) -> Vec<[u32; 4]> {
    let s = scene();
    let (what, handles) = edit::handles(&s, camera);
    let mut out = vec![[first, s.objects.iter().filter(|o| !o.hidden).count() as u32, what, 0]];
    out.extend(handles.map(|h| h.map(f32::to_bits)));
    for o in s.objects.iter().filter(|o| !o.hidden) {
        let r = 0.5 * dot(o.size, o.size).sqrt();
        out.push([o.at[0], o.at[1], o.at[2], r].map(f32::to_bits));
    }
    out
}

pub(crate) const USAGE: &str = "rt prop list|clear|add ball|block|cylinder|FILE [X Y Z|here]|remove N|\
set N at|size|turn|colour X Y Z|set N metal|rough V";

fn numbers<const N: usize>(words: &[&str]) -> Result<[f32; N], String> {
    let v: Vec<f32> = words.iter().filter_map(|w| w.parse().ok()).filter(|x: &f32| x.is_finite() && x.abs() <= 1.0e6).collect();
    if v.len() != words.len() {
        return Err(USAGE.into());
    }
    <[f32; N]>::try_from(v).map_err(|_| USAGE.into())
}

const LARGEST: u64 = 512 << 20;

fn model(what: &str) -> Result<Vec<Triangle>, String> {
    Ok(match what {
        "ball" => ball(32, 64),
        "block" => block(),
        "cylinder" => cylinder(64),
        file => {
            if std::fs::metadata(file).is_ok_and(|m| m.len() > LARGEST) {
                return Err(format!("{file}: it is too large"));
            }
            let bytes = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
            let lower = file.to_lowercase();
            let mut m = if lower.ends_with(".obj") {
                obj(&String::from_utf8_lossy(&bytes))
            } else if lower.ends_with(".stl") {
                stl(&bytes)
            } else if lower.ends_with(".glb") {
                glb::read(&bytes)
            } else {
                Err("only .glb, .obj and .stl files".into())
            }
            .map_err(|e| format!("{file}: {e}"))?;
            fit(&mut m);
            fewer(m, MOST_IN_MODEL)
        }
    })
}

/// devctl `rt prop`; `camera`: where it is and which way it looks.
pub(crate) fn control(args: &[&str], camera: Option<edit::Camera>) -> Result<String, String> {
    let before = scene().objects.clone();
    match args {
        ["list"] | [] => {}
        ["clear"] => scene().objects.clear(),
        ["add", what, place @ ..] => {
            let at = match place {
                [] | ["here"] => {
                    let c = camera.ok_or("the camera is not known yet")?;
                    std::array::from_fn(|i| c.at[i] + 12.0 * c.forward[i])
                }
                p => numbers::<3>(p)?,
            };
            let m = model(what)?;
            let mut s = scene();
            if s.objects.len() >= MOST_OBJECTS {
                return Err(format!("at most {MOST_OBJECTS} objects"));
            }
            if s.objects.iter().map(|o| o.model.len()).sum::<usize>() + m.len() > MOST_IN_ALL {
                return Err(format!("more than {MOST_IN_ALL} triangles in all"));
            }
            // A file by its whole path: the next start may be from elsewhere.
            let from = std::fs::canonicalize(what).ok().and_then(|p| p.to_str().map(String::from)).filter(|_| what.contains('.')).unwrap_or_else(|| what.to_string());
            let name = edit::first_name(what);
            s.objects.push(Object { name, from, model: Arc::new(m), at, size: [4.0; 3], turn: [0.0; 3], colour: if what.contains('.') { WHITE } else { [0.8; 3] }, metal: 0.0, rough: 0.4, hidden: false });
        }
        ["remove", n] => {
            let mut s = scene();
            let i = n.parse::<usize>().ok().filter(|&i| i < s.objects.len()).ok_or("no such object")?;
            s.objects.remove(i);
        }
        ["set", n, what, v @ ..] => {
            let mut s = scene();
            let o = n.parse::<usize>().ok().and_then(|i| s.objects.get_mut(i)).ok_or("no such object")?;
            match *what {
                "at" => o.at = numbers(v)?,
                "turn" => o.turn = numbers(v)?,
                "size" => o.size = numbers::<3>(v)?.map(|x| x.clamp(0.01, 2048.0)),
                "colour" => o.colour = numbers::<3>(v)?.map(|x| x.clamp(0.0, 1.0)),
                "metal" => o.metal = numbers::<1>(v)?[0].clamp(0.0, 1.0),
                "rough" => o.rough = numbers::<1>(v)?[0].clamp(0.0, 1.0),
                _ => return Err(USAGE.into()),
            }
        }
        _ => return Err(USAGE.into()),
    }
    let mut s = scene();
    if !matches!(args, [] | ["list"]) {
        s.keep(before);
        s.changed();
    }
    let lines: Vec<String> = s
        .objects
        .iter()
        .enumerate()
        .map(|(i, o)| format!("{i} {} at {:.1?} size {:.1?} turn {:.0?} colour {:.2?} metal {:.2} rough {:.2} triangles {}", o.name, o.at, o.size, o.turn, o.colour, o.metal, o.rough, o.model.len()))
        .collect();
    Ok(if lines.is_empty() { "no objects".into() } else { lines.join("; ") })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every edge is shared by two faces that run along it opposite ways, and
    /// every face looks away from the middle, the way its normals do.
    fn closed_and_outward(shape: &[Triangle]) {
        let key = |v: &Vertex| v.at.map(|x| (x * 1e5).round() as i32);
        let mut edges = std::collections::HashMap::new();
        for t in shape {
            let n = face_normal(t[0].at, t[1].at, t[2].at).expect("a face");
            assert!(dot(n, t[0].at) > 0.0, "{t:?}");
            for k in 0..3 {
                assert!(dot(n, t[k].normal) > 0.3, "{t:?}");
                let (a, b) = (key(&t[k]), key(&t[(k + 1) % 3]));
                *edges.entry((a, b)).or_insert(0) += 1;
            }
        }
        for (&(a, b), &n) in &edges {
            assert_eq!((n, edges.get(&(b, a))), (1, Some(&1)));
        }
    }

    #[test]
    fn shapes_are_closed_and_look_outward() {
        assert_eq!(block().len(), 12);
        assert_eq!(ball(24, 48).len(), 2 * 48 * 23);
        for s in [ball(24, 48), ball(3, 3), block(), cylinder(48)] {
            closed_and_outward(&s);
        }
    }

    #[test]
    fn obj_faces() {
        let square = "v 0 0 0\nv 2 0 0\nv 2 2 0\nv 0 2 0\nvt 0 0\n";
        let a = obj(&format!("{square}f 1/1 2/1 3/1 4/1 # four\n")).unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0][0].normal, [0.0, 0.0, 1.0]);
        assert_eq!(a[0][0].uv, [0.0, 1.0]);
        assert_eq!(obj(&format!("{square}f -4/-1 -3/-1 -2/-1 -1/-1\n")).unwrap(), a);
        assert_eq!(obj(&format!("{square}vn 0 0 3\nf 1//1 2//1 3//1\n")).unwrap()[0][1].normal, [0.0, 0.0, 1.0]);
    }

    #[test]
    fn a_model_of_too_many_triangles_keeps_its_shape_and_colour() {
        let mut m = ball(128, 256);
        m.iter_mut().flatten().for_each(|v| v.colour = [0.2, 0.4, 0.6]);
        fit(&mut m);
        let few = fewer(m.clone(), 5000);
        assert!(few.len() <= 5000 && few.len() > 1500, "{}", few.len());
        for v in few.iter().flatten() {
            let r = dot(v.at, v.at).sqrt();
            assert!((r - 0.5).abs() < 0.03, "{r}");
            assert_eq!(v.colour, [0.2, 0.4, 0.6]);
        }
        assert_eq!(fewer(m.clone(), m.len()).len(), m.len());
    }

    #[test]
    fn bad_files_are_refused() {
        for t in ["", "f 1 2 3", "v 0 0 0\nf 1 1", "v 0 0 0\nf 0 0 0", "v 0 0 0\nf 9 1 1", "v 0 0 0\nf -9223372036854775808 1 1", "v a b c"] {
            assert!(obj(t).is_err(), "{t}");
        }
        assert!(obj("v nan 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3").is_err());
        assert!(stl(b"").is_err());
        assert!(stl(&[255; 90]).is_err());
        assert!(stl(b"solid\nvertex 0 0 0\nendfacet\n").is_err());
        let mut many = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf".to_string();
        many.push_str(&" 1 2 3".repeat(MOST_TRIANGLES + 1));
        assert!(obj(&many).is_err());
    }

    #[test]
    fn both_kinds_of_stl_are_the_same() {
        let text = "solid a\nfacet normal 0 0 0\nouter loop\nvertex 0 0 0\nvertex 4 0 0\nvertex 0 2 0\nendloop\nendfacet\nendsolid\n";
        let mut bin = b"solid".to_vec();
        bin.resize(80, 0);
        bin.extend(1u32.to_le_bytes());
        for x in [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 4.0, 0.0, 0.0, 0.0, 2.0, 0.0] {
            bin.extend(x.to_le_bytes());
        }
        bin.extend([0; 2]);
        let mut a = stl(text.as_bytes()).unwrap();
        assert_eq!(stl(&bin).unwrap(), a);
        fit(&mut a);
        assert_eq!(a[0].map(|v| v.at), [[-0.5, -0.25, 0.0], [0.5, -0.25, 0.0], [-0.5, 0.25, 0.0]]);
    }

    #[test]
    fn objects_are_placed_and_their_vertices_laid_out() {
        // The scene is the client's own: one test alone uses it.
        control(&["add", "block", "10", "20", "30"], None).unwrap();
        control(&["set", "0", "size", "2", "4", "6"], None).unwrap();
        control(&["set", "0", "metal", "1"], None).unwrap();
        control(&["set", "0", "rough", "0.25"], None).unwrap();
        let v = vertices();
        assert_eq!(v.len(), 12 * 3 * 24);
        for v in v.chunks_exact(24) {
            assert_eq!((v[7], v[11], v[15]), (1.0, 0.25, 2.0));
            let off = [v[12] - 10.0, v[13] - 20.0, v[14] - 30.0].map(f32::abs);
            assert_eq!(off, [1.0, 2.0, 3.0]);
        }
        let own = frame(12).unwrap();
        assert_eq!(own.triangles, 12);
        assert!(frame(11).is_none(), "no room");
        let b = bounds(77, None);
        assert_eq!(b[0], [77, 1, 0, 0]);
        assert_eq!(f32::from_bits(b[9][3]), 14.0f32.sqrt());
        control(&["set", "0", "turn", "0", "90", "0"], None).unwrap();
        assert!(frame(12).unwrap().version > own.version);
        let v = vertices();
        assert!((v[12] - 10.0).abs() > 2.9, "its long side along x now");
        for bad in [&["add", "ball", "1", "nan", "2"][..], &["add", "here"], &["set", "1", "metal", "1"], &["add", "ball"], &["set", "0", "size", "1"]] {
            assert!(control(bad, None).is_err(), "{bad:?}");
        }
        assert_eq!(control(&["clear"], None).unwrap(), "no objects");
        assert_eq!(count(), 0);
    }
}
