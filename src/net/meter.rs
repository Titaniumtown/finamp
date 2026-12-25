//! What the connection carries, measured from what arrives.
//!
//! Every transfer reports its bytes here, so the figure is for the link
//! and not for one request. Time counts only while something is being
//! received: a link that sits idle between tracks is not a slow one.
//! Two averages are kept, one that follows the last few seconds and one
//! that remembers longer, and the lower is what is believed: quick to
//! see a link get worse, slow to trust that it got better.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A sample is taken once this much receiving time has gone by.
const WINDOW: Duration = Duration::from_millis(200);
const FAST_HALF_LIFE: f64 = 2.0;
/// What the link does this moment is taken over this long: see
/// [`Speed::now_bits_per_second`].
const NOW: f64 = 1.0;
const SLOW_HALF_LIFE: f64 = 8.0;
const SPREAD_HALF_LIFE: f64 = 6.0;
/// However unsteady the link, this much of its average is believed.
const UNSTEADY_FLOOR: f64 = 0.75;

#[derive(Clone, Copy, Default)]
struct Average {
    value: f64,
    /// How much of the average is made of samples, 0 to 1: the rest is
    /// the nothing it started from, and is divided out.
    filled: f64,
}

impl Average {
    fn add(&mut self, sample: f64, weight: f64, half_life: f64) {
        let keep = 0.5f64.powf(weight / half_life);
        self.value = self.value * keep + sample * (1.0 - keep);
        self.filled = self.filled * keep + (1.0 - keep);
    }

    fn get(&self) -> Option<f64> {
        (self.filled > 0.0).then_some(self.value / self.filled)
    }
}

struct State {
    receiving: u32,
    /// When the time now being counted began.
    mark: Instant,
    window_time: Duration,
    window_bytes: u64,
    /// The last samples, newest last: bits a second, and for how long.
    lately: std::collections::VecDeque<(f64, f64)>,
    fast: Average,
    slow: Average,
    /// How far the samples fall short of the fast average, on average:
    /// what an unsteady link takes off the figure that is counted on.
    spread: Average,
    sampled: Option<Instant>,
    latency: Average,
    /// What the application says the link carried last time.
    told: Option<f64>,
}

/// The speed of the connection. One for all transfers.
pub struct Meter {
    state: Mutex<State>,
}

/// What the meter says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Speed {
    /// Bits a second: what to count on.
    pub bits_per_second: f64,
    /// What arrived in the last second or so, where that is less: for
    /// choosing what to fall back to when the link has just got worse,
    /// before the steadier figure has caught up.
    pub now_bits_per_second: f64,
    /// How long ago that was last measured; `None` if it never was, and
    /// the figure is what the application gave.
    pub age: Option<Duration>,
}

impl Meter {
    pub fn new(told_bits_per_second: Option<f64>) -> Self {
        Self {
            state: Mutex::new(State {
                receiving: 0,
                mark: Instant::now(),
                window_time: Duration::ZERO,
                window_bytes: 0,
                lately: std::collections::VecDeque::new(),
                fast: Average::default(),
                slow: Average::default(),
                spread: Average::default(),
                sampled: None,
                latency: Average::default(),
                told: told_bits_per_second,
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A transfer starts to receive: time counts until [`Meter::end`].
    pub fn begin(&self) {
        let mut state = self.state();
        if state.receiving == 0 {
            state.mark = Instant::now();
        }
        state.receiving += 1;
    }

    /// A transfer that began is over.
    pub fn end(&self) {
        let mut state = self.state();
        state.receiving = state.receiving.saturating_sub(1);
        if state.receiving == 0 {
            let now = Instant::now();
            let counted = now.saturating_duration_since(state.mark);
            state.window_time += counted;
            state.mark = now;
        }
    }

    /// Bytes arrived, on a transfer that is receiving.
    pub fn arrived(&self, bytes: usize) {
        self.arrived_at(bytes, Instant::now());
    }

    fn arrived_at(&self, bytes: usize, now: Instant) {
        let mut state = self.state();
        state.window_bytes += bytes as u64;
        let time = state.window_time + now.saturating_duration_since(state.mark);
        if time >= WINDOW {
            let secs = time.as_secs_f64();
            let rate = state.window_bytes as f64 * 8.0 / secs;
            state.lately.push_back((rate, secs));
            while state.lately.iter().map(|s| s.1).sum::<f64>() - state.lately.front().map_or(0.0, |s| s.1) >= NOW {
                state.lately.pop_front();
            }
            if let Some(fast) = state.fast.get() {
                // Only falling short counts: a link that has just got
                // better is not an unsteady one.
                // And only by more than a tenth: that much is how any
                // link looks, measured a quarter of a second at a time.
                state.spread.add((fast * 0.9 - rate).max(0.0), secs, SPREAD_HALF_LIFE);
            }
            state.fast.add(rate, secs, FAST_HALF_LIFE);
            state.slow.add(rate, secs, SLOW_HALF_LIFE);
            state.sampled = Some(now);
            state.window_bytes = 0;
            state.window_time = Duration::ZERO;
            state.mark = now;
        }
    }

    /// How long a request took to be answered.
    pub fn answered(&self, took: Duration) {
        self.state().latency.add(took.as_secs_f64(), 1.0, 3.0);
    }

    /// What a request costs before its first byte, as far as is known.
    pub fn latency(&self) -> Duration {
        Duration::from_secs_f64(self.state().latency.get().unwrap_or(0.15))
    }

    /// What the link carries, if anything is known of it.
    pub fn speed(&self) -> Option<Speed> {
        self.speed_at(Instant::now())
    }

    fn speed_at(&self, now: Instant) -> Option<Speed> {
        let state = self.state();
        match (state.fast.get(), state.slow.get(), state.sampled) {
            (Some(fast), Some(slow), Some(at)) => {
                // A link that comes and goes carries its average only on
                // average: what it varies by is not counted on, up to a
                // point.
                let believed = fast.min(slow);
                let bits_per_second = (believed - state.spread.get().unwrap_or(0.0)).max(believed * UNSTEADY_FLOOR);
                Some(Speed {
                    bits_per_second,
                    now_bits_per_second: {
                        let time: f64 = state.lately.iter().map(|s| s.1).sum();
                        let bits: f64 = state.lately.iter().map(|s| s.0 * s.1).sum();
                        if time > 0.0 {
                            (bits / time).min(bits_per_second)
                        } else {
                            bits_per_second
                        }
                    },
                    age: Some(now.saturating_duration_since(at)),
                })
            }
            _ => state.told.map(|told| Speed { bits_per_second: told, now_bits_per_second: told, age: None }),
        }
    }

    /// Forgets what was measured: the network changed. `told` is what
    /// the new one is expected to carry, if the application knows.
    pub fn reset(&self, told_bits_per_second: Option<f64>) {
        let mut state = self.state();
        state.lately.clear();
        state.fast = Average::default();
        state.slow = Average::default();
        state.spread = Average::default();
        state.sampled = None;
        state.window_bytes = 0;
        state.window_time = Duration::ZERO;
        state.mark = Instant::now();
        state.told = told_bits_per_second;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `rate` bits a second for `secs`, a piece every 50 ms.
    fn feed(meter: &Meter, from: Instant, secs: f64, rate: f64) -> Instant {
        let steps = (secs / 0.05).round() as u32;
        let mut now = from;
        for _ in 0..steps {
            now += Duration::from_millis(50);
            meter.arrived_at((rate / 8.0 * 0.05) as usize, now);
        }
        now
    }

    #[test]
    fn a_steady_link_is_measured_as_what_it_is() {
        let meter = Meter::new(None);
        assert_eq!(meter.speed(), None);
        meter.begin();
        let start = meter.state().mark;
        let now = feed(&meter, start, 3.0, 2_000_000.0);
        let speed = meter.speed_at(now).unwrap();
        assert!((speed.bits_per_second - 2_000_000.0).abs() < 20_000.0, "{speed:?}");
        assert_eq!(speed.age, Some(Duration::ZERO));
    }

    #[test]
    fn an_unsteady_link_is_counted_on_for_less_than_its_average() {
        let meter = Meter::new(None);
        let mut now = Instant::now();
        // Two megabits on average, as a second at three and a second at one.
        for _ in 0..12 {
            now = feed(&meter, now, 1.0, 3_000_000.0);
            now = feed(&meter, now, 1.0, 1_000_000.0);
        }
        let unsteady = meter.speed_at(now).unwrap().bits_per_second;
        assert!((900_000.0..1_700_000.0).contains(&unsteady), "{unsteady}");
        // The same link gone steady is believed again before long.
        now = feed(&meter, now, 30.0, 2_000_000.0);
        let steady = meter.speed_at(now).unwrap().bits_per_second;
        assert!(steady > 1_900_000.0, "{steady}");
    }

    #[test]
    fn a_drop_is_believed_sooner_than_a_rise() {
        let meter = Meter::new(None);
        meter.begin();
        let start = meter.state().mark;
        let now = feed(&meter, start, 20.0, 4_000_000.0);
        let now = feed(&meter, now, 3.0, 400_000.0);
        let fell = meter.speed_at(now).unwrap().bits_per_second;
        assert!(fell < 1_800_000.0, "three seconds after a tenfold drop it says {fell}");
        let fell_now = meter.speed_at(now).unwrap().now_bits_per_second;
        assert!(fell_now < 450_000.0, "and of this moment, {fell_now}");

        let meter = Meter::new(None);
        meter.begin();
        let start = meter.state().mark;
        let now = feed(&meter, start, 20.0, 400_000.0);
        let now = feed(&meter, now, 3.0, 4_000_000.0);
        let rose = meter.speed_at(now).unwrap().bits_per_second;
        assert!(rose < 1_400_000.0, "three seconds after a tenfold rise it says {rose}");
        let now = feed(&meter, now, 30.0, 4_000_000.0);
        assert!(meter.speed_at(now).unwrap().bits_per_second > 3_500_000.0);
    }

    #[test]
    fn idle_time_is_not_slowness_and_a_told_speed_serves_until_one_is_measured() {
        let meter = Meter::new(Some(900_000.0));
        assert_eq!(
            meter.speed().unwrap(),
            Speed { bits_per_second: 900_000.0, now_bits_per_second: 900_000.0, age: None }
        );
        meter.begin();
        let start = meter.state().mark;
        let now = feed(&meter, start, 2.0, 1_000_000.0);
        meter.end();
        // A minute of nothing, then the same speed again.
        std::thread::sleep(Duration::from_millis(30));
        meter.begin();
        let start = meter.state().mark.max(now);
        meter.state().mark = start;
        let now = feed(&meter, start, 2.0, 1_000_000.0);
        let speed = meter.speed_at(now).unwrap().bits_per_second;
        assert!((speed - 1_000_000.0).abs() < 30_000.0, "{speed}");
        meter.reset(None);
        assert_eq!(meter.speed(), None);
    }
}
