//! The build tools' bar: a tool, a new object, undo. While it is up the left
//! button builds and the game keeps the keyboard, but for the keys the bar
//! shows; the right button turns the camera as ever. What the tools do is
//! `rt/props/edit.rs`.

use super::paint::{Canvas, Colour, Rect, Weight};
use super::*;
use crate::android::rt::props::edit::{self, Look, Shown, Tool};
use crate::android::rt::props::files;
use crate::android::rt::trace::camera;

#[path = "objects.rs"]
mod objects;
use objects::{Field, Over, Typed, What};
use std::path::PathBuf;

const CELL: f32 = 56.0;
const TALL: f32 = 52.0;
const GAP: f32 = 9.0;
/// Room for the game's own bar at the bottom of the screen.
const BELOW: f32 = 84.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Do {
    Use(Tool),
    Add(&'static str),
    Model,
    Snap,
    Undo,
    Redo,
    Copy,
    Delete,
    Done,
}

/// Each with its word and its key; `None` leaves a gap.
const BAR: [Option<(Do, &str, &str)>; 18] = [
    Some((Do::Use(Tool::Select), "Select", "1")),
    Some((Do::Use(Tool::Move), "Move", "2")),
    Some((Do::Use(Tool::Turn), "Turn", "3")),
    Some((Do::Use(Tool::Size), "Resize", "4")),
    None,
    Some((Do::Add("ball"), "Ball", "")),
    Some((Do::Add("block"), "Block", "")),
    Some((Do::Add("cylinder"), "Cylinder", "")),
    Some((Do::Model, "Model", "")),
    None,
    Some((Do::Snap, "Snap", "G")),
    Some((Do::Undo, "Undo", "^Z")),
    Some((Do::Redo, "Redo", "^Y")),
    None,
    Some((Do::Copy, "Copy", "^D")),
    Some((Do::Delete, "Delete", "Bksp")),
    None,
    Some((Do::Done, "Done", "")),
];

struct Bar {
    hover: Option<Do>,
    inside: bool,
    /// The left button went down here, on the bar or in the world.
    down: bool,
    hidden: bool,
    /// The panel's slider being dragged, by its place in [`SLIDERS`].
    slides: Option<usize>,
    over: Option<Part>,
    painted: Option<(Look, Option<Part>, (u32, u32), Option<Field>)>,
    /// What is being typed.
    field: Option<Field>,
    /// The list: the row it starts at, what the pointer is over, which row
    /// was selected when it last scrolled there.
    from: usize,
    row: Option<Over>,
    chosen: Option<usize>,
    listed: Option<objects::Painted>,
    /// The model files to choose from, while they are in the list's place.
    files: Option<Vec<PathBuf>>,
    /// Keys that went down as ours, until they are let go.
    keys: Vec<u64>,
    drawn: Option<(Shown, Option<Do>, (u32, u32), bool)>,
    fonts: Option<Fonts>,
}

static BAR_STATE: Mutex<Bar> =
    Mutex::new(Bar { hover: None, inside: false, down: false, hidden: false, slides: None, over: None, painted: None, field: None, from: 0, row: None, chosen: None, listed: None, files: None, keys: Vec::new(), drawn: None, fonts: None });
static ON: AtomicBool = AtomicBool::new(false);
static BAR_FRAME: Mutex<Option<Arc<Frame>>> = Mutex::new(None);
static PANEL_FRAME: Mutex<Option<Arc<Frame>>> = Mutex::new(None);
static LIST_FRAME: Mutex<Option<Arc<Frame>>> = Mutex::new(None);
/// What became of the last model, for the foot of the list.
static NOTE: Mutex<String> = Mutex::new(String::new());

pub(super) fn on() -> bool {
    ON.load(Relaxed)
}

pub(super) fn tip() -> Option<Arc<Frame>> {
    super::tip::frame()
}

pub(super) fn tick_tip(screen: (u32, u32)) {
    if screen.0 > 0 && screen.1 > 0 {
        super::tip::tick(screen, next_version);
    }
}

pub(super) fn frames() -> Vec<Arc<Frame>> {
    if !on() {
        return Vec::new();
    }
    [&BAR_FRAME, &PANEL_FRAME, &LIST_FRAME].into_iter().filter_map(|f| lock(f).clone()).collect()
}

fn no_frames() {
    (*lock(&BAR_FRAME), *lock(&PANEL_FRAME), *lock(&LIST_FRAME)) = (None, None, None);
}

pub(super) fn set_on(v: bool) {
    ON.store(v, Relaxed);
    edit::set_on(v);
    let mut b = lock(&BAR_STATE);
    (b.hover, b.inside, b.down, b.hidden, b.drawn) = (None, false, false, false, None);
    (b.slides, b.over, b.painted) = (None, None, None);
    (b.field, b.row, b.listed, b.from, b.files) = (None, None, None, 0, None);
    lock(&NOTE).clear();
    no_frames();
}

fn wide() -> f32 {
    BAR.iter().map(|b| if b.is_some() { CELL } else { GAP }).sum()
}

fn scale((w, h): (u32, u32)) -> f32 {
    (h as f32 / 1080.0).clamp(1.0, 3.0).min(w as f32 / (wide() + 16.0)).max(0.4)
}

/// The bar's corner in pixels of the picture.
fn corner(screen: (u32, u32)) -> (f32, f32) {
    let s = scale(screen);
    (((screen.0 as f32 - wide() * s) * 0.5).max(0.0).round(), (screen.1 as f32 - (TALL + BELOW) * s).max(0.0).round())
}

fn cells() -> impl Iterator<Item = (Rect, Option<(Do, &'static str, &'static str)>)> {
    BAR.iter().scan(0.0, |x, b| {
        let w = if b.is_some() { CELL } else { GAP };
        let r = Rect::new(*x, 0.0, w, TALL);
        *x += w;
        Some((r, *b))
    })
}

fn at(x: f32, y: f32, screen: (u32, u32)) -> (bool, Option<Do>) {
    let ((cx, cy), s) = (corner(screen), scale(screen));
    let (x, y) = ((x - cx) / s, (y - cy) / s);
    let on = cells().find(|(r, _)| r.has(x, y));
    (on.is_some(), on.and_then(|(_, b)| b.map(|b| b.0)))
}

fn run(d: Do) {
    let done = match d {
        Do::Use(t) => Ok(edit::set_tool(t)),
        Do::Add(what) => edit::add(what, camera()),
        Do::Model => Ok(flip_files()),
        Do::Snap => Ok(edit::flip_snap()),
        Do::Undo => Ok(edit::step(true)),
        Do::Redo => Ok(edit::step(false)),
        Do::Copy => edit::copy(),
        Do::Delete => Ok(edit::delete()),
        Do::Done => Ok(set_on(false)),
    };
    if let Err(why) = done {
        println!("[android] build tools: {why}");
    }
}

/// Shows the model files in the list's place, or the objects again.
fn flip_files() {
    let files = if lock(&BAR_STATE).files.is_some() { None } else { Some(files::list()) };
    lock(&NOTE).clear();
    let mut b = lock(&BAR_STATE);
    (b.files, b.from, b.row) = (files, 0, None);
}

/// Reads file `i` of those shown and puts it in front of the camera. Not on
/// this thread, which the game waits for.
fn take_file(i: usize) {
    let Some(file) = lock(&BAR_STATE).files.as_ref().and_then(|f| f.get(i).cloned()) else { return };
    let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
    *lock(&NOTE) = format!("Reading {name}");
    let read = move || {
        let done = file.to_str().ok_or_else(|| "its name is not readable".to_string()).and_then(|f| edit::add(f, camera()));
        match done {
            Ok(()) => {
                lock(&NOTE).clear();
                lock(&BAR_STATE).files = None;
            }
            Err(why) => {
                println!("[android] build tools: {why}");
                // Without the path before it, which is long.
                let why = file.to_str().and_then(|f| why.strip_prefix(f)?.strip_prefix(": ")).unwrap_or(&why).to_string();
                *lock(&NOTE) = why;
            }
        }
    };
    if let Err(e) = std::thread::Builder::new().name("model".into()).spawn(read) {
        *lock(&NOTE) = e.to_string();
    }
}

/// How many rows the list has, none when it is not shown.
fn rows_of(b: &Bar) -> Option<usize> {
    let n = b.files.as_ref().map_or_else(|| edit::shown().objects, Vec::len);
    (!b.hidden && (n > 0 || b.files.is_some())).then_some(n)
}

/// Whether the pointer is the build tools'.
pub(super) fn motion(x: f32, y: f32, screen: (u32, u32), game_holds: bool) -> bool {
    let mut b = lock(&BAR_STATE);
    if game_holds && !b.down {
        return false;
    }
    if let Some(i) = b.slides {
        let share = on_panel(x, y, screen).0;
        drop(b);
        slide(i, share, false);
        return true;
    }
    let over = if b.hidden || b.down || edit::look().is_none() { None } else { part_at(x, y, screen) };
    b.over = over;
    b.row = rows_of(&b).filter(|_| !b.down).and_then(|n| objects::over(x, y, screen, b.from, n));
    if over.is_some() || b.row.is_some() {
        (b.inside, b.hover) = (true, None);
        return true;
    }
    let (inside, hover) = if b.hidden || b.down { (false, None) } else { at(x, y, screen) };
    (b.inside, b.hover) = (inside, hover);
    let down = b.down;
    drop(b);
    edit::motion([x, y], [screen.0 as f32, screen.1 as f32], camera().filter(|_| !inside)) || inside || down
}

pub(super) fn button(button: u32, down: bool, x: f32, y: f32, screen: (u32, u32)) -> bool {
    let mut b = lock(&BAR_STATE);
    let (inside, act) = if b.hidden { (false, None) } else { at(x, y, screen) };
    let part = if b.hidden || edit::look().is_none() { None } else { part_at(x, y, screen) };
    let row = rows_of(&b).and_then(|n| objects::over(x, y, screen, b.from, n));
    let choosing = b.files.is_some();
    if button != 1 {
        return down && (inside || part.is_some() || row.is_some());
    }
    if !down {
        let ours = std::mem::take(&mut b.down);
        b.slides = None;
        drop(b);
        edit::release();
        return ours;
    }
    b.down = true;
    let typed = b.field.take();
    if let Some(Part::Slider(i)) = part {
        b.slides = Some(i);
    }
    drop(b);
    // A click elsewhere ends the typing, as Enter does.
    if let Some(f) = typed {
        finish(&f);
    }
    match row {
        Some(Over::Row(i) | Over::Eye(i)) if choosing => take_file(i),
        Some(Over::Row(i)) => edit::choose(i),
        Some(Over::Eye(i)) => edit::hide(i),
        _ => {}
    }
    if row.is_some() {
        return true;
    }
    if let Some(what) = part.and_then(|p| match p {
        Part::Name => Some(What::Name),
        Part::Number(i, k) => Some(What::Number(i, k)),
        _ => None,
    }) {
        begin(what);
        return true;
    }
    if let Some(part) = part {
        let share = on_panel(x, y, screen).0;
        press_part(part, share);
        return true;
    }
    match act {
        Some(d) => run(d),
        None if !inside => edit::press([x, y], [screen.0 as f32, screen.1 as f32], camera()),
        None => {}
    }
    true
}

/// The wheel over the list.
pub(super) fn wheel(x: f32, y: f32, detents: f32, screen: (u32, u32)) -> bool {
    let mut b = lock(&BAR_STATE);
    let Some(rows) = rows_of(&b).filter(|n| objects::over(x, y, screen, b.from, *n).is_some()) else { return false };
    let to = objects::first(b.from, rows) as f32 - detents;
    b.from = objects::first(to.max(0.0).round() as usize, rows);
    true
}

fn plain(v: f32) -> String {
    format!("{:.2}", if v.abs() < 0.005 { 0.0 } else { v })
}

/// Starts typing a name or a number of the selected object.
fn begin(what: What) {
    let field = edit::look().map(|l| {
        let text = match what {
            What::Name => l.name.clone(),
            What::Number(i, k) => plain([l.at, l.size, l.turn][i][k]),
        };
        Field::new(what, text)
    });
    lock(&BAR_STATE).field = field;
}

/// Takes over what was typed; what is no number changes nothing.
fn finish(f: &Field) {
    match f.what {
        What::Name => edit::rename(&f.text),
        What::Number(i, k) => {
            // As it was shown: the exact number stays.
            let same = edit::look().is_some_and(|l| plain([l.at, l.size, l.turn][i][k]) == f.text);
            if let Some(v) = objects::number(&f.text).filter(|_| !same) {
                edit::set_number(i, k, v);
            }
        }
    }
}

pub(super) fn inside() -> bool {
    on() && lock(&BAR_STATE).inside
}

pub(super) fn let_go() {
    let mut b = lock(&BAR_STATE);
    (b.down, b.slides, b.field) = (false, None, None);
    b.keys.clear();
    drop(b);
    edit::release();
}

/// What a key does, by its keysym and whether Control is held.
fn key_does(keysym: u64, control: bool) -> Option<Do> {
    Some(match (keysym, control) {
        (0x31, false) => Do::Use(Tool::Select),
        (0x32, false) => Do::Use(Tool::Move),
        (0x33, false) => Do::Use(Tool::Turn),
        (0x34, false) => Do::Use(Tool::Size),
        (0x67, false) => Do::Snap,
        (0xff08, false) => Do::Delete,
        (0x7a, true) => Do::Undo,
        (0x79, true) => Do::Redo,
        (0x64, true) => Do::Copy,
        _ => return None,
    })
}

/// A key of the bar's, or H, which hides it with the handles for a picture.
pub(super) fn key(down: bool, keysym: u64, state: u32, typing: bool) -> bool {
    let mut b = lock(&BAR_STATE);
    if !down {
        let had = b.keys.len();
        b.keys.retain(|k| *k != keysym);
        return b.keys.len() != had;
    }
    if typing {
        return false;
    }
    let mut field = b.field.take();
    if let Some(f) = &mut field {
        let typed = f.key(keysym, state & 4 != 0);
        if typed == Typed::Pass {
            b.field = field;
            return false;
        }
        if !b.keys.contains(&keysym) {
            b.keys.push(keysym);
        }
        if typed == Typed::Going {
            b.field = field;
            return true;
        }
        drop(b);
        if typed != Typed::Dropped {
            finish(f);
        }
        if let (Typed::Next, What::Number(i, k)) = (typed, f.what) {
            let n = (3 * i + k + 1) % 9;
            begin(What::Number(n / 3, n % 3));
        }
        return true;
    }
    let again = b.keys.contains(&keysym);
    let does = key_does(keysym, state & 4 != 0);
    let hide = keysym == 0x68 && state & 4 == 0;
    if !again && !hide && does.is_none() {
        return false;
    }
    if !again {
        b.keys.push(keysym);
        if hide {
            b.hidden = !b.hidden;
            (b.drawn, b.painted) = (None, None);
            edit::set_on(!b.hidden);
            no_frames();
        }
    }
    drop(b);
    if let Some(d) = does.filter(|_| !again) {
        run(d);
    }
    true
}

/// A sign 20 points across, its middle at `x`, `y`.
fn sign(c: &mut Canvas, d: Do, x: f32, y: f32, colour: Colour) {
    let mut path = |points: &[(f32, f32)]| {
        for p in points.windows(2) {
            c.stroke((x + p[0].0, y + p[0].1), (x + p[1].0, y + p[1].1), 1.5, colour);
        }
    };
    let arc = |cx: f32, cy: f32, rx: f32, ry: f32, from: f32, to: f32| -> Vec<(f32, f32)> {
        (0..=20).map(|i| (from + (to - from) * i as f32 / 20.0).to_radians().sin_cos()).map(|(s, k)| (cx + rx * k, cy + ry * s)).collect()
    };
    match d {
        Do::Use(Tool::Select) => path(&[(-5.0, -8.0), (-5.0, 6.0), (-1.5, 2.8), (1.0, 8.0), (3.2, 7.0), (0.8, 2.0), (5.5, 2.0), (-5.0, -8.0)]),
        Do::Use(Tool::Move) => {
            path(&[(-8.0, 0.0), (8.0, 0.0)]);
            path(&[(0.0, -8.0), (0.0, 8.0)]);
            path(&[(-5.5, -2.5), (-8.0, 0.0), (-5.5, 2.5)]);
            path(&[(5.5, -2.5), (8.0, 0.0), (5.5, 2.5)]);
            path(&[(-2.5, -5.5), (0.0, -8.0), (2.5, -5.5)]);
            path(&[(-2.5, 5.5), (0.0, 8.0), (2.5, 5.5)]);
        }
        Do::Use(Tool::Turn) => {
            path(&arc(0.0, 0.0, 7.0, 7.0, -40.0, 270.0));
            path(&[(-3.0, -10.0), (0.5, -7.0), (-3.0, -4.0)]);
        }
        Do::Use(Tool::Size) => {
            path(&[(-7.0, 0.0), (-7.0, 7.0), (0.0, 7.0), (0.0, 0.0), (-7.0, 0.0)]);
            path(&[(1.5, -1.5), (7.0, -7.0)]);
            path(&[(2.5, -7.0), (7.0, -7.0), (7.0, -2.5)]);
        }
        Do::Add("ball") => {
            path(&arc(0.0, 0.0, 7.5, 7.5, 0.0, 360.0));
            path(&arc(0.0, 0.0, 7.5, 2.8, 0.0, 180.0));
        }
        Do::Add("block") => {
            path(&[(0.0, -8.0), (7.0, -4.0), (7.0, 4.0), (0.0, 8.0), (-7.0, 4.0), (-7.0, -4.0), (0.0, -8.0)]);
            path(&[(-7.0, -4.0), (0.0, 0.0), (7.0, -4.0)]);
            path(&[(0.0, 0.0), (0.0, 8.0)]);
        }
        Do::Add(_) => {
            path(&arc(0.0, -5.0, 6.0, 2.6, 0.0, 360.0));
            path(&arc(0.0, 5.0, 6.0, 2.6, 0.0, 180.0));
            path(&[(-6.0, -5.0), (-6.0, 5.0)]);
            path(&[(6.0, -5.0), (6.0, 5.0)]);
        }
        Do::Model => {
            path(&[(-7.0, -2.0), (-7.0, 7.0), (7.0, 7.0), (7.0, -2.0)]);
            path(&[(0.0, -8.0), (0.0, 3.0)]);
            path(&[(-3.5, -0.5), (0.0, 3.0), (3.5, -0.5)]);
        }
        Do::Snap => {
            for k in [-7.0, 0.0, 7.0] {
                path(&[(-7.0, k), (7.0, k)]);
                path(&[(k, -7.0), (k, 7.0)]);
            }
        }
        Do::Undo | Do::Redo => {
            let m = if d == Do::Undo { 1.0 } else { -1.0 };
            let mirror = |p: Vec<(f32, f32)>| p.into_iter().map(|(x, y)| (m * x, y)).collect::<Vec<_>>();
            let mut way = vec![(-7.0, -3.0), (2.0, -3.0)];
            way.extend(arc(2.0, 1.5, 4.5, 4.5, -90.0, 90.0));
            way.push((-4.0, 6.0));
            path(&mirror(way));
            path(&mirror(vec![(-3.5, -6.5), (-7.0, -3.0), (-3.5, 0.5)]));
        }
        Do::Copy => {
            path(&[(-7.0, -3.0), (3.0, -3.0), (3.0, 7.0), (-7.0, 7.0), (-7.0, -3.0)]);
            path(&[(-3.0, -7.0), (7.0, -7.0), (7.0, 3.0)]);
        }
        Do::Delete => {
            path(&[(-6.0, -6.0), (6.0, 6.0)]);
            path(&[(6.0, -6.0), (-6.0, 6.0)]);
        }
        Do::Done => path(&[(-7.0, 0.5), (-2.0, 5.5), (7.0, -5.0)]),
    }
}

fn draw(c: &mut Canvas, s: &Shown, hover: Option<Do>, choosing: bool) {
    let w = wide();
    c.fill(Rect::new(0.0, 0.0, w, TALL), BACK);
    for (r, b) in cells() {
        let Some((d, word, key)) = b else {
            c.fill(Rect::new(r.x + (GAP * 0.5).floor(), 10.0, 1.0, TALL - 20.0), LINE);
            continue;
        };
        let chosen = d == Do::Use(s.tool) || d == Do::Snap && s.snap || d == Do::Model && choosing;
        let can = match d {
            Do::Undo => s.undo,
            Do::Redo => s.redo,
            Do::Copy | Do::Delete => s.selected,
            _ => true,
        };
        let (back, ink) = match (chosen, can, hover == Some(d)) {
            (true, ..) => (TEXT, BACK),
            (_, false, _) => (BACK, FILL),
            (_, _, true) => (HOVER, TEXT),
            _ => (BACK, TEXT),
        };
        c.fill(r, back);
        sign(c, d, r.x + r.w * 0.5, 20.0, ink);
        c.text(r.x + (r.w - c.width(word, 11.0, Weight::Medium)) * 0.5, 41.0, 11.0, Weight::Medium, ink, word);
        let dim = if chosen { FILL } else { DIM };
        c.text_right(r.x + r.w - 4.0, 8.0, 9.0, Weight::Medium, if can { dim } else { FILL }, key);
    }
    for r in [Rect::new(0.0, 0.0, w, 1.0), Rect::new(0.0, TALL - 1.0, w, 1.0), Rect::new(0.0, 0.0, 1.0, TALL), Rect::new(w - 1.0, 0.0, 1.0, TALL)] {
        c.fill(r, LINE);
    }
}

// ------------------------------------------------ the selected object

const WIDE: f32 = 236.0;
const HIGH: f32 = 356.0;
const INSET: f32 = 10.0;
const ROW_: f32 = 24.0;

/// Name, metal, roughness.
const MATERIALS: [(&str, f32, f32); 4] = [("Matte", 0.0, 0.9), ("Plastic", 0.0, 0.2), ("Metal", 1.0, 0.3), ("Mirror", 1.0, 0.0)];
const SLIDERS: [&str; 5] = ["Red", "Green", "Blue", "Metal", "Roughness"];
const COLOURS: [Colour; 16] = [
    0xffffff, 0xcccccc, 0x808080, 0x1c1c1c, 0x6b4a32, 0xb98b5e, 0xe8d5b0, 0xf2c230, //
    0xe07b28, 0xd03a2f, 0x8c1f2b, 0xd977a8, 0x7a4fc0, 0x2f5fd0, 0x4fb3d9, 0x3f9a4a,
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Part {
    Material(usize),
    Colour(usize),
    Slider(usize),
    Name,
    Number(usize, usize),
    /// The panel itself: the click is not the world's.
    Back,
}

/// Every part and where it is, the panel first.
fn parts() -> Vec<(Rect, Part)> {
    let inner = WIDE - 2.0 * INSET;
    let mut out = vec![(Rect::new(0.0, 0.0, WIDE, HIGH), Part::Back)];
    let w = (inner - 3.0) / 4.0;
    out.extend((0..4).map(|i| (Rect::new(INSET + i as f32 * (w + 1.0), 38.0, w, ROW_), Part::Material(i))));
    let w = (inner - 7.0 * 3.0) / 8.0;
    out.extend((0..16).map(|i| (Rect::new(INSET + (i % 8) as f32 * (w + 3.0), 72.0 + (i / 8) as f32 * (w + 3.0), w, w), Part::Colour(i))));
    out.extend((0..5).map(|i| (Rect::new(INSET, 134.0 + i as f32 * (ROW_ + 1.0) + if i > 2 { 8.0 } else { 0.0 }, inner, ROW_), Part::Slider(i))));
    out.push((Rect::new(4.0, 4.0, 140.0, 20.0), Part::Name));
    out.extend((0..9).map(|n| (Rect::new(WIDE - 7.0 - (3 - n % 3) as f32 * 52.0, 282.0 + 24.0 * (n / 3) as f32, 50.0, 20.0), Part::Number(n / 3, n % 3))));
    out
}

fn panel_corner(screen: (u32, u32)) -> (f32, f32) {
    let s = scale(screen);
    ((screen.0 as f32 - (WIDE + 16.0) * s).max(0.0).round(), ((screen.1 as f32 - HIGH * s) * 0.4).max(0.0).round())
}

/// How far along a slider the pointer is, and the pointer in the panel.
fn on_panel(x: f32, y: f32, screen: (u32, u32)) -> (f32, f32, f32) {
    let ((px, py), s) = (panel_corner(screen), scale(screen));
    let (x, y) = ((x - px) / s, (y - py) / s);
    (((x - INSET) / (WIDE - 2.0 * INSET)).clamp(0.0, 1.0), x, y)
}

fn part_at(x: f32, y: f32, screen: (u32, u32)) -> Option<Part> {
    let (_, x, y) = on_panel(x, y, screen);
    parts().iter().rev().find(|(r, _)| r.has(x, y)).map(|p| p.1)
}

fn rgb(c: Colour) -> [f32; 3] {
    [16, 8, 0].map(|s| (c >> s & 255) as f32 / 255.0)
}

fn slide(i: usize, share: f32, first: bool) {
    let Some(mut l) = edit::look() else { return };
    let v = (share * 100.0).round() / 100.0;
    match i {
        0..=2 => l.colour[i] = v,
        3 => l.metal = v,
        _ => l.rough = v,
    }
    edit::paint(l.colour, l.metal, l.rough, first);
}

fn press_part(p: Part, share: f32) {
    let Some(l) = edit::look() else { return };
    match p {
        Part::Material(i) => edit::paint(l.colour, MATERIALS[i].1, MATERIALS[i].2, true),
        Part::Colour(i) => edit::paint(rgb(COLOURS[i]), l.metal, l.rough, true),
        Part::Slider(i) => slide(i, share, true),
        Part::Name | Part::Number(..) | Part::Back => {}
    }
}

/// A text that can be clicked and typed into: marked text, or a caret.
fn typing(c: &mut Canvas, r: Rect, field: &Field, size: f32, weight: Weight, left: bool) {
    c.fill(r, TEXT);
    c.fill(Rect::new(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0), BACK);
    let w = c.width(&field.text, size, weight);
    let x = if left { r.x + 6.0 } else { r.x + r.w - 3.0 - w };
    if field.all && w > 0.0 {
        c.fill(Rect::new(x - 1.0, r.y + 3.0, w + 2.0, r.h - 6.0), FILL_HOVER);
    }
    c.text(x, r.y + r.h * 0.5, size, weight, TEXT, &field.text);
    if !field.all {
        c.fill(Rect::new(x + w, r.y + 4.0, 1.0, r.h - 8.0), TEXT);
    }
}

fn draw_panel(c: &mut Canvas, l: &Look, over: Option<Part>, field: Option<&Field>) {
    c.fill(Rect::new(0.0, 0.0, WIDE, HIGH), BACK);
    c.fill(Rect::new(0.0, 0.0, WIDE, 28.0), RAISED);
    c.text_right(WIDE - INSET, 14.0, 11.0, Weight::Medium, DIM, &format!("{} triangles", l.triangles));
    let values = [l.colour[0], l.colour[1], l.colour[2], l.metal, l.rough];
    for (r, p) in parts() {
        let lit = over == Some(p);
        match p {
            Part::Back => {}
            Part::Name => match field.filter(|f| f.what == What::Name) {
                Some(f) => typing(c, r, f, 13.0, Weight::Bold, true),
                None => {
                    if lit {
                        c.fill(r, HOVER);
                    }
                    let mut name = l.name.clone();
                    while c.width(&name, 13.0, Weight::Bold) > r.w - 10.0 && name.pop().is_some() {}
                    c.text(INSET, 14.0, 13.0, Weight::Bold, TEXT, &name);
                }
            },
            Part::Number(i, k) => match field.filter(|f| f.what == What::Number(i, k)) {
                Some(f) => typing(c, r, f, 12.0, Weight::Medium, false),
                None => {
                    if lit {
                        c.fill(r, HOVER);
                    }
                    c.text_right(r.x + r.w - 3.0, r.y + 10.0, 12.0, Weight::Medium, TEXT, &plain([l.at, l.size, l.turn][i][k]));
                }
            },
            Part::Material(i) => {
                let (word, metal, rough) = MATERIALS[i];
                let chosen = (l.metal, l.rough) == (metal, rough);
                let (back, ink) = if chosen { (TEXT, BACK) } else { (if lit { HOVER } else { RAISED }, TEXT) };
                c.fill(r, back);
                c.text(r.x + (r.w - c.width(word, 12.0, Weight::Medium)) * 0.5, r.y + r.h * 0.5, 12.0, Weight::Medium, ink, word);
            }
            Part::Colour(i) => {
                let chosen = rgb(COLOURS[i]).iter().zip(l.colour).all(|(a, b)| (a - b).abs() < 0.003);
                c.fill(r, if chosen || lit { TEXT } else { LINE });
                let e = if chosen { 2.0 } else { 1.0 };
                c.fill(Rect::new(r.x + e, r.y + e, r.w - 2.0 * e, r.h - 2.0 * e), if chosen { BACK } else { COLOURS[i] });
                c.fill(Rect::new(r.x + e + 1.0, r.y + e + 1.0, r.w - 2.0 * e - 2.0, r.h - 2.0 * e - 2.0), COLOURS[i]);
            }
            Part::Slider(i) => {
                c.fill(r, RAISED);
                if values[i] > 0.0 {
                    c.fill(Rect::new(r.x, r.y, r.w * values[i], r.h), if lit { FILL_HOVER } else { FILL });
                }
                c.text(r.x + 8.0, r.y + r.h * 0.5, 12.0, Weight::Medium, TEXT, SLIDERS[i]);
                c.text_right(r.x + r.w - 8.0, r.y + r.h * 0.5, 12.0, Weight::Medium, TEXT, &format!("{:.0}", values[i] * 100.0));
            }
        }
    }
    for (i, word) in ["Position", "Size", "Turn"].into_iter().enumerate() {
        c.text(INSET, 292.0 + 24.0 * i as f32, 12.0, Weight::Medium, DIM, word);
    }
    c.fill(Rect::new(INSET, 276.0, WIDE - 2.0 * INSET, 1.0), LINE);
    for r in [Rect::new(0.0, 0.0, WIDE, 1.0), Rect::new(0.0, HIGH - 1.0, WIDE, 1.0), Rect::new(0.0, 0.0, 1.0, HIGH), Rect::new(WIDE - 1.0, 0.0, 1.0, HIGH)] {
        c.fill(r, LINE);
    }
}

pub(super) fn tick(screen: (u32, u32)) {
    if !on() || screen.0 == 0 || screen.1 == 0 {
        return;
    }
    let mut b = lock(&BAR_STATE);
    if b.hidden {
        return;
    }
    if b.fonts.is_none() {
        b.fonts = Fonts::load().ok();
    }
    let look = edit::look().map(|l| (l, b.slides.map(Part::Slider).or(b.over), screen, b.field.clone()));
    if b.painted != look {
        *lock(&PANEL_FRAME) = look.as_ref().map(|(l, over, _, field)| {
            let mut c = Canvas::new(WIDE, HIGH, scale(screen), b.fonts.as_mut());
            draw_panel(&mut c, l, *over, field.as_ref());
            let ((x, y), w, h) = (panel_corner(screen), c.w as u32, c.h as u32);
            Arc::new(Frame { version: next_version(), x: x as u32, y: y as u32, w, h, pixels: c.pixels })
        });
        b.painted = look;
    }
    let (rows, triangles) = edit::rows();
    let chosen = rows.iter().position(|r| r.selected);
    if b.chosen != chosen && b.files.is_none() {
        b.chosen = chosen;
        b.from = chosen.map_or(b.from, |i| objects::to_show(i, b.from));
    }
    let files = b.files.as_ref().map(|f| f.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect());
    let list = Some(objects::Painted { rows, triangles, files, note: lock(&NOTE).clone(), from: b.from, over: b.row, screen });
    if b.listed != list {
        *lock(&LIST_FRAME) = list.as_ref().and_then(|p| objects::paint(p, b.fonts.as_mut()));
        b.listed = list;
    }
    let now = (edit::shown(), b.hover, screen, b.files.is_some());
    if b.drawn == Some(now) {
        return;
    }
    let mut c = Canvas::new(wide(), TALL, scale(screen), b.fonts.as_mut());
    draw(&mut c, &now.0, now.1, now.3);
    let (w, h, pixels) = (c.w as u32, c.h as u32, c.pixels);
    b.drawn = Some(now);
    let (x, y) = corner(screen);
    *lock(&BAR_FRAME) = Some(Arc::new(Frame { version: next_version(), x: x as u32, y: y as u32, w, h, pixels }));
}

/// For devctl: every button with its middle.
pub(super) fn list(screen: (u32, u32)) -> String {
    let s = scale(screen);
    let (px, py) = panel_corner(screen);
    let panel = edit::look().map_or(String::new(), |_| {
        parts().iter().map(|(r, p)| format!("{p:?}@{:.0},{:.0} ", px + (r.x + r.w * 0.5) * s, py + (r.y + r.h * 0.5) * s)).collect()
    });
    let panel = panel + &{
        let b = lock(&BAR_STATE);
        objects::places(screen, b.from, rows_of(&b).unwrap_or(0))
    };
    let (x, y) = corner(screen);
    panel + &cells().filter_map(|(r, b)| b.map(|b| format!("{}@{:.0},{:.0}", b.1, x + (r.x + r.w * 0.5) * s, y + TALL * 0.5 * s))).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_stays_on_the_picture_and_every_button_is_found() {
        for screen in [(1280, 720), (3440, 1440), (800, 600), (640, 480)] {
            let ((x, y), s) = (corner(screen), scale(screen));
            assert!(x + wide() * s <= screen.0 as f32 + 1.0 && y >= 0.0, "{screen:?}");
            for (r, b) in cells() {
                let hit = at(x + (r.x + r.w * 0.5) * s, y + 10.0 * s, screen);
                assert_eq!(hit, (true, b.map(|b| b.0)));
            }
            assert_eq!(at(x + 5.0, y - 5.0, screen), (false, None));
        }
    }

    #[test]
    fn walking_keys_stay_with_the_game() {
        for k in [b'w', b'a', b's', b'd', b' '] {
            assert_eq!(key_does(k as u64, false), None);
        }
        assert_eq!(key_does(0x7a, true), Some(Do::Undo));
        assert_eq!(key_does(0x7a, false), None);
    }

    #[test]
    fn the_panel_is_on_the_picture_and_its_parts_do_not_overlap() {
        let all = parts();
        for (i, (a, _)) in all.iter().enumerate().skip(1) {
            assert!(a.x >= 3.9 && a.x + a.w <= WIDE - 3.9 && a.y + a.h < HIGH);
            assert!(all[i + 1..].iter().all(|(b, _)| a.and(b).w < 0.01 || a.and(b).h < 0.01));
        }
        for screen in [(1280, 720), (3440, 1440), (640, 480)] {
            let ((x, y), s) = (panel_corner(screen), scale(screen));
            assert!(x + WIDE * s <= screen.0 as f32 && y + HIGH * s <= screen.1 as f32, "{screen:?}");
            for (r, p) in &all[1..] {
                assert_eq!(part_at(x + (r.x + r.w * 0.5) * s, y + (r.y + r.h * 0.5) * s, screen), Some(*p));
            }
            assert_eq!(part_at(x - 3.0, y, screen), None);
        }
    }
}
