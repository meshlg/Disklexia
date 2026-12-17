use crate::types::Totals;
use std::collections::VecDeque;

pub(crate) const MIN: u64 = 60_000;
pub(crate) const HOUR: u64 = 60 * MIN;
pub(crate) const DAY: u64 = 24 * HOUR;
pub(crate) use crate::types::MAX_SAMPLE_GAP_MS as MAX_GAP;

#[derive(Clone, Copy, Default)]
struct Sum {
    bytes: u64,
    ms: u64,
}

impl Sum {
    fn since(self, earlier: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_sub(earlier.bytes),
            ms: self.ms.saturating_sub(earlier.ms),
        }
    }
}

// Prefix sums let both short windows share one hour of measured intervals.
#[derive(Default)]
struct RecentIntervals {
    ends: VecDeque<IntervalEnd>,
    before: IntervalEnd,
}

#[derive(Default)]
struct IntervalEnd {
    at: u64,
    covered_ms: u64,
    bytes: u128,
}

impl RecentIntervals {
    fn add(&mut self, start: u64, end: u64, bytes: u64) {
        let cutoff = end.saturating_sub(HOUR);
        while self.ends.front().is_some_and(|sample| sample.at <= cutoff) {
            self.before = self.ends.pop_front().unwrap();
        }
        let previous = self.ends.back().unwrap_or(&self.before);
        self.ends.push_back(IntervalEnd {
            at: end,
            covered_ms: previous.covered_ms + (end - start),
            bytes: previous.bytes + u128::from(bytes),
        });
    }

    fn since(&self, cutoff: u64) -> Sum {
        let index = self.ends.partition_point(|sample| sample.at <= cutoff);
        let Some(first) = self.ends.get(index) else {
            return Sum::default();
        };
        let before = if index == 0 {
            &self.before
        } else {
            &self.ends[index - 1]
        };
        let last = self.ends.back().unwrap();
        // The coverage delta recovers the first interval's start even after a gap.
        let duration = first.covered_ms - before.covered_ms;
        let clipped = cutoff.saturating_sub(first.at - duration);
        let mut bytes = last.bytes - before.bytes;
        if clipped > 0 {
            let first_bytes = first.bytes - before.bytes;
            bytes = last.bytes - first.bytes
                + first_bytes * u128::from(duration - clipped) / u128::from(duration);
        }
        Sum {
            bytes: u64::try_from(bytes).unwrap_or(u64::MAX),
            ms: last.covered_ms - before.covered_ms - clipped,
        }
    }
}

// Cumulative minute buckets for the daily total and process anomaly detection.
struct Buckets {
    step: u64,
    limit: usize,
    first: u64,
    before: Sum,
    ends: VecDeque<Sum>,
    total: Sum,
}

impl Buckets {
    fn new(step: u64, span: u64) -> Self {
        Self {
            step,
            limit: (span / step) as usize + 1,
            first: 0,
            before: Sum::default(),
            ends: VecDeque::new(),
            total: Sum::default(),
        }
    }

    fn advance(&mut self, id: u64) {
        let next = self.first + self.ends.len() as u64;
        if self.ends.is_empty() || id.saturating_sub(next) >= self.limit as u64 {
            self.first = id;
            self.before = self.total;
            self.ends.clear();
        }
        while self.first + self.ends.len() as u64 <= id {
            if self.ends.len() == self.limit {
                self.before = self.ends.pop_front().unwrap();
                self.first += 1;
            }
            self.ends.push_back(self.total);
        }
    }

    fn add(&mut self, start: u64, end: u64, bytes: u64) {
        let mut at = start;
        let mut assigned = 0;
        while at < end {
            let id = at / self.step;
            let until = end.min((id + 1) * self.step);
            let cumulative = if until == end {
                bytes
            } else {
                ((bytes as u128 * (until - start) as u128) / (end - start) as u128) as u64
            };
            self.advance(id);
            self.total.bytes = self.total.bytes.saturating_add(cumulative - assigned);
            self.total.ms += until - at;
            *self.ends.back_mut().unwrap() = self.total;
            assigned = cumulative;
            at = until;
        }
    }

    fn limits(&self, id: u64) -> (Sum, Sum) {
        if id < self.first {
            return (self.before, self.before);
        }
        let index = (id - self.first) as usize;
        let Some(&end) = self.ends.get(index) else {
            return (self.total, self.total);
        };
        let start = if index == 0 {
            self.before
        } else {
            self.ends[index - 1]
        };
        (start, end)
    }

    fn since(&self, cutoff: u64) -> Sum {
        let id = cutoff / self.step;
        if cutoff.is_multiple_of(self.step) {
            return self.total.since(self.limits(id).0);
        }
        let (start, end) = self.limits(id);
        let part = end.since(start);
        let offset = cutoff % self.step;
        let prefix = Sum {
            bytes: start.bytes + ((part.bytes as u128 * offset as u128) / self.step as u128) as u64,
            ms: start.ms + part.ms * offset / self.step,
        };
        self.total.since(prefix)
    }

    fn closed_minute(&self, id: u64) -> Option<u64> {
        let (a, b) = self.limits(id);
        let delta = b.since(a);
        (delta.ms == MIN).then_some(delta.bytes)
    }
}

pub(crate) struct Series {
    prev: Option<(u64, u64)>,
    recent: RecentIntervals,
    coarse: Buckets,
    rate: Option<f64>,
    last_end: u64,
}

impl Default for Series {
    fn default() -> Self {
        Self {
            prev: None,
            recent: RecentIntervals::default(),
            coarse: Buckets::new(MIN, DAY),
            rate: None,
            last_end: 0,
        }
    }
}

impl Series {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn reset(&mut self) {
        self.prev = None;
        self.rate = None;
    }

    pub fn observe(&mut self, now: u64, value: Option<u64>) {
        let last = self.prev.take();
        self.rate = None;
        if let Some(value) = value {
            self.prev = Some((now, value));
            if let Some((then, previous)) = last {
                let elapsed = now.saturating_sub(then);
                if then >= self.last_end
                    && (1..=MAX_GAP).contains(&elapsed)
                    && let Some(bytes) = value.checked_sub(previous)
                {
                    self.recent.add(then, now, bytes);
                    self.coarse.add(then, now, bytes);
                    self.rate = Some(bytes as f64 * 1000.0 / elapsed as f64);
                    self.last_end = now;
                }
            }
        }
    }

    pub fn totals(&self, now: u64) -> Totals {
        let ten = self.recent.since(now.saturating_sub(10 * MIN));
        let hour = self.recent.since(now.saturating_sub(HOUR));
        let day_cutoff = now.saturating_sub(DAY);
        let day = if day_cutoff >= self.last_end {
            Sum::default()
        } else {
            self.coarse.since(day_cutoff)
        };
        Totals {
            rate: self.rate,
            ten: ten.bytes,
            hour: hour.bytes,
            day: day.bytes,
            ten_ms: ten.ms,
            hour_ms: hour.ms,
            covered_ms: day.ms,
        }
    }

    pub fn anomalous(&self, minute: u64) -> bool {
        if minute < 33 {
            return false;
        }
        let mut lowest = u64::MAX;
        for id in minute - 3..minute {
            match self.coarse.closed_minute(id) {
                Some(value) if value >= 10_000_000 => lowest = lowest.min(value),
                _ => return false,
            }
        }
        let history_end = minute - 3;
        let mut values: Vec<_> = (history_end.saturating_sub(360)..history_end)
            .filter_map(|id| self.coarse.closed_minute(id))
            .collect();
        if values.len() < 30 {
            return false;
        }
        values.sort_unstable();
        let middle = values.len() / 2;
        let median_twice = values[middle] as u128 + values[(values.len() - 1) / 2] as u128;
        median_twice != 0 && (lowest as u128) * 2 > median_twice * 10
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DiskWriteStatus;

    #[test]
    fn partial_oldest_bucket_expires_without_double_counting() {
        let mut s = Series::default();
        // One byte/ms across 25 hours, crossing both tiers' wrap points.
        for t in (0..=25 * HOUR + 5000).step_by(5000) {
            s.observe(t, Some(12345 + t));
        }
        let t = s.totals(25 * HOUR + 5000);
        assert_eq!(
            (t.ten, t.hour, t.day, t.covered_ms),
            (10 * MIN, HOUR, DAY, DAY)
        );
        assert_eq!(t.rate, Some(1000.0));
    }

    #[test]
    fn bursts_keep_their_full_volume_until_the_window_cuts_the_sample_interval() {
        for (span, bytes, warning) in [
            (10 * MIN, 200_000_000, DiskWriteStatus::OverTenMinutes),
            (HOUR, 2_000_000_000, DiskWriteStatus::OverHour),
        ] {
            let mut s = Series::default();
            s.observe(8000, Some(0));
            s.observe(10_000, Some(bytes));
            for now in (12_000..span + 6000).step_by(2000) {
                s.observe(now, Some(bytes));
            }

            for (cutoff, volume, coverage, expected_level) in [
                (6000, bytes, span - 2000, warning),
                (8000, bytes, span, warning),
                (9000, bytes / 2, span, DiskWriteStatus::WithinLimits),
                (10_000, 0, span, DiskWriteStatus::WithinLimits),
            ] {
                let now = span + cutoff;
                s.observe(now, Some(bytes));
                let t = s.totals(now);
                let actual = if span == HOUR {
                    (t.hour, t.hour_ms)
                } else {
                    (t.ten, t.ten_ms)
                };
                assert_eq!(actual, (volume, coverage), "window {span}, cutoff {cutoff}");
                assert!(
                    DiskWriteStatus::measured(&t, true, false) == expected_level,
                    "window {span}, cutoff {cutoff}"
                );
            }
        }
    }

    #[test]
    fn short_window_starting_in_a_gap_counts_only_observed_intervals() {
        let mut s = Series::default();
        for (t, value) in [
            (0, Some(0)),
            (2000, Some(200)),
            (4000, None),
            (6000, Some(1000)),
            (8000, Some(1400)),
        ] {
            s.observe(t, value);
        }
        let t = s.totals(10 * MIN + 4000);
        assert_eq!((t.ten, t.ten_ms), (400, 2000));
    }

    #[test]
    fn missing_reset_and_sleep_are_not_credited() {
        let mut s = Series::default();
        for (t, v) in [
            (0, Some(100)),
            (2000, Some(120)),
            (4000, None),
            (6000, Some(800)),
            (8000, Some(10)),
            (10000, Some(15)),
            (HOUR, Some(9000)),
        ] {
            s.observe(t, v);
        }
        let t = s.totals(HOUR);
        assert_eq!((t.ten, t.day, t.covered_ms, t.rate), (0, 25, 4000, None));
    }

    #[test]
    fn anomaly_needs_valid_baseline_and_three_complete_hot_minutes() {
        let mut s = Series::default();
        let mut count = 0;
        for tick in 0..=33 * 30 {
            if tick > 0 {
                count += if tick > 30 * 30 { 1_000_000 } else { 10_000 };
            }
            s.observe(tick * 2000, Some(count));
        }
        assert!(!s.anomalous(32));
        assert!(s.anomalous(33));
    }
}
