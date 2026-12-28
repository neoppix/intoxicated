//! The engine's SPIR-V, as it is handed to `vkCreateShaderModule`: read to
//! tell vertex shaders from the rest, and changed in one way only, so that
//! the scene's geometry, its base colour and its place in the world can be
//! captured with transform feedback.
//!
//! # The change
//!
//! A vertex shader that writes `gl_Position` (`BuiltIn Position`, a member
//! of the `gl_PerVertex` block or a variable of its own) gets:
//!
//! * `OpCapability TransformFeedback`, when it lacks it;
//! * `OpExecutionMode <entry> Xfb` on its vertex entry point;
//! * `XfbBuffer 0` and `XfbStride 64` on the output variable that holds the
//!   position, and `Offset 0` on the position itself;
//! * `XfbBuffer 0`, `XfbStride 64` and `Offset 16` on its colour output,
//!   and `Offset 32` on its camera vector output;
//! * an output of ours, `Offset 48`, at a location the shader does not use,
//!   holding the vertex's world position (w: 1 for a static vertex, 0 for
//!   one placed by bones), stored right after the shader computes its
//!   camera vector from it: one constant, one variable and one vector are
//!   added, and the entry point's interface names the variable. The fragment
//!   shader never reads it.
//!
//! The colour output is the `vec4` output, of the lowest location, whose
//! value comes from the vertex input at location 2: that is where the
//! engine's shaders take their vertex colour, and what they pass on as the
//! colour (times the colour of the instance or the bone, for the shaders
//! that have one). The camera vector is the output that holds the camera's
//! position (from a uniform block) minus the vertex's position in the world
//! (from the position input): the engine's lit shaders pass it on for their
//! lighting. With the world position it gives the camera's position, and it
//! ties the clip-space positions to a space with true angles, from which the
//! real projection is worked out (see `build.comp`). A shader without both
//! is taken not to be lit world geometry and is left as it came, so it is
//! never captured: in Timebomb Duels' lobby those are the particle and
//! billboard shaders (camera-facing quads), the sky and a shader that
//! outputs only a position.
//!
//! No instruction of the shader's own is changed or removed. While transform
//! feedback is not active the decorations have no effect at all, and while
//! it is, the outputs are written to our buffer as well as passed on; what
//! is rasterised is the same. A module of any other shape (no vertex entry
//! point, two of them, no position output, a position already captured, no
//! free location, a module that is not SPIR-V) is left as it came too.

use std::collections::{HashMap, HashSet};

/// The first word of every SPIR-V module.
pub(crate) const MAGIC: u32 = 0x0723_0203;

const OP_EXT_INST_IMPORT: u16 = 11;
const OP_EXT_INST: u16 = 12;
const OP_ENTRY_POINT: u16 = 15;
const OP_EXECUTION_MODE: u16 = 16;
const OP_CAPABILITY: u16 = 17;
const OP_TYPE_INT: u16 = 21;
const OP_TYPE_FLOAT: u16 = 22;
const OP_TYPE_VECTOR: u16 = 23;
const OP_TYPE_MATRIX: u16 = 24;
const OP_TYPE_ARRAY: u16 = 28;
const OP_TYPE_STRUCT: u16 = 30;
const OP_TYPE_POINTER: u16 = 32;
const OP_CONSTANT: u16 = 43;
const OP_FUNCTION: u16 = 54;
const OP_FUNCTION_END: u16 = 56;
const OP_VARIABLE: u16 = 59;
const OP_LOAD: u16 = 61;
const OP_STORE: u16 = 62;
const OP_ACCESS_CHAIN: u16 = 65;
const OP_IN_BOUNDS_ACCESS_CHAIN: u16 = 66;
const OP_PTR_ACCESS_CHAIN: u16 = 67;
const OP_VECTOR_SHUFFLE: u16 = 79;
const OP_COMPOSITE_CONSTRUCT: u16 = 80;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_COMPOSITE_INSERT: u16 = 82;
const OP_F_SUB: u16 = 131;
const OP_DECORATE: u16 = 71;
const OP_MEMBER_DECORATE: u16 = 72;
const OP_EXECUTION_MODE_ID: u16 = 331;

const DECORATION_BUILTIN: u32 = 11;
const DECORATION_LOCATION: u32 = 30;
const DECORATION_OFFSET: u32 = 35;
const DECORATION_XFB_BUFFER: u32 = 36;
const DECORATION_XFB_STRIDE: u32 = 37;
const BUILTIN_POSITION: u32 = 0;
const EXECUTION_MODE_XFB: u32 = 11;
const CAPABILITY_TRANSFORM_FEEDBACK: u32 = 53;
const STORAGE_INPUT: u32 = 1;
const STORAGE_OUTPUT: u32 = 3;
pub(crate) const MODEL_VERTEX: u32 = 0;
const MODEL_FRAGMENT: u32 = 4;

/// Bytes per captured vertex: the clip-space position, the colour, the
/// camera vector, the world position.
pub(crate) const STRIDE: u32 = 96;
/// Where the colour, the camera vector and the world position are in a
/// captured vertex.
pub(crate) const COLOUR_OFFSET: u32 = 16;
pub(crate) const CAMERA_OFFSET: u32 = 32;
pub(crate) const WORLD_OFFSET: u32 = 48;
/// Where the texture coordinates are (when the shader has them).
pub(crate) const UV_OFFSET: u32 = 64;
/// Where the row of the studs' picture the surface takes is (the third
/// component of its studs output, see `studs_output`).
pub(crate) const STUDS_OFFSET: u32 = 72;
/// Where the tint of a surface's own pictures is (see `tint_output`): red,
/// green and blue, 0 to 255 each, as one whole number, red lowest.
pub(crate) const TINT_OFFSET: u32 = 76;
/// Where the vertex normal in the world is (when the shader has one).
pub(crate) const NORMAL_OFFSET: u32 = 80;
/// The vertex input the engine's shaders take their texture coordinates
/// from.
const UV_INPUT_LOCATION: u32 = 4;
/// Output locations a vertex shader can use on the GPUs this runs on
/// (`maxVertexOutputComponents` 128 on NVIDIA).
const OUTPUT_LOCATIONS: u32 = 32;
/// The vertex input the engine's shaders take their vertex colour from.
const COLOUR_INPUT_LOCATION: u32 = 2;

/// One instruction: where it starts in the module and its opcode.
#[derive(Clone, Copy, Debug)]
struct Inst {
    at: usize,
    op: u16,
    len: usize,
}

/// The instructions of a module, after its five-word header, or why it is
/// not one.
fn instructions(words: &[u32]) -> Result<Vec<Inst>, &'static str> {
    if words.len() < 5 || words[0] != MAGIC {
        return Err("not SPIR-V");
    }
    let mut out = Vec::new();
    let mut at = 5;
    while at < words.len() {
        let len = (words[at] >> 16) as usize;
        if len == 0 || at + len > words.len() {
            return Err("a malformed instruction");
        }
        out.push(Inst { at, op: (words[at] & 0xffff) as u16, len });
        at += len;
    }
    Ok(out)
}

/// What a module is, for the dump and the capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    /// The execution model of each entry point.
    pub models: Vec<u32>,
    /// Whether it writes `BuiltIn Position` (declares it, strictly).
    pub position: bool,
}

pub(crate) fn summary(words: &[u32]) -> Summary {
    let Ok(list) = instructions(words) else { return Summary::default() };
    let mut s = Summary::default();
    for i in &list {
        let w = &words[i.at..i.at + i.len];
        match i.op {
            OP_ENTRY_POINT if i.len >= 3 => s.models.push(w[1]),
            OP_DECORATE if i.len >= 4 && w[2] == DECORATION_BUILTIN && w[3] == BUILTIN_POSITION => s.position = true,
            OP_MEMBER_DECORATE if i.len >= 5 && w[3] == DECORATION_BUILTIN && w[4] == BUILTIN_POSITION => s.position = true,
            _ => {}
        }
    }
    s
}

/// Where the position is.
enum Position {
    /// Member `member` of the block type `block`, in the output `var`.
    Member { block: u32, member: u32, var: u32 },
    /// The output variable `var` itself.
    Variable { var: u32 },
}

/// The module with the position captured to transform feedback buffer 0, or
/// why it is left as it is.
pub(crate) fn instrument_vertex(words: &[u32]) -> Result<Vec<u32>, &'static str> {
    let list = instructions(words)?;
    let w = |i: &Inst| &words[i.at..i.at + i.len];
    let entries: Vec<&Inst> = list.iter().filter(|i| i.op == OP_ENTRY_POINT).collect();
    let vertex: Vec<&Inst> = entries.iter().copied().filter(|i| i.len >= 3 && w(i)[1] == MODEL_VERTEX).collect();
    let entry = match (vertex.as_slice(), entries.len()) {
        ([one], 1) => w(one)[2],
        ([], _) => return Err("no vertex entry point"),
        _ => return Err("more than one entry point"),
    };
    if list.iter().any(|i| i.op == OP_EXECUTION_MODE && i.len >= 3 && w(i)[2] == EXECUTION_MODE_XFB) {
        return Err("it already declares Xfb");
    }
    if list.iter().any(|i| {
        let x = w(i);
        i.op == OP_DECORATE
            && i.len >= 3
            && (matches!(x[2], DECORATION_XFB_BUFFER | DECORATION_XFB_STRIDE)
                || (x[2] == DECORATION_OFFSET && is_output_var(words, &list, x[1])))
    }) {
        return Err("it already has transform feedback decorations");
    }
    // The position: a decorated member of a block, or a decorated variable.
    let mut position = None;
    for i in &list {
        let x = w(i);
        if i.op == OP_MEMBER_DECORATE && i.len >= 5 && x[3] == DECORATION_BUILTIN && x[4] == BUILTIN_POSITION {
            let (block, member) = (x[1], x[2]);
            let vars = output_vars_of_struct(words, &list, block);
            match vars.as_slice() {
                [var] => position = Some(Position::Member { block, member, var: *var }),
                [] => continue,
                _ => return Err("the position block has more than one output variable"),
            }
            if list.iter().any(|j| {
                let y = w(j);
                j.op == OP_MEMBER_DECORATE && j.len >= 4 && y[1] == block && y[3] == DECORATION_OFFSET
            }) {
                return Err("the position block already has offsets");
            }
            break;
        }
        if i.op == OP_DECORATE && i.len >= 4 && x[2] == DECORATION_BUILTIN && x[3] == BUILTIN_POSITION && is_output_var(words, &list, x[1]) {
            position = Some(Position::Variable { var: x[1] });
            break;
        }
    }
    let Some(position) = position else { return Err("no position output") };
    let has_capability = list.iter().any(|i| i.op == OP_CAPABILITY && i.len >= 2 && w(i)[1] == CAPABILITY_TRANSFORM_FEEDBACK);

    // Where each addition goes, in the module's logical layout.
    let last_capability = list.iter().rposition(|i| i.op == OP_CAPABILITY).ok_or("no capability")?;
    let after_modes = list
        .iter()
        .rposition(|i| matches!(i.op, OP_EXECUTION_MODE | OP_EXECUTION_MODE_ID | OP_ENTRY_POINT))
        .ok_or("no entry point")?;
    // Decorations go after the module's last one, or, when it has none
    // other than in groups, before its first type.
    let after_decorations = list.iter().rposition(|i| matches!(i.op, OP_DECORATE | OP_MEMBER_DECORATE)).ok_or("no decorations")?;
    if !(last_capability < after_modes && after_modes < after_decorations) {
        return Err("the module is not in the logical layout");
    }
    let var = match position {
        Position::Member { var, .. } | Position::Variable { var } => var,
    };
    let mut decorations = vec![
        op(OP_DECORATE, &[var, DECORATION_XFB_BUFFER, 0]),
        op(OP_DECORATE, &[var, DECORATION_XFB_STRIDE, STRIDE]),
    ];
    decorations.push(match position {
        Position::Member { block, member, .. } => op(OP_MEMBER_DECORATE, &[block, member, DECORATION_OFFSET, 0]),
        Position::Variable { var } => op(OP_DECORATE, &[var, DECORATION_OFFSET, 0]),
    });

    // The colour and the camera vector, which lit world geometry has, and
    // an output of ours for the world position.
    let flow = Flow::new(words, &list);
    let colour = colour_output(words, &list, &flow);
    let camera = camera_vector_output(words, &list, &flow);
    // Terrain has no colour to pass on (its material's colour comes from
    // textures in the fragment shader), and some of its shaders no camera
    // vector either; it is captured without them, its world position taken
    // where it is made into the vec4 the projection multiplies.
    let terrain = is_terrain(words, &list, &flow);
    let caster = if camera.is_none() && !terrain { shadow_caster(words, &list, &flow) } else { None };
    if camera.is_none() && !terrain && caster.is_none() {
        return Err("no camera vector output (not lit world geometry)");
    }
    if colour.is_none() && !terrain && caster.is_none() {
        return Err("no colour output");
    }
    let (world, after, fixed) = match (&camera, &caster) {
        (Some(c), _) => (c.world, c.difference, c.fixed),
        (None, Some(c)) => (c.world, c.world, true),
        (None, None) => {
            let (w, at) = projected_world(words, &list, &flow).ok_or("no world position (terrain)")?;
            (w, at, true)
        }
    };
    let (float, _, vec4) = float_types(words, &list).ok_or("no float type")?;
    let vec4 = vec4.ok_or("no vec4 type")?;
    let location = free_output_location(words, &list, &flow).ok_or("no free output location for the world position")?;
    // The studs' row goes in an output of our own as well: the shader's has
    // it in a vec3, too long for the place left beside the coordinates.
    let studs = studs_output(words, &list, &flow).filter(|_| caster.is_none() && location + 1 < OUTPUT_LOCATIONS && uv_output(words, &list, &flow).is_some());
    let first_own = location + 1 + u32::from(studs.is_some());
    let tint = tint_output(words, &list, &flow).filter(|_| caster.is_none() && first_own < OUTPUT_LOCATIONS).zip(glsl(words, &list));
    let mut bound = words[3];
    let mut new_id = || {
        bound += 1;
        bound - 1
    };
    let mut globals: Vec<Vec<u32>> = Vec::new();
    let pointer = match list.iter().find(|i| i.op == OP_TYPE_POINTER && i.len >= 4 && w(i)[2] == STORAGE_OUTPUT && w(i)[3] == vec4) {
        Some(i) => w(i)[1],
        None => {
            let id = new_id();
            globals.push(op(OP_TYPE_POINTER, &[id, STORAGE_OUTPUT, vec4]));
            id
        }
    };
    // The world position's w: 1 for a static vertex, plus 2 when the normal
    // is captured too.
    // 4 more without a camera vector (FIT leaves such vertices out).
    let normal = match (&camera, colour) {
        (Some(c), Some(colour)) => normal_output(words, &list, &flow, c.output, colour),
        _ => None,
    };
    let flag = new_id();
    let flag_value = f32::from(u8::from(fixed)) + if normal.is_some() { 2.0 } else { 0.0 } + if camera.is_none() { 4.0 } else { 0.0 };
    globals.push(op(OP_CONSTANT, &[float, flag, flag_value.to_bits()]));
    let world_out = new_id();
    globals.push(op(OP_VARIABLE, &[pointer, world_out, STORAGE_OUTPUT]));
    let world4 = new_id();
    decorations.push(op(OP_DECORATE, &[world_out, DECORATION_LOCATION, location]));
    let mut captured = vec![(world_out, WORLD_OFFSET)];
    if let Some(c) = &camera {
        captured.push((c.output, CAMERA_OFFSET));
    }
    if let Some(colour) = colour {
        captured.push((colour, COLOUR_OFFSET));
    }
    // A shadow's: the part's colour, read from its instance beside the matrix.
    let part = match &caster {
        Some(_) if location + 1 >= OUTPUT_LOCATIONS => return Err("no free output location for the part's colour"),
        Some(c) => {
            let (var, chain, value) = (new_id(), new_id(), new_id());
            let four = new_id();
            let unsigned = list.iter().find(|i| i.op == OP_CONSTANT && i.len >= 4 && w(i)[2] == c.index[c.index.len() - 1]).map(|i| w(i)[1]).ok_or("no index type")?;
            globals.push(op(OP_CONSTANT, &[unsigned, four, PART_COLOUR]));
            globals.push(op(OP_VARIABLE, &[pointer, var, STORAGE_OUTPUT]));
            decorations.push(op(OP_DECORATE, &[var, DECORATION_LOCATION, location + 1]));
            captured.push((var, COLOUR_OFFSET));
            let mut a = vec![c.pointer, chain, c.block];
            a.extend_from_slice(&c.index[..c.index.len() - 1]);
            a.push(four);
            let mut code = op(OP_ACCESS_CHAIN, &a);
            code.extend(op(OP_LOAD, &[vec4, value, chain]));
            code.extend(op(OP_STORE, &[var, value]));
            Some((var, code))
        }
        None => None,
    };
    if let Some(uv) = uv_output(words, &list, &flow) {
        captured.push((uv.1, UV_OFFSET));
    }
    if let Some(n) = normal {
        captured.push((n, NORMAL_OFFSET));
    }
    let row = studs.map(|s| {
        let (pointer, var, value) = (new_id(), new_id(), new_id());
        globals.push(op(OP_TYPE_POINTER, &[pointer, STORAGE_OUTPUT, float]));
        globals.push(op(OP_VARIABLE, &[pointer, var, STORAGE_OUTPUT]));
        decorations.push(op(OP_DECORATE, &[var, DECORATION_LOCATION, location + 1]));
        captured.push((var, STUDS_OFFSET));
        (s, var, value)
    });
    let tint = tint.map(|(t, glsl)| {
        let (pointer, var) = (new_id(), new_id());
        globals.push(op(OP_TYPE_POINTER, &[pointer, STORAGE_OUTPUT, float]));
        globals.push(op(OP_VARIABLE, &[pointer, var, STORAGE_OUTPUT]));
        decorations.push(op(OP_DECORATE, &[var, DECORATION_LOCATION, first_own]));
        captured.push((var, TINT_OFFSET));
        let mut constant = |v: f32| {
            let id = new_id();
            globals.push(op(OP_CONSTANT, &[float, id, v.to_bits()]));
            id
        };
        let [zero, one, half, most] = [0.0, 1.0, 0.5, 255.0].map(&mut constant);
        let places = [1.0, 256.0, 65536.0].map(&mut constant);
        // floor(clamp(c, 0, 1) * 255 + 0.5) of each, times its place, summed.
        let mut code = Vec::new();
        let mut sum = zero;
        for (k, place) in places.into_iter().enumerate() {
            let [c, held, scaled, up, whole, put, next] = [(); 7].map(|()| new_id());
            code.extend(op(OP_COMPOSITE_EXTRACT, &[float, c, t.value, k as u32]));
            code.extend(op(OP_EXT_INST, &[float, held, glsl, GLSL_CLAMP, c, zero, one]));
            code.extend(op(OP_F_MUL, &[float, scaled, held, most]));
            code.extend(op(OP_F_ADD, &[float, up, scaled, half]));
            code.extend(op(OP_EXT_INST, &[float, whole, glsl, GLSL_FLOOR, up]));
            code.extend(op(OP_F_MUL, &[float, put, whole, place]));
            code.extend(op(OP_F_ADD, &[float, next, sum, put]));
            sum = next;
        }
        code.extend(op(OP_STORE, &[var, sum]));
        (t.store, var, code)
    });
    for (v, offset) in captured {
        decorations.push(op(OP_DECORATE, &[v, DECORATION_XFB_BUFFER, 0]));
        decorations.push(op(OP_DECORATE, &[v, DECORATION_XFB_STRIDE, STRIDE]));
        decorations.push(op(OP_DECORATE, &[v, DECORATION_OFFSET, offset]));
    }
    let first_function = list.iter().position(|i| i.op == OP_FUNCTION).ok_or("no function")?;
    if first_function <= after_decorations {
        return Err("the module is not in the logical layout");
    }

    let mut out = Vec::with_capacity(words.len() + 64);
    out.extend_from_slice(&words[..5]);
    out[3] = bound;
    for (n, i) in list.iter().enumerate() {
        if n == first_function {
            for g in &globals {
                out.extend_from_slice(g);
            }
        }
        if i.op == OP_ENTRY_POINT && w(i)[2] == entry {
            // Our output joins the entry point's interface.
            let mut e = w(i).to_vec();
            e.push(world_out);
            e.extend(row.iter().map(|r| r.1));
            e.extend(tint.iter().map(|t| t.1));
            e.extend(part.iter().map(|p| p.0));
            e[0] = ((e.len() as u32) << 16) | OP_ENTRY_POINT as u32;
            out.extend(e);
        } else {
            out.extend_from_slice(w(i));
        }
        if let Some((s, var, value)) = row.as_ref().filter(|r| r.0.store == n) {
            out.extend(op(OP_COMPOSITE_EXTRACT, &[float, *value, s.value, 2]));
            out.extend(op(OP_STORE, &[*var, *value]));
        }
        if let Some((_, _, code)) = tint.as_ref().filter(|t| t.0 == n) {
            out.extend_from_slice(code);
        }
        if matches!(i.op, OP_F_SUB | OP_COMPOSITE_CONSTRUCT) && i.len >= 3 && w(i)[2] == after {
            // Right after the camera vector (or the projected position) is
            // computed, in the same block: the world position it was
            // computed from, and whether static.
            out.extend(op(OP_COMPOSITE_CONSTRUCT, &[vec4, world4, world, flag]));
            out.extend(op(OP_STORE, &[world_out, world4]));
            if let Some((_, code)) = &part {
                out.extend_from_slice(code);
            }
        }
        if n == last_capability && !has_capability {
            out.extend(op(OP_CAPABILITY, &[CAPABILITY_TRANSFORM_FEEDBACK]));
        }
        if n == after_modes {
            out.extend(op(OP_EXECUTION_MODE, &[entry, EXECUTION_MODE_XFB]));
        }
        if n == after_decorations {
            for d in &decorations {
                out.extend_from_slice(d);
            }
        }
    }
    Ok(out)
}

/// The ids of the 32-bit float type and of its 3- and 4-vectors.
fn float_types(words: &[u32], list: &[Inst]) -> Option<(u32, Option<u32>, Option<u32>)> {
    let float = list.iter().find(|i| i.op == OP_TYPE_FLOAT && i.len >= 3 && words[i.at + 2] == 32).map(|i| words[i.at + 1])?;
    let vec = |n: u32| {
        list.iter()
            .find(|i| i.op == OP_TYPE_VECTOR && i.len >= 4 && words[i.at + 2] == float && words[i.at + 3] == n)
            .map(|i| words[i.at + 1])
    };
    Some((float, vec(3), vec(4)))
}

/// The location of each decorated variable.
fn locations(words: &[u32], list: &[Inst]) -> HashMap<u32, u32> {
    list.iter()
        .filter(|i| i.op == OP_DECORATE && i.len >= 4 && words[i.at + 2] == DECORATION_LOCATION)
        .map(|i| (words[i.at + 1], words[i.at + 3]))
        .collect()
}

/// The Output and Input variables: (variable, pointee type, storage class).
fn interface_vars(words: &[u32], list: &[Inst]) -> Vec<(u32, u32, u32)> {
    let pointee: HashMap<u32, u32> =
        list.iter().filter(|i| i.op == OP_TYPE_POINTER && i.len >= 4).map(|i| (words[i.at + 1], words[i.at + 3])).collect();
    list.iter()
        .filter(|i| i.op == OP_VARIABLE && i.len >= 4 && matches!(words[i.at + 3], STORAGE_INPUT | STORAGE_OUTPUT))
        .filter_map(|i| Some((words[i.at + 2], *pointee.get(&words[i.at + 1])?, words[i.at + 3])))
        .collect()
}

/// A value an instruction depends on: another result, or what was stored
/// in a variable.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Value(u32),
    Memory(u32),
}

/// How values flow through a module's functions, over-approximated where an
/// instruction's operands are not known (an unknown literal taken for an id
/// at worst adds a dependency).
struct Flow {
    /// Each result: its opcode and its operands after the result id.
    defs: HashMap<u32, (u16, Vec<u32>)>,
    deps: HashMap<u32, Vec<Source>>,
    /// The values stored into each variable, through any access chain.
    stores: HashMap<u32, Vec<u32>>,
    /// Interface variables by (location, storage class), and their types.
    vars: Vec<(u32, u32, u32)>,
    loc: HashMap<u32, u32>,
    builtins: HashSet<u32>,
}

impl Flow {
    fn new(words: &[u32], list: &[Inst]) -> Flow {
        let w = |i: &Inst| &words[i.at..i.at + i.len];
        let mut f = Flow {
            defs: HashMap::new(),
            deps: HashMap::new(),
            stores: HashMap::new(),
            vars: interface_vars(words, list),
            loc: locations(words, list),
            builtins: list.iter().filter(|i| i.op == OP_DECORATE && i.len >= 3 && w(i)[2] == DECORATION_BUILTIN).map(|i| w(i)[1]).collect(),
        };
        let mut root: HashMap<u32, u32> = HashMap::new();
        let mut in_function = false;
        for i in list {
            let x = w(i);
            match i.op {
                OP_FUNCTION => {
                    in_function = true;
                    continue;
                }
                OP_FUNCTION_END => {
                    in_function = false;
                    continue;
                }
                _ if !in_function => continue,
                OP_STORE if i.len >= 3 => {
                    let r = *root.get(&x[1]).unwrap_or(&x[1]);
                    f.stores.entry(r).or_default().push(x[2]);
                    continue;
                }
                OP_LOAD if i.len >= 4 => {
                    // What was stored there, and the pointer itself: an
                    // access chain's indices (a bone index picking a
                    // matrix) are what the loaded value depends on too.
                    let r = *root.get(&x[3]).unwrap_or(&x[3]);
                    f.deps.insert(x[2], vec![Source::Memory(r), Source::Value(x[3])]);
                    f.defs.insert(x[2], (i.op, x[3..].to_vec()));
                    continue;
                }
                OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN | OP_PTR_ACCESS_CHAIN if i.len >= 4 => {
                    let r = *root.get(&x[3]).unwrap_or(&x[3]);
                    root.insert(x[2], r);
                    f.deps.insert(x[2], x[4..].iter().map(|&v| Source::Value(v)).collect());
                    continue;
                }
                // No result: stores, copies, branches, merges, returns, kills,
                // barriers, image and atomic writes, line markers; and labels.
                62..=64 | 245..=255 | 8 | 317 | 224 | 225 | 99 | 228 | 55 => continue,
                _ => {}
            }
            if i.len < 3 {
                continue;
            }
            let operands = &x[3..];
            let ids: &[u32] = match i.op {
                OP_COMPOSITE_EXTRACT => &operands[..operands.len().min(1)],
                OP_COMPOSITE_INSERT | OP_VECTOR_SHUFFLE => &operands[..operands.len().min(2)],
                OP_EXT_INST => operands.get(2..).unwrap_or(&[]),
                _ => operands,
            };
            f.deps.insert(x[2], ids.iter().map(|&v| Source::Value(v)).collect());
            f.defs.insert(x[2], (i.op, operands.to_vec()));
        }
        f
    }

    /// The variables whose stored values `start` depends on.
    fn memories(&self, start: u32) -> HashSet<u32> {
        let mut seen = HashSet::new();
        let mut out = HashSet::new();
        let mut todo = vec![Source::Value(start)];
        while let Some(s) = todo.pop() {
            if !seen.insert(s) {
                continue;
            }
            match s {
                Source::Memory(v) => {
                    out.insert(v);
                    todo.extend(self.stores.get(&v).into_iter().flatten().map(|&x| Source::Value(x)));
                }
                Source::Value(v) => todo.extend(self.deps.get(&v).into_iter().flatten().copied()),
            }
        }
        out
    }

    fn inputs_at(&self, location: u32) -> HashSet<u32> {
        self.vars
            .iter()
            .filter(|&&(v, _, class)| class == STORAGE_INPUT && self.loc.get(&v) == Some(&location))
            .map(|&(v, _, _)| v)
            .collect()
    }

    /// The Output variables of type `ty` (not built-ins), by location.
    fn outputs_of(&self, ty: Option<u32>) -> Vec<(u32, u32)> {
        let mut o: Vec<(u32, u32)> = self
            .vars
            .iter()
            .filter(|&&(v, t, class)| class == STORAGE_OUTPUT && Some(t) == ty && !self.builtins.contains(&v))
            .filter_map(|&(v, _, _)| Some((*self.loc.get(&v)?, v)))
            .collect();
        o.sort_unstable();
        o
    }
}

/// The shader's colour output: the `vec4` float Output variable (not a
/// built-in, not in a block) of the lowest location whose stored value
/// depends on the vertex input at [`COLOUR_INPUT_LOCATION`].
fn colour_output(words: &[u32], list: &[Inst], flow: &Flow) -> Option<u32> {
    let (_, _, vec4) = float_types(words, list)?;
    let inputs = flow.inputs_at(COLOUR_INPUT_LOCATION);
    if inputs.is_empty() {
        return None;
    }
    flow.outputs_of(vec4)
        .into_iter()
        .find(|&(_, v)| flow.stores.get(&v).is_some_and(|s| s.iter().any(|&x| !flow.memories(x).is_disjoint(&inputs))))
        .map(|(_, v)| v)
}

/// The shader's texture coordinate output: the `vec2` float output of the
/// lowest location whose value depends on the vertex input at
/// [`UV_INPUT_LOCATION`]: (location, variable).
fn uv_output(words: &[u32], list: &[Inst], flow: &Flow) -> Option<(u32, u32)> {
    let (float, _, _) = float_types(words, list)?;
    let vec2 = list
        .iter()
        .find(|i| i.op == OP_TYPE_VECTOR && i.len >= 4 && words[i.at + 2] == float && words[i.at + 3] == 2)
        .map(|i| words[i.at + 1])?;
    let inputs = flow.inputs_at(UV_INPUT_LOCATION);
    if inputs.is_empty() {
        return None;
    }
    flow.outputs_of(Some(vec2))
        .into_iter()
        .find(|&(_, v)| flow.stores.get(&v).is_some_and(|s| s.iter().any(|&x| !flow.memories(x).is_disjoint(&inputs))))
}

/// The shader's vertex normal output: a `vec3` or `vec4` output (not the
/// colour or the camera vector), of the lowest location, whose value comes
/// from a vertex input other than the position, the colour and the texture
/// coordinates, and not from the position or the coordinates: the normal
/// (or tangent) the instance's or bone's rotation turned into the world.
/// Of the engine's lit shaders the lowest such is the normal; the tangent,
/// where there is one, comes after it.
fn normal_output(words: &[u32], list: &[Inst], flow: &Flow, camera: u32, colour: u32) -> Option<u32> {
    let (_, vec3, vec4) = float_types(words, list)?;
    let excluded: HashSet<u32> = [0, COLOUR_INPUT_LOCATION, UV_INPUT_LOCATION].iter().flat_map(|&l| flow.inputs_at(l)).collect();
    let position_or_uv: HashSet<u32> = [0, UV_INPUT_LOCATION].iter().flat_map(|&l| flow.inputs_at(l)).collect();
    let others: HashSet<u32> = flow
        .vars
        .iter()
        .filter(|v| v.2 == STORAGE_INPUT && !excluded.contains(&v.0) && !flow.builtins.contains(&v.0))
        .map(|v| v.0)
        .collect();
    let mut candidates = flow.outputs_of(vec3);
    candidates.extend(flow.outputs_of(vec4));
    candidates.sort_unstable();
    candidates
        .into_iter()
        .filter(|&(_, v)| v != camera && v != colour)
        .find(|&(_, v)| {
            flow.stores.get(&v).is_some_and(|s| {
                !s.is_empty()
                    && s.iter().all(|&x| {
                        let m = flow.memories(x);
                        !m.is_disjoint(&others) && m.is_disjoint(&position_or_uv)
                    })
            })
        })
        .map(|(_, v)| v)
}

/// What the capture keeps of a vertex shader it instrumented: the locations
/// of the outputs the fragment shader reads its colour and texture
/// coordinates at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VertexInfo {
    pub colour: u32,
    pub uv: Option<u32>,
    /// The output with a surface's studs: the coordinates (x four times
    /// over) and the row of the studs' picture.
    pub studs: Option<u32>,
    /// The output with the tint of the surface's own pictures.
    pub tint: Option<u32>,
    /// It passes on a vertex normal: a lit mesh, not a flat interface quad.
    pub normal: bool,
    /// It places its vertices by bones (a character), not by the part's own
    /// matrices.
    pub skinned: bool,
    /// The engine's terrain: no colour is passed on (`colour` is `u32::MAX`),
    /// nor a normal.
    pub terrain: bool,
}

/// An output stored once and whole.
struct Stored {
    location: u32,
    /// Where the output is stored (the instruction's place in the module),
    /// the value stored and its type.
    store: usize,
    value: u32,
}

/// The output that holds a surface's studs: the vec3 made from the texture
/// coordinates, stored once and whole.
fn studs_output(words: &[u32], list: &[Inst], flow: &Flow) -> Option<Stored> {
    let (float, _, _) = float_types(words, list)?;
    let vec3 = list
        .iter()
        .find(|i| i.op == OP_TYPE_VECTOR && i.len >= 4 && words[i.at + 2] == float && words[i.at + 3] == 3)
        .map(|i| words[i.at + 1])?;
    let inputs = flow.inputs_at(UV_INPUT_LOCATION);
    let (location, var) = flow
        .outputs_of(Some(vec3))
        .into_iter()
        .find(|&(_, v)| flow.stores.get(&v).is_some_and(|s| s.len() == 1 && !flow.memories(s[0]).is_disjoint(&inputs)))?;
    let store = list.iter().position(|i| i.op == OP_STORE && i.len >= 3 && words[i.at + 1] == var)?;
    Some(Stored { location, store, value: words[list[store].at + 2] })
}

/// The output that holds the tint of a surface's own pictures (the engine's
/// SurfaceAppearance): a `vec3` that is the same for the whole part, so made
/// from no vertex input. Its fragment shaders multiply the picture with it,
/// and take the part's colour only where the picture is see-through.
fn tint_output(words: &[u32], list: &[Inst], flow: &Flow) -> Option<Stored> {
    let (_, vec3, _) = float_types(words, list)?;
    let inputs: HashSet<u32> =
        flow.vars.iter().filter(|v| v.2 == STORAGE_INPUT && !flow.builtins.contains(&v.0)).map(|v| v.0).collect();
    let (location, var) = flow.outputs_of(Some(vec3?)).into_iter().find(|&(_, v)| {
        flow.stores.get(&v).is_some_and(|s| {
            let from = flow.memories(s[0]);
            s.len() == 1 && !from.is_empty() && from.is_disjoint(&inputs)
        })
    })?;
    let store = list.iter().position(|i| i.op == OP_STORE && i.len >= 3 && words[i.at + 1] == var)?;
    Some(Stored { location, store, value: words[list[store].at + 2] })
}

/// The module's import of the GLSL functions.
fn glsl(words: &[u32], list: &[Inst]) -> Option<u32> {
    let name: Vec<u32> = b"GLSL.std.450\0\0\0\0".chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
    list.iter().find(|i| i.op == OP_EXT_INST_IMPORT && i.len == 6 && words[i.at + 2..i.at + 6] == name[..]).map(|i| words[i.at + 1])
}

/// Whether a vertex shader draws the engine's terrain: its position input
/// (location 0) is a vector of integers (the voxel mesh's quantized
/// positions), where every other mesh's is of floats. Not its decoration
/// grass, which thins its blades by their vertex index, nor what sways or
/// waves (grass in the wind, water), which takes a sine: what changes from
/// frame to frame flickers in the trace.
fn is_terrain(words: &[u32], list: &[Inst], flow: &Flow) -> bool {
    const BUILTIN_VERTEX_INDEX: u32 = 42;
    const GLSL_SIN: u32 = 13;
    let vertex_index = list.iter().any(|i| {
        (i.op == OP_DECORATE && i.len >= 4 && words[i.at + 2] == DECORATION_BUILTIN && words[i.at + 3] == BUILTIN_VERTEX_INDEX)
            || (i.op == OP_MEMBER_DECORATE && i.len >= 5 && words[i.at + 3] == DECORATION_BUILTIN && words[i.at + 4] == BUILTIN_VERTEX_INDEX)
    });
    let sine = list.iter().any(|i| i.op == OP_EXT_INST && i.len >= 5 && words[i.at + 4] == GLSL_SIN);
    if vertex_index || sine {
        return false;
    }
    let pointee = |id: u32| list.iter().find(|i| i.op == OP_TYPE_VECTOR && i.len >= 4 && words[i.at + 1] == id).map(|i| words[i.at + 2]);
    let is_int = |id: u32| list.iter().any(|i| i.op == OP_TYPE_INT && i.len >= 3 && words[i.at + 1] == id);
    let inputs = flow.inputs_at(0);
    !inputs.is_empty()
        && flow
            .vars
            .iter()
            .filter(|v| inputs.contains(&v.0))
            .all(|v| pointee(v.1).is_some_and(is_int))
}

pub(crate) fn vertex_info(words: &[u32]) -> Option<VertexInfo> {
    let list = instructions(words).ok()?;
    let flow = Flow::new(words, &list);
    let Some(colour) = colour_output(words, &list, &flow) else {
        return is_terrain(words, &list, &flow).then_some(VertexInfo { colour: u32::MAX, uv: None, studs: None, tint: None, normal: false, skinned: false, terrain: true });
    };
    let camera = camera_vector_output(words, &list, &flow);
    let output = camera.as_ref().map_or(0, |c| c.output);
    Some(VertexInfo {
        colour: *flow.loc.get(&colour)?,
        uv: uv_output(words, &list, &flow).map(|(l, _)| l),
        studs: studs_output(words, &list, &flow).map(|s| s.location),
        tint: tint_output(words, &list, &flow).map(|t| t.location),
        normal: normal_output(words, &list, &flow, output, colour).is_some(),
        skinned: camera.is_some_and(|c| !c.fixed),
        terrain: false,
    })
}

/// How a fragment shader takes its base colour: a texture (by descriptor set
/// and binding) sampled at the texture coordinates of one input location,
/// multiplied with the colour of another; `scalar` when only one channel of
/// the texture is (a grey detail texture, applied twice over: the engine's
/// parts take `colour * texture.x * 2`), else the colour times all three.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Albedo {
    pub set: u32,
    pub binding: u32,
    pub uv: u32,
    pub colour: u32,
    pub scalar: bool,
    /// Its coordinates are the vertex shader's times the first value of the
    /// engine's material block (`MATERIAL_SET`, `MATERIAL_BINDING`).
    pub scaled: bool,
    /// `uv` is the studs' output (`VertexInfo::studs`): the texture is the
    /// studs' picture, four rows of which the surface takes one.
    pub studs: bool,
    /// Pixels where the texture's alpha is less than half are left out
    /// (leaves, grilles): see [`cut_out`].
    pub cutout: bool,
}

/// Where the engine's fragment shaders have their material's uniform block.
pub(crate) const MATERIAL_SET: u32 = 0;
pub(crate) const MATERIAL_BINDING: u32 = 2;
/// Where those that take a surface's own pictures (`VertexInfo::tint`) have
/// how the picture and the part's colour go together: two numbers, 0 or 1.
/// The first: the part's colour shows where the picture is see-through. The
/// second: only what is not see-through is tinted.
pub(crate) const SURFACE_BINDING: u32 = 3;

const OP_SAMPLED_IMAGE: u16 = 86;
const OP_IMAGE_SAMPLE_IMPLICIT_LOD: u16 = 87;
const OP_IMAGE_SAMPLE_EXPLICIT_LOD: u16 = 88;
const OP_VECTOR_TIMES_SCALAR: u16 = 142;
const OP_F_MUL: u16 = 133;
const DECORATION_BINDING: u32 = 33;
const DECORATION_DESCRIPTOR_SET: u32 = 34;
const STORAGE_UNIFORM_CONSTANT: u32 = 0;

/// The base colour of a fragment shader, when it is a texture sampled at an
/// input's coordinates as they come (not scaled or offset), times another
/// input: see [`Albedo`]. The first such product in the module.
pub(crate) fn fragment_albedo(words: &[u32]) -> Option<Albedo> {
    let list = instructions(words).ok()?;
    if !list.iter().any(|i| i.op == OP_ENTRY_POINT && i.len >= 3 && words[i.at + 1] == MODEL_FRAGMENT) {
        return None;
    }
    let flow = Flow::new(words, &list);
    let decoration = |id: u32, what: u32| {
        list.iter()
            .find(|i| i.op == OP_DECORATE && i.len >= 4 && words[i.at + 1] == id && words[i.at + 2] == what)
            .map(|i| words[i.at + 3])
    };
    let is_value = |id: u32, v: f32| list.iter().any(|i| i.op == OP_CONSTANT && i.len >= 4 && words[i.at + 2] == id && words[i.at + 3] == v.to_bits());
    let is_one = |id: u32| {
        let mut id = id;
        for _ in 0..2 {
            let Some(i) = list.iter().find(|i| matches!(i.op, OP_CONSTANT | OP_CONSTANT_COMPOSITE) && i.len >= 4 && words[i.at + 2] == id) else {
                return false;
            };
            if i.op == OP_CONSTANT {
                return words[i.at + 3] == 1f32.to_bits();
            }
            id = words[i.at + 3];
        }
        false
    };
    // The first value of the engine's material block (its texture scale).
    let is_material_scale = |id: u32| {
        let Some((OP_LOAD, x)) = flow.defs.get(&id) else { return false };
        // (`Flow` keeps no access chains among its definitions.)
        let chain = list.iter().find(|i| matches!(i.op, OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN) && i.len >= 5 && Some(&words[i.at + 2]) == x.first());
        let Some(chain) = chain.map(|i| &words[i.at + 3..i.at + i.len]) else { return false };
        chain.len() >= 2
            && decoration(chain[0], DECORATION_DESCRIPTOR_SET) == Some(MATERIAL_SET)
            && decoration(chain[0], DECORATION_BINDING) == Some(MATERIAL_BINDING)
            && chain[1..].iter().all(|&k| list.iter().any(|i| i.op == OP_CONSTANT && i.len >= 4 && words[i.at + 2] == k && words[i.at + 3] == 0))
    };
    let type_of = |id: u32| list.iter().find(|i| i.len >= 3 && words[i.at + 2] == id).map(|i| (i.op, words[i.at + 1]));
    let float = list.iter().find(|i| i.op == OP_TYPE_FLOAT && i.len >= 3 && words[i.at + 2] == 32).map(|i| words[i.at + 1])?;
    let uniform_constant: HashSet<u32> = list
        .iter()
        .filter(|i| i.op == OP_VARIABLE && i.len >= 4 && words[i.at + 3] == STORAGE_UNIFORM_CONSTANT)
        .map(|i| words[i.at + 2])
        .collect();
    // The input location a value is loaded straight from, or picked from
    // such a load (a swizzle or one component of it).
    let input_of = |id: u32| {
        let mut id = id;
        for _ in 0..4 {
            match flow.defs.get(&id) {
                Some((OP_VECTOR_SHUFFLE | OP_COMPOSITE_EXTRACT, x)) if !x.is_empty() => id = x[0],
                Some((OP_LOAD, x)) if !x.is_empty() => {
                    return flow
                        .vars
                        .iter()
                        .find(|v| v.0 == x[0] && v.2 == STORAGE_INPUT)
                        .and_then(|v| flow.loc.get(&v.0).copied());
                }
                _ => return None,
            }
        }
        None
    };
    // Every value that depends on `start`, by walking forward is costly; so
    // each product's operands are walked back instead.
    let reaches = |from: u32, target: u32| {
        let mut seen = HashSet::new();
        let mut todo = vec![from];
        while let Some(v) = todo.pop() {
            if v == target {
                return true;
            }
            if !seen.insert(v) || seen.len() > 64 {
                continue;
            }
            if let Some(d) = flow.deps.get(&v) {
                todo.extend(d.iter().filter_map(|s| match s {
                    Source::Value(x) => Some(*x),
                    Source::Memory(_) => None,
                }));
            }
        }
        false
    };
    // The input texture coordinates come from, and whether they are scaled
    // by the material: as they come, times the scale, or moved by the sine
    // of a random number (which hides a texture's repeats; the move is left
    // out, the texture is the same).
    let coordinates_of = |id: u32| -> Option<(u32, bool, bool)> {
        if let Some(at) = input_of(id) {
            return Some((at, false, false));
        }
        let (op, x) = flow.defs.get(&id)?;
        // `(uv.x, (fract(uv.y) + row) / 4)`, all of one input.
        if *op == OP_COMPOSITE_INSERT && x.len() == 3 && x[2] == 1 {
            let at = input_of(x[1])?;
            let fract = flow.defs.iter().any(|(&f, (op, y))| {
                *op == OP_EXT_INST && y.len() >= 3 && y[1] == GLSL_FRACT && input_of(y[2]) == Some(at) && reaches(x[0], f)
            });
            return fract.then_some((at, false, true));
        }
        if x.len() < 2 {
            return None;
        }
        // Cut into four by four pieces, laid out by a second picture so the
        // texture does not seem to repeat (stone floors): `(that picture at
        // floor(c)) + fract(c) / 4`, c four times the scaled coordinates.
        // Taken as the texture laid out plainly: its pieces fit each other.
        if *op == OP_F_ADD {
            let times = |id: u32, by: f32| match flow.defs.get(&id) {
                Some((OP_VECTOR_TIMES_SCALAR, x)) if x.len() >= 2 && is_value(x[1], by) => Some(x[0]),
                _ => None,
            };
            let piece = |id: u32| {
                let Some((OP_EXT_INST, y)) = flow.defs.get(&times(id, 0.25)?) else { return None };
                let whole = (y.len() >= 3 && y[1] == GLSL_FRACT).then(|| times(y[2], 4.0))??;
                match flow.defs.get(&whole) {
                    Some((OP_VECTOR_TIMES_SCALAR, z)) if z.len() >= 2 && is_material_scale(z[1]) => input_of(z[0]),
                    _ => None,
                }
            };
            if let Some(at) = piece(x[0]).or_else(|| piece(x[1])) {
                return Some((at, true, false));
            }
        }
        [(x[0], x[1]), (x[1], x[0])].into_iter().find_map(|(uv, by)| {
            let at = input_of(uv)?;
            match *op {
                OP_VECTOR_TIMES_SCALAR if is_material_scale(by) => Some((at, true, false)),
                OP_F_MUL => match flow.defs.get(&by) {
                    Some((OP_COMPOSITE_CONSTRUCT, s)) if !s.is_empty() && s.iter().all(|&s| is_material_scale(s)) => Some((at, true, false)),
                    _ => None,
                },
                OP_F_ADD => match flow.defs.get(&by) {
                    Some((OP_EXT_INST, s)) if s.len() >= 2 && s[1] == GLSL_SIN => Some((at, false, false)),
                    _ => None,
                },
                _ => None,
            }
        })
    };
    // The input a colour comes from: as it comes, or mixed from white by
    // the texture's alpha (`mix(1, colour, a)`), taken as the colour.
    let colour_of = |id: u32| {
        input_of(id).or_else(|| match flow.defs.get(&id) {
            Some((OP_EXT_INST, x)) if x.len() == 5 && x[1] == GLSL_MIX && is_one(x[2]) => input_of(x[3]),
            _ => None,
        })
    };
    // The texture variable a sampled image comes from.
    let texture_of = |id: u32| {
        let load = match flow.defs.get(&id) {
            Some((OP_SAMPLED_IMAGE, x)) if !x.is_empty() => x[0],
            _ => id,
        };
        match flow.defs.get(&load) {
            Some((OP_LOAD, x)) if !x.is_empty() && uniform_constant.contains(&x[0]) => Some(x[0]),
            _ => None,
        }
    };
    let samples: Vec<(u32, u32, (u32, bool, bool))> = list
        .iter()
        .filter(|i| matches!(i.op, OP_IMAGE_SAMPLE_IMPLICIT_LOD | OP_IMAGE_SAMPLE_EXPLICIT_LOD) && i.len >= 5)
        .filter_map(|i| {
            let (result, image, coord) = (words[i.at + 2], words[i.at + 3], words[i.at + 4]);
            Some((result, texture_of(image)?, coordinates_of(coord)?))
        })
        .collect();
    for i in list.iter().filter(|i| matches!(i.op, OP_F_MUL | OP_VECTOR_TIMES_SCALAR) && i.len >= 5) {
        let (a, b) = (words[i.at + 3], words[i.at + 4]);
        for &(sample, texture, (uv, scaled, studs)) in &samples {
            for (tex_side, other) in [(a, b), (b, a)] {
                if !reaches(tex_side, sample) {
                    continue;
                }
                // The other side: an input's colour, as it comes.
                let Some(colour) = colour_of(other) else { continue };
                let scalar = type_of(tex_side).is_some_and(|(_, t)| t == float);
                return Some(Albedo {
                    set: decoration(texture, DECORATION_DESCRIPTOR_SET).unwrap_or(0),
                    binding: decoration(texture, DECORATION_BINDING)?,
                    uv,
                    colour,
                    scalar,
                    scaled,
                    studs,
                    cutout: cut_out(words, &list, &flow, sample),
                });
            }
        }
    }
    None
}

const OP_F_ORD_LESS_THAN: u16 = 184;
const OP_LABEL: u16 = 248;
const OP_BRANCH_CONDITIONAL: u16 = 250;
const OP_KILL: u16 = 252;

/// Whether the shader leaves a pixel out where the alpha of `sample` is below
/// something: `if (sample.a < x) discard;`, x being half a number of the
/// frame block in all 51 of the engine's lit shaders that do.
fn cut_out(words: &[u32], list: &[Inst], flow: &Flow, sample: u32) -> bool {
    let below = |id: u32| {
        let Some((OP_F_ORD_LESS_THAN, x)) = flow.defs.get(&id) else { return false };
        matches!(x.first().and_then(|a| flow.defs.get(a)), Some((OP_COMPOSITE_EXTRACT, e)) if e[..] == [sample, 3])
    };
    let kills = |label: u32| list.windows(2).any(|w| w[0].op == OP_LABEL && words[w[0].at + 1] == label && w[1].op == OP_KILL);
    list.iter().any(|i| i.op == OP_BRANCH_CONDITIONAL && i.len >= 4 && below(words[i.at + 1]) && kills(words[i.at + 2]))
}

const OP_TYPE_IMAGE: u16 = 25;
const OP_TYPE_SAMPLED_IMAGE: u16 = 27;
const DIM_3D: u32 = 2;

/// The descriptor set and the bindings of the engine's light grid in its lit
/// fragment shaders: the light of the lamps, and how much sky and sun
/// reaches each place.
pub(crate) const GRID_SET: u32 = 1;
pub(crate) const GRID_LAMPS: u32 = 6;
pub(crate) const GRID_SKY: u32 = 7;
pub(crate) const SKY_CUBE: u32 = 15;
const DIM_CUBE: u32 = 3;
/// The engine's shadow map of the sun, and in set 0 the matrices into it.
pub(crate) const SUN_MAP: u32 = 1;
pub(crate) const SUN_CASCADES: u32 = 8;
const DIM_2D: u32 = 1;

/// Whether a lit fragment shader reads the engine's shadow map of the sun.
pub(crate) fn reads_sun_map(words: &[u32]) -> bool {
    reads_light_grid(words) && reads_texture(words, SUN_MAP, DIM_2D)
}

/// Whether such a shader finds its place in the map by the matrices of the
/// four cascades. In places with the engine's older light it does not: one
/// matrix in the frame's block, and only characters are in the map.
pub(crate) fn reads_sun_cascades(words: &[u32]) -> bool {
    let Ok(list) = instructions(words) else { return false };
    let at = |what: u32, value: u32| {
        list.iter().filter(move |i| i.op == OP_DECORATE && i.len >= 4 && words[i.at + 2] == what && words[i.at + 3] == value).map(|i| words[i.at + 1])
    };
    at(DECORATION_BINDING, SUN_CASCADES).any(|id| at(DECORATION_DESCRIPTOR_SET, MATERIAL_SET).any(|other| other == id))
}

/// Whether a fragment shader reads the engine's light grid: float 3D
/// textures at both of its places (379 of the 381 shaders with 3D textures
/// looked at do; the other two have theirs elsewhere).
pub(crate) fn reads_light_grid(words: &[u32]) -> bool {
    [GRID_LAMPS, GRID_SKY].iter().all(|&b| reads_texture(words, b, DIM_3D))
}

/// The engine's least roughness and the rest of its range: its lit shaders
/// make `0.089 + 0.911 * r` of the roughness `r` their picture has.
const ROUGHNESS_RANGE: f32 = 0.911;
/// `mix` in GLSL.std.450.
const GLSL_FMIX: u32 = 46;

/// Where a lit fragment shader's roughness comes from: the binding in
/// `GRID_SET` and the channel of its picture, by the product with
/// [`ROUGHNESS_RANGE`]. Only the two bindings whose pictures lie on the
/// surface as its colour does: 5 (metal in red, roughness in green) and 9 (a
/// surface's own roughness, in red).
pub(crate) fn roughness_map(words: &[u32]) -> Option<(u32, u32)> {
    let list = instructions(words).ok()?;
    let by_result = |id: u32| list.iter().find(|i| i.len >= 4 && matches!(i.op, OP_COMPOSITE_EXTRACT | OP_EXT_INST | OP_IMAGE_SAMPLE_IMPLICIT_LOD | OP_IMAGE_SAMPLE_EXPLICIT_LOD | OP_LOAD) && words[i.at + 2] == id);
    let is_range = |id: u32| list.iter().any(|i| i.op == OP_CONSTANT && i.len >= 4 && words[i.at + 2] == id && (f32::from_bits(words[i.at + 3]) - ROUGHNESS_RANGE).abs() < 1e-5);
    list.iter().filter(|i| i.op == OP_F_MUL && i.len >= 5).find_map(|i| {
        let (a, b) = (words[i.at + 3], words[i.at + 4]);
        let value = if is_range(b) { a } else if is_range(a) { b } else { return None };
        let part = by_result(value).filter(|d| d.op == OP_COMPOSITE_EXTRACT && d.len == 5)?;
        // A blend of two samples of it (what hides a texture's repeats) is as
        // good as the first.
        let whole = by_result(words[part.at + 3])?;
        let first = if whole.op == OP_EXT_INST && whole.len == 8 && words[whole.at + 4] == GLSL_FMIX { words[whole.at + 5] } else { words[part.at + 3] };
        let sample = by_result(first).filter(|d| matches!(d.op, OP_IMAGE_SAMPLE_IMPLICIT_LOD | OP_IMAGE_SAMPLE_EXPLICIT_LOD))?;
        let picture = by_result(words[sample.at + 3]).filter(|d| d.op == OP_LOAD)?;
        let decorated = |what: u32| list.iter().find(|d| d.op == OP_DECORATE && d.len >= 4 && words[d.at + 1] == words[picture.at + 3] && words[d.at + 2] == what).map(|d| words[d.at + 3]);
        let found = (decorated(DECORATION_BINDING)?, words[part.at + 4]);
        (decorated(DECORATION_DESCRIPTOR_SET) == Some(GRID_SET) && matches!(found, (5, 1) | (9, 0))).then_some(found)
    })
}

/// Whether a lit fragment shader has the engine's picture of the surface's
/// bumps, at binding 4 of `GRID_SET`: a normal as `2 * xyz - 1`, along the
/// colour's coordinates.
pub(crate) const BUMP_MAP: u32 = 4;
pub(crate) fn reads_bump_map(words: &[u32]) -> bool {
    reads_light_grid(words) && reads_texture(words, BUMP_MAP, DIM_2D)
}

/// Whether a fragment shader reads the engine's picture of the whole sky, a
/// cube map its lit shaders reflect.
pub(crate) fn reads_sky(words: &[u32]) -> bool {
    reads_texture(words, SKY_CUBE, DIM_CUBE)
}

/// Whether a fragment shader has a float texture of dimension `dim` at
/// `binding` of `GRID_SET`.
fn reads_texture(words: &[u32], binding: u32, dim: u32) -> bool {
    let Ok(list) = instructions(words) else { return false };
    if !list.iter().any(|i| i.op == OP_ENTRY_POINT && i.len >= 3 && words[i.at + 1] == MODEL_FRAGMENT) {
        return false;
    }
    let def = |op: u16, id: u32| list.iter().find(|i| i.op == op && i.len >= 3 && words[i.at + 1] == id);
    let decorated = |id: u32, what: u32, value: u32| {
        list.iter().any(|i| i.op == OP_DECORATE && i.len >= 4 && words[i.at + 1..i.at + 4] == [id, what, value])
    };
    let float_of_dim = |pointer: u32| -> bool {
        let image = def(OP_TYPE_POINTER, pointer)
            .filter(|p| p.len >= 4)
            .and_then(|p| def(OP_TYPE_SAMPLED_IMAGE, words[p.at + 3]))
            .and_then(|s| def(OP_TYPE_IMAGE, words[s.at + 2]));
        image.is_some_and(|i| i.len >= 4 && words[i.at + 3] == dim && def(OP_TYPE_FLOAT, words[i.at + 2]).is_some())
    };
    list.iter().any(|v| {
        v.op == OP_VARIABLE
            && v.len >= 4
            && words[v.at + 3] == STORAGE_UNIFORM_CONSTANT
            && decorated(words[v.at + 2], DECORATION_BINDING, binding)
            && decorated(words[v.at + 2], DECORATION_DESCRIPTOR_SET, GRID_SET)
            && float_of_dim(words[v.at + 1])
    })
}

/// A fragment shader that gives off light rather than taking it: its colour
/// `scale * pow(colour * gain, power)` of an input's colour, as the engine
/// draws its Neon material (`pow(c * 1.35, 4) * 4`, unlit, before its
/// exposure). The first such power in the module.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Emission {
    pub gain: f32,
    pub power: f32,
    pub scale: f32,
}

impl Emission {
    /// Packed for the draw list and the traced triangles (`build.comp`,
    /// `ssr.comp`): gain / 4, power / 8 and scale / 16 as unorm bytes,
    /// and 255 in the top byte; 0 for none.
    pub(crate) fn packed(self) -> u32 {
        let byte = |v: f32, range: f32| ((v / range).clamp(0.0, 1.0) * 255.0).round() as u32;
        byte(self.gain, 4.0) | (byte(self.power, 8.0) << 8) | (byte(self.scale, 16.0) << 16) | (255 << 24)
    }
}

const OP_CONSTANT_COMPOSITE: u16 = 44;
const GLSL_FLOOR: u32 = 8;
const GLSL_FRACT: u32 = 10;
const GLSL_POW: u32 = 26;
const GLSL_SIN: u32 = 13;
const GLSL_CLAMP: u32 = 43;
const GLSL_MIX: u32 = 46;
const OP_F_ADD: u16 = 129;

pub(crate) fn fragment_emission(words: &[u32]) -> Option<Emission> {
    let list = instructions(words).ok()?;
    if !list.iter().any(|i| i.op == OP_ENTRY_POINT && i.len >= 3 && words[i.at + 1] == MODEL_FRAGMENT) {
        return None;
    }
    let flow = Flow::new(words, &list);
    // A float constant, or the first component of a constant vector.
    let constant = |id: u32| -> Option<f32> {
        let mut id = id;
        for _ in 0..2 {
            let i = list.iter().find(|i| matches!(i.op, OP_CONSTANT | OP_CONSTANT_COMPOSITE) && i.len >= 4 && words[i.at + 2] == id)?;
            if i.op == OP_CONSTANT {
                return Some(f32::from_bits(words[i.at + 3]));
            }
            id = words[i.at + 3];
        }
        None
    };
    // `x * constant` in either order: (x, the constant).
    let scaled = |id: u32| -> Option<(u32, f32)> {
        match flow.defs.get(&id) {
            Some((OP_F_MUL | OP_VECTOR_TIMES_SCALAR, x)) if x.len() >= 2 => {
                constant(x[1]).map(|k| (x[0], k)).or_else(|| constant(x[0]).map(|k| (x[1], k)))
            }
            _ => None,
        }
    };
    let inputs: HashSet<u32> = flow.vars.iter().filter(|v| v.2 == STORAGE_INPUT).map(|v| v.0).collect();
    for (&pow, (op, x)) in &flow.defs {
        if *op != OP_EXT_INST || x.len() != 4 || x[1] != GLSL_POW {
            continue;
        }
        let Some(power) = constant(x[3]) else { continue };
        let Some((colour, gain)) = scaled(x[2]) else { continue };
        // The colour comes from exactly one input, and nothing else varies.
        let from = flow.memories(colour);
        if from.len() != 1 || !from.is_subset(&inputs) {
            continue;
        }
        let scale = flow
            .defs
            .iter()
            .filter(|(_, (op, y))| matches!(*op, OP_F_MUL | OP_VECTOR_TIMES_SCALAR) && y.len() >= 2 && (y[0] == pow || y[1] == pow))
            .find_map(|(_, (_, y))| constant(if y[0] == pow { y[1] } else { y[0] }));
        let Some(scale) = scale else { continue };
        if gain > 0.0 && power > 0.0 && scale > 0.0 {
            return Some(Emission { gain, power, scale });
        }
    }
    None
}

/// The shader's camera vector output: a `vec3` output that is, or a `vec4`
/// output whose x, y and z are, `a - b` where `a` depends on no vertex
/// input (the camera's position from a uniform block) and `b` on the
/// position input at location 0 (the vertex in the world). The engine's
/// lit shaders pass it on for their lighting; particles, billboards, the
/// sky and the interface have none. Of the lowest location.
fn camera_vector_output(words: &[u32], list: &[Inst], flow: &Flow) -> Option<CameraVector> {
    let (_, vec3, vec4) = float_types(words, list)?;
    let vec3 = vec3?;
    let position = flow.inputs_at(0);
    let any_input: HashSet<u32> = flow.vars.iter().filter(|v| v.2 == STORAGE_INPUT).map(|v| v.0).collect();
    if position.is_empty() {
        return None;
    }
    let is_difference = |id: u32| {
        let Some((op, x)) = flow.defs.get(&id) else { return false };
        // OpFSub: result type was dropped with the result id; the operands.
        *op == OP_F_SUB
            && x.len() == 2
            && list.iter().any(|i| i.op == OP_F_SUB && words[i.at + 2] == id && words[i.at + 1] == vec3)
            && flow.memories(x[0]).is_disjoint(&any_input)
            && !flow.memories(x[1]).is_disjoint(&position)
    };
    // The difference a stored value is, or is made of.
    let difference_of = |stored: u32, four: bool| -> Option<u32> {
        if !four {
            return is_difference(stored).then_some(stored);
        }
        let Some((OP_COMPOSITE_CONSTRUCT, parts)) = flow.defs.get(&stored) else { return None };
        if parts.len() == 2 {
            return is_difference(parts[0]).then_some(parts[0]);
        }
        // Its first three parts the components 0, 1 and 2 of one difference.
        if parts.len() != 4 {
            return None;
        }
        let of = |k: usize| match flow.defs.get(&parts[k]) {
            Some((OP_COMPOSITE_EXTRACT, e)) if e.len() == 2 && e[1] == k as u32 => Some(e[0]),
            _ => None,
        };
        match (of(0), of(1), of(2)) {
            (Some(a), Some(b), Some(c)) if a == b && b == c && is_difference(a) => Some(a),
            _ => None,
        }
    };
    let mut candidates: Vec<(u32, u32, bool)> = flow.outputs_of(Some(vec3)).into_iter().map(|(l, v)| (l, v, false)).collect();
    candidates.extend(flow.outputs_of(vec4).into_iter().map(|(l, v)| (l, v, true)));
    candidates.sort_unstable();
    candidates.into_iter().find_map(|(_, v, four)| {
        let stored = flow.stores.get(&v)?;
        let diffs: Vec<u32> = stored.iter().map(|&x| difference_of(x, four)).collect::<Option<Vec<u32>>>()?;
        let &first = diffs.first()?;
        if diffs.iter().any(|&d| d != first) {
            return None;
        }
        let world = flow.defs.get(&first)?.1[1];
        // Static: the world position depends on no vertex input but the
        // position and built-ins such as the instance index (so not on
        // bone indices or weights).
        let fixed = flow.memories(world).iter().all(|m| !any_input.contains(m) || position.contains(m) || flow.builtins.contains(m));
        Some(CameraVector { output: v, difference: first, world, fixed })
    })
}

/// A shader without a camera vector: the world position, a `vec3` from the
/// position input made into a `vec4` with w 1 (for the projection), and that
/// `OpCompositeConstruct`.
fn projected_world(words: &[u32], list: &[Inst], flow: &Flow) -> Option<(u32, u32)> {
    let (_, vec3, vec4) = float_types(words, list)?;
    let (vec3, vec4) = (vec3?, vec4?);
    let position = flow.inputs_at(0);
    let one = |id: u32| list.iter().any(|i| i.op == OP_CONSTANT && i.len >= 4 && words[i.at + 2] == id && f32::from_bits(words[i.at + 3]) == 1.0);
    let is_vec3 = |id: u32| list.iter().any(|i| i.len >= 3 && words[i.at + 2] == id && words[i.at + 1] == vec3);
    // x, y and z picked out of one vec3, in order.
    let picked = |ids: &[u32]| -> Option<u32> {
        let mut from = None;
        for (k, id) in ids.iter().enumerate() {
            match flow.defs.get(id) {
                Some((OP_COMPOSITE_EXTRACT, x)) if x.len() == 2 && x[1] == k as u32 && from.is_none_or(|f| f == x[0]) => from = Some(x[0]),
                _ => return None,
            }
        }
        from
    };
    list.iter()
        .filter(|i| i.op == OP_COMPOSITE_CONSTRUCT && matches!(i.len, 5 | 7) && words[i.at + 1] == vec4)
        .filter_map(|i| {
            let x = &words[i.at + 3..i.at + i.len];
            let (xyz, w) = if x.len() == 2 { (Some(x[0]), x[1]) } else { (picked(&x[..3]), x[3]) };
            Some((xyz?, w, words[i.at + 2]))
        })
        .find(|&(x, w, _)| one(w) && is_vec3(x) && !flow.memories(x).is_disjoint(&position))
        .map(|(x, _, at)| (x, at))
}

/// In the engine's block of instances: the member after the matrix's three
/// rows and the scale, the part's colour (w how opaque it is).
const PART_COLOUR: u32 = 4;
const OP_DOT: u16 = 148;
const OP_SELECT: u16 = 169;

/// A vertex shader that draws a part into a shadow map: where it has the
/// part's place in the world and its colour.
struct Caster {
    /// The world position, a vec3 made of three dot products with the rows
    /// of the instance's matrix.
    world: u32,
    /// How the first row is reached: the pointer's type, the block and the
    /// indices, the last of them the member.
    pointer: u32,
    block: u32,
    index: Vec<u32>,
}

/// Only one whose shape is known to the bit: the position from the three
/// rows (members 0, 1 and 2) of the instance's matrix, and the fourth
/// component of member [`PART_COLOUR`] of the same instance read as well.
fn shadow_caster(words: &[u32], list: &[Inst], flow: &Flow) -> Option<Caster> {
    let (mut world, _) = projected_world(words, list, flow)?;
    // The engine can take the camera off it first; the plain one is last.
    if let Some((OP_SELECT, x)) = flow.defs.get(&world) {
        world = *x.get(2)?;
    }
    let Some((OP_COMPOSITE_CONSTRUCT, rows)) = flow.defs.get(&world) else { return None };
    let constant = |id: u32| list.iter().find(|i| i.op == OP_CONSTANT && i.len == 4 && words[i.at + 2] == id).map(|i| words[i.at + 3]);
    let chain = |id: u32| {
        list.iter()
            .find(|i| matches!(i.op, OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN) && i.len >= 6 && words[i.at + 2] == id)
            .map(|i| &words[i.at + 1..i.at + i.len])
    };
    let row = |k: usize| {
        let Some((OP_DOT, d)) = flow.defs.get(rows.get(k)?) else { return None };
        let Some((OP_LOAD, from)) = flow.defs.get(d.first()?) else { return None };
        chain(from[0]).filter(|c| constant(c[c.len() - 1]) == Some(k as u32))
    };
    if rows.len() != 3 {
        return None;
    }
    let (a, b, c) = (row(0)?, row(1)?, row(2)?);
    let until = a.len() - 1;
    // (Beyond the pointer's own id, the same up to the member.)
    let same = |x: &[u32]| x.len() > until && x[0] == a[0] && x[2..until] == a[2..until];
    if !same(b) || !same(c) {
        return None;
    }
    let opaque = list.iter().filter(|i| matches!(i.op, OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN)).any(|i| {
        let x = &words[i.at + 1..i.at + i.len];
        x.len() == until + 2 && x[2..until] == a[2..until] && constant(x[until]) == Some(PART_COLOUR) && constant(x[until + 1]) == Some(3)
    });
    // Placed by its instance alone, no bones.
    let any_input: HashSet<u32> = flow.vars.iter().filter(|v| v.2 == STORAGE_INPUT).map(|v| v.0).collect();
    let position = flow.inputs_at(0);
    let fixed = flow.memories(world).iter().all(|m| !any_input.contains(m) || position.contains(m) || flow.builtins.contains(m));
    (opaque && fixed).then(|| Caster { world, pointer: a[0], block: a[2], index: a[3..].to_vec() })
}

/// Whether a vertex shader is one [`instrument_vertex`] captures as a
/// shadow's.
pub(crate) fn casts(words: &[u32]) -> bool {
    let Ok(list) = instructions(words) else { return false };
    let flow = Flow::new(words, &list);
    camera_vector_output(words, &list, &flow).is_none() && !is_terrain(words, &list, &flow) && shadow_caster(words, &list, &flow).is_some()
}

/// Whether a module samples no image at all.
pub(crate) fn reads_no_image(words: &[u32]) -> bool {
    instructions(words).is_ok_and(|l| !l.iter().any(|i| matches!(i.op, 25 | 27)))
}

/// The camera vector output and what it is made of.
struct CameraVector {
    output: u32,
    /// The `OpFSub` (camera minus world) and its second operand.
    difference: u32,
    world: u32,
    /// The world position depends on the position input alone.
    fixed: bool,
}

/// A location after every one the shader's outputs use.
fn free_output_location(words: &[u32], list: &[Inst], flow: &Flow) -> Option<u32> {
    let slots = |ty: u32| -> u32 {
        let Some(i) = list.iter().find(|i| matches!(i.op, OP_TYPE_ARRAY | OP_TYPE_MATRIX) && words[i.at + 1] == ty) else { return 1 };
        if i.op == OP_TYPE_MATRIX {
            return words[i.at + 3];
        }
        // The array's length, a constant; an unknown one counts as many.
        let len = words[i.at + 3];
        list.iter().find(|c| c.op == OP_CONSTANT && c.len >= 4 && words[c.at + 2] == len).map_or(OUTPUT_LOCATIONS, |c| words[c.at + 3])
    };
    let end = flow
        .vars
        .iter()
        .filter(|v| v.2 == STORAGE_OUTPUT)
        .filter_map(|&(v, ty, _)| Some(flow.loc.get(&v)? + slots(ty)))
        .max()
        .unwrap_or(0);
    (end < OUTPUT_LOCATIONS).then_some(end)
}

fn op(code: u16, operands: &[u32]) -> Vec<u32> {
    let mut v = vec![((operands.len() as u32 + 1) << 16) | code as u32];
    v.extend_from_slice(operands);
    v
}

/// Whether `id` is an `OpVariable` in the Output storage class.
fn is_output_var(words: &[u32], list: &[Inst], id: u32) -> bool {
    list.iter().any(|i| i.op == OP_VARIABLE && i.len >= 4 && words[i.at + 2] == id && words[i.at + 3] == STORAGE_OUTPUT)
}

/// The Output variables whose type is a pointer to `block`.
fn output_vars_of_struct(words: &[u32], list: &[Inst], block: u32) -> Vec<u32> {
    let pointers: Vec<u32> = list
        .iter()
        .filter(|i| i.op == OP_TYPE_POINTER && i.len >= 4 && words[i.at + 2] == STORAGE_OUTPUT && words[i.at + 3] == block)
        .map(|i| words[i.at + 1])
        .collect();
    let is_struct = list.iter().any(|i| i.op == OP_TYPE_STRUCT && words[i.at + 1] == block);
    if !is_struct {
        return Vec::new();
    }
    list.iter()
        .filter(|i| i.op == OP_VARIABLE && i.len >= 4 && pointers.contains(&words[i.at + 1]) && words[i.at + 3] == STORAGE_OUTPUT)
        .map(|i| words[i.at + 2])
        .collect()
}

/// FNV-1a over the module's bytes: the name a dumped module is written
/// under, and how a pipeline's shaders are told apart in the tables.
pub(crate) fn hash(words: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for w in words {
        for b in w.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    // `glslc -O --target-env=vulkan1.0 -mfmt=num` of a vertex shader that
    // transforms a position by a uniform matrix, as the engine's do; and
    // the same with `gl_Position` as an output of its own is not something
    // GLSL can say, so that case is built by hand below.
    const VS: &[u32] = include!("test_vs.spv.rs");

    fn ops(words: &[u32]) -> Vec<(u16, Vec<u32>)> {
        instructions(words).unwrap().iter().map(|i| (i.op, words[i.at + 1..i.at + i.len].to_vec())).collect()
    }

    #[test]
    fn a_vertex_shader_gets_its_outputs_captured_and_nothing_else_changes() {
        let s = summary(VS);
        assert_eq!(s.models, vec![MODEL_VERTEX]);
        assert!(s.position);
        let out = instrument_vertex(VS).expect("instrumented");
        assert_eq!(&out[..3], &VS[..3]);
        assert_eq!(out[3], VS[3] + 3, "three ids added: a constant, a variable, a vector");
        let before = ops(VS);
        let after = ops(&out);
        // Every instruction of the shader but its entry point (whose
        // interface gains our output) is there, in its order.
        let mut it = after.iter();
        for b in before.iter().filter(|(o, _)| *o != OP_ENTRY_POINT) {
            assert!(it.any(|a| a == b), "{b:?} kept in order");
        }
        let added: Vec<_> = after.iter().filter(|a| !before.contains(a)).collect();
        // The colour is `color`, at offset 16; the camera vector
        // `to_camera`, at 32; ours, the world position, at 48 and location 3.
        let color = output_at(&out, 1);
        assert!(added.contains(&&(OP_DECORATE, vec![color, DECORATION_OFFSET, COLOUR_OFFSET])));
        let to_camera = output_at(&out, 2);
        assert!(added.contains(&&(OP_DECORATE, vec![to_camera, DECORATION_OFFSET, CAMERA_OFFSET])));
        let world = output_at(&out, 3);
        assert!(added.contains(&&(OP_DECORATE, vec![world, DECORATION_OFFSET, WORLD_OFFSET])));
        assert!(after.iter().any(|(o, a)| *o == OP_ENTRY_POINT && a.last() == Some(&world)));
        assert!(after.iter().any(|(o, a)| *o == OP_STORE && a[0] == world));
        // The test shader places its vertex by its instance's matrix:
        // static, 1; skinned, by a bone a vertex input picks: 0; both pass on
        // their world normal (`world_normal`, location 0, offset 80): plus 2.
        assert_eq!(world_flag(&out), 3.0);
        assert_eq!(world_flag(&instrument_vertex(SKINNED).unwrap()), 2.0);
        let normal = output_at(&out, 0);
        assert!(added.contains(&&(OP_DECORATE, vec![normal, DECORATION_OFFSET, NORMAL_OFFSET])));
        validate(&instrument_vertex(SKINNED).unwrap());
        assert!(added.contains(&&(OP_CAPABILITY, vec![CAPABILITY_TRANSFORM_FEEDBACK])));
        assert!(added.iter().any(|(o, a)| *o == OP_EXECUTION_MODE && a[1] == EXECUTION_MODE_XFB));
        assert!(added.iter().any(|(o, a)| *o == OP_MEMBER_DECORATE && a[1] == 0 && a[2] == DECORATION_OFFSET && a[3] == 0));
        assert!(added.iter().any(|(o, a)| *o == OP_DECORATE && a[1] == DECORATION_XFB_STRIDE && a[2] == STRIDE));
        // Done once only.
        assert_eq!(instrument_vertex(&out), Err("it already declares Xfb"));
    }

    const SKINNED: &[u32] = include!("test_vs_skinned.spv.rs");

    #[test]
    fn a_shadow_maps_parts_are_captured_with_their_place_and_colour() {
        const CASTER: &[u32] = include!("test_vs_caster.spv.rs");
        const BARE: &[u32] = include!("test_vs_caster_bare.spv.rs");
        assert!(casts(CASTER) && !casts(BARE) && !casts(VS) && !casts(SKINNED));
        let out = instrument_vertex(CASTER).expect("instrumented");
        validate(&out);
        let after = ops(&out);
        // The world position at location 1, the part's colour at 2.
        for (location, offset) in [(1, WORLD_OFFSET), (2, COLOUR_OFFSET)] {
            let var = output_at(&out, location);
            assert!(after.contains(&(OP_DECORATE, vec![var, DECORATION_OFFSET, offset])), "{location}");
        }
        // The colour is what was loaded from member 4, whole.
        let var = output_at(&out, 2);
        let stored = after.iter().find(|(o, a)| *o == OP_STORE && a[0] == var).unwrap().1[1];
        let from = after.iter().find(|(o, a)| *o == OP_LOAD && a[1] == stored).unwrap().1[2];
        let chain = &after.iter().find(|(o, a)| *o == OP_ACCESS_CHAIN && a[1] == from).unwrap().1;
        let member = chain.last().unwrap();
        let value = after.iter().find(|(o, a)| *o == OP_CONSTANT && a[1] == *member).unwrap().1[2];
        assert_eq!(value, PART_COLOUR);
        // Without the part's opacity read, nothing says which member it is.
        assert!(instrument_vertex(BARE).is_err());
    }

    /// The static flag stored with the world position: the constant in the
    /// vector made right before the store to our output.
    fn world_flag(words: &[u32]) -> f32 {
        let after = ops(words);
        let world = output_at(words, 3);
        let at = after.iter().position(|(o, a)| *o == OP_STORE && a[0] == world).unwrap();
        let (_, c) = &after[at - 1];
        let constant = c[3];
        let (_, k) = after.iter().find(|(o, a)| *o == OP_CONSTANT && a[1] == constant).unwrap();
        f32::from_bits(k[2])
    }

    /// The Output variable at `location`.
    fn output_at(words: &[u32], location: u32) -> u32 {
        let list = instructions(words).unwrap();
        let loc = locations(words, &list);
        interface_vars(words, &list)
            .into_iter()
            .find(|&(v, _, class)| class == STORAGE_OUTPUT && loc.get(&v) == Some(&location))
            .unwrap()
            .0
    }

    /// The test shader with its input at location 2 moved to 7, so nothing
    /// is its colour.
    fn without_colour() -> Vec<u32> {
        let mut words = VS.to_vec();
        let list = instructions(&words).unwrap();
        let inputs: Vec<u32> = interface_vars(&words, &list).into_iter().filter(|v| v.2 == STORAGE_INPUT).map(|v| v.0).collect();
        for i in &list {
            let at = i.at;
            if i.op == OP_DECORATE && words[at + 2] == DECORATION_LOCATION && words[at + 3] == 2 && inputs.contains(&words[at + 1]) {
                words[at + 3] = 7;
            }
        }
        words
    }

    #[test]
    fn a_shader_without_a_colour_or_a_camera_vector_is_left_alone() {
        let words = without_colour();
        assert_eq!(instrument_vertex(&words), Err("no colour output"));
        // The position input moved: nothing depends on it any more.
        let mut moved = VS.to_vec();
        let list = instructions(&moved).unwrap();
        let inputs: Vec<u32> = interface_vars(&moved, &list).into_iter().filter(|v| v.2 == STORAGE_INPUT).map(|v| v.0).collect();
        for i in &list {
            let at = i.at;
            if i.op == OP_DECORATE && moved[at + 2] == DECORATION_LOCATION && moved[at + 3] == 0 && inputs.contains(&moved[at + 1]) {
                moved[at + 3] = 9;
            }
        }
        assert_eq!(instrument_vertex(&moved), Err("no camera vector output (not lit world geometry)"));
    }

    #[test]
    fn a_fragment_shader_s_base_colour_texture_is_found() {
        const FS: &[u32] = include!("test_fs.spv.rs");
        const DETAIL: &[u32] = include!("test_fs_detail.spv.rs");
        const SCALED: &[u32] = include!("test_fs_scaled.spv.rs");
        const CUTOUT: &[u32] = include!("test_fs_cutout.spv.rs");
        assert_eq!(fragment_albedo(CUTOUT), Some(Albedo { set: 0, binding: 3, uv: 0, colour: 1, scalar: false, scaled: false, studs: false, cutout: true }));
        assert_eq!(fragment_albedo(FS), Some(Albedo { set: 0, binding: 3, uv: 0, colour: 1, scalar: false, scaled: false, studs: false, cutout: false }));
        assert_eq!(fragment_albedo(DETAIL), Some(Albedo { set: 0, binding: 3, uv: 0, colour: 1, scalar: true, scaled: false, studs: false, cutout: false }));
        const TILES: &[u32] = include!("test_fs_tiles.spv.rs");
        assert_eq!(fragment_albedo(TILES), Some(Albedo { set: 1, binding: 3, uv: 0, colour: 1, scalar: false, scaled: true, studs: false, cutout: false }));
        assert_eq!(fragment_albedo(SCALED), None, "scaled coordinates are not followed");
        assert_eq!(fragment_albedo(VS), None, "a vertex shader has none");
        // The test vertex shader passes its colour at 1 and has no texture
        // coordinates.
        assert_eq!(vertex_info(VS), Some(VertexInfo { colour: 1, uv: None, studs: None, tint: None, normal: true, skinned: false, terrain: false }));
        assert!(vertex_info(SKINNED).is_some_and(|v| v.skinned && v.normal));
    }

    #[test]
    fn the_roughness_picture_is_found_by_what_the_engine_makes_of_it() {
        const ROUGH: &[u32] = include!("test_fs_rough.spv.rs");
        const MIXED: &[u32] = include!("test_fs_rough_mixed.spv.rs");
        const FS: &[u32] = include!("test_fs.spv.rs");
        assert_eq!(roughness_map(MIXED), Some((5, 1)));
        assert_eq!(roughness_map(ROUGH), Some((5, 1)));
        assert_eq!(roughness_map(FS), None);
    }

    #[test]
    fn a_surface_s_own_tint_is_captured_beside_the_part_s_colour() {
        const SURFACE: &[u32] = include!("test_vs_surface.spv.rs");
        assert_eq!(
            vertex_info(SURFACE),
            Some(VertexInfo { colour: 1, uv: Some(3), studs: None, tint: Some(4), normal: true, skinned: false, terrain: false })
        );
        let out = instrument_vertex(SURFACE).expect("instrumented");
        validate(&out);
        let list = instructions(&out).unwrap();
        // The world position is at the first free location, the tint, a
        // number of ours, at the next.
        let captured = |location: u32, offset: u32| {
            let v = output_at(&out, location);
            list.iter().any(|i| i.op == OP_DECORATE && i.len == 4 && out[i.at + 1..i.at + 4] == [v, DECORATION_OFFSET, offset])
        };
        assert!(captured(1, COLOUR_OFFSET) && captured(3, UV_OFFSET) && captured(5, WORLD_OFFSET) && captured(6, TINT_OFFSET));
        assert!(!captured(4, TINT_OFFSET), "the shader's own is a vec3, too long for the place");
    }

    #[test]
    fn terrain_is_captured_without_a_colour() {
        const TERRAIN: &[u32] = include!("test_terrain.spv.rs");
        const NOCAMERA: &[u32] = include!("test_terrain_nocamera.spv.rs");
        for (words, what) in [(TERRAIN, "with a camera vector"), (NOCAMERA, "without one")] {
            assert_eq!(vertex_info(words), Some(VertexInfo { colour: u32::MAX, uv: None, studs: None, tint: None, normal: false, skinned: false, terrain: true }), "{what}");
            let out = instrument_vertex(words).unwrap_or_else(|e| panic!("{what}: {e}"));
            validate(&out);
            // The world position (and the camera vector where there is one)
            // are captured, no colour.
            let list = instructions(&out).unwrap();
            let offsets: Vec<u32> = list
                .iter()
                .filter(|i| i.op == OP_DECORATE && out[i.at + 2] == DECORATION_OFFSET)
                .map(|i| out[i.at + 3])
                .collect();
            assert!(offsets.contains(&WORLD_OFFSET) && !offsets.contains(&COLOUR_OFFSET), "{what}: {offsets:?}");
            assert_eq!(offsets.contains(&CAMERA_OFFSET), words == TERRAIN, "{what}");
        }
        // A float position is no terrain: without a colour it stays out.
        let list = instructions(VS).unwrap();
        let flow = Flow::new(VS, &list);
        assert!(!is_terrain(VS, &list, &flow));
    }

    /// Prints what is found in the shaders of `INTOXICATED_SPV_DIR` (from
    /// `INTOXICATED_RT_DUMP`), one a line.
    #[test]
    #[ignore = "needs a directory of dumped shaders"]
    fn list_the_textures_of_dumped_shaders() {
        let dir = std::env::var("INTOXICATED_SPV_DIR").expect("INTOXICATED_SPV_DIR");
        for f in std::fs::read_dir(dir).expect("the directory").flatten() {
            let path = f.path();
            if path.extension().is_none_or(|e| e != "spv") {
                continue;
            }
            let words: Vec<u32> = std::fs::read(&path).expect("a shader").chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            if let Ok(out) = instrument_vertex(&words) {
                validate(&out);
            }
            println!("SPV {} {:?} {:?}", path.display(), fragment_albedo(&words), vertex_info(&words));
        }
    }

    #[test]
    fn the_suns_cascades_are_found_by_their_place() {
        let with = |set: u32, binding: u32| {
            let decorate = 4 << 16 | OP_DECORATE as u32;
            [0x0723_0203, 0x1_0000, 0, 10, 0, decorate, 7, DECORATION_BINDING, binding, decorate, 7, DECORATION_DESCRIPTOR_SET, set]
        };
        assert!(reads_sun_cascades(&with(MATERIAL_SET, SUN_CASCADES)));
        assert!(!reads_sun_cascades(&with(MATERIAL_SET, 2)));
        assert!(!reads_sun_cascades(&with(GRID_SET, SUN_CASCADES)));
    }

    #[test]
    fn the_light_grid_is_found_by_its_places() {
        const GRID: &[u32] = include!("test_grid.spv.rs");
        const FS: &[u32] = include!("test_fs.spv.rs");
        const VS: &[u32] = include!("test_vs.spv.rs");
        assert!(reads_light_grid(GRID));
        assert!(!reads_light_grid(FS), "no 3D textures");
        assert!(!reads_light_grid(VS), "a vertex shader");
        // The same shader with one of the two elsewhere.
        let mut moved = GRID.to_vec();
        let at = moved.windows(2).position(|w| w == [DECORATION_BINDING, GRID_SKY]).expect("its binding");
        moved[at + 1] = 5;
        assert!(!reads_light_grid(&moved));
    }

    #[test]
    fn the_neon_material_gives_off_light() {
        const NEON: &[u32] = include!("test_neon.spv.rs");
        const FS: &[u32] = include!("test_fs.spv.rs");
        let e = fragment_emission(NEON).expect("found");
        assert!((e.gain - 1.35).abs() < 1e-6 && e.power == 4.0 && e.scale == 4.0, "{e:?}");
        assert_eq!(e.packed() >> 24, 255);
        assert_eq!(fragment_emission(FS), None, "a lit shader gives off none");
        assert_eq!(fragment_emission(VS), None, "a vertex shader has none");
        if let Ok(dir) = std::env::var("INTOXICATED_TEST_SHADERS") {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let bytes = std::fs::read(&path).unwrap();
                let words: Vec<u32> = bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                if let Some(e) = fragment_emission(&words) {
                    eprintln!("EMISSIVE {} {e:?}", path.display());
                }
                if let Some(v) = vertex_info(&words).filter(|v| v.terrain) {
                    let out = instrument_vertex(&words);
                    eprintln!("TERRAIN {} {v:?} {:?}", path.display(), out.as_ref().map(|o| o.len()));
                    if let Ok(o) = out {
                        validate(&o);
                    }
                }
            }
        }
    }

    #[test]
    fn anything_else_is_left_alone() {
        assert_eq!(instrument_vertex(&[1, 2, 3]), Err("not SPIR-V"));
        let mut frag = VS.to_vec();
        // The entry point's execution model, made Fragment (4).
        let list = instructions(&frag).unwrap();
        let e = list.iter().find(|i| i.op == OP_ENTRY_POINT).unwrap().at;
        frag[e + 1] = 4;
        assert_eq!(instrument_vertex(&frag), Err("no vertex entry point"));
        // An instruction that runs past the end of the module.
        let mut cut = VS.to_vec();
        let last = cut.len() - 1;
        cut[last] = (5 << 16) | (cut[last] & 0xffff);
        assert_eq!(instrument_vertex(&cut), Err("a malformed instruction"));
    }

    /// The instrumented module is valid Vulkan SPIR-V, whenever the
    /// system's validator is there to say so.
    #[test]
    fn the_instrumented_module_validates() {
        validate(&instrument_vertex(VS).unwrap());
    }

    fn validate(out: &[u32]) {
        const VAL: &str = "/usr/local/bin/spirv-val";
        if !std::path::Path::new(VAL).is_file() {
            return;
        }
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("intoxicated-rt-test-{}-{n}.spv", std::process::id()));
        std::fs::write(&path, out.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
        let run = std::process::Command::new(VAL).args(["--target-env", "vulkan1.0"]).arg(&path).output().unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    }

    #[test]
    fn the_hash_tells_modules_apart() {
        let out = instrument_vertex(VS).unwrap();
        assert_ne!(hash(VS), hash(&out));
        assert_eq!(hash(VS), hash(&VS.to_vec()));
    }
}
