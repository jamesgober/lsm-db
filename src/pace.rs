//! Pacing of background compaction ([`LsmConfig::compaction_rate`]).
//!
//! The compactor counts the bytes it writes (merge output and wipes) and
//! sleeps whenever it is ahead of the rate. It checks at most every
//! [`CHECK_BYTES`] and sleeps at most [`SLICE`] at a time, so a reason to
//! stop pacing (too many runs, a caller waiting) takes effect within one
//! slice.
//!
//! [`LsmConfig::compaction_rate`]: crate::LsmConfig::compaction_rate

use std::{
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

/// The most bytes written between two checks of the rate.
const CHECK_BYTES: u64 = 64 * 1024;

/// The longest single sleep.
const SLICE: Duration = Duration::from_millis(20);

/// What a paced compaction reads to decide whether to sleep. One per
/// engine.
#[derive(Debug, Default)]
pub(crate) struct Gauge {
    /// Bytes per second; 0: unpaced.
    pub(crate) rate: AtomicU64,
    /// The live runs, as the last install left them.
    pub(crate) runs: AtomicUsize,
    /// Callers waiting on the compactor ([`Lsm::compact`], a close): while
    /// any is, nothing is paced.
    ///
    /// [`Lsm::compact`]: crate::Lsm::compact
    pub(crate) urgent: AtomicUsize,
}

impl Gauge {
    pub(crate) fn new(rate: u64, runs: usize) -> Self {
        Self {
            rate: AtomicU64::new(rate),
            runs: AtomicUsize::new(runs),
            urgent: AtomicUsize::new(0),
        }
    }

    /// The rate to pace at now, or `None` when pacing gives way: no rate
    /// set, a caller waiting, or `bound` runs or more.
    fn rate(&self, bound: usize) -> Option<u64> {
        let rate = self.rate.load(Ordering::Relaxed);
        let lifted = rate == 0
            || self.urgent.load(Ordering::Acquire) > 0
            || self.runs.load(Ordering::Relaxed) >= bound;
        (!lifted).then_some(rate)
    }
}

/// Holds `urgent` up while it lives.
pub(crate) struct Urgent<'a>(&'a Gauge);

impl<'a> Urgent<'a> {
    pub(crate) fn new(gauge: &'a Gauge) -> Self {
        let _ = gauge.urgent.fetch_add(1, Ordering::AcqRel);
        Self(gauge)
    }
}

impl Drop for Urgent<'_> {
    fn drop(&mut self) {
        let _ = self.0.urgent.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The bytes one compaction wrote, and when it started counting.
pub(crate) struct Pace<'a> {
    /// The gauge and the run count at which pacing gives way; `None`: never
    /// paced.
    gauge: Option<(&'a Gauge, usize)>,
    began: Instant,
    bytes: u64,
    unchecked: u64,
}

impl<'a> Pace<'a> {
    /// A compaction that is never paced.
    pub(crate) fn off() -> Self {
        Self {
            gauge: None,
            began: Instant::now(),
            bytes: 0,
            unchecked: 0,
        }
    }

    /// A compaction paced by `gauge`, unpaced while the store has `bound`
    /// runs or more.
    pub(crate) fn new(gauge: &'a Gauge, bound: usize) -> Self {
        Self {
            gauge: Some((gauge, bound)),
            ..Self::off()
        }
    }

    /// Count `n` bytes written, and sleep while they are ahead of the rate.
    pub(crate) fn wrote(&mut self, n: usize) {
        let Some((gauge, bound)) = self.gauge else {
            return;
        };
        let n = u64::try_from(n).unwrap_or(u64::MAX);
        self.bytes = self.bytes.saturating_add(n);
        self.unchecked = self.unchecked.saturating_add(n);
        // At a low rate the check comes sooner, so one sleep stays short.
        let check = gauge.rate.load(Ordering::Relaxed).div_ceil(64);
        if self.unchecked < CHECK_BYTES.min(check.max(1)) {
            return;
        }
        self.unchecked = 0;
        loop {
            let Some(rate) = gauge.rate(bound) else {
                // Counted afresh when pacing resumes, so it does not then
                // sleep off the bytes written meanwhile.
                self.began = Instant::now();
                self.bytes = 0;
                return;
            };
            let due = Duration::from_secs_f64(self.bytes as f64 / rate as f64);
            match due.checked_sub(self.began.elapsed()) {
                Some(ahead) if !ahead.is_zero() => std::thread::sleep(ahead.min(SLICE)),
                _ => return,
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_off_never_sleeps() {
        let began = Instant::now();
        let mut pace = Pace::off();
        for _ in 0..1024 {
            pace.wrote(1 << 20);
        }
        assert!(began.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn test_paced_bytes_take_their_time() {
        // 256 KiB at 1 MiB/s: about 250 ms.
        let gauge = Gauge::new(1 << 20, 0);
        let mut pace = Pace::new(&gauge, 8);
        let began = Instant::now();
        for _ in 0..64 {
            pace.wrote(4096);
        }
        let took = began.elapsed();
        assert!(took >= Duration::from_millis(200), "{took:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn test_pacing_gives_way_to_runs_and_callers() {
        for (runs, urgent) in [(8, false), (0, true)] {
            let gauge = Gauge::new(1024, runs);
            let _urgent = urgent.then(|| Urgent::new(&gauge));
            let mut pace = Pace::new(&gauge, 8);
            let began = Instant::now();
            for _ in 0..64 {
                pace.wrote(4096);
            }
            assert!(began.elapsed() < Duration::from_millis(100));
        }
    }

    #[test]
    fn test_pacing_resumes_without_catching_up() {
        let gauge = Gauge::new(1 << 20, 8);
        let mut pace = Pace::new(&gauge, 8);
        // Unpaced while the runs are at the bound.
        for _ in 0..256 {
            pace.wrote(4096);
        }
        gauge.runs.store(0, Ordering::Relaxed);
        let began = Instant::now();
        pace.wrote(64 * 1024);
        // Only the 64 KiB since are due: about 62 ms, not the whole MiB.
        assert!(began.elapsed() < Duration::from_millis(500));
    }
}
