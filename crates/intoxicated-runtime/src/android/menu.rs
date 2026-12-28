//! The in-game shader menu: Delete opens and closes it.
//!
//! Its pages are built from the effects' own tables (`ssr::EFFECTS`: every
//! knob with its range, every look, the modes), so a knob added there shows
//! up here, and what a control changes is what devctl changes. Changes apply
//! to the next frame and are saved to `<profile>/shaders.json`.
//!
//! * [`paint`] draws it into opaque pixels, only when something changed.
//! * [`overlay`] copies those onto the frame being presented.
//! * This file has the pages, the mouse, the key and the saved settings.
//!
//! The mouse is the menu's over the panel and the game's everywhere else, and
//! a button belongs to whichever it went down on until it is let go. The
//! keyboard stays with the game, but for Delete; with a Roblox text box
//! focused Delete is an ordinary key.
//!
//! `INTOXICATED_MENU=0` leaves it out (Delete then goes to Roblox); `1` has it
//! even when nothing at start asked for an effect.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::rt;
use super::ssr::{self, Effect, Kind, Knob, EFFECTS, MODES};
use crate::effects_hotkey::{Matcher, Verdict};

#[cfg(feature = "rt")]
mod build;
#[cfg(not(feature = "rt"))]
#[path = "menu/no_build.rs"]
mod build;
mod compare;
#[cfg(feature = "rt")]
mod tip;
pub(crate) mod overlay;
mod paint;

use paint::{Canvas, Colour, Fonts, Rect, Weight};

pub const ENV: &str = "INTOXICATED_MENU";
const FILE: &str = "shaders.json";

/// Delete: its keysym (`XK_Delete`) and evdev code.
const XK_DELETE: u64 = 0xffff;
const KEY_DELETE: i32 = 111;

// ------------------------------------------------------------ the look

// One narrow column, square and without a colour of its own: it lies over a
// picture whose colours are being judged.

const W: f32 = 380.0;
const H: f32 = 620.0;
const HEAD: f32 = 32.0;
const PAD: f32 = 12.0;
/// A setting, and the head of a section.
const ROW: f32 = 24.0;
const SECTION: f32 = 30.0;

const BACK: Colour = 0x161616;
const RAISED: Colour = 0x222222;
const HOVER: Colour = 0x2d2d2d;
const LINE: Colour = 0x363636;
/// A slider up to where it stands.
const FILL: Colour = 0x4b4b4b;
const FILL_HOVER: Colour = 0x5a5a5a;
const TEXT: Colour = 0xe6e6e6;
const DIM: Colour = 0x969696;

// ---------------------------------------------------------- the settings

/// One number the menu changes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Val {
    /// Effect, knob and, for a colour, which of its three.
    Knob(usize, usize, usize),
    /// By place in [`RT`].
    Rt(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Switch,
    Slider { min: f32, max: f32, step: f32 },
    Choice(&'static [(&'static str, f32)]),
}

/// The ray tracing's settings: the name `rt::setting` knows, what the menu
/// calls it, how it is changed and its default.
const RT: [(&str, &str, Shape, f32); 17] = [
    ("on", "Ray traced reflections", Shape::Switch, 1.0),
    ("fps_target", "Frame rate to hold (0 is off)", Shape::Slider { min: 0.0, max: 240.0, step: 10.0 }, 0.0),
    ("bounces", "Mirror bounces", Shape::Slider { min: 0.0, max: 15.0, step: 1.0 }, 10.0),
    ("soft", "Soft reflections", Shape::Switch, 0.0),
    ("gi", "Bounced light (RTGI)", Shape::Switch, 1.0),
    ("gi_gain", "Bounced light strength", Shape::Slider { min: 0.0, max: 4.0, step: 0.05 }, 2.2),
    ("neon_gain", "Neon light strength", Shape::Slider { min: 0.0, max: 4.0, step: 0.05 }, 1.6),
    ("gi_blocks", "Light detail", Shape::Choice(&[("Auto", 0.0), ("Low", 4.0), ("Medium", 3.0), ("High", 2.0)]), 0.0),
    ("world", "Light from off screen", Shape::Switch, 1.0),
    ("blocks", "Reflection detail", Shape::Choice(&[("Normal", 2.0), ("High", 1.0)]), 2.0),
    ("materials", "Reflect by material", Shape::Switch, 1.0),
    ("bumps", "Bumps in reflections", Shape::Switch, 1.0),
    ("shadows", "Ray traced shadows", Shape::Switch, 1.0),
    ("shadow_soft", "Shadow softness (0 is sharp)", Shape::Slider { min: 0.0, max: 8.0, step: 0.1 }, 1.0),
    ("sky", "Custom sky", Shape::Choice(&[("Off", 0.0), ("Stars", 1.0), ("Aurora", 2.0)]), 0.0),
    ("sky_gain", "Custom sky brightness", Shape::Slider { min: 0.2, max: 1.5, step: 0.05 }, 1.0),
    ("tips", "Look around tip", Shape::Switch, 1.0),
];
const RT_ON: usize = 0;
const RT_GI: usize = 4;

/// What a knob is called here, where its own name does not say it, and the
/// range worth sliding over where the knob takes far more.
fn wording(fx: &Effect, k: &Knob) -> (String, Option<(f32, f32)>) {
    let (label, range) = match (fx.name, k.name) {
        ("ssr", "intensity") => ("Strength", None),
        ("ssr", "roughness") => ("Floor and reflection blur", None),
        ("ssr", "fresnel") => ("Fade when seen head on", None),
        ("ssr", "up_only") => ("Floors only", None),
        ("ssr", "up_threshold") => ("How flat a floor must be", None),
        ("ssr", "max_distance") => ("Reach", Some((0.0, 50.0))),
        ("ssr", "darken") => ("Darken surface", None),
        ("ssr", "keep_colour") => ("Keep surface colour", None),
        ("ssr", "steps") => ("Quality", None),
        ("dof", "strength") => ("Blur", None),
        ("dof", "focus_mode") => ("Focus on", None),
        ("dof", "focus_distance") => ("Focus distance", Some((0.5, 200.0))),
        ("dof", "focus_range") => ("Sharp in front", None),
        ("dof", "far_range") => ("Sharp behind", None),
        ("dof", "near_blur") => ("Blur what is close", None),
        ("dof", "samples") => ("Quality", None),
        ("bloom", "intensity") => ("Strength", None),
        ("bloom", "threshold") => ("Glow above brightness", None),
        ("bloom", "knee") => ("Softness of the start", None),
        ("bloom", "radius") => ("Width", None),
        ("lens", "aberration") => ("Colour split", None),
        ("lens", "vignette") => ("Dark corners", None),
        ("lens", "halo") => ("Rainbow halo", None),
        ("sharpen", "limit") => ("Most change per pixel", None),
        ("sharpen", "depth_aware") => ("Leave outlines alone", None),
        ("sharpen", "smooth_light") => ("Even out striped light", None),
        (_, name) => return (nice(name), None),
    };
    (label.into(), range)
}

/// `clean_mirror` as `Clean mirror`.
fn nice(name: &str) -> String {
    let mut s = name.replace('_', " ");
    if let Some(c) = s.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    s
}

fn shape(v: Val) -> Shape {
    match v {
        Val::Rt(i) => RT[i].2,
        Val::Knob(f, k, _) => {
            let (fx, knob) = (EFFECTS[f], &EFFECTS[f].knobs[k]);
            if (fx.name, knob.name) == ("dof", "focus_mode") {
                return Shape::Choice(&[("Distance", 0.0), ("Character", 1.0), ("Behind", 2.0)]);
            }
            let range = wording(fx, knob).1;
            match knob.kind {
                Kind::Switch => Shape::Switch,
                Kind::Whole { min, max } => Shape::Slider { min: min as f32, max: max as f32, step: 1.0 },
                Kind::Number { min, max } | Kind::Rgb { min, max } => {
                    let (min, max) = range.unwrap_or((min, max));
                    Shape::Slider { min, max, step: if max - min > 20.0 { 0.5 } else { 0.01 } }
                }
            }
        }
    }
}

fn get(v: Val) -> f32 {
    match v {
        Val::Rt(i) => rt::setting(RT[i].0),
        Val::Knob(f, k, c) => EFFECTS[f].get(&EFFECTS[f].knobs[k])[c],
    }
}

fn set(v: Val, to: f32) {
    match v {
        Val::Rt(i) => {
            if let Err(why) = rt::set_setting(RT[i].0, to) {
                println!("[android] menu: {why}");
            }
        }
        Val::Knob(f, k, c) => {
            let (fx, knob) = (EFFECTS[f], &EFFECTS[f].knobs[k]);
            let mut all = fx.get(knob);
            if matches!(knob.kind, Kind::Rgb { .. }) {
                all[c] = to;
            } else {
                all = [to; 3];
            }
            fx.set(knob, all);
        }
    }
}

fn shown(v: Val, x: f32) -> String {
    match shape(v) {
        Shape::Slider { step, .. } if step >= 1.0 => format!("{x:.0}"),
        Shape::Slider { step, .. } if step >= 0.5 => {
            if x == 0.0 && matches!(v, Val::Knob(0, ..)) {
                "No limit".into()
            } else {
                format!("{x:.1}")
            }
        }
        _ => format!("{x:.2}"),
    }
}

/// The knobs of an effect the menu shows: with the rays traced, the ones of
/// the march they replace do nothing and are left out. The camera's angle is
/// not a matter of taste.
fn listed(fx: &Effect, k: &Knob) -> bool {
    if fx.name != "ssr" {
        return true;
    }
    let march = matches!(k.name, "steps" | "thickness" | "edge_fade");
    k.name != "fov" && !(march && rt::requested() && rt::setting("on") != 0.0)
}

// ------------------------------------------------------------- the pages

const PAGES: usize = 3 + EFFECTS_N;
/// The last one: the picture without and with the effects.
const COMPARE: usize = PAGES - 1;
const EFFECTS_N: usize = 5;

fn page_name(p: usize) -> &'static str {
    match p {
        0 => "",
        1 => "Ray tracing",
        COMPARE => "Compare",
        _ => match EFFECTS[p - 2].name {
            "ssr" => "Reflections",
            "dof" => "Depth of field",
            "bloom" => "Glow",
            "lens" => "Lens",
            "sharpen" => "Sharpening",
            other => other,
        },
    }
}

/// What a click does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    Page(usize),
    Close,
    /// The build tools' bar in place of the panel.
    Build,
    Reset,
    Mode(usize),
    /// The next key pressed is the comparison's.
    AskKey,
    /// Take the comparison now.
    Compare,
    Effect(usize),
    Look(usize, usize),
    Flip(Val),
    Pick(Val, f32),
    /// The slider's track: from x, its width.
    Slide(Val, f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Slide(Val, f32, f32),
    /// The panel by its title: where in it the pointer took hold, in pixels.
    Move(f32, f32),
}

pub(crate) struct Frame {
    pub version: u64,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u32>,
}

struct Menu {
    /// The section that is open; 0 for none.
    page: usize,
    /// The panel's corner in pixels of the picture; none before it opened.
    at: Option<(f32, f32)>,
    scale: f32,
    scroll: f32,
    /// How far the page can scroll.
    scroll_most: f32,
    /// How much of [`H`] the panel takes, by what is in it.
    tall: f32,
    hits: Vec<(Rect, Act)>,
    hover: Option<Act>,
    inside: bool,
    held: Option<Held>,
    /// Mouse buttons that went down on the panel, by bit.
    buttons: u32,
    dirty: bool,
    unsaved: Option<Instant>,
    fps: u32,
    fps_from: Option<(Instant, u64)>,
    fonts: Option<Fonts>,
}

static MENU: Mutex<Menu> = Mutex::new(Menu {
    page: 0,
    at: None,
    scale: 1.0,
    scroll: 0.0,
    scroll_most: 0.0,
    tall: H,
    hits: Vec::new(),
    hover: None,
    inside: false,
    held: None,
    buttons: 0,
    dirty: false,
    unsaved: None,
    fps: 0,
    fps_from: None,
    fonts: None,
});
static OPEN: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static FRAME: Mutex<Option<Arc<Frame>>> = Mutex::new(None);
static KEY: Mutex<Matcher> = Mutex::new(Matcher::new(Some(KEY_DELETE)));
static SAVED: Mutex<Option<serde_json::Value>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Menu {
    /// Draw the panel and note where its controls are.
    fn draw(&mut self, c: &mut Canvas) {
        self.hits.clear();
        let whole = Rect::new(0.0, 0.0, W, H);
        c.fill(whole, BACK);

        // The title: drag it to move the panel.
        c.fill(Rect::new(0.0, 0.0, W, HEAD), RAISED);
        c.text(PAD, HEAD * 0.5, 14.0, Weight::Bold, TEXT, "Shaders");
        if self.fps > 0 {
            c.text(PAD + 62.0, HEAD * 0.5, 13.0, Weight::Medium, DIM, &format!("{} fps", self.fps));
        }
        if rt::requested() {
            c.text_right(W - 72.0, HEAD * 0.5, 13.0, Weight::Medium, self.shade(Act::Build), "Build");
            self.hits.push((Rect::new(W - 116.0, 0.0, 52.0, HEAD), Act::Build));
        }
        let close = Rect::new(W - 58.0, 0.0, 58.0, HEAD);
        c.text_right(W - PAD, HEAD * 0.5, 13.0, Weight::Medium, self.shade(Act::Close), "Close");
        self.hits.push((close, Act::Close));

        // The rest scrolls under it.
        let body = Rect::new(0.0, HEAD, W, H - HEAD);
        c.clip = body;
        let first = self.hits.len();
        let mut y = self.presets(c, HEAD + PAD - self.scroll);
        for p in 1..PAGES {
            y = self.section(c, y, p);
        }
        for (r, _) in &mut self.hits[first..] {
            *r = r.and(&body);
        }
        self.hits.retain(|(r, _)| r.w > 0.0 && r.h > 0.0);
        self.scroll_most = (y + self.scroll + PAD - H).max(0.0);
        if self.scroll_most > 0.0 {
            let tall = body.h * body.h / (body.h + self.scroll_most);
            c.fill(Rect::new(W - 4.0, body.y + (body.h - tall) * self.scroll / self.scroll_most, 3.0, tall), FILL);
        }
        c.clip = whole;
        self.tall = (y + self.scroll + PAD).min(H).ceil();
        for r in [
            Rect::new(0.0, 0.0, W, 1.0),
            Rect::new(0.0, self.tall - 1.0, W, 1.0),
            Rect::new(0.0, 0.0, 1.0, self.tall),
            Rect::new(W - 1.0, 0.0, 1.0, self.tall),
        ] {
            c.fill(r, LINE);
        }
    }

    /// The colour of words that can be clicked.
    fn shade(&self, act: Act) -> Colour {
        if self.hover == Some(act) {
            TEXT
        } else {
            DIM
        }
    }

    /// A box with a word in it; the chosen one has its colours swapped.
    fn cell(&mut self, c: &mut Canvas, r: Rect, label: &str, act: Act, chosen: bool) {
        let (back, text) = match (chosen, self.hover == Some(act)) {
            (true, _) => (TEXT, BACK),
            (_, true) => (HOVER, TEXT),
            _ => (RAISED, TEXT),
        };
        c.fill(r, back);
        c.text(r.x + (r.w - c.width(label, 13.0, Weight::Medium)) * 0.5, r.y + r.h * 0.5, 13.0, Weight::Medium, text, label);
        self.hits.push((r, act));
    }

    /// Cells of one width, so many to a line.
    fn cells(&mut self, c: &mut Canvas, mut y: f32, across: usize, list: &[(String, Act, bool)]) -> f32 {
        let wide = (W - 2.0 * PAD - (across - 1) as f32) / across as f32;
        for line in list.chunks(across) {
            for (i, (label, act, chosen)) in line.iter().enumerate() {
                self.cell(c, Rect::new(PAD + i as f32 * (wide + 1.0), y, wide, ROW), label, *act, *chosen);
            }
            y += ROW + 1.0;
        }
        y
    }

    fn check(&self, c: &mut Canvas, x: f32, mid: f32, on: bool, lit: bool) {
        c.fill(Rect::new(x, mid - 7.0, 14.0, 14.0), if on || lit { TEXT } else { DIM });
        c.fill(Rect::new(x + 1.0, mid - 6.0, 12.0, 12.0), BACK);
        if on {
            c.fill(Rect::new(x + 3.0, mid - 4.0, 8.0, 8.0), TEXT);
        }
    }

    fn lines(&self, c: &mut Canvas, mut y: f32, text: &str) -> f32 {
        for line in c.wrap(text, 12.0, Weight::Medium, W - 2.0 * PAD) {
            c.text(PAD, y + 8.0, 12.0, Weight::Medium, DIM, &line);
            y += 16.0;
        }
        y
    }

    fn row(&mut self, c: &mut Canvas, y: f32, label: &str, v: Val, shape: Shape) -> f32 {
        let (mid, wide) = (y + ROW * 0.5, W - 2.0 * PAD);
        match shape {
            Shape::Switch => {
                let act = Act::Flip(v);
                self.check(c, PAD + 5.0, mid, get(v) != 0.0, self.hover == Some(act));
                c.text(PAD + 28.0, mid, 13.0, Weight::Medium, TEXT, label);
                self.hits.push((Rect::new(PAD, y, wide, ROW), act));
            }
            Shape::Slider { min, max, .. } => {
                // The whole row slides.
                let act = Act::Slide(v, PAD, wide);
                let now = get(v);
                let part = ((now - min) / (max - min)).clamp(0.0, 1.0);
                let busy = self.hover == Some(act) || matches!(self.held, Some(Held::Slide(h, ..)) if h == v);
                c.fill(Rect::new(PAD, y, wide, ROW), RAISED);
                if part > 0.0 {
                    c.fill(Rect::new(PAD, y, wide * part, ROW), if busy { FILL_HOVER } else { FILL });
                }
                c.text(PAD + 8.0, mid, 13.0, Weight::Medium, TEXT, label);
                c.text_right(W - PAD - 8.0, mid, 13.0, Weight::Medium, TEXT, &shown(v, now));
                self.hits.push((Rect::new(PAD, y, wide, ROW), act));
            }
            Shape::Choice(options) => {
                c.text(PAD + 8.0, mid, 13.0, Weight::Medium, TEXT, label);
                let each = |c: &Canvas, name: &str| c.width(name, 13.0, Weight::Medium) + 16.0;
                let mut x = W - PAD - options.iter().map(|(name, _)| each(c, name)).sum::<f32>() - (options.len() - 1) as f32;
                for &(name, value) in options {
                    let w = each(c, name);
                    self.cell(c, Rect::new(x, y, w, ROW), name, Act::Pick(v, value), get(v) == value);
                    x += w + 1.0;
                }
            }
        }
        y + ROW + 1.0
    }

    fn presets(&mut self, c: &mut Canvas, y: f32) -> f32 {
        let now = ssr::mode_now();
        let list: Vec<_> = MODES.iter().enumerate().map(|(i, m)| (m.title.to_string(), Act::Mode(i), now == Some(i))).collect();
        let y = self.cells(c, y, MODES.len(), &list) + 6.0;
        // What the one pointed at does, else the one in use.
        let told = match self.hover {
            Some(Act::Mode(i)) => Some(i),
            _ => now,
        };
        self.lines(c, y, told.map_or("Your own settings.", |i| MODES[i].description));
        // Always room for the longest, so nothing below moves.
        y + 4.0 * 16.0
    }

    /// One effect: its head, and its settings while it is the open one.
    fn section(&mut self, c: &mut Canvas, y: f32, p: usize) -> f32 {
        c.fill(Rect::new(0.0, y, W, 1.0), LINE);
        let (open, mid) = (self.page == p, y + SECTION * 0.5);
        let head = Rect::new(0.0, y + 1.0, W, SECTION - 1.0);
        if self.hover == Some(Act::Page(p)) {
            c.fill(head, RAISED);
        }
        self.hits.push((head, Act::Page(p)));
        let switch = match p {
            1 => rt::requested().then(|| (rt::setting("on") != 0.0, Act::Flip(Val::Rt(RT_ON)))),
            COMPARE => None,
            _ => Some((EFFECTS[p - 2].is_on(), Act::Effect(p - 2))),
        };
        if let Some((on, act)) = switch {
            self.check(c, PAD, mid, on, self.hover == Some(act));
            self.hits.push((Rect::new(0.0, y + 1.0, PAD + 20.0, SECTION - 1.0), act));
        }
        let lit = switch.is_none_or(|s| s.0);
        c.text(PAD + 24.0, mid, 14.0, Weight::Bold, if lit { TEXT } else { DIM }, page_name(p));
        let look = match p {
            1 if !rt::requested() => "Not started".into(),
            1 => String::new(),
            COMPARE if compare::key() == 0 => "No key".into(),
            COMPARE => compare::key_name(compare::key()),
            _ => EFFECTS[p - 2].look_now().map_or("Custom".into(), nice),
        };
        c.text_right(W - PAD, mid, 13.0, Weight::Medium, DIM, &look);
        let y = y + SECTION;
        if !open {
            return y;
        }
        let y = match p {
            1 => self.ray_tracing(c, y),
            COMPARE => self.compare(c, y),
            _ => self.effect(c, y, p - 2),
        };
        if p == COMPARE || (p == 1 && !rt::requested()) {
            return y + 8.0;
        }
        c.text_right(W - PAD, y + 12.0, 12.0, Weight::Medium, self.shade(Act::Reset), "Reset");
        self.hits.push((Rect::new(W - PAD - 40.0, y + 2.0, 40.0, 20.0), Act::Reset));
        y + 26.0
    }

    fn ray_tracing(&mut self, c: &mut Canvas, mut y: f32) -> f32 {
        if !rt::requested() {
            return self.lines(c, y, "Start the game with INTOXICATED_RT=1 to use it.");
        }
        for (i, &(name, label, shape, _)) in RT.iter().enumerate() {
            let light = matches!(name, "gi" | "gi_gain" | "neon_gain" | "gi_blocks" | "world");
            // Its own switch is in the section's head.
            if i != RT_ON && (!light || rt::gi_possible()) {
                y = self.row(c, y, label, Val::Rt(i), shape);
            }
        }
        if !rt::gi_possible() {
            y = self.lines(c, y + 4.0, "Bounced light needs INTOXICATED_RT_GI=1 at start.");
        }
        y
    }

    fn compare(&mut self, c: &mut Canvas, mut y: f32) -> f32 {
        let asking = compare::asking();
        let key = if asking { "Press a key".to_string() } else { format!("Key: {}", compare::key_name(compare::key())) };
        y = self.cells(c, y, 2, &[(key, Act::AskKey, asking), ("Take it now".into(), Act::Compare, false)]) + 6.0;
        let help = if asking { "Escape keeps the old key, Delete removes it." } else { "Copies one image to the clipboard: effects off and on." };
        self.lines(c, y, help)
    }

    fn effect(&mut self, c: &mut Canvas, mut y: f32, f: usize) -> f32 {
        let fx = EFFECTS[f];
        let now = fx.look_now();
        let looks: Vec<_> = fx.looks.iter().enumerate().map(|(i, l)| (nice(l.name), Act::Look(f, i), now == Some(l.name))).collect();
        y = self.cells(c, y, 3, &looks) + 6.0;
        for (i, k) in fx.knobs.iter().enumerate() {
            if !listed(fx, k) {
                continue;
            }
            if matches!(k.kind, Kind::Rgb { .. }) {
                for (n, part) in ["red", "green", "blue"].iter().enumerate() {
                    let v = Val::Knob(f, i, n);
                    y = self.row(c, y, &format!("Tint {part}"), v, shape(v));
                }
            } else {
                let v = Val::Knob(f, i, 0);
                y = self.row(c, y, &wording(fx, k).0, v, shape(v));
            }
        }
        y
    }

    // ---------------------------------------------------------- the mouse

    /// A point of the picture on the panel, in points.
    fn on_panel(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let (px, py) = self.at?;
        let (x, y) = ((x - px) / self.scale, (y - py) / self.scale);
        Rect::new(0.0, 0.0, W, self.tall).has(x, y).then_some((x, y))
    }

    fn act_at(&self, x: f32, y: f32) -> Option<Act> {
        // The last one drawn lies on top.
        self.hits.iter().rev().find(|(r, _)| r.has(x, y)).map(|&(_, a)| a)
    }

    fn slide(&mut self, v: Val, x0: f32, w: f32, x: f32) {
        let Shape::Slider { min, max, step } = shape(v) else { return };
        let raw = min + (max - min) * ((x - x0) / w).clamp(0.0, 1.0);
        let to = ((raw / step).round() * step).clamp(min, max);
        if to != get(v) {
            set(v, to);
            self.changed();
        }
    }

    fn changed(&mut self) {
        self.dirty = true;
        self.unsaved = Some(Instant::now());
    }

    fn keep_on_screen(&mut self, (sw, sh): (u32, u32)) {
        if let Some((x, y)) = self.at {
            let most = |screen: u32, panel: f32| (screen as f32 - (panel * self.scale).round()).max(0.0);
            self.at = Some((x.round().clamp(0.0, most(sw, W)), y.round().clamp(0.0, most(sh, H))));
        }
    }

    fn motion(&mut self, x: f32, y: f32, game_holds: bool, screen: (u32, u32)) -> bool {
        match self.held {
            Some(Held::Slide(v, x0, w)) => {
                let (px, _) = self.at.unwrap_or_default();
                self.slide(v, x0, w, (x - px) / self.scale);
                return true;
            }
            Some(Held::Move(dx, dy)) => {
                let before = self.at;
                self.at = Some((x - dx, y - dy));
                self.keep_on_screen(screen);
                self.dirty |= self.at != before;
                return true;
            }
            None if self.buttons != 0 => return true,
            None if game_holds => return false,
            None => {}
        }
        let on = self.on_panel(x, y);
        let hover = on.and_then(|(x, y)| self.act_at(x, y));
        self.inside = on.is_some();
        if hover != self.hover {
            self.hover = hover;
            self.dirty = true;
        }
        self.inside
    }

    fn button_event(&mut self, button: u32, down: bool, x: f32, y: f32) -> bool {
        let bit = 1u32 << button.min(31);
        if !down {
            let ours = self.buttons & bit != 0;
            self.buttons &= !bit;
            if ours && button == 1 && self.held.take().is_some() {
                self.dirty = true;
            }
            return ours;
        }
        let Some((lx, ly)) = self.on_panel(x, y) else { return false };
        self.buttons |= bit;
        if button == 1 {
            match self.act_at(lx, ly) {
                Some(Act::Slide(v, x0, w)) => {
                    self.held = Some(Held::Slide(v, x0, w));
                    self.dirty = true;
                    self.slide(v, x0, w, lx);
                }
                Some(act) => self.click(act),
                None if ly < HEAD => {
                    let (px, py) = self.at.unwrap_or_default();
                    self.held = Some(Held::Move(x - px, y - py));
                }
                None => {}
            }
        }
        true
    }

    fn click(&mut self, act: Act) {
        self.dirty = true;
        compare::ask(act == Act::AskKey && !compare::asking());
        match act {
            Act::AskKey => return,
            Act::Compare => return compare::start(),
            Act::Page(p) => {
                self.page = if self.page == p { 0 } else { p };
                return;
            }
            Act::Close => return self.shut(),
            Act::Build => {
                self.shut();
                return build::set_on(true);
            }
            Act::Mode(i) => {
                if let Some(Err(why)) = ssr::control_verb("shaders", &["mode", MODES[i].name]) {
                    println!("[android] menu: {why}");
                }
            }
            Act::Effect(f) => ssr::set_on(EFFECTS[f], !EFFECTS[f].is_on()),
            Act::Look(f, i) => EFFECTS[f].apply_look(EFFECTS[f].looks[i].name),
            Act::Flip(v) => {
                let on = get(v) == 0.0;
                set(v, f32::from(on));
                // The rays are traced in place of the reflections' march,
                // so those have to be on.
                if on && v == Val::Rt(RT_ON) {
                    ssr::set_on(&ssr::SSR, true);
                }
            }
            Act::Pick(v, to) => set(v, to),
            Act::Slide(..) => {}
            Act::Reset => match self.page {
                0 | COMPARE => {}
                1 => {
                    for (i, r) in RT.iter().enumerate() {
                        if i == RT_ON || rt::gi_possible() || i < RT_GI {
                            set(Val::Rt(i), r.3);
                        }
                    }
                }
                p => EFFECTS[p - 2].reset(),
            },
        }
        self.changed();
    }

    fn wheel(&mut self, x: f32, y: f32, detents: f32) -> bool {
        if self.on_panel(x, y).is_none() {
            return false;
        }
        let to = (self.scroll - detents * 40.0).clamp(0.0, self.scroll_most);
        if to != self.scroll && self.held.is_none() {
            self.scroll = to;
            self.dirty = true;
        }
        true
    }

    fn show(&mut self) {
        self.dirty = true;
        self.fps = 0;
        self.fps_from = None;
        OPEN.store(true, Relaxed);
    }

    fn shut(&mut self) {
        OPEN.store(false, Relaxed);
        compare::ask(false);
        (self.held, self.hover, self.inside, self.buttons) = (None, None, false, 0);
        *lock(&FRAME) = None;
        self.save();
    }

    // ---------------------------------------------------------- each pump

    fn tick(&mut self, screen: (u32, u32), presents: u64) {
        if screen.0 == 0 || screen.1 == 0 {
            return;
        }
        let scale = scale_for(screen);
        if scale != self.scale || self.at.is_none() {
            self.scale = scale;
            self.dirty = true;
            if self.at.is_none() {
                self.at = Some((24.0 * scale, (screen.1 as f32 - H * scale) * 0.5));
            }
        }
        let before = self.at;
        self.keep_on_screen(screen);
        self.dirty |= before != self.at;
        let now = Instant::now();
        match self.fps_from {
            Some((t, from)) if now - t >= Duration::from_millis(500) => {
                let fps = (presents.saturating_sub(from) as f64 / (now - t).as_secs_f64()).round() as u32;
                self.dirty |= fps != self.fps;
                self.fps = fps;
                self.fps_from = Some((now, presents));
            }
            Some(_) => {}
            None => self.fps_from = Some((now, presents)),
        }
        if self.unsaved.is_some_and(|t| now - t > Duration::from_secs(1)) {
            self.save();
        }
        if !self.dirty {
            return;
        }
        let mut fonts = match self.fonts.take() {
            Some(f) => f,
            None => match Fonts::load() {
                Ok(f) => f,
                Err(why) => {
                    println!("[android] menu: no font: {why}; Delete goes to Roblox");
                    ACTIVE.store(false, Relaxed);
                    return self.shut();
                }
            },
        };
        let mut c = Canvas::new(W, H, self.scale, Some(&mut fonts));
        self.draw(&mut c);
        if self.scroll > self.scroll_most {
            // The page got shorter: once more, from where it can be.
            self.scroll = self.scroll_most;
            self.draw(&mut c);
        }
        let (w, mut h, mut pixels) = (c.w as u32, c.h as u32, c.pixels);
        h = h.min((self.tall * self.scale).round() as u32);
        pixels.truncate((w * h) as usize);
        self.fonts = Some(fonts);
        self.dirty = false;
        let (x, y) = self.at.unwrap_or_default();
        let version = next_version();
        *lock(&FRAME) = Some(Arc::new(Frame { version, x: x as u32, y: y as u32, w, h, pixels }));
    }

    // ---------------------------------------------------------- the file

    fn save(&mut self) {
        // With everything off by the switch the settings are not what the
        // switches say; saved once they are back.
        if self.unsaved.is_none() || ssr::all_are_off() {
            return;
        }
        self.unsaved = None;
        let path = crate::profile::active().join(FILE);
        let text = serde_json::to_string_pretty(&document(&launch_settings(std::env::vars()))).expect("plain JSON");
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, text + "\n").and_then(|()| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(&tmp);
            println!("[android] menu: {} was not saved: {e}", path.display());
        }
    }
}

/// Tells one picture for the overlay from the next.
fn next_version() -> u64 {
    static VERSION: AtomicU64 = AtomicU64::new(0);
    VERSION.fetch_add(1, Relaxed) + 1
}

/// Pixels a point: 1 at 1080 lines, more above, and never so many that the
/// panel does not fit.
fn scale_for((w, h): (u32, u32)) -> f32 {
    let fits = (w as f32 / (W + 16.0)).min(h as f32 / (H + 16.0));
    (h as f32 / 1080.0).clamp(1.0, 3.0).min(fits).max(0.5)
}

/// The variables that set the effects at start, as they are now. The saved
/// settings belong to them: started with others, those are the newer choice.
fn launch_settings(vars: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    const NAMES: [&str; 7] = ["SSR", "DOF", "BLOOM", "LENS", "SHARPEN", "SHADERS_MODE", "RT"];
    vars.filter(|(k, v)| {
        !v.trim().is_empty()
            && k != "INTOXICATED_RT_DUMP"
            && k.strip_prefix("INTOXICATED_").is_some_and(|k| {
                NAMES.iter().any(|n| k.strip_prefix(n).is_some_and(|rest| rest.is_empty() || rest.starts_with('_')))
            })
    })
    .collect()
}

fn document(launch: &BTreeMap<String, String>) -> serde_json::Value {
    let effects: serde_json::Map<String, serde_json::Value> = EFFECTS
        .iter()
        .map(|fx| {
            let values: serde_json::Map<String, serde_json::Value> =
                fx.knobs.iter().map(|k| (k.name.to_string(), k.show(fx.get(k)).into())).collect();
            (fx.name.to_string(), serde_json::json!({ "on": fx.is_on(), "values": values }))
        })
        .collect();
    let mut doc = serde_json::json!({ "version": 1, "launch": launch, "effects": effects, "compare_key": compare::key() });
    if rt::requested() {
        let values: serde_json::Map<String, serde_json::Value> =
            RT.iter().map(|r| (r.0.to_string(), f64::from(rt::setting(r.0)).into())).collect();
        doc["rt"] = values.into();
    }
    doc
}

/// Put a saved document's settings in place; one with other launch settings
/// is left alone. Whether any effect is on, or `None` when nothing was done.
fn apply(doc: &serde_json::Value, launch: &BTreeMap<String, String>) -> Option<bool> {
    if doc["version"] != 1 || doc["launch"] != serde_json::json!(launch) {
        return None;
    }
    let mut any = false;
    for fx in EFFECTS {
        let saved = &doc["effects"][fx.name];
        for k in fx.knobs {
            if let Some(Ok(v)) = saved["values"][k.name].as_str().map(|t| k.parse(t)) {
                fx.set(k, v);
            }
        }
        if let Some(on) = saved["on"].as_bool() {
            fx.on.store(on, Relaxed);
        }
        any |= fx.is_on();
    }
    if rt::requested() {
        for r in RT {
            if let Some(v) = doc["rt"][r.0].as_f64() {
                // One that this start has no room for stays as it is.
                let _ = rt::set_setting(r.0, v as f32);
            }
        }
    }
    Some(any)
}

// ---------------------------------------------------------- entry points

/// Read the switch and the saved settings, once, before the engine starts.
pub fn load() {
    let switch = std::env::var(ENV).unwrap_or_default();
    if switch.trim() == "0" {
        return;
    }
    let path = crate::profile::active().join(FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(doc) => {
                // The key is the player's whatever the launch asks for.
                let doc: serde_json::Value = doc;
                compare::set_key(doc["compare_key"].as_u64().unwrap_or(0));
                *lock(&SAVED) = Some(doc);
            }
            Err(e) => println!("  menu: {} is not understood ({e}); it is not used", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => println!("  menu: {}: {e}", path.display()),
    }
    if super::vk_layer::passes::wanted() {
        ACTIVE.store(true, Relaxed);
        println!("  menu: Delete opens the shader menu in game ({ENV}=0 leaves it out)");
    }
}

/// Whether the switch asks for the menu whatever else is set.
pub(crate) fn forced() -> bool {
    std::env::var(ENV).is_ok_and(|v| v.trim() == "1")
}

/// The saved settings, over what the launch set (`ssr::requested_at_start`).
pub(crate) fn apply_saved() -> bool {
    let Some(doc) = lock(&SAVED).take() else { return false };
    match apply(&doc, &launch_settings(std::env::vars())) {
        Some(any) => {
            println!("[android] menu: using the settings saved from the menu ({FILE})");
            any
        }
        None => {
            println!("[android] menu: started with other shader settings than the saved ones; using the new ones");
            false
        }
    }
}

/// Whether the menu can be opened in this run (the swapchain is made for it).
pub(crate) fn active() -> bool {
    ACTIVE.load(Relaxed)
}

#[inline]
pub(crate) fn is_open() -> bool {
    panel_open() || build::on()
}

fn panel_open() -> bool {
    OPEN.load(Relaxed)
}

/// Whether something of the menu's goes on the frame being presented: the
/// panel, or a line it has to say. Not while a comparison is taken.
#[inline]
pub(crate) fn on_frame() -> bool {
    (is_open() || NOTED.load(Relaxed)) && !compare::busy()
}

static NOTED: AtomicBool = AtomicBool::new(false);

/// What goes on it, the last on top.
pub(crate) fn frames() -> Vec<Arc<Frame>> {
    let panel = if panel_open() { lock(&FRAME).clone() } else { compare::note().or_else(build::tip) };
    build::frames().into_iter().chain(panel).collect()
}

pub(crate) fn close() {
    if panel_open() {
        lock(&MENU).shut();
    }
    if build::on() {
        build::set_on(false);
    }
}

fn toggle() {
    let mut m = lock(&MENU);
    if panel_open() {
        m.shut();
    } else {
        m.show();
    }
}

/// A real key: whether it is the menu's.
pub(crate) fn intercept(down: bool, keysym: u64, x_state: u32, box_focused: bool) -> bool {
    if !active() {
        return false;
    }
    match compare::key_event(down, keysym, x_state, box_focused) {
        compare::Key::Pass => {}
        compare::Key::Kept => return true,
        compare::Key::Chosen => {
            lock(&MENU).changed();
            return true;
        }
        compare::Key::Take => {
            compare::start();
            return true;
        }
    }
    if keysym != XK_DELETE {
        return build::on() && build::key(down, keysym, x_state, box_focused);
    }
    let verdict = lock(&KEY).key_event(down, KEY_DELETE as u32 + 8, x_state, box_focused);
    if verdict == Verdict::Toggle {
        toggle();
    }
    verdict != Verdict::Pass
}

/// The window gained or lost the keyboard.
pub(crate) fn focus_changed() {
    lock(&KEY).forget_held();
    compare::focus_changed();
    let mut m = lock(&MENU);
    (m.held, m.buttons) = (None, 0);
    drop(m);
    build::let_go();
}

/// The pointer at `x`, `y` of a window of `window`; `game_holds` while a
/// button that went down on the game is held. Whether it is the menu's.
pub(crate) fn motion(x: f32, y: f32, window: (i32, i32), game_holds: bool) -> bool {
    if !is_open() {
        return false;
    }
    let (x, y) = on_picture(x, y, window);
    pointer(x, y, game_holds)
}

/// The panel lies over the build tools.
fn pointer(x: f32, y: f32, game_holds: bool) -> bool {
    let screen = super::frame_capture::extent();
    (panel_open() && lock(&MENU).motion(x, y, game_holds, screen)) || (build::on() && build::motion(x, y, screen, game_holds))
}

fn press(button: u32, down: bool, x: f32, y: f32) -> bool {
    (panel_open() && lock(&MENU).button_event(button, down, x, y))
        || (build::on() && build::button(button, down, x, y, super::frame_capture::extent()))
}

pub(crate) fn button(button: u32, down: bool, x: f32, y: f32, window: (i32, i32)) -> bool {
    if !is_open() {
        return false;
    }
    let (x, y) = on_picture(x, y, window);
    press(button, down, x, y)
}

pub(crate) fn wheel(x: f32, y: f32, detents: f32, window: (i32, i32)) -> bool {
    if !is_open() {
        return false;
    }
    let (x, y) = on_picture(x, y, window);
    turn_wheel(x, y, detents)
}

fn turn_wheel(x: f32, y: f32, detents: f32) -> bool {
    (panel_open() && lock(&MENU).wheel(x, y, detents)) || (build::on() && build::wheel(x, y, detents, super::frame_capture::extent()))
}

/// Whether the pointer is over the panel, which hides the game's own cursor.
pub(crate) fn over_panel() -> bool {
    (panel_open() && lock(&MENU).inside) || build::inside()
}

/// The picture can be of another size than the window for a moment.
fn on_picture(x: f32, y: f32, (w, h): (i32, i32)) -> (f32, f32) {
    let (pw, ph) = super::frame_capture::extent();
    if w <= 0 || h <= 0 || pw == 0 || ph == 0 {
        return (x, y);
    }
    (x * pw as f32 / w as f32, y * ph as f32 / h as f32)
}

/// Every pump of the window's events: draw what changed, save what is due.
pub(crate) fn tick() {
    if active() {
        compare::tick(next_version);
        build::tick_tip(super::frame_capture::extent());
        NOTED.store(compare::note().or_else(build::tip).is_some(), Relaxed);
    }
    build::tick(super::frame_capture::extent());
    if panel_open() {
        let presents = super::glcount::QUEUE_PRESENT.load(Relaxed);
        lock(&MENU).tick(super::frame_capture::extent(), presents as u64);
    }
}

pub(crate) const USAGE: &str = "menu [get]|open|close|build|key <keysym> <state>|move <x> <y>|press <x> <y>|release|wheel <x> <y> <detents>|compare";

/// devctl `menu`: what the mouse and the key do, in pixels of the picture.
/// The answer lists what can be clicked, each with its middle.
pub fn control(args: &[&str]) -> Result<String, String> {
    if !active() {
        return Err(format!("the menu is not on in this run ({ENV}=1 at start turns it on)"));
    }
    let numbers: Option<Vec<f32>> = args.iter().skip(1).map(|a| a.parse().ok()).collect();
    let screen = super::frame_capture::extent();
    match (args.first().copied(), numbers.as_deref()) {
        (None | Some("get"), Some([])) => {}
        (Some("open"), Some([])) if !panel_open() => lock(&MENU).show(),
        (Some("open"), Some([])) => {}
        (Some("close"), Some([])) => close(),
        (Some("build"), Some([])) => build::set_on(!build::on()),
        (Some("key"), Some(&[sym, state])) => drop((build::on() && build::key(true, sym as u64, state as u32, false), build::key(false, sym as u64, 0, false))),
        (Some("move"), Some(&[x, y])) => drop(pointer(x, y, false)),
        (Some("press"), Some(&[x, y])) if is_open() => drop(press(1, true, x, y)),
        (Some("release"), Some([])) => drop(press(1, false, 0.0, 0.0)),
        (Some("compare"), Some([])) => compare::start(),
        (Some("wheel"), Some(&[x, y, n])) => drop(turn_wheel(x, y, n)),
        _ => return Err(USAGE.into()),
    }
    tick();
    let m = lock(&MENU);
    let (px, py) = m.at.unwrap_or_default();
    let hits: Vec<String> = m
        .hits
        .iter()
        .filter(|_| panel_open())
        .map(|(r, a)| format!("{a:?}@{:.0},{:.0}", px + (r.x + r.w * 0.5) * m.scale, py + (r.y + r.h * 0.5) * m.scale).replace(' ', ""))
        .collect();
    let bar = if build::on() { build::list(screen) } else { String::new() };
    Ok(format!("open={} page={:?} scroll={:.0}/{:.0} {} build={} {bar}", panel_open(), page_name(m.page), m.scroll, m.scroll_most, hits.join(" "), build::on()))
}

#[cfg(test)]
mod tests;
