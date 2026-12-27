//! The build tools' list of objects, on the left: which is selected, which
//! are hidden, how much room is left. And the field a name or a number of the
//! selected one is typed into.

use super::*;
use crate::android::rt::props::edit::Row;
use crate::android::rt::props::{MOST_IN_ALL, MOST_OBJECTS};

const WIDE: f32 = 204.0;
const HEAD: f32 = 28.0;
const ROW: f32 = 22.0;
const SHOWN: usize = 12;
const EYE: f32 = 30.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Over {
    Row(usize),
    Eye(usize),
    Back,
}

/// What the list is painted from.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Painted {
    pub rows: Vec<Row>,
    pub triangles: usize,
    /// The model files to choose from, shown in place of the objects.
    pub files: Option<Vec<String>>,
    pub note: String,
    /// The first row shown.
    pub from: usize,
    pub over: Option<Over>,
    pub screen: (u32, u32),
}

fn high(rows: usize) -> f32 {
    // One without rows says where files go.
    HEAD + rows.clamp(2, SHOWN) as f32 * ROW + 24.0
}

fn list_corner(screen: (u32, u32)) -> (f32, f32) {
    ((16.0 * scale(screen)).round(), panel_corner(screen).1)
}

/// The first row shown: as wanted, but never past the end.
pub(super) fn first(wanted: usize, rows: usize) -> usize {
    wanted.min(rows.saturating_sub(SHOWN))
}

/// The first row shown so that row `i` is.
pub(super) fn to_show(i: usize, now: usize) -> usize {
    now.clamp((i + 1).saturating_sub(SHOWN), i)
}

pub(super) fn over(x: f32, y: f32, screen: (u32, u32), from: usize, rows: usize) -> Option<Over> {
    let ((cx, cy), s) = (list_corner(screen), scale(screen));
    let (x, y) = ((x - cx) / s, (y - cy) / s);
    if !Rect::new(0.0, 0.0, WIDE, high(rows)).has(x, y) {
        return None;
    }
    let row = ((y - HEAD) / ROW).floor();
    if row < 0.0 || row >= rows.min(SHOWN) as f32 {
        return Some(Over::Back);
    }
    let i = first(from, rows) + row as usize;
    Some(if x >= WIDE - EYE { Over::Eye(i) } else { Over::Row(i) })
}

fn eye(c: &mut Canvas, x: f32, y: f32, shut: bool, colour: Colour) {
    let lid = |up: f32| (0..=12).map(move |i| i as f32 / 12.0).map(move |t| (x - 6.5 + 13.0 * t, y + up * 4.2 * (t * std::f32::consts::PI).sin()));
    for up in [-1.0, 1.0] {
        if shut && up < 0.0 {
            continue;
        }
        let p: Vec<_> = lid(up).collect();
        for w in p.windows(2) {
            c.stroke(w[0], w[1], 1.2, colour);
        }
    }
    if !shut {
        c.fill(Rect::new(x - 1.5, y - 1.5, 3.0, 3.0), colour);
    }
}

/// `text` as far as it fits.
fn fitted(c: &Canvas, text: &str, wide: f32) -> String {
    let mut t = text.to_string();
    while c.width(&t, 12.0, Weight::Medium) > wide && t.pop().is_some() {}
    t
}

fn paint_files(c: &mut Canvas, p: &Painted, files: &[String]) {
    c.text(INSET, 14.0, 13.0, Weight::Bold, TEXT, "Models");
    c.text_right(WIDE - INSET, 14.0, 11.0, Weight::Medium, DIM, &files.len().to_string());
    if files.is_empty() {
        c.text(INSET, HEAD + 14.0, 12.0, Weight::Medium, TEXT, "No .glb, .obj or .stl file in");
        c.text(INSET, HEAD + 32.0, 12.0, Weight::Medium, TEXT, "Downloads or the models folder");
    }
    let from = first(p.from, files.len());
    for (k, (i, f)) in files.iter().enumerate().skip(from).take(SHOWN).enumerate() {
        let y = HEAD + k as f32 * ROW;
        if matches!(p.over, Some(Over::Row(o) | Over::Eye(o)) if o == i) {
            c.fill(Rect::new(1.0, y, WIDE - 2.0, ROW), HOVER);
        }
        let name = fitted(c, f, WIDE - 2.0 * INSET);
        c.text(INSET, y + 11.0, 12.0, Weight::Medium, TEXT, &name);
    }
}

fn paint_objects(c: &mut Canvas, p: &Painted) {
    c.text(INSET, 14.0, 13.0, Weight::Bold, TEXT, "Objects");
    c.text_right(WIDE - INSET, 14.0, 11.0, Weight::Medium, DIM, &format!("{} of {MOST_OBJECTS}", p.rows.len()));
    let from = first(p.from, p.rows.len());
    for (k, (i, r)) in p.rows.iter().enumerate().skip(from).take(SHOWN).enumerate() {
        let y = HEAD + k as f32 * ROW;
        let lit = matches!(p.over, Some(Over::Row(o) | Over::Eye(o)) if o == i);
        let back = if r.selected { FILL } else if lit { HOVER } else { BACK };
        c.fill(Rect::new(1.0, y, WIDE - 2.0, ROW), back);
        c.fill(Rect::new(INSET, y + 6.0, 10.0, 10.0), LINE);
        let colour = r.colour.iter().fold(0, |c, v| c << 8 | (v * 255.0).round() as Colour);
        c.fill(Rect::new(INSET + 1.0, y + 7.0, 8.0, 8.0), colour);
        let ink = if r.hidden { DIM } else { TEXT };
        let name = fitted(c, &r.name, WIDE - EYE - 30.0);
        c.text(INSET + 18.0, y + 11.0, 12.0, Weight::Medium, ink, &name);
        let bright = p.over == Some(Over::Eye(i));
        eye(c, WIDE - EYE * 0.5, y + 11.0, r.hidden, if bright { TEXT } else { DIM });
    }
}

pub(super) fn paint(p: &Painted, fonts: Option<&mut Fonts>) -> Option<Arc<Frame>> {
    let rows = p.files.as_ref().map_or(p.rows.len(), Vec::len);
    if rows == 0 && p.files.is_none() {
        return None;
    }
    let tall = high(rows);
    let mut canvas = Canvas::new(WIDE, tall, scale(p.screen), fonts);
    let c = &mut canvas;
    c.fill(Rect::new(0.0, 0.0, WIDE, tall), BACK);
    c.fill(Rect::new(0.0, 0.0, WIDE, HEAD), RAISED);
    match &p.files {
        Some(f) => paint_files(c, p, f),
        None => paint_objects(c, p),
    }
    if rows > SHOWN {
        let (all, area) = (rows as f32, SHOWN as f32 * ROW);
        c.fill(Rect::new(WIDE - 3.0, HEAD + area * first(p.from, rows) as f32 / all, 2.0, area * SHOWN as f32 / all), FILL_HOVER);
    }
    c.fill(Rect::new(0.0, tall - 24.0, WIDE, 1.0), LINE);
    let foot = if !p.note.is_empty() {
        p.note.clone()
    } else if let Some(f) = &p.files {
        let dir = crate::android::rt::props::files::folder().to_string_lossy().into_owned();
        let home = std::env::var("HOME").unwrap_or_default();
        if f.is_empty() { dir.strip_prefix(&home).map_or(dir.clone(), |d| format!("~{d}")) } else { "The newest first".to_string() }
    } else {
        format!("{} of {MOST_IN_ALL} triangles", p.triangles)
    };
    let foot = fitted(c, &foot, WIDE - 2.0 * INSET);
    c.text(INSET, tall - 12.0, 11.0, Weight::Medium, if p.note.is_empty() { DIM } else { TEXT }, &foot);
    for r in [Rect::new(0.0, 0.0, WIDE, 1.0), Rect::new(0.0, tall - 1.0, WIDE, 1.0), Rect::new(0.0, 0.0, 1.0, tall), Rect::new(WIDE - 1.0, 0.0, 1.0, tall)] {
        c.fill(r, LINE);
    }
    let ((x, y), w, h) = (list_corner(p.screen), c.w as u32, c.h as u32);
    Some(Arc::new(Frame { version: next_version(), x: x as u32, y: y as u32, w, h, pixels: canvas.pixels }))
}

/// For devctl: every row shown, with its middle and its eye's.
pub(super) fn places(screen: (u32, u32), from: usize, rows: usize) -> String {
    let ((x, y), s) = (list_corner(screen), scale(screen));
    let from = first(from, rows);
    (from..rows.min(from + SHOWN))
        .map(|i| {
            let mid = y + (HEAD + ((i - from) as f32 + 0.5) * ROW) * s;
            format!("Row({i})@{:.0},{mid:.0} Eye({i})@{:.0},{mid:.0} ", x + 60.0 * s, x + (WIDE - EYE * 0.5) * s)
        })
        .collect()
}

// ------------------------------------------------------------ typing

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum What {
    Name,
    /// Position, size or turn, and which of the three numbers.
    Number(usize, usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Field {
    pub what: What,
    pub text: String,
    /// The whole text is marked: what is typed takes its place.
    pub all: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum Typed {
    /// Not a field's key (Shift and the like).
    Pass,
    Going,
    Done,
    Next,
    Dropped,
}

pub(super) fn number(text: &str) -> Option<f32> {
    text.trim().replace(',', ".").parse::<f32>().ok().filter(|v| v.is_finite())
}

/// The letter of a keysym, if it is one.
fn letter(keysym: u64) -> Option<char> {
    let c = match keysym {
        0x20..=0x7e | 0xa0..=0xff => keysym as u32,
        0xffb0..=0xffb9 => (keysym - 0xffb0) as u32 + '0' as u32,
        0xffac | 0xffae => '.' as u32,
        0xffad => '-' as u32,
        0x100_0100..=0x110_ffff => (keysym - 0x100_0000) as u32,
        _ => return None,
    };
    char::from_u32(c)
}

impl Field {
    pub(super) fn new(what: What, text: String) -> Field {
        Field { what, text, all: true }
    }

    pub(super) fn key(&mut self, keysym: u64, control: bool) -> Typed {
        match keysym {
            0xff0d | 0xff8d => return Typed::Done,
            0xff09 => return Typed::Next,
            0xff1b => return Typed::Dropped,
            0xff08 => {
                if std::mem::take(&mut self.all) {
                    self.text.clear();
                } else {
                    self.text.pop();
                }
                return Typed::Going;
            }
            0xfe00..=0xfe0f | 0xff7f | 0xffe1..=0xffee => return Typed::Pass,
            _ => {}
        }
        let Some(c) = letter(keysym).filter(|_| !control) else { return Typed::Going };
        let (fits, most) = match self.what {
            What::Name => (true, 32),
            What::Number(..) => (c.is_ascii_digit() || matches!(c, '.' | ',' | '-'), 10),
        };
        if fits {
            if std::mem::take(&mut self.all) {
                self.text.clear();
            }
            if self.text.chars().count() < most {
                self.text.push(c);
            }
        }
        Typed::Going
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_and_its_eye_are_found_where_they_are_drawn() {
        for screen in [(1280, 720), (3440, 1440), (640, 480)] {
            let ((x, y), s) = (list_corner(screen), scale(screen));
            assert!(y + high(64) * s <= screen.1 as f32);
            let at = |px: f32, row: f32| over(x + px * s, y + (HEAD + (row + 0.5) * ROW) * s, screen, 60, 64);
            // 60 is past the end: 52 is the first of the last twelve.
            assert_eq!((at(50.0, 0.0), at(WIDE - 5.0, 11.0)), (Some(Over::Row(52)), Some(Over::Eye(63))));
            assert_eq!(over(x + 5.0, y + 5.0, screen, 0, 3), Some(Over::Back));
            assert_eq!((over(x + 5.0, y - 2.0, screen, 0, 3), over(x + 5.0, y + 5.0, screen, 0, 0)), (None, Some(Over::Back)));
        }
    }

    #[test]
    fn the_selected_row_is_scrolled_to() {
        assert_eq!((to_show(3, 0), to_show(20, 0), to_show(2, 9)), (0, 9, 2));
    }

    #[test]
    fn typing_replaces_the_marked_text_and_takes_only_what_fits() {
        let mut f = Field::new(What::Number(0, 1), "12.50".into());
        for k in "-3,5x".chars() {
            assert_eq!(f.key(k as u64, false), Typed::Going);
        }
        assert_eq!((f.text.as_str(), number(&f.text)), ("-3,5", Some(-3.5)));
        assert_eq!(f.key(0xff08, false), Typed::Going);
        assert_eq!(number(&f.text), Some(-3.0));
        assert_eq!((f.key(0xff0d, false), f.key(0xff09, false), f.key(0xffe1, false)), (Typed::Done, Typed::Next, Typed::Pass));
        assert_eq!((number("inf"), number("")), (None, None));
        let mut n = Field::new(What::Name, "ball".into());
        for k in ['M' as u64, 0xfc, 0x20, 'x' as u64] {
            n.key(k, false);
        }
        assert_eq!(n.text, "M\u{fc} x");
    }
}
