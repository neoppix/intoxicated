//! glTF 2.0 in its one-file form (`.glb`): the triangles of its scene where
//! its nodes put them, their normals and colours. A colour is the material's
//! times the corner's times what the material's picture shows there. Bones,
//! movements and lights are not read.
//!
//! The file comes from anywhere: every number in it is checked before use.

use super::{add_coloured, Triangle};
use serde_json::Value;

/// How deep nodes may lie in one another, and how many are looked at.
const DEEPEST: usize = 64;
const MOST_NODES: usize = 100_000;
/// The most pixels a picture may have.
const MOST_PIXELS: usize = 1 << 26;
/// The most corners all parts may have.
const MOST_CORNERS: usize = 30_000_000;

type Matrix = [[f32; 4]; 4];

const SAME: Matrix = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

struct Picture {
    wide: usize,
    high: usize,
    rgb: Vec<u8>,
}

struct Material {
    colour: [f32; 3],
    picture: Option<usize>,
    /// Which of the corners' places in pictures it takes.
    set: usize,
}

struct File<'a> {
    json: Value,
    bin: &'a [u8],
    materials: Vec<Material>,
    pictures: Vec<Option<Picture>>,
    corners: usize,
    nodes: usize,
}

fn index(v: &Value) -> Option<usize> {
    v.as_u64().and_then(|v| usize::try_from(v).ok())
}

/// A light's share as the screen's colours have it.
fn to_screen(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    // (The curve's end is a hair below 1.)
    if v >= 1.0 { 1.0 } else if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

/// Columns, as glTF has them.
fn times(a: &Matrix, b: &Matrix) -> Matrix {
    std::array::from_fn(|c| std::array::from_fn(|r| (0..4).map(|k| a[k][r] * b[c][k]).sum()))
}

fn floats<const N: usize>(v: &Value) -> Option<[f32; N]> {
    let a = v.as_array().filter(|a| a.len() == N)?;
    let mut out = [0.0; N];
    for (o, v) in out.iter_mut().zip(a) {
        *o = v.as_f64()? as f32;
    }
    Some(out)
}

fn matrix_of(node: &Value) -> Matrix {
    if let Some(m) = floats::<16>(&node["matrix"]) {
        return std::array::from_fn(|c| std::array::from_fn(|r| m[4 * c + r]));
    }
    let t = floats::<3>(&node["translation"]).unwrap_or([0.0; 3]);
    let [x, y, z, w] = floats::<4>(&node["rotation"]).unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let s = floats::<3>(&node["scale"]).unwrap_or([1.0; 3]);
    let turn = [
        [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y + z * w), 2.0 * (x * z - y * w)],
        [2.0 * (x * y - z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z + x * w)],
        [2.0 * (x * z + y * w), 2.0 * (y * z - x * w), 1.0 - 2.0 * (x * x + y * y)],
    ];
    let column = |c: usize| [turn[c][0] * s[c], turn[c][1] * s[c], turn[c][2] * s[c], 0.0];
    [column(0), column(1), column(2), [t[0], t[1], t[2], 1.0]]
}

fn png(bytes: &[u8]) -> Option<Picture> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::normalize_to_color8());
    let mut r = d.read_info().ok()?;
    let (w, h) = (r.info().width as usize, r.info().height as usize);
    if w.checked_mul(h)? > MOST_PIXELS {
        return None;
    }
    let mut all = vec![0; r.output_buffer_size()?];
    let info = r.next_frame(&mut all).ok()?;
    let step = info.color_type.samples();
    let rgb = all.get(..info.buffer_size())?.chunks_exact(step).flat_map(|p| if step < 3 { [p[0]; 3] } else { [p[0], p[1], p[2]] }).collect();
    Some(Picture { wide: w, high: h, rgb })
}

fn jpeg(bytes: &[u8]) -> Option<Picture> {
    use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    let how = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB).set_max_width(16384).set_max_height(16384);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), how);
    d.decode_headers().ok()?;
    let (w, h) = d.dimensions()?;
    if w.checked_mul(h)? > MOST_PIXELS {
        return None;
    }
    Some(Picture { wide: w, high: h, rgb: d.decode().ok()? })
}

impl Picture {
    /// The colour at a place in it, which repeats past its edges.
    fn at(&self, uv: [f32; 2]) -> [f32; 3] {
        let place = |v: f32, n: usize| ((v.rem_euclid(1.0) * n as f32) as usize).min(n.saturating_sub(1));
        let i = 3 * (place(uv[1], self.high) * self.wide + place(uv[0], self.wide));
        self.rgb.get(i..i + 3).map_or([1.0; 3], |p| [p[0], p[1], p[2]].map(|v| v as f32 / 255.0))
    }
}

impl<'a> File<'a> {
    fn view(&self, i: usize) -> Option<(&'a [u8], usize)> {
        let v = &self.json["bufferViews"][i];
        // The first buffer is the file's own; others lie beside it.
        if index(&v["buffer"])? != 0 {
            return None;
        }
        let from = index(&v["byteOffset"]).unwrap_or(0);
        let to = from.checked_add(index(&v["byteLength"])?)?;
        Some((self.bin.get(from..to)?, index(&v["byteStride"]).unwrap_or(0)))
    }

    /// The numbers of an accessor, `N` for each entry; missing ones are 1.
    fn numbers<const N: usize>(&self, accessor: &Value) -> Option<Vec<[f32; N]>> {
        let a = &self.json["accessors"][index(accessor)?];
        if !a["sparse"].is_null() {
            return None;
        }
        let parts = match a["type"].as_str()? {
            "SCALAR" => 1,
            "VEC2" => 2,
            "VEC3" => 3,
            "VEC4" => 4,
            _ => return None,
        };
        let kind = a["componentType"].as_u64()?;
        let long = match kind {
            5120 | 5121 => 1,
            5122 | 5123 => 2,
            5125 | 5126 => 4,
            _ => return None,
        };
        let count = index(&a["count"])?;
        let (bytes, stride) = self.view(index(&a["bufferView"])?)?;
        let bytes = bytes.get(index(&a["byteOffset"]).unwrap_or(0)..)?;
        let stride = if stride == 0 { parts * long } else { stride };
        if count == 0 || count > MOST_CORNERS || stride.checked_mul(count - 1)?.checked_add(parts * long)? > bytes.len() {
            return None;
        }
        let whole = a["normalized"].as_bool().unwrap_or(false);
        let one = |b: &[u8]| -> f32 {
            let (v, most) = match kind {
                5120 => (b[0] as i8 as f32, 127.0),
                5121 => (b[0] as f32, 255.0),
                5122 => (i16::from_le_bytes([b[0], b[1]]) as f32, 32767.0),
                5123 => (u16::from_le_bytes([b[0], b[1]]) as f32, 65535.0),
                5125 => (u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32, 1.0),
                _ => return f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            };
            if whole { (v / most).max(-1.0) } else { v }
        };
        Some((0..count).map(|i| std::array::from_fn(|k| if k < parts { one(&bytes[i * stride + k * long..]) } else { 1.0 })).collect())
    }

    fn corner_list(&self, accessor: &Value) -> Option<Vec<usize>> {
        let a = &self.json["accessors"][index(accessor)?];
        let long = match a["componentType"].as_u64()? {
            5121 => 1,
            5123 => 2,
            5125 => 4,
            _ => return None,
        };
        let count = index(&a["count"]).filter(|n| *n <= MOST_CORNERS)?;
        let (bytes, _) = self.view(index(&a["bufferView"])?)?;
        let from = index(&a["byteOffset"]).unwrap_or(0);
        let bytes = bytes.get(from..from.checked_add(count * long)?)?;
        Some(bytes.chunks_exact(long).map(|b| b.iter().rev().fold(0, |v, b| v << 8 | *b as usize)).collect())
    }

    fn material(&self, m: &Value) -> Material {
        let p = &m["pbrMetallicRoughness"];
        // An older way to say the same, still common.
        let old = &m["extensions"]["KHR_materials_pbrSpecularGlossiness"];
        let (factor, picture) = if p["baseColorTexture"].is_null() && old.is_object() {
            (&old["diffuseFactor"], &old["diffuseTexture"])
        } else {
            (&p["baseColorFactor"], &p["baseColorTexture"])
        };
        let mut c = floats::<4>(factor).unwrap_or([1.0; 4]);
        // What gives off light has often no colour but that.
        if let Some(e) = floats::<3>(&m["emissiveFactor"]) {
            for i in 0..3 {
                c[i] = c[i].max(e[i]);
            }
        }
        let texture = index(&picture["index"]).map(|i| &self.json["textures"][i]);
        Material { colour: [c[0], c[1], c[2]].map(to_screen), picture: texture.and_then(|t| index(&t["source"])), set: index(&picture["texCoord"]).unwrap_or(0) }
    }

    fn picture(&self, i: usize) -> Option<Picture> {
        let bytes = self.view(index(&self.json["images"][i]["bufferView"])?)?.0;
        if bytes.starts_with(b"\x89PNG") { png(bytes) } else { jpeg(bytes) }
    }

    fn part(&mut self, p: &Value, m: &Matrix, out: &mut Vec<Triangle>) -> Result<(), String> {
        let kind = p["mode"].as_u64().unwrap_or(4);
        if !(4..=6).contains(&kind) {
            return Ok(()); // Points and lines.
        }
        let bad = || "a part of it is not readable".to_string();
        let at: Vec<[f32; 3]> = self.numbers(&p["attributes"]["POSITION"]).ok_or_else(bad)?;
        let normals: Option<Vec<[f32; 3]>> = self.numbers(&p["attributes"]["NORMAL"]);
        let tints: Option<Vec<[f32; 3]>> = self.numbers(&p["attributes"]["COLOR_0"]);
        let plain = Material { colour: [1.0; 3], picture: None, set: 0 };
        let material = index(&p["material"]).and_then(|i| self.materials.get(i)).unwrap_or(&plain);
        let uvs: Option<Vec<[f32; 2]>> = self.numbers(&p["attributes"][format!("TEXCOORD_{}", material.set)]);
        let picture = material.picture.and_then(|i| self.pictures.get(i)?.as_ref());
        let list = if p["indices"].is_null() { (0..at.len()).collect() } else { self.corner_list(&p["indices"]).ok_or_else(bad)? };
        self.corners = self.corners.saturating_add(list.len());
        if self.corners > MOST_CORNERS {
            return Err("it is too large".into());
        }
        let point = |v: [f32; 3], w: f32| -> [f32; 3] { std::array::from_fn(|r| m[0][r] * v[0] + m[1][r] * v[1] + m[2][r] * v[2] + m[3][r] * w) };
        // Normals go by the cofactors, which also turn them with a mirror.
        let c = |a: usize, b: usize| super::cross([m[a][0], m[a][1], m[a][2]], [m[b][0], m[b][1], m[b][2]]);
        let (cx, cy, cz) = (c(1, 2), c(2, 0), c(0, 1));
        let mirrored = super::dot([m[0][0], m[0][1], m[0][2]], cx) < 0.0;
        let faces: Box<dyn Iterator<Item = [usize; 3]>> = match kind {
            4 => Box::new(list.chunks_exact(3).map(|c| [c[0], c[1], c[2]])),
            5 => Box::new(list.windows(3).enumerate().map(|(i, c)| if i % 2 == 0 { [c[0], c[1], c[2]] } else { [c[1], c[0], c[2]] })),
            _ => Box::new(list.get(1..).unwrap_or(&[]).windows(2).map(|c| [list[0], c[0], c[1]])),
        };
        for mut f in faces {
            if f.iter().any(|i| *i >= at.len()) {
                return Err(bad());
            }
            if mirrored {
                f.swap(1, 2);
            }
            let uv = f.map(|i| uvs.as_ref().and_then(|u| u.get(i)).copied().unwrap_or([0.0; 2]));
            let mid: [f32; 2] = std::array::from_fn(|k| (uv[0][k] + uv[1][k] + uv[2][k]) / 3.0);
            let colour = std::array::from_fn(|k| {
                let tint = tints.as_ref().and_then(|t| t.get(f[k])).map_or([1.0; 3], |t| t.map(to_screen));
                // A little inside, or a corner on the edge between two of
                // the picture's fields took the wrong one.
                let seen = picture.map_or([1.0; 3], |p| p.at(std::array::from_fn(|a| uv[k][a] + 0.1 * (mid[a] - uv[k][a]))));
                std::array::from_fn(|c| material.colour[c] * tint[c] * seen[c])
            });
            let normal = f.map(|i| normals.as_ref()?.get(i).map(|n| std::array::from_fn(|r| cx[r] * n[0] + cy[r] * n[1] + cz[r] * n[2])));
            add_coloured(out, f.map(|i| point(at[i], 1.0)), normal, uv, colour)?;
        }
        Ok(())
    }

    fn node(&mut self, i: usize, above: &Matrix, deep: usize, out: &mut Vec<Triangle>) -> Result<(), String> {
        self.nodes += 1;
        if deep > DEEPEST || self.nodes > MOST_NODES {
            return Err("its parts lie in one another without an end".into());
        }
        let node = self.json["nodes"][i].clone();
        let m = times(above, &matrix_of(&node));
        if let Some(mesh) = index(&node["mesh"]) {
            let parts = self.json["meshes"][mesh]["primitives"].clone();
            // One with bones stands where the bones are, not where it hangs.
            let place = if node["skin"].is_null() { m } else { SAME };
            for p in parts.as_array().into_iter().flatten() {
                self.part(p, &place, out)?;
            }
        }
        for child in node["children"].as_array().into_iter().flatten() {
            self.node(index(child).ok_or("a node is not readable")?, &m, deep + 1, out)?;
        }
        Ok(())
    }
}

pub(crate) fn read(bytes: &[u8]) -> Result<Vec<Triangle>, String> {
    let word = |i: usize| bytes.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if !bytes.starts_with(b"glTF") {
        return Err("no GLB file".into());
    }
    if word(4) != Some(2) {
        return Err("an old kind of GLB, only version 2 can be read".into());
    }
    let (mut json, mut bin, mut at) = (None, &[][..], 12);
    while let (Some(long), Some(kind)) = (word(at), word(at + 4)) {
        let to = (at + 8).checked_add(long as usize).ok_or("it is cut short")?;
        let part = bytes.get(at + 8..to).ok_or("it is cut short")?;
        match kind {
            0x4e4f_534a if json.is_none() => json = Some(serde_json::from_slice::<Value>(part).map_err(|e| format!("its description is not readable: {e}"))?),
            0x004e_4942 if bin.is_empty() => bin = part,
            _ => {}
        }
        at = to;
    }
    let json = json.ok_or("it has no description")?;
    // Packed corners cannot be read without what packed them.
    const KNOWN: [&str; 5] = ["KHR_materials_pbrSpecularGlossiness", "KHR_materials_unlit", "KHR_mesh_quantization", "KHR_texture_transform", "KHR_materials_emissive_strength"];
    for e in json["extensionsRequired"].as_array().into_iter().flatten() {
        let e = e.as_str().unwrap_or("?");
        if e.contains("draco") || e.contains("meshopt") {
            return Err("it is compressed: save it without compression".into());
        }
        if !KNOWN.contains(&e) && !e.starts_with("KHR_materials") {
            println!("[android] build tools: the model asks for {e}, which is left out");
        }
    }
    let mut f = File { json, bin, materials: Vec::new(), pictures: Vec::new(), corners: 0, nodes: 0 };
    f.materials = f.json["materials"].as_array().into_iter().flatten().map(|m| f.material(m)).collect();
    let used = |i: usize| f.materials.iter().any(|m| m.picture == Some(i));
    let images = f.json["images"].as_array().map_or(0, Vec::len);
    f.pictures = (0..images).map(|i| if used(i) { f.picture(i) } else { None }).collect();
    let scene = index(&f.json["scene"]).unwrap_or(0);
    let mut roots: Vec<usize> = f.json["scenes"][scene]["nodes"].as_array().into_iter().flatten().filter_map(index).collect();
    if roots.is_empty() {
        roots = (0..f.json["nodes"].as_array().map_or(0, Vec::len)).collect();
    }
    let mut out = Vec::new();
    for r in roots {
        f.node(r, &SAME, 0, &mut out)?;
    }
    if out.is_empty() { Err("no faces in it".into()) } else { Ok(out) }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub(in super::super) fn file(json: &Value, bin: &[u8]) -> Vec<u8> {
        let mut j = json.to_string().into_bytes();
        j.resize(j.len().next_multiple_of(4), b' ');
        let mut out = b"glTF".to_vec();
        for w in [2, (28 + j.len() + bin.len()) as u32, j.len() as u32, 0x4e4f_534a] {
            out.extend(w.to_le_bytes());
        }
        out.extend(j);
        out.extend((bin.len() as u32).to_le_bytes());
        out.extend(0x004e_4942u32.to_le_bytes());
        out.extend(bin);
        out
    }

    /// A red triangle on the floor, looking up, in a node of its own.
    pub(in super::super) fn triangle(node: Value) -> (Value, Vec<u8>) {
        let mut bin: Vec<u8> = [0.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        bin.extend([0u16, 1, 2, 0].iter().flat_map(|v| v.to_le_bytes()));
        let json = json!({
            "asset": { "version": "2.0" }, "scene": 0, "scenes": [{ "nodes": [0] }], "nodes": [node],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1, "material": 0 }] }],
            "materials": [{ "pbrMetallicRoughness": { "baseColorFactor": [1.0, 0.0, 0.0, 1.0] } }],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR" }],
            "bufferViews": [{ "buffer": 0, "byteLength": 36 }, { "buffer": 0, "byteOffset": 36, "byteLength": 6 }],
            "buffers": [{ "byteLength": bin.len() }]
        });
        (json, bin)
    }

    #[test]
    fn a_part_stands_where_its_node_puts_it_in_its_colour() {
        let (j, b) = triangle(json!({ "mesh": 0, "translation": [10, 0, 0], "scale": [2, 2, 2] }));
        let t = read(&file(&j, &b)).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].map(|v| v.at), [[10.0, 0.0, 0.0], [10.0, 0.0, 2.0], [12.0, 0.0, 0.0]]);
        assert_eq!((t[0][0].colour, t[0][0].normal), ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]));
        // Mirrored, it still looks up.
        let (j, b) = triangle(json!({ "mesh": 0, "scale": [-1, 1, 1] }));
        assert_eq!(read(&file(&j, &b)).unwrap()[0][0].normal, [0.0, 1.0, 0.0]);
        // A quarter round x: up becomes south.
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let (j, b) = triangle(json!({ "mesh": 0, "rotation": [h, 0, 0, h] }));
        assert!(read(&file(&j, &b)).unwrap()[0][0].normal[2] > 0.999);
    }

    #[test]
    fn a_picture_gives_the_corners_their_colours() {
        let (mut j, mut b) = triangle(json!({ "mesh": 0 }));
        let from = b.len();
        // Left half green, right half blue.
        let mut pic = Vec::new();
        let mut e = png::Encoder::new(&mut pic, 2, 1);
        e.set_color(png::ColorType::Rgb);
        e.write_header().unwrap().write_image_data(&[0, 255, 0, 0, 0, 255]).unwrap();
        b.extend([0.1f32, 0.5, 0.2, 0.5, 0.9, 0.5].iter().flat_map(|v| v.to_le_bytes()));
        b.extend(&pic);
        j["bufferViews"].as_array_mut().unwrap().extend([json!({ "buffer": 0, "byteOffset": from, "byteLength": 24 }), json!({ "buffer": 0, "byteOffset": from + 24, "byteLength": pic.len() })]);
        j["accessors"].as_array_mut().unwrap().push(json!({ "bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2" }));
        j["meshes"][0]["primitives"][0]["attributes"]["TEXCOORD_0"] = json!(2);
        j["images"] = json!([{ "bufferView": 3, "mimeType": "image/png" }]);
        j["textures"] = json!([{ "source": 0 }]);
        j["materials"] = json!([{ "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } } }]);
        let t = read(&file(&j, &b)).unwrap();
        assert_eq!(t[0].map(|v| v.colour), [[0.0, 1.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
    }

    #[test]
    fn broken_files_are_refused_and_nothing_else_happens() {
        let (j, b) = triangle(json!({ "mesh": 0 }));
        let good = file(&j, &b);
        assert!(read(&good).is_ok());
        for cut in 0..good.len() {
            let _ = read(&good[..cut]);
        }
        // Every byte of it wrong once.
        for i in 0..good.len() {
            for with in [0u8, 0xff, b'9'] {
                let mut f = good.clone();
                f[i] = with;
                let _ = read(&f);
            }
        }
        let (mut j, b) = triangle(json!({ "mesh": 0, "children": [0] }));
        assert!(read(&file(&j, &b)).is_err_and(|e| e.contains("without an end")));
        j["nodes"][0]["children"] = json!([]);
        j["accessors"][0]["count"] = json!(u64::MAX);
        assert!(read(&file(&j, &b)).is_err());
        j["extensionsRequired"] = json!(["KHR_draco_mesh_compression"]);
        assert!(read(&file(&j, &b)).is_err_and(|e| e.contains("compressed")));
    }
}
