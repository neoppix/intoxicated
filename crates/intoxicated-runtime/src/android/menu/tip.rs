//! "Look around once": the engine draws only what the camera sees, so what
//! was never looked at is missing in reflections. Said once a start, until
//! the camera has turned most of the way round, and in the first three only.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::paint::{Canvas, Fonts, Rect, Weight};
use super::{lock, rt, Frame, BACK, LINE, TEXT};
use crate::android::rt::trace::camera;

const LINE_: &str = "Look around once so reflections can learn this place";
const FILE: &str = "look-around-tip";
const TIMES: u32 = 3;
const LONGEST: Duration = Duration::from_secs(20);
const WAIT: Duration = Duration::from_secs(60);

static SHOWN: Mutex<Option<Arc<Frame>>> = Mutex::new(None);
static SINCE: Mutex<Option<Instant>> = Mutex::new(None);
static DONE: AtomicBool = AtomicBool::new(false);
/// The eighths of the way round the camera has faced.
static FACED: AtomicU8 = AtomicU8::new(0);

/// The eighth a direction is in, none for one nearly straight up or down.
fn eighth(forward: [f32; 3]) -> Option<u8> {
    let (x, z) = (forward[0], forward[2]);
    if !(x * x + z * z > 0.04) {
        return None;
    }
    let turn = z.atan2(x) / std::f32::consts::TAU + 0.5;
    Some(((turn * 8.0) as u8).min(7))
}

fn enough(faced: u8) -> bool {
    faced.count_ones() >= 6
}

pub(super) fn frame() -> Option<Arc<Frame>> {
    lock(&SHOWN).clone()
}

pub(super) fn tick(screen: (u32, u32), version: impl FnOnce() -> u64) {
    if DONE.load(Relaxed) {
        return;
    }
    let Some(cam) = camera() else { return };
    if let Some(e) = eighth(cam.forward) {
        FACED.fetch_or(1 << e, Relaxed);
    }
    // Games show the place behind their loading screens.
    let turned = FACED.load(Relaxed).count_ones() > 1;
    let mut since = lock(&SINCE);
    let Some(start) = *since else {
        let path = crate::profile::active().join(FILE);
        let times = std::fs::read_to_string(&path).ok().and_then(|t| t.trim().parse::<u32>().ok()).unwrap_or(0);
        if times >= TIMES || rt::setting("tips") == 0.0 || rt::setting("on") == 0.0 {
            DONE.store(true, Relaxed);
            return;
        }
        let Some(f) = paint(screen, version) else {
            DONE.store(true, Relaxed);
            return;
        };
        if let Err(e) = std::fs::write(&path, format!("{}\n", times + 1)) {
            println!("[android] menu: {} was not saved: {e}", path.display());
        }
        *lock(&SHOWN) = Some(f);
        *since = Some(Instant::now());
        return;
    };
    if enough(FACED.load(Relaxed)) || start.elapsed() > if turned { LONGEST } else { WAIT } || rt::setting("tips") == 0.0 {
        *lock(&SHOWN) = None;
        DONE.store(true, Relaxed);
    }
}

fn paint(screen: (u32, u32), version: impl FnOnce() -> u64) -> Option<Arc<Frame>> {
    let mut fonts = Fonts::load().ok()?;
    let scale = super::scale_for(screen);
    let wide = Canvas::new(1.0, 1.0, scale, Some(&mut fonts)).width(LINE_, 14.0, Weight::Medium) + 32.0;
    let mut c = Canvas::new(wide, 36.0, scale, Some(&mut fonts));
    c.fill(Rect::new(0.0, 0.0, wide, 36.0), LINE);
    c.fill(Rect::new(1.0, 1.0, wide - 2.0, 34.0), BACK);
    c.text(16.0, 18.0, 14.0, Weight::Medium, TEXT, LINE_);
    let (w, h) = (c.w as u32, c.h as u32);
    // Above where games have their hotbar.
    (w <= screen.0 && 6 * h <= screen.1)
        .then(|| Arc::new(Frame { version: version(), x: (screen.0 - w) / 2, y: screen.1 * 4 / 5 - h, w, h, pixels: c.pixels }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_of_the_way_round_is_enough_and_less_is_not() {
        let turned = |degrees: std::ops::Range<i32>| {
            degrees.step_by(5).fold(0u8, |f, d| {
                let a = (d as f32).to_radians();
                f | eighth([a.cos(), -0.2, a.sin()]).map_or(0, |e| 1 << e)
            })
        };
        assert!(enough(turned(0..360)) && enough(turned(10..300)));
        assert!(!enough(turned(0..90)) && !enough(turned(80..260)));
        assert_eq!((eighth([0.0, -1.0, 0.0]), eighth([f32::NAN, 0.0, 0.0])), (None, None));
    }
}
