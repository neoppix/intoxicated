//! The frame rate the player asked for (`fps_target` in the menu, 0 for
//! none): detail steps down while the frames come slower, and up again when
//! there is room. Only what the ray tracing costs changes, never what is on.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Steps down there are; what each one takes away is [`limits`].
pub(crate) const MOST: u32 = 3;
/// How often it looks.
const LOOK: Duration = Duration::from_millis(500);
/// Looks in a row under the target before a step down.
const SLOW_LOOKS: u32 = 3;
/// What a look may miss the target by.
const CLOSE: f64 = 0.95;
/// All steps together have to bring this much, or the ray tracing is not what is slow.
const WORTH: f64 = 1.04;
/// Looks at the target before a step up is tried, doubled each time one had
/// to be taken back.
const TRY: u32 = 20;
const TRY_MOST: u32 = 240;
/// Looks at the target after which a step up has held.
const HELD: u32 = 16;
/// Looks it leaves things alone after detail turned out not to be it.
const REST: u32 = 120;
/// A gap this long is a loading screen or a hidden window, not a slow frame.
const GAP: Duration = Duration::from_millis(400);

static TARGET: AtomicU32 = AtomicU32::new(0);

pub(crate) fn target() -> u32 {
    TARGET.load(Relaxed)
}

pub(crate) fn set_target(v: f32) -> Result<(), String> {
    if v != 0.0 && !(10.0..=500.0).contains(&v) {
        return Err("the frame rate is 10 to 500, or 0 for none".into());
    }
    TARGET.store(v as u32, Relaxed);
    Ok(())
}

/// What a step allows: the finest reflection blocks and bounced light blocks,
/// in pixels a side, and the most mirror bounces.
pub(crate) fn limits(step: u32) -> (u32, u32, u32) {
    match step {
        0 => (1, 2, 15),
        1 => (2, 2, 4),
        2 => (2, 3, 2),
        _ => (2, 4, 1),
    }
}

#[derive(Debug)]
pub(crate) struct Pace {
    step: u32,
    target: u32,
    last: Option<Instant>,
    since: Duration,
    frames: u32,
    slow: u32,
    good: u32,
    wait: u32,
    /// The step and rate the way down began at, until the target is met or
    /// the last step has been judged.
    before: Option<(u32, f64)>,
    /// The last step up is not yet proven.
    trying: bool,
    /// Looks left in which it leaves things alone: it was not the detail.
    rest: u32,
}

impl Default for Pace {
    fn default() -> Self {
        Self { step: 0, target: 0, last: None, since: Duration::ZERO, frames: 0, slow: 0, good: 0, wait: TRY, before: None, trying: false, rest: 0 }
    }
}

impl Pace {
    pub(crate) fn step(&self) -> u32 {
        self.step
    }

    /// A frame at `now`: the step to draw it with.
    pub(crate) fn frame(&mut self, now: Instant, target: u32) -> u32 {
        if target != self.target {
            *self = Self { target, last: self.last, ..Self::default() };
        }
        let gap = self.last.map(|l| now.saturating_duration_since(l));
        self.last = Some(now);
        if target == 0 {
            return 0;
        }
        match gap {
            Some(g) if g < GAP => {
                self.since += g;
                self.frames += 1;
            }
            _ => {
                (self.since, self.frames) = (Duration::ZERO, 0);
            }
        }
        if self.since >= LOOK {
            let rate = self.frames as f64 / self.since.as_secs_f64();
            (self.since, self.frames) = (Duration::ZERO, 0);
            self.look(rate);
        }
        self.step
    }

    fn look(&mut self, rate: f64) {
        if self.rest > 0 {
            self.rest -= 1;
            return;
        }
        if rate >= CLOSE * self.target as f64 {
            self.slow = 0;
            self.good += 1;
            self.before = None;
            if self.trying && self.good >= HELD {
                (self.trying, self.wait) = (false, TRY);
            }
            if self.step > 0 && self.good >= self.wait {
                self.step -= 1;
                (self.good, self.trying) = (0, true);
            }
            return;
        }
        self.good = 0;
        self.slow += 1;
        if self.slow < SLOW_LOOKS {
            return;
        }
        self.slow = 0;
        if self.trying {
            // The step up did not hold: back, and longer until the next try.
            self.trying = false;
            self.wait = (2 * self.wait).min(TRY_MOST);
            self.step = (self.step + 1).min(MOST);
            return;
        }
        if self.step < MOST {
            self.before.get_or_insert((self.step, rate));
            self.step += 1;
        } else if let Some((from, was)) = self.before.take() {
            if rate < WORTH * was {
                // It brought nothing, so something else is slow: the detail
                // back.
                (self.step, self.rest) = (from, REST);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `secs` of frames whose length depends on the step; the steps seen.
    fn run(p: &mut Pace, now: &mut Instant, target: u32, secs: f64, ms: impl Fn(u32) -> f64) -> Vec<u32> {
        let end = *now + Duration::from_secs_f64(secs);
        let mut seen = vec![p.step];
        while *now < end {
            *now += Duration::from_secs_f64(ms(p.step) / 1000.0);
            let s = p.frame(*now, target);
            if seen.last() != Some(&s) {
                seen.push(s);
            }
        }
        seen
    }

    #[test]
    fn without_a_target_nothing_changes() {
        let (mut p, mut t) = (Pace::default(), Instant::now());
        assert_eq!(run(&mut p, &mut t, 0, 20.0, |_| 50.0), [0]);
    }

    #[test]
    fn it_steps_down_only_as_far_as_needed() {
        let (mut p, mut t) = (Pace::default(), Instant::now());
        // 40, 50, 62 and 80 frames a second.
        let seen = run(&mut p, &mut t, 60, 9.0, |s| [25.0, 20.0, 16.1, 12.5][s as usize]);
        assert_eq!(seen, [0, 1, 2]);
    }

    #[test]
    fn a_step_up_that_fails_is_taken_back_and_tried_ever_more_rarely() {
        let (mut p, mut t) = (Pace::default(), Instant::now());
        let seen = run(&mut p, &mut t, 60, 400.0, |s| [25.0, 20.0, 16.1, 12.5][s as usize]);
        assert!(seen.iter().all(|s| (0..=2).contains(s)), "{seen:?}");
        assert!(seen.len() < 14, "it swings: {seen:?}");
        assert_eq!(p.wait, TRY_MOST);
    }

    #[test]
    fn detail_comes_back_when_the_scene_gets_lighter() {
        let (mut p, mut t) = (Pace::default(), Instant::now());
        run(&mut p, &mut t, 60, 9.0, |s| [25.0, 20.0, 16.1, 12.5][s as usize]);
        assert_eq!(p.step, 2);
        run(&mut p, &mut t, 60, 60.0, |_| 8.0);
        assert_eq!(p.step, 0);
    }

    #[test]
    fn a_slow_processor_does_not_cost_detail() {
        let (mut p, mut t) = (Pace::default(), Instant::now());
        run(&mut p, &mut t, 60, 30.0, |_| 25.0);
        assert_eq!(p.step, 0);
    }

    #[test]
    fn a_first_step_that_brings_little_is_not_the_end() {
        let (mut p, mut t) = (Pace::default(), Instant::now());
        run(&mut p, &mut t, 60, 12.0, |s| [25.0, 24.9, 20.0, 16.1][s as usize]);
        assert_eq!(p.step, 3);
    }

    #[test]
    fn a_loading_screen_is_no_slow_frame() {
        let (mut p, mut t) = (Pace::default(), Instant::now());
        assert_eq!(run(&mut p, &mut t, 60, 60.0, |_| 900.0), [0]);
    }
}
