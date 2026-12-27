//! The owner's own objects in the scene (the build tools): their shapes, and
//! models read from files. Only triangles are made here; nothing of the game
//! is read or changed.
//!
//! Files come from anywhere, so every count and index in them is checked, and
//! a model over [`MOST_TRIANGLES`] is refused.

/// The most triangles one model may have.
pub(crate) const MOST_TRIANGLES: usize = 200_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Vertex {
    pub at: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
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
        Vertex { at: n.map(|x| 0.5 * x), normal: n, uv: [u, v] }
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
                uv: [0.5 + 0.5 * a, 0.5 - 0.5 * b],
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
            uv: [u as f32 / sides as f32, 0.5 - y],
        };
        let (a, b, c, d) = (side(p, 0.5, s), side(q, 0.5, s + 1), side(q, -0.5, s + 1), side(p, -0.5, s));
        out.push([a, b, c]);
        out.push([a, c, d]);
        for y in [0.5f32, -0.5] {
            let cap = |c: [f32; 2]| Vertex {
                at: [0.5 * c[0], y, 0.5 * c[1]],
                normal: [0.0, 2.0 * y, 0.0],
                uv: [0.5 + 0.5 * c[0], 0.5 + 0.5 * c[1]],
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
    if at.iter().flatten().chain(uv.iter().flatten()).any(|x| !x.is_finite()) {
        return Err("a number in it is not finite".into());
    }
    let Some(face) = face_normal(at[0], at[1], at[2]) else { return Ok(()) };
    room(out, 1)?;
    out.push(std::array::from_fn(|k| Vertex { at: at[k], normal: normals[k].and_then(unit).unwrap_or(face), uv: uv[k] }));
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
}
