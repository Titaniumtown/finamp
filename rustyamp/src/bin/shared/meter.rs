//! Measures what playback costs: processor time and wakeups per thread,
//! read from /proc. Linux only; elsewhere it reports nothing.

use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Clone, Copy, Default)]
struct Sample {
    cpu_ns: u64,
    wakeups: u64,
}

/// Running totals per thread name, which survive threads ending.
pub struct Meter {
    started: Instant,
    /// The latest reading of every thread seen, by thread id.
    seen: BTreeMap<u64, (String, Sample)>,
    base: BTreeMap<String, Sample>,
}

#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub seconds: f64,
    /// Per thread name: processor seconds per hour and wakeups per second.
    pub threads: BTreeMap<String, (f64, f64)>,
}

impl Usage {
    /// The sum over threads whose name passes `keep`.
    pub fn total(&self, keep: impl Fn(&str) -> bool) -> (f64, f64) {
        self.threads.iter().filter(|(name, _)| keep(name)).fold((0.0, 0.0), |a, (_, v)| (a.0 + v.0, a.1 + v.1))
    }
}

fn read_threads() -> Vec<(u64, String, Sample)> {
    let mut found = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return found };
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(tid) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse().ok()) else { continue };
        let Ok(name) = std::fs::read_to_string(path.join("comm")) else { continue };
        // Time on a processor in nanoseconds is the first field.
        let cpu_ns = std::fs::read_to_string(path.join("schedstat"))
            .ok()
            .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
            .unwrap_or(0);
        // A voluntary switch is the thread going to sleep, so each one is
        // followed by a wakeup.
        let wakeups = std::fs::read_to_string(path.join("status"))
            .ok()
            .and_then(|s| {
                s.lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:").and_then(|v| v.trim().parse().ok()))
            })
            .unwrap_or(0);
        found.push((tid, name.trim().to_string(), Sample { cpu_ns, wakeups }));
    }
    found
}

impl Meter {
    pub fn start() -> Self {
        let mut meter = Self { started: Instant::now(), seen: BTreeMap::new(), base: BTreeMap::new() };
        meter.sample();
        meter.base = meter.totals();
        meter
    }

    /// Takes a reading. Call at least every second or so, so little is
    /// lost of threads that end in between.
    pub fn sample(&mut self) {
        for (tid, name, sample) in read_threads() {
            self.seen.insert(tid, (name, sample));
        }
    }

    fn totals(&self) -> BTreeMap<String, Sample> {
        let mut totals: BTreeMap<String, Sample> = BTreeMap::new();
        for (name, sample) in self.seen.values() {
            let t = totals.entry(name.clone()).or_default();
            t.cpu_ns += sample.cpu_ns;
            t.wakeups += sample.wakeups;
        }
        totals
    }

    /// Usage since the meter was started or last reset.
    pub fn usage(&mut self) -> Usage {
        self.sample();
        let seconds = self.started.elapsed().as_secs_f64().max(1e-9);
        let mut threads = BTreeMap::new();
        for (name, now) in self.totals() {
            let base = self.base.get(&name).copied().unwrap_or_default();
            let cpu = now.cpu_ns.saturating_sub(base.cpu_ns) as f64 / 1e9;
            let wakeups = now.wakeups.saturating_sub(base.wakeups) as f64;
            threads.insert(name, (cpu / seconds * 3600.0, wakeups / seconds));
        }
        Usage { seconds, threads }
    }

    pub fn reset(&mut self) {
        self.sample();
        self.base = self.totals();
        self.started = Instant::now();
    }
}
