//! Editing the owner's own objects with the mouse: which one is selected,
//! the handles to move, turn and resize it, snapping, undo. The toolbar is
//! `menu/build.rs`; the handles are drawn by `ssr.comp` (`apply_handles`)
//! from what [`handles`] gives it, so they sit still on the object however
//! late the camera gets here.

use super::*;

/// The camera as the trace last measured it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Camera {
    pub at: [f32; 3],
    pub right: [f32; 3],
    pub up: [f32; 3],
    pub forward: [f32; 3],
    /// Tangents of half the fields of view.
    pub tan: [f32; 2],
}

impl Camera {
    /// The ray through a point of the picture, `size` large.
    fn ray(&self, p: [f32; 2], size: [f32; 2]) -> [f32; 3] {
        let (x, y) = ((2.0 * p[0] / size[0] - 1.0) * self.tan[0], (1.0 - 2.0 * p[1] / size[1]) * self.tan[1]);
        unit(std::array::from_fn(|i| self.forward[i] + x * self.right[i] + y * self.up[i])).unwrap_or(self.forward)
    }

    fn depth(&self, w: [f32; 3]) -> f32 {
        dot(sub(w, self.at), self.forward)
    }

    fn project(&self, w: [f32; 3], size: [f32; 2]) -> Option<[f32; 2]> {
        let (v, z) = (sub(w, self.at), self.depth(w));
        (z > 0.1).then(|| {
            let (x, y) = (dot(v, self.right) / (z * self.tan[0]), dot(v, self.up) / (z * self.tan[1]));
            [(x * 0.5 + 0.5) * size[0], (0.5 - y * 0.5) * size[1]]
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Tool {
    #[default]
    Select,
    Move,
    Turn,
    Size,
}

struct Drag {
    /// Twice the axis, and one more for the handle on its far side.
    handle: usize,
    from: f32,
    start: Object,
    before: Vec<Object>,
}

pub(super) struct Edit {
    on: bool,
    selected: Option<usize>,
    tool: Tool,
    snap: bool,
    hover: Option<usize>,
    drag: Option<Drag>,
    undo: Vec<Vec<Object>>,
    redo: Vec<Vec<Object>>,
}

impl Edit {
    pub(super) const NEW: Edit = Edit { on: false, selected: None, tool: Tool::Select, snap: true, hover: None, drag: None, undo: Vec::new(), redo: Vec::new() };

    pub(super) fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Another scene is there: nothing chosen in it, nothing to undo.
    pub(super) fn forget(&mut self) {
        (self.selected, self.hover, self.drag) = (None, None, None);
        self.undo.clear();
        self.redo.clear();
    }
}

const UNDO_MOST: usize = 100;
const SNAP_STUDS: f32 = 0.5;
const SNAP_DEGREES: f32 = 15.0;
const SMALLEST: f32 = 0.1;
/// How near the pointer has to come to a handle, in points.
const REACH: f32 = 9.0;

fn along(p: [f32; 3], d: [f32; 3], t: f32) -> [f32; 3] {
    std::array::from_fn(|i| p[i] + d[i] * t)
}

/// Rows of the turn by `angle` around the unit vector `a`.
fn around(a: [f32; 3], angle: f32) -> [[f32; 3]; 3] {
    let (s, c) = angle.sin_cos();
    let k = 1.0 - c;
    [
        [c + a[0] * a[0] * k, a[0] * a[1] * k - a[2] * s, a[0] * a[2] * k + a[1] * s],
        [a[1] * a[0] * k + a[2] * s, c + a[1] * a[1] * k, a[1] * a[2] * k - a[0] * s],
        [a[2] * a[0] * k - a[1] * s, a[2] * a[1] * k + a[0] * s, c + a[2] * a[2] * k],
    ]
}

/// The object's own axes in the world.
fn axes(o: &Object) -> [[f32; 3]; 3] {
    std::array::from_fn(|i| turned(o, std::array::from_fn(|k| f32::from(k == i))))
}

/// `o` turned by `angle` around the world direction `a`, as three angles.
fn turn_by(o: &Object, a: [f32; 3], angle: f32) -> [f32; 3] {
    let r = around(a, angle);
    // Columns: where the object's axes go.
    let m = axes(o).map(|v| r.map(|row| dot(row, v)));
    let y = (-m[0][2]).clamp(-1.0, 1.0).asin();
    let (x, z) = if m[0][2].abs() < 0.99999 {
        (m[1][2].atan2(m[2][2]), m[0][1].atan2(m[0][0]))
    } else {
        ((-m[2][1]).atan2(m[1][1]), 0.0)
    };
    [x, y, z].map(f32::to_degrees)
}

struct Handles {
    /// Their length in studs, the same on the screen however far away.
    long: f32,
    axes: [[f32; 3]; 3],
    /// From the middle to where the object ends along each.
    ends: [f32; 3],
    ring: f32,
}

fn handles_of(o: &Object, tool: Tool, cam: &Camera) -> Handles {
    let own = axes(o);
    let long = 0.2 * cam.depth(o.at).max(0.5) * cam.tan[1];
    let world = tool == Tool::Move;
    let axes = if world { [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]] } else { own };
    let ends = std::array::from_fn(|i| {
        if world { (0..3).map(|k| 0.5 * o.size[k] * own[k][i].abs()).sum() } else { 0.5 * o.size[i] }
    });
    Handles { long, axes, ends, ring: (0.5 * dot(o.size, o.size).sqrt() + 0.1 * long).max(long) }
}

fn off_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (d, v) = ([b[0] - a[0], b[1] - a[1]], [p[0] - a[0], p[1] - a[1]]);
    let t = ((v[0] * d[0] + v[1] * d[1]) / (d[0] * d[0] + d[1] * d[1]).max(1e-6)).clamp(0.0, 1.0);
    (v[0] - t * d[0]).hypot(v[1] - t * d[1])
}

/// The handle under the pointer.
fn handle_at(o: &Object, tool: Tool, cam: &Camera, p: [f32; 2], size: [f32; 2]) -> Option<usize> {
    let h = handles_of(o, tool, cam);
    let reach = REACH * (size[1] / 1080.0).clamp(1.0, 3.0);
    let mut best = None;
    let mut take = |i: usize, d: f32| {
        if d < best.map_or(reach, |(_, b)| b) {
            best = Some((i, d));
        }
    };
    for i in 0..3 {
        if tool == Tool::Turn {
            let (u, v) = beside(h.axes[i]);
            let at = |k: usize| {
                let (s, c) = (k as f32 * std::f32::consts::TAU / 64.0).sin_cos();
                cam.project(along(along(o.at, u, c * h.ring), v, s * h.ring), size)
            };
            for k in 0..64 {
                if let (Some(a), Some(b)) = (at(k), at(k + 1)) {
                    take(2 * i, off_segment(p, a, b));
                }
            }
            continue;
        }
        for far in 0..2 {
            let d = h.axes[i].map(|x| if far == 1 { -x } else { x });
            let from = if tool == Tool::Size { 0.4 } else { 0.15 };
            let to = if tool == Tool::Size { 0.4 } else { 1.0 };
            let (a, b) = (along(o.at, d, h.ends[i] + from * h.long), along(o.at, d, h.ends[i] + to * h.long));
            if let (Some(a), Some(b)) = (cam.project(a, size), cam.project(b, size)) {
                take(2 * i + far, off_segment(p, a, b));
            }
        }
    }
    best.map(|b| b.0)
}

/// Two directions across `a`: with it, right-handed.
fn beside(a: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let u = unit(cross(a, if a[1].abs() < 0.9 { [0.0, 1.0, 0.0] } else { [1.0, 0.0, 0.0] })).unwrap_or([1.0, 0.0, 0.0]);
    (u, cross(a, u))
}

/// Where along the handle's axis the pointer is: studs, or radians of a turn.
fn grip(o: &Object, tool: Tool, handle: usize, cam: &Camera, d: [f32; 3]) -> Option<f32> {
    let w = sub(o.at, cam.at);
    if tool == Tool::Turn {
        let a = axes(o)[handle / 2];
        let across = dot(a, d);
        if across.abs() < 0.02 {
            return None;
        }
        let t = dot(a, w) / across;
        let hit = sub(along(cam.at, d, t), o.at);
        let (u, v) = beside(a);
        return (t > 0.0).then(|| dot(hit, v).atan2(dot(hit, u)));
    }
    let a = if tool == Tool::Move { std::array::from_fn(|k| f32::from(k == handle / 2)) } else { axes(o)[handle / 2] };
    let b = dot(a, d);
    let s = (b * dot(d, w) - dot(a, w)) / (1.0 - b * b);
    (1.0 - b * b > 1e-3 && s.abs() < 1.0e4).then_some(s)
}

/// The nearest object the ray meets.
fn pick(objects: &[Object], from: [f32; 3], d: [f32; 3]) -> Option<usize> {
    let mut best: Option<(usize, f32)> = None;
    for (i, o) in objects.iter().enumerate().filter(|(_, o)| !o.hidden) {
        let (m, r2) = (sub(o.at, from), 0.25 * dot(o.size, o.size));
        if dot(m, m) - dot(m, d) * dot(m, d) > r2 {
            continue;
        }
        for t in o.model.iter() {
            let [a, b, c] = std::array::from_fn(|k| placed(o, &t[k]).0);
            let (e, f) = (sub(b, a), sub(c, a));
            let h = cross(d, f);
            let det = dot(e, h);
            if det.abs() < 1e-9 {
                continue;
            }
            let s = sub(from, a);
            let u = dot(s, h) / det;
            let q = cross(s, e);
            let (v, t) = (dot(d, q) / det, dot(f, q) / det);
            if u >= 0.0 && v >= 0.0 && u + v <= 1.0 && t > 0.05 && best.is_none_or(|(_, n)| t < n) {
                best = Some((i, t));
            }
        }
    }
    best.map(|b| b.0)
}

fn to_step(v: f32, step: f32, on: bool) -> f32 {
    if on { (v / step).round() * step } else { v }
}

impl Scene {
    pub(super) fn keep(&mut self, before: Vec<Object>) {
        self.edit.undo.push(before);
        if self.edit.undo.len() > UNDO_MOST {
            self.edit.undo.remove(0);
        }
        self.edit.redo.clear();
    }

    pub(super) fn changed(&mut self) {
        self.version += 1;
        COUNT.store(self.objects.len(), Relaxed);
        if self.edit.selected.is_some_and(|i| i >= self.objects.len()) {
            (self.edit.selected, self.edit.drag, self.edit.hover) = (None, None, None);
        }
    }

    fn step(&mut self, back: bool) {
        self.edit.drag = None;
        let from = if back { &mut self.edit.undo } else { &mut self.edit.redo };
        let Some(objects) = from.pop() else { return };
        let was = std::mem::replace(&mut self.objects, objects);
        if back { &mut self.edit.redo } else { &mut self.edit.undo }.push(was);
        self.changed();
    }

    fn drag_to(&mut self, cam: &Camera, d: [f32; 3]) {
        let e = &self.edit;
        let (Some(g), Some(i)) = (&e.drag, e.selected) else { return };
        let (axis, side) = (g.handle / 2, if g.handle % 2 == 1 { -1.0 } else { 1.0 });
        let Some(now) = grip(&g.start, e.tool, g.handle, cam, d) else { return };
        let mut o = g.start.clone();
        match e.tool {
            Tool::Select => return,
            // The place itself on the grid, not how far it went.
            Tool::Move => o.at[axis] = to_step(o.at[axis] + now - g.from, SNAP_STUDS, e.snap),
            Tool::Turn => o.turn = turn_by(&g.start, axes(&g.start)[axis], to_step((now - g.from).to_degrees(), SNAP_DEGREES, e.snap).to_radians()),
            Tool::Size => {
                let least = if e.snap { SNAP_STUDS } else { SMALLEST };
                let long = to_step(o.size[axis] + side * (now - g.from), SNAP_STUDS, e.snap).clamp(least, 2048.0);
                o.at = along(o.at, axes(&g.start)[axis], 0.5 * side * (long - o.size[axis]));
                o.size[axis] = long;
            }
        }
        let was = &self.objects[i];
        if (was.at, was.turn, was.size) != (o.at, o.turn, o.size) {
            self.objects[i] = o;
            self.changed();
        }
    }
}

/// What the toolbar shows: the tool, whether it snaps, whether something is
/// selected, can be undone and redone, how many objects and triangles.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Shown {
    pub tool: Tool,
    pub snap: bool,
    pub selected: bool,
    pub undo: bool,
    pub redo: bool,
    pub objects: usize,
    pub triangles: usize,
}

pub(crate) fn shown() -> Shown {
    let s = scene();
    let e = &s.edit;
    Shown {
        tool: e.tool,
        snap: e.snap,
        selected: e.selected.is_some(),
        undo: !e.undo.is_empty(),
        redo: !e.redo.is_empty(),
        objects: s.objects.len(),
        triangles: s.objects.iter().map(|o| o.model.len()).sum(),
    }
}

/// The selected object, for the panel.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Look {
    pub name: String,
    pub triangles: usize,
    pub at: [f32; 3],
    pub size: [f32; 3],
    pub turn: [f32; 3],
    pub colour: [f32; 3],
    pub metal: f32,
    pub rough: f32,
}

pub(crate) fn look() -> Option<Look> {
    let s = scene();
    let o = &s.objects[s.edit.selected?];
    Some(Look {
        name: o.name.clone(),
        triangles: o.model.len(),
        at: o.at,
        size: o.size,
        turn: o.turn,
        colour: o.colour,
        metal: o.metal,
        rough: o.rough,
    })
}

/// The selected object in this colour and material. `first`: a step to undo
/// begins, which the rest of a slider's way belongs to.
pub(crate) fn paint(colour: [f32; 3], metal: f32, rough: f32, first: bool) {
    let mut s = scene();
    let Some(i) = s.edit.selected else { return };
    if first {
        let before = s.objects.clone();
        s.keep(before);
    }
    let o = &mut s.objects[i];
    if (o.colour, o.metal, o.rough) != (colour, metal, rough) {
        (o.colour, o.metal, o.rough) = (colour, metal, rough);
        s.changed();
    }
}

/// One object in the list.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub name: String,
    pub colour: [f32; 3],
    pub hidden: bool,
    pub selected: bool,
}

/// The list, and the triangles of all.
pub(crate) fn rows() -> (Vec<Row>, usize) {
    let s = scene();
    let row = |(i, o): (usize, &Object)| Row { name: o.name.clone(), colour: o.colour, hidden: o.hidden, selected: s.edit.selected == Some(i) };
    (s.objects.iter().enumerate().map(row).collect(), s.objects.iter().map(|o| o.model.len()).sum())
}

/// A shape's or a file's name for the list.
pub(super) fn first_name(what: &str) -> String {
    let mut n = tidy_name(what.rsplit('/').next().unwrap_or(what));
    if let Some(first) = n.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    n
}

pub(super) fn tidy_name(name: &str) -> String {
    name.trim().chars().filter(|c| !c.is_control()).take(32).collect()
}

/// Selects object `i`, as a click on it does.
pub(crate) fn choose(i: usize) {
    let mut s = scene();
    if i < s.objects.len() {
        (s.edit.selected, s.edit.drag, s.edit.hover) = (Some(i), None, None);
    }
}

/// One change of object `i` that can be undone.
fn change(i: Option<usize>, how: impl FnOnce(&mut Object)) {
    let mut s = scene();
    let Some(i) = i.or(s.edit.selected).filter(|&i| i < s.objects.len()) else { return };
    let before = s.objects.clone();
    s.keep(before);
    how(&mut s.objects[i]);
    s.changed();
}

pub(crate) fn hide(i: usize) {
    change(Some(i), |o| o.hidden = !o.hidden);
}

pub(crate) fn rename(name: &str) {
    let name = tidy_name(name);
    if !name.is_empty() && look().is_some_and(|l| l.name != name) {
        change(None, |o| o.name = name);
    }
}

/// The selected object's position (0), size (1) or turn (2) along axis `k`.
pub(crate) fn set_number(what: usize, k: usize, v: f32) {
    if !v.is_finite() || k > 2 {
        return;
    }
    change(None, |o| match what {
        0 => o.at[k] = v.clamp(-1.0e6, 1.0e6),
        1 => o.size[k] = v.clamp(SMALLEST, 2048.0),
        _ => o.turn[k] = v % 360.0,
    });
}

pub(crate) fn set_on(on: bool) {
    let mut s = scene();
    s.edit.on = on;
    (s.edit.drag, s.edit.hover) = (None, None);
}

pub(crate) fn set_tool(t: Tool) {
    let mut s = scene();
    (s.edit.tool, s.edit.drag, s.edit.hover) = (t, None, None);
}

pub(crate) fn flip_snap() {
    let mut s = scene();
    s.edit.snap = !s.edit.snap;
}

pub(crate) fn step(back: bool) {
    scene().step(back);
}

/// A new object in front of the camera, selected.
pub(crate) fn add(what: &str, camera: Option<Camera>) -> Result<(), String> {
    let cam = camera.ok_or("the camera is not known yet")?;
    let snap = scene().edit.snap;
    let at = along(cam.at, cam.forward, 16.0).map(|v| to_step(v, SNAP_STUDS, snap));
    let [x, y, z] = at.map(|v| v.to_string());
    control(&["add", what, &x, &y, &z], None)?;
    let mut s = scene();
    s.edit.selected = s.objects.len().checked_sub(1);
    if s.edit.tool == Tool::Select {
        s.edit.tool = Tool::Move;
    }
    Ok(())
}

pub(crate) fn copy() -> Result<(), String> {
    let mut s = scene();
    let Some(mut o) = s.edit.selected.map(|i| s.objects[i].clone()) else { return Ok(()) };
    if s.objects.len() >= MOST_OBJECTS || s.objects.iter().map(|o| o.model.len()).sum::<usize>() + o.model.len() > MOST_IN_ALL {
        return Err("no room for another".into());
    }
    let before = s.objects.clone();
    s.keep(before);
    o.at[0] += o.size[0].max(1.0);
    o.hidden = false;
    s.objects.push(o);
    s.edit.selected = Some(s.objects.len() - 1);
    s.changed();
    Ok(())
}

pub(crate) fn delete() {
    let mut s = scene();
    let Some(i) = s.edit.selected.take() else { return };
    let before = s.objects.clone();
    s.keep(before);
    s.objects.remove(i);
    (s.edit.drag, s.edit.hover) = (None, None);
    s.changed();
}

/// The pointer at `p` of a picture `size` large. Whether a handle has it.
pub(crate) fn motion(p: [f32; 2], size: [f32; 2], camera: Option<Camera>) -> bool {
    let Some(cam) = camera else { return false };
    let mut s = scene();
    if s.edit.drag.is_some() {
        s.drag_to(&cam, cam.ray(p, size));
        return true;
    }
    let hover = s.edit.selected.filter(|&i| s.edit.tool != Tool::Select && !s.objects[i].hidden).and_then(|i| handle_at(&s.objects[i], s.edit.tool, &cam, p, size));
    s.edit.hover = hover;
    hover.is_some()
}

/// The left button went down there: a handle, else what is under it.
pub(crate) fn press(p: [f32; 2], size: [f32; 2], camera: Option<Camera>) {
    let Some(cam) = camera else { return };
    let mut s = scene();
    let (tool, d) = (s.edit.tool, cam.ray(p, size));
    if let Some(i) = s.edit.selected.filter(|&i| tool != Tool::Select && !s.objects[i].hidden) {
        if let Some(handle) = handle_at(&s.objects[i], tool, &cam, p, size) {
            let start = s.objects[i].clone();
            if let Some(from) = grip(&start, tool, handle, &cam, d) {
                let before = s.objects.clone();
                s.edit.hover = Some(handle);
                s.edit.drag = Some(Drag { handle, from, start, before });
            }
            return;
        }
    }
    s.edit.selected = pick(&s.objects, cam.at, d);
    s.edit.hover = None;
}

pub(crate) fn release() {
    let mut s = scene();
    if let (Some(g), Some(i)) = (s.edit.drag.take(), s.edit.selected) {
        let (a, b) = (&g.start, &s.objects[i]);
        if (a.at, a.turn, a.size) != (b.at, b.turn, b.size) {
            s.keep(g.before);
        }
    }
}

/// The word of the header that says what to draw, and the eight vec4 it is
/// drawn from (`ssr.comp` `prop_gizmo`): the middle and the handles' length,
/// the object's axes and half its size, the handles' axes and where the
/// object ends along each, the rings' radius.
pub(super) fn handles(s: &Scene, camera: Option<Camera>) -> (u32, [[f32; 4]; 8]) {
    let mut out = [[0.0; 4]; 8];
    let e = &s.edit;
    let (Some(o), Some(cam)) = (e.selected.filter(|_| e.on).map(|i| &s.objects[i]).filter(|o| !o.hidden), camera) else { return (0, out) };
    let h = handles_of(o, e.tool, &cam);
    let own = axes(o);
    out[0] = [o.at[0], o.at[1], o.at[2], h.long];
    for i in 0..3 {
        out[1 + i] = [own[i][0], own[i][1], own[i][2], 0.5 * o.size[i]];
        out[4 + i] = [h.axes[i][0], h.axes[i][1], h.axes[i][2], h.ends[i]];
    }
    out[7][0] = h.ring;
    (1 + e.tool as u32 | e.hover.map_or(0, |h| h as u32 + 1) << 4, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: [f32; 2] = [1600.0, 900.0];

    fn cam() -> Camera {
        Camera { at: [0.0, 0.0, 10.0], right: [1.0, 0.0, 0.0], up: [0.0, 1.0, 0.0], forward: [0.0, 0.0, -1.0], tan: [16.0 / 9.0, 1.0] }
    }

    fn object() -> Object {
        Object { name: "block".into(), from: "block".into(), model: Arc::new(block()), at: [0.0; 3], size: [2.0; 3], turn: [0.0; 3], colour: [1.0; 3], metal: 0.0, rough: 0.5, hidden: false }
    }

    fn with(tool: Tool) -> Scene {
        let mut s = Scene { objects: vec![object()], version: 1, edit: Edit::NEW };
        (s.edit.on, s.edit.selected, s.edit.tool, s.edit.snap) = (true, Some(0), tool, false);
        s
    }

    fn drag(s: &mut Scene, handle: usize, a: [f32; 3], b: [f32; 3]) {
        let c = cam();
        let (a, b) = (c.project(a, SIZE).unwrap(), c.project(b, SIZE).unwrap());
        let start = s.objects[0].clone();
        let from = grip(&start, s.edit.tool, handle, &c, c.ray(a, SIZE)).unwrap();
        s.edit.drag = Some(Drag { handle, from, start, before: vec![] });
        s.drag_to(&c, c.ray(b, SIZE));
    }

    #[test]
    fn a_ray_goes_where_the_point_was_projected_from() {
        let c = cam();
        let w = [1.5, -2.0, 3.0];
        let d = c.ray(c.project(w, SIZE).unwrap(), SIZE);
        let want = unit(sub(w, c.at)).unwrap();
        assert!((0..3).all(|i| (d[i] - want[i]).abs() < 1e-5));
        assert!(c.project([0.0, 0.0, 11.0], SIZE).is_none(), "behind it");
    }

    #[test]
    fn a_click_takes_the_nearest_object_and_none_beside_them() {
        let mut far = object();
        far.at = [0.0, 0.0, -10.0];
        let c = cam();
        let all = [far, object()];
        assert_eq!(pick(&all, c.at, c.ray([800.0, 450.0], SIZE)), Some(1));
        assert_eq!(pick(&all, c.at, c.ray([10.0, 10.0], SIZE)), None);
    }

    #[test]
    fn dragging_moves_and_resizes_by_what_the_pointer_did() {
        let mut s = with(Tool::Move);
        drag(&mut s, 0, [2.0, 0.0, 0.0], [5.0, 0.0, 0.0]);
        assert!((s.objects[0].at[0] - 3.0).abs() < 1e-3 && s.objects[0].at[1] == 0.0);
        let mut s = with(Tool::Size);
        drag(&mut s, 1, [-1.5, 0.0, 0.0], [-4.5, 0.0, 0.0]);
        let o = &s.objects[0];
        // The far side stays where it is.
        assert!((o.size[0] - 5.0).abs() < 1e-3 && (o.at[0] + 1.5).abs() < 1e-3, "{o:?}");
        s.edit.snap = true;
        drag(&mut s, 0, [1.5, 0.0, 0.0], [-9.0, 0.0, 0.0]);
        assert_eq!(s.objects[0].size[0], SNAP_STUDS, "never gone");
    }

    #[test]
    fn a_ring_turns_and_the_angles_say_the_same_turn() {
        let mut s = with(Tool::Turn);
        drag(&mut s, 4, [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]);
        assert!((s.objects[0].turn[2].abs() - 90.0).abs() < 0.1, "{:?}", s.objects[0].turn);
        for turn in [[20.0, 30.0, 40.0], [-170.0, 80.0, 10.0], [15.0, 90.0, 0.0]] {
            let mut o = object();
            o.turn = turn;
            let a = unit([1.0, 2.0, -0.5]).unwrap();
            let want = axes(&o).map(|v| around(a, 0.7).map(|r| dot(r, v)));
            o.turn = turn_by(&o, a, 0.7);
            let got = axes(&o);
            assert!((0..9).all(|k| (got[k / 3][k % 3] - want[k / 3][k % 3]).abs() < 1e-3), "{turn:?}: {got:?} {want:?}");
        }
    }

    #[test]
    fn each_handle_is_found_where_it_is_drawn() {
        let (c, o) = (cam(), object());
        let h = handles_of(&o, Tool::Move, &c);
        let p = c.project([h.ends[0] + 0.6 * h.long, 0.0, 0.0], SIZE).unwrap();
        assert_eq!(handle_at(&o, Tool::Move, &c, p, SIZE), Some(0));
        assert_eq!(handle_at(&o, Tool::Move, &c, [p[0], p[1] + 40.0], SIZE), None);
        let p = c.project([0.0, -h.ends[1] - 0.4 * h.long, 0.0], SIZE).unwrap();
        assert_eq!(handle_at(&o, Tool::Size, &c, p, SIZE), Some(3));
    }

    #[test]
    fn undo_and_redo_go_back_and_forth() {
        let mut s = with(Tool::Move);
        let before = s.objects.clone();
        s.keep(before);
        s.objects.clear();
        s.changed();
        assert_eq!(s.edit.selected, None, "what was selected is gone");
        s.step(true);
        assert_eq!(s.objects.len(), 1);
        s.step(false);
        assert_eq!(s.objects.len(), 0);
        s.step(false);
        assert_eq!(s.objects.len(), 0, "nothing more to redo");
    }
}
