//! The build tools' bar: a tool, a new object, undo. While it is up the left
//! button builds and the game keeps the keyboard, but for the keys the bar
//! shows; the right button turns the camera as ever. What the tools do is
//! `rt/props/edit.rs`.

use super::paint::{Canvas, Colour, Rect, Weight};
use super::*;
use crate::android::rt::props::edit::{self, Shown, Tool};
use crate::android::rt::trace::camera;

const CELL: f32 = 56.0;
const TALL: f32 = 52.0;
const GAP: f32 = 9.0;
/// Room for the game's own bar at the bottom of the screen.
const BELOW: f32 = 84.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Do {
    Use(Tool),
    Add(&'static str),
    Snap,
    Undo,
    Redo,
    Copy,
    Delete,
    Done,
}

/// Each with its word and its key; `None` leaves a gap.
const BAR: [Option<(Do, &str, &str)>; 17] = [
    Some((Do::Use(Tool::Select), "Select", "1")),
    Some((Do::Use(Tool::Move), "Move", "2")),
    Some((Do::Use(Tool::Turn), "Turn", "3")),
    Some((Do::Use(Tool::Size), "Resize", "4")),
    None,
    Some((Do::Add("ball"), "Ball", "")),
    Some((Do::Add("block"), "Block", "")),
    Some((Do::Add("cylinder"), "Cylinder", "")),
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
    /// Keys that went down as ours, until they are let go.
    keys: Vec<u64>,
    drawn: Option<(Shown, Option<Do>, (u32, u32))>,
    fonts: Option<Fonts>,
}

static BAR_STATE: Mutex<Bar> =
    Mutex::new(Bar { hover: None, inside: false, down: false, hidden: false, keys: Vec::new(), drawn: None, fonts: None });
static ON: AtomicBool = AtomicBool::new(false);
static BAR_FRAME: Mutex<Option<Arc<Frame>>> = Mutex::new(None);

pub(super) fn on() -> bool {
    ON.load(Relaxed)
}

pub(super) fn frame() -> Option<Arc<Frame>> {
    lock(&BAR_FRAME).clone().filter(|_| on())
}

pub(super) fn set_on(v: bool) {
    ON.store(v, Relaxed);
    edit::set_on(v);
    let mut b = lock(&BAR_STATE);
    (b.hover, b.inside, b.down, b.hidden, b.drawn) = (None, false, false, false, None);
    *lock(&BAR_FRAME) = None;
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

/// Whether the pointer is the build tools'.
pub(super) fn motion(x: f32, y: f32, screen: (u32, u32), game_holds: bool) -> bool {
    let mut b = lock(&BAR_STATE);
    if game_holds && !b.down {
        return false;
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
    if button != 1 {
        return down && inside;
    }
    if !down {
        let ours = std::mem::take(&mut b.down);
        drop(b);
        edit::release();
        return ours;
    }
    b.down = true;
    drop(b);
    match act {
        Some(d) => run(d),
        None if !inside => edit::press([x, y], [screen.0 as f32, screen.1 as f32], camera()),
        None => {}
    }
    true
}

pub(super) fn inside() -> bool {
    on() && lock(&BAR_STATE).inside
}

pub(super) fn let_go() {
    let mut b = lock(&BAR_STATE);
    b.down = false;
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
            b.drawn = None;
            edit::set_on(!b.hidden);
            *lock(&BAR_FRAME) = None;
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

fn draw(c: &mut Canvas, s: &Shown, hover: Option<Do>) {
    let w = wide();
    c.fill(Rect::new(0.0, 0.0, w, TALL), BACK);
    for (r, b) in cells() {
        let Some((d, word, key)) = b else {
            c.fill(Rect::new(r.x + (GAP * 0.5).floor(), 10.0, 1.0, TALL - 20.0), LINE);
            continue;
        };
        let chosen = d == Do::Use(s.tool) || d == Do::Snap && s.snap;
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

pub(super) fn tick(screen: (u32, u32)) {
    if !on() || screen.0 == 0 || screen.1 == 0 {
        return;
    }
    let mut b = lock(&BAR_STATE);
    let now = (edit::shown(), b.hover, screen);
    if b.hidden || b.drawn == Some(now) {
        return;
    }
    if b.fonts.is_none() {
        b.fonts = Fonts::load().ok();
    }
    let mut c = Canvas::new(wide(), TALL, scale(screen), b.fonts.as_mut());
    draw(&mut c, &now.0, now.1);
    let (w, h, pixels) = (c.w as u32, c.h as u32, c.pixels);
    b.drawn = Some(now);
    let (x, y) = corner(screen);
    *lock(&BAR_FRAME) = Some(Arc::new(Frame { version: next_version(), x: x as u32, y: y as u32, w, h, pixels }));
}

/// For devctl: every button with its middle.
pub(super) fn list(screen: (u32, u32)) -> String {
    let ((x, y), s) = (corner(screen), scale(screen));
    cells().filter_map(|(r, b)| b.map(|b| format!("{}@{:.0},{:.0}", b.1, x + (r.x + r.w * 0.5) * s, y + TALL * 0.5 * s))).collect::<Vec<_>>().join(" ")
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
}
