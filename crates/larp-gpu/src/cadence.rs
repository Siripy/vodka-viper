//! The title's frame clock and the screen's refreshes (VIper).
//!
//! The clock of `crate::frame` ticks every 33.333 ms for a cap of 30. A
//! "60 Hz" screen often shows 59.94 pictures a second, two of which take
//! 33.367 ms. With VSync the two slide past each other: for a while a frame
//! lands just before a refresh or just behind it, and is shown for one
//! refresh or three instead of two, at an even 30 frames a second on the
//! counter. Here the screen's refresh is measured from what DXGI tells after
//! a present, the clock takes that many refreshes as its interval, and each
//! present asks to stay for them.

use std::time::Duration;

/// Most refreshes a present can ask to stay for (DXGI's limit).
const MOST: u32 = 4;

/// The refreshes of `period` a frame of `asked` takes, and their time, if
/// the two agree to 1%. A 144 Hz screen has no such number for 30.
pub(crate) fn lock(asked: Duration, period: Duration) -> Option<(u32, Duration)> {
    if period.is_zero() || asked.is_zero() {
        return None;
    }
    let n = (asked.as_secs_f64() / period.as_secs_f64()).round() as u32;
    // A screen of variable refresh tells the pace of our own presents.
    // Following that would be following ourselves.
    if !(1..=MOST).contains(&n) || n == 1 && period > Duration::from_millis(25) {
        return None;
    }
    let time = period * n;
    (time.abs_diff(asked) * 100 <= asked).then_some((n, time))
}

/// The screen's refresh time, from the count of its refreshes and the time
/// of the newest.
pub(crate) struct Refresh {
    /// Where the measure began: (refresh, time in ns).
    from: Option<(u32, u64)>,
    newest: Option<(u32, u64)>,
    period: Option<Duration>,
}

impl Refresh {
    /// Refreshes a measure takes at least, and at most before the next one
    /// begins.
    const LEAST: u32 = 120;
    const WHOLE: u32 = 1200;

    pub(crate) const fn new() -> Self {
        Refresh { from: None, newest: None, period: None }
    }

    /// Takes refresh number `count` at `at` ns. A new refresh time, if one
    /// came of it.
    pub(crate) fn take(&mut self, count: u32, at: u64) -> Option<Duration> {
        let step = self.newest.replace((count, at)).map(|(c, t)| (count.wrapping_sub(c), at.saturating_sub(t)));
        let Some((from, began)) = self.from else {
            self.from = Some((count, at));
            return None;
        };
        // Counted back, or a long gap (the window was away): begin again.
        if step.is_none_or(|(n, t)| n > 1000 || n != 0 && t == 0 || t > 1_000_000_000) {
            self.from = Some((count, at));
            return None;
        }
        let n = count.wrapping_sub(from);
        if n < Self::LEAST {
            return None;
        }
        let period = Duration::from_nanos((at - began) / u64::from(n));
        if !(Duration::from_micros(2_000)..=Duration::from_millis(50)).contains(&period) {
            self.from = Some((count, at));
            return None;
        }
        // The longer the measure, the finer: told at its least length, then
        // at each whole one.
        let whole = n >= Self::WHOLE;
        if whole {
            self.from = Some((count, at));
        }
        if self.period.is_some() && !whole {
            // Another screen mode shows at once.
            let moved = self.period.is_some_and(|p| p.abs_diff(period) * 200 > p);
            if !moved {
                return None;
            }
            self.from = Some((count, at));
        }
        self.period = Some(period);
        Some(period)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hz(v: f64) -> Duration {
        Duration::from_secs_f64(1.0 / v)
    }

    #[test]
    fn a_cap_takes_the_screens_own_refreshes() {
        for (cap, screen, n) in [
            (30.0, 59.94, 2),
            (30.0, 60.0, 2),
            (30.0, 119.88, 4),
            (30.0, 89.9, 3),
            (40.0, 120.0, 3),
            (60.0, 59.94, 1),
            (60.0, 119.88, 2),
        ] {
            let (refreshes, time) = lock(hz(cap), hz(screen)).unwrap_or_else(|| panic!("{cap} on {screen}"));
            assert_eq!(refreshes, n);
            assert!(time.abs_diff(hz(screen) * n) < Duration::from_nanos(10));
        }
        for (cap, screen) in [(30.0, 144.0), (30.0, 165.0), (30.0, 240.0), (40.0, 60.0), (60.0, 75.0), (30.0, 30.0)] {
            assert_eq!(lock(hz(cap), hz(screen)), None, "{cap} on {screen}");
        }
        assert_eq!(lock(hz(30.0), Duration::ZERO), None);
    }

    #[test]
    fn the_refresh_is_measured_to_a_few_parts_in_a_million() {
        let period = 1e9 / 59.94;
        let mut screen = Refresh::new();
        let mut told = Vec::new();
        // a present every second refresh, each time read 20 us off
        for i in 0..3000u32 {
            let count = 5_000_000 + i * 2;
            let off = if i % 2 == 0 { 20_000.0 } else { 0.0 };
            if let Some(p) = screen.take(count, (1e12 + f64::from(i * 2) * period + off) as u64) {
                told.push(p.as_nanos() as f64);
            }
        }
        assert!((2..=6).contains(&told.len()), "{}", told.len());
        assert!((told[0] - period).abs() / period < 2e-4, "{}", told[0]);
        assert!((told.last().unwrap() - period).abs() / period < 2e-5, "{told:?}");
    }

    #[test]
    fn a_new_mode_is_found_and_a_gap_is_not_measured_across() {
        let mut screen = Refresh::new();
        let (mut count, mut at) = (10u32, 1_000_000_000u64);
        let mut run = |screen: &mut Refresh, n: u32, period: u64| {
            let mut last = None;
            for _ in 0..n {
                count += 2;
                at += 2 * period;
                last = screen.take(count, at).or(last);
            }
            last
        };
        assert_eq!(run(&mut screen, 100, 16_666_667), Some(Duration::from_nanos(16_666_667)));
        let found = run(&mut screen, 2000, 8_333_333).unwrap();
        assert!(found.abs_diff(Duration::from_nanos(8_333_333)) < Duration::from_nanos(50), "{found:?}");
        // away for five seconds without a count
        assert_eq!(screen.take(count + 1, at + 5_000_000_000), None);
        assert_eq!(screen.from, Some((count + 1, at + 5_000_000_000)));
        // the count begins anew
        assert_eq!(screen.take(3, at + 5_100_000_000), None);
        assert_eq!(screen.from, Some((3, at + 5_100_000_000)));
    }
}
