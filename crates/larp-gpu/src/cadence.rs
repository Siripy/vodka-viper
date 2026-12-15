//! The title's frame clock and the screen's refreshes (VIper).
//!
//! The clock of `crate::frame` ticks every 33.333 ms for a cap of 30. A
//! "60 Hz" screen often shows 59.94 pictures a second, two of which take
//! 33.367 ms. With VSync the two slide past each other: for a while a frame
//! lands just before a refresh or just behind it, and is shown for one
//! refresh or three instead of two, at an even 30 frames a second on the
//! counter. Here the screen's refresh is measured from what DXGI tells after
//! a present, and the clock takes that many refreshes as its interval.
//!
//! No frame is kept waiting for that: a queue would hide long frames, at 30
//! to 55 ms more between the hand and the screen. Instead both waits a frame
//! has anyway are taken out of it ([`Timing`]):
//!
//! - the finished picture's, for the next refresh. The clock's ticks are
//!   moved to stand just ahead of one, by as much as the card still needs
//!   after the present (Special K's Latent Sync and RTSS's scanline sync
//!   have the same aim).
//! - the input's, for the picture. The title reads the pads at the start of
//!   a tick and works on up to three frames at once, so a frame that is
//!   done early waits for the clock with old input in it. The readings get a
//!   schedule of their own, on the same clock, and slide towards the presents
//!   until just enough of that wait is left.

use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Most refreshes a frame stays for (a 240 Hz screen at 30).
const MOST: u32 = 8;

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

/// When a frame's input is read and its present stands, from how the last
/// ones went.
pub(crate) struct Timing {
    // of the frames being counted
    spare: [u32; Timing::FRAMES],
    past: [u32; Timing::FRAMES],
    n: usize,
    late: u32,
    /// How far ahead of a refresh the presents stand.
    lead: u32,
    /// How far the readings of the input have been moved later, in all.
    moved: i32,
    /// The least the card took after a present, when it had waited for it.
    least: u32,
    /// Counts until they may move later again, and how many that is.
    rest: u32,
    patience: u32,
}

impl Timing {
    const FRAMES: usize = 60;
    /// What a tick leaves of the title's wait for the clock, in us.
    const SPARE: u32 = 4_000;
    /// The most the readings move later at a time.
    const STEP: u32 = 1_500;
    /// Kept between the card's end and the refresh.
    const GUARD: u32 = 1_500;

    pub(crate) const fn new() -> Self {
        Timing {
            spare: [0; Self::FRAMES],
            past: [0; Self::FRAMES],
            n: 0,
            late: 0,
            lead: 4_000,
            moved: 0,
            least: u32::MAX,
            rest: 0,
            patience: 5,
        }
    }

    /// Takes one frame: how long its present waited for the clock, and how
    /// long after the present the card was done with it. Gives the lead and
    /// how far the readings are moved, in us.
    pub(crate) fn frame(&mut self, spare: Duration, past: Duration, refresh: Duration) -> (Duration, i32) {
        let us = |d: Duration| d.as_micros().min(1_000_000) as u32;
        (self.spare[self.n], self.past[self.n]) = (us(spare), us(past));
        self.late += u32::from(spare.is_zero());
        self.n += 1;
        if self.n == Self::FRAMES {
            self.n = 0;
            self.look(us(refresh));
        }
        (Duration::from_micros(self.lead.into()), self.moved)
    }

    fn look(&mut self, refresh: u32) {
        self.spare.sort_unstable();
        self.past.sort_unstable();
        let late = std::mem::take(&mut self.late);
        let (spare, end) = (self.spare[Self::FRAMES / 10], self.past[Self::FRAMES * 19 / 20]);
        let past = self.past[Self::FRAMES * 4 / 5];
        // The card's end, for all but the longest frames, and a little more. Moved
        // by a part at a time: the clock follows it smoothly.
        let lead = (end + Self::GUARD).clamp(1_500, (refresh * 9 / 10).max(1_500));
        self.lead = if lead > self.lead { lead } else { self.lead - (self.lead - lead) / 4 };
        // (let up slowly, so one lucky count does not set it for good)
        self.least = self.least.saturating_add(20).min(self.past[Self::FRAMES / 10]);
        // The card still busy at the present, or presents that came late,
        // in more than single long frames: the input was read too late.
        let over = past.saturating_sub(self.least + 700);
        if over > 0 || late >= 10 {
            self.moved -= (over + 2_000).min(4_000) as i32;
            self.rest = self.patience;
            self.patience = (self.patience * 2).min(60);
        } else if self.rest > 0 {
            self.rest -= 1;
        } else {
            self.moved += spare.saturating_sub(Self::SPARE).min(Self::STEP) as i32;
        }
    }
}

/// When the next tick reads its input.
struct Readings {
    due: Option<Instant>,
    /// Of [`Timing`]'s moves, how far `due` has been moved.
    moved: i32,
}

impl Readings {
    /// The wait before the reading of a tick that begins at `now`.
    fn next(&mut self, now: Instant, interval: Duration, moved: i32) -> Duration {
        let by = moved - std::mem::replace(&mut self.moved, moved);
        let step = (interval.as_micros() as i64 + i64::from(by)).max(0) as u64;
        // A reading behind its time leaves the schedule as it is, so the next
        // ones catch up. One further behind than a frame starts it anew.
        let due = match self.due.map(|due| due + Duration::from_micros(step)) {
            Some(due) if due + interval > now && due < now + interval * 2 => due,
            _ => now,
        };
        self.due = Some(due);
        due.saturating_duration_since(now)
    }
}

static MOVED: AtomicI32 = AtomicI32::new(0);
/// The last present's wait for the clock, in us.
static SPARE: AtomicU32 = AtomicU32::new(0);
/// The last tick's wait before its reading, in us.
static HELD: AtomicU32 = AtomicU32::new(0);

/// The title waited `spare` for the clock before a present.
pub(crate) fn waited(spare: Duration) {
    SPARE.store(spare.as_micros().min(1_000_000) as u32, Relaxed);
}

/// The card was done with a present `past` after it.
pub(crate) fn landed(past: Duration) {
    static TIMING: Mutex<Timing> = Mutex::new(Timing::new());
    let Some((refresh, _)) = crate::frame::on_screen() else { return };
    let spare = Duration::from_micros(SPARE.load(Relaxed).into());
    let (lead, moved) = TIMING.lock().unwrap_or_else(|e| e.into_inner()).frame(spare, past, refresh);
    crate::frame::lead(lead);
    MOVED.store(moved, Relaxed);
}

/// The title's update thread is about to read the input of a tick: waits for
/// its time while the clock follows the screen.
pub fn reading() {
    static READINGS: Mutex<Readings> = Mutex::new(Readings { due: None, moved: 0 });
    // (frame generation paces itself)
    let screen = if crate::dlssfg::generated_each() == 0 { crate::frame::on_screen() } else { None };
    let wait = match screen {
        Some((_, interval)) => {
            let mut readings = READINGS.lock().unwrap_or_else(|e| e.into_inner());
            readings.next(Instant::now(), interval, MOVED.load(Relaxed))
        }
        None => Duration::ZERO,
    };
    HELD.store(wait.as_micros() as u32, Relaxed);
    crate::frame::sleep_then_spin(wait);
}

/// How long the last tick waited so: room the frame had.
pub(crate) fn held() -> Duration {
    Duration::from_micros(HELD.load(Relaxed).into())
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
            (30.0, 240.0, 8),
            (40.0, 120.0, 3),
            (60.0, 59.94, 1),
            (60.0, 119.88, 2),
        ] {
            let (refreshes, time) = lock(hz(cap), hz(screen)).unwrap_or_else(|| panic!("{cap} on {screen}"));
            assert_eq!(refreshes, n);
            assert!(time.abs_diff(hz(screen) * n) < Duration::from_nanos(10));
        }
        for (cap, screen) in [(30.0, 144.0), (30.0, 165.0), (30.0, 360.0), (40.0, 60.0), (60.0, 75.0), (30.0, 30.0)] {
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

    /// A small generator, so every run is the same.
    struct Dice(u64);
    impl Dice {
        fn roll(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as f64 / (1u64 << 31) as f64
        }
        fn around(&mut self, mean: f64, spread: f64) -> f64 {
            mean + spread * ((0..12).map(|_| self.roll()).sum::<f64>() - 6.0)
        }
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Way {
        /// The clock on its own, presents shown at the next refresh.
        Free,
        /// Each present stays two refreshes, three pictures in the chain.
        Queue,
        /// [`Timing`].
        JustInTime,
    }

    #[derive(Debug)]
    struct Ran {
        /// From the reading of the input to the screen, ms.
        delay: f64,
        /// Frames shown for other than two refreshes, percent.
        uneven: f64,
        fps: f64,
    }

    /// The title's frame: its update thread reads the input, then waits for
    /// the render thread to end the frame before. The render thread records
    /// and waits for the card to end the frame before. The submit thread
    /// waits for the clock and presents.
    fn play(way: Way, update: f64, record: f64, card: (f64, f64), spikes: f64, seed: u64) -> Ran {
        const N: usize = 9000;
        let (v, mut dice) = (1000.0 / 59.94, Dice(seed));
        let step = if way == Way::Free { 1000.0 / 30.0 } else { 2.0 * v };
        let mut timing = Timing::new();
        let mut start = dice.roll() * v;
        let zero = Instant::now();
        let mut readings = Readings { due: None, moved: 0 };
        let mut moved = 0;
        let (mut built, mut recorded, mut gpu, mut presented, mut tick) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let mut flips: Vec<f64> = Vec::new();
        let (mut sum, mut uneven, mut counted, mut from) = (0.0, 0, 0, 0.0);
        for k in 0..N {
            let mut input = built;
            if way == Way::JustInTime {
                let now = zero + Duration::from_secs_f64(built / 1e3);
                input += readings.next(now, Duration::from_secs_f64(step / 1e3), moved).as_secs_f64() * 1e3;
            }
            built = (input + dice.around(update, update * 0.1)).max(recorded);
            let spike = if dice.roll() < spikes { 8.0 + dice.roll() * 10.0 } else { 0.0 };
            let begun = built;
            let before = gpu;
            gpu = (begun + record * 0.5).max(gpu) + dice.around(card.0, card.1) + spike;
            recorded = (begun + dice.around(record, record * 0.1)).max(before);
            // the next tick of the clock, or at once where it has passed
            let ready = recorded.max(presented);
            let next = start + ((ready - start) / step).floor() * step + step;
            let passed = next - step > tick + step * 0.5;
            tick = if passed { next - step } else { next.max(tick + step) };
            presented = tick.max(ready);
            let spare = presented - ready;
            if way == Way::Queue && k >= 2 {
                presented = presented.max(flips[k - 2]);
            }
            let mut done = gpu.max(presented) + 0.4;
            if way == Way::Queue && k >= 3 {
                done = done.max(flips[k - 2]);
            }
            gpu = done;
            let mut flip = (done / v).ceil() * v;
            if let Some(&last) = flips.last() {
                flip = flip.max(last + if way == Way::Queue { 2.0 * v } else { v });
                flip = (flip / v).round() * v;
                if k > N / 3 {
                    uneven += u32::from(((flip - last) / v).round() as u32 != 2);
                    sum += flip - input;
                    counted += 1;
                } else {
                    from = flip;
                }
            }
            flips.push(flip);
            if way == Way::JustInTime {
                let ms = |x: f64| Duration::from_secs_f64(x.max(0.0) / 1e3);
                let (lead, later) = timing.frame(ms(spare), ms(done - presented), ms(v));
                moved = later;
                let off = (-(lead.as_secs_f64() * 1e3) - start).rem_euclid(v);
                let off = if off > v / 2.0 { off - v } else { off };
                start += off.clamp(-0.25, 0.25);
            }
        }
        let n = f64::from(counted);
        Ran { delay: sum / n, uneven: f64::from(uneven) * 100.0 / n, fps: n * 1000.0 / (flips[N - 1] - from) }
    }

    #[test]
    fn input_is_read_late_and_frames_are_still_shown_evenly() {
        // (update ms, recording ms, card ms and its spread, long frames)
        for (name, update, record, card, spikes) in [
            ("a light place", 8.0, 10.0, (18.0, 1.0), 0.005),
            ("the city", 10.0, 14.0, (26.0, 1.5), 0.01),
            ("a heavy place", 12.0, 16.0, (30.0, 1.5), 0.01),
        ] {
            let run = |way| {
                let all: Vec<Ran> = (0..12).map(|s| play(way, update, record, card, spikes, 77 + s * 7919)).collect();
                let mean = |f: fn(&Ran) -> f64| all.iter().map(f).sum::<f64>() / all.len() as f64;
                Ran { delay: mean(|r| r.delay), uneven: mean(|r| r.uneven), fps: mean(|r| r.fps) }
            };
            let [free, queue, just] = [Way::Free, Way::Queue, Way::JustInTime].map(run);
            assert!(just.delay < free.delay * 0.75, "{name}: {just:.1?}, {free:.1?}");
            assert!(just.delay < queue.delay * 0.7, "{name}: {just:.1?}, {queue:.1?}");
            // A long frame is seen (one shown longer, the next shorter) with no
            // queue to hide it. Little comes on top.
            assert!(just.uneven < spikes * 200.0 + 1.0, "{name}: {just:.1?}");
            assert!(just.fps > 29.9, "{name}: {just:.1?}");
        }
    }
}
