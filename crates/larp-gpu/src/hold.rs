//! Holds the frame-rate cap where a place is too heavy for it (VIper,
//! `LARP_HOLD_FPS=1`).
//!
//! The render size cannot change while the title runs without a reset of its
//! targets, which is a long frame itself. What the title takes at once is its
//! detail distances and its crowds. When frames stay late for two seconds
//! those go down a step, and come back a step at a time once there has been
//! room for a while. One long frame (a load, a compiled pipeline) changes
//! nothing.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::Duration;

/// What is left of the detail at each step.
const SCALES: [f32; 5] = [1.0, 0.9, 0.8, 0.7, 0.6];

static STEP: AtomicU32 = AtomicU32::new(0);

/// `LARP_HOLD_FPS` (default off).
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_HOLD_FPS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
    })
}

/// The step asked for now (0: full detail).
pub fn step() -> u32 {
    STEP.load(Relaxed)
}

/// What is left of the detail at `step`.
pub fn scale(step: u32) -> f32 {
    SCALES[(step as usize).min(SCALES.len() - 1)]
}

/// Takes one frame of the title's: the time since the one before, the part
/// of it that was spent waiting for the cap, and the cap's interval.
pub(crate) fn frame(took: Duration, spare: Duration, interval: Duration) {
    static HOLD: std::sync::Mutex<Hold> = std::sync::Mutex::new(Hold::new());
    let step = HOLD.lock().unwrap_or_else(|e| e.into_inner()).frame(took, spare, interval);
    if STEP.swap(step, Relaxed) != step {
        tracing::info!("frame rate held: detail distances and crowds at {:.0}%", scale(step) * 100.0);
    }
}

/// Whether a frame that took `took` missed its place.
pub(crate) fn late(took: Duration, interval: Duration) -> bool {
    took * 5 > interval * 6
}

struct Hold {
    step: u32,
    // of the second being counted
    time: Duration,
    spare: Duration,
    frames: u32,
    late: u32,
    /// Seconds in a row with late frames, and those with room.
    bad: u32,
    good: u32,
    /// Seconds with room before a step back up, and since the last one.
    patience: u32,
    since: u32,
}

impl Hold {
    const PATIENCE: u32 = 10;

    const fn new() -> Self {
        Hold {
            step: 0,
            time: Duration::ZERO,
            spare: Duration::ZERO,
            frames: 0,
            late: 0,
            bad: 0,
            good: 0,
            patience: Self::PATIENCE,
            since: u32::MAX / 2,
        }
    }

    fn frame(&mut self, took: Duration, spare: Duration, interval: Duration) -> u32 {
        // A load, a menu, a window brought back: no measure of the place.
        if took > Duration::from_millis(250) || interval.is_zero() {
            (self.time, self.spare, self.frames, self.late) = (Duration::ZERO, Duration::ZERO, 0, 0);
            (self.bad, self.good) = (0, 0);
            return self.step;
        }
        self.time += took;
        self.spare += spare.min(interval);
        self.frames += 1;
        self.late += u32::from(late(took, interval));
        if self.time < Duration::from_secs(1) {
            return self.step;
        }
        let bad = self.late >= 3 && self.late * 10 >= self.frames;
        let room = self.late == 0 && self.spare * 20 >= interval * self.frames * 3;
        (self.time, self.spare, self.frames, self.late) = (Duration::ZERO, Duration::ZERO, 0, 0);
        self.since = self.since.saturating_add(1);
        if bad {
            self.good = 0;
            self.bad += 1;
            if self.bad >= 2 {
                self.bad = 0;
                if self.since < 15 {
                    // The step back up was too early: wait longer next time.
                    self.patience = (self.patience * 2).min(120);
                    self.since = u32::MAX / 2;
                }
                self.step = (self.step + 1).min(SCALES.len() as u32 - 1);
            }
        } else {
            self.bad = 0;
            self.good = if room { self.good + 1 } else { 0 };
            if self.step > 0 && self.good >= self.patience {
                self.good = 0;
                self.since = 0;
                self.step -= 1;
            }
            if self.step == 0 && self.good >= 120 {
                self.patience = Self::PATIENCE;
            }
        }
        self.step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_micros(33_333);

    /// `seconds` of frames of `ms`, with `spare` ms of each left.
    fn run(h: &mut Hold, seconds: u32, ms: f64, spare: f64) -> u32 {
        let took = Duration::from_secs_f64(ms / 1e3);
        let mut t = Duration::ZERO;
        while t < Duration::from_secs(seconds.into()) {
            h.frame(took, Duration::from_secs_f64(spare / 1e3), CAP);
            t += took;
        }
        h.step
    }

    #[test]
    fn a_heavy_place_gives_up_detail_step_by_step_and_no_further_than_the_last() {
        let mut h = Hold::new();
        assert_eq!(run(&mut h, 1, 42.0, 0.0), 0, "one second is not enough");
        assert_eq!(run(&mut h, 2, 42.0, 0.0), 1);
        assert_eq!(run(&mut h, 60, 42.0, 0.0), 4);
        assert_eq!(scale(h.step), 0.6);
        assert_eq!(scale(99), 0.6);
    }

    #[test]
    fn single_long_frames_and_loads_change_nothing() {
        let mut h = Hold::new();
        for _ in 0..60 {
            run(&mut h, 1, 33.3, 4.0);
            h.frame(Duration::from_millis(70), Duration::ZERO, CAP);
        }
        assert_eq!(h.step, 0);
        for _ in 0..50 {
            h.frame(Duration::from_millis(400), Duration::ZERO, CAP);
        }
        assert_eq!(h.step, 0);
    }

    #[test]
    fn detail_comes_back_only_with_room_to_spare() {
        let mut h = Hold::new();
        run(&mut h, 5, 42.0, 0.0);
        let down = h.step;
        assert!(down >= 2);
        assert_eq!(run(&mut h, 60, 33.3, 1.0), down, "on time, but with no room");
        assert_eq!(run(&mut h, 12, 33.3, 9.0), down - 1);
        assert_eq!(run(&mut h, 60, 33.3, 9.0), 0);
    }

    #[test]
    fn a_step_up_that_fails_is_tried_less_often() {
        let mut h = Hold::new();
        run(&mut h, 3, 42.0, 0.0);
        assert_eq!(h.step, 1);
        let mut waits = Vec::new();
        for _ in 0..4 {
            let mut seconds = 0;
            while h.step > 0 {
                run(&mut h, 1, 33.4, 9.0);
                seconds += 1;
                assert!(seconds < 300);
            }
            waits.push(seconds);
            while h.step == 0 {
                run(&mut h, 1, 42.0, 0.0);
            }
        }
        assert!(waits.windows(2).all(|w| w[1] > w[0] + 5), "{waits:?}");
    }
}
