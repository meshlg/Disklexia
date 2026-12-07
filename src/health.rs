use crate::history::{MAX_GAP, MIN};
use crate::types::{ObserverMetrics, ObserverRaw};
use std::collections::VecDeque;

#[derive(Default)]
pub(crate) struct Health {
    previous: Option<(u64, Option<u64>, Option<u64>)>,
    cpu_since: Option<u64>,
    ram_since: Option<u64>,
    io_until: Option<u64>,
    minutes: VecDeque<(u64, u64)>,
    growing: bool,
}

fn sustained(since: &mut Option<u64>, now: u64, high: bool) -> bool {
    if !high {
        *since = None;
        return false;
    }
    now.saturating_sub(*since.get_or_insert(now)) >= MIN
}

impl Health {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn observe(&mut self, now: u64, raw: ObserverRaw) -> ObserverMetrics {
        if self
            .previous
            .is_some_and(|(t, _, _)| now <= t || now - t > MAX_GAP)
        {
            self.reset();
        }
        let mut cpu = None;
        if let Some((t, old_cpu, old_writes)) = self.previous {
            if let (Some(current), Some(prev)) = (raw.cpu_time_100ns, old_cpu)
                && let Some(delta) = current.checked_sub(prev)
                && raw.cpu_count > 0
            {
                cpu = Some(delta as f64 / (100.0 * (now - t) as f64 * f64::from(raw.cpu_count)));
            }
            if let (Some(a), Some(b)) = (raw.write_bytes, old_writes)
                && a > b
            {
                self.io_until = Some(now + MIN);
            }
        }
        self.previous = Some((now, raw.cpu_time_100ns, raw.write_bytes));
        const MIB: u64 = 1 << 20;
        let cpu_high = sustained(&mut self.cpu_since, now, cpu.is_some_and(|v| v > 1.0));
        let ram_high = sustained(
            &mut self.ram_since,
            now,
            raw.private_bytes.is_some_and(|v| v > 100 * MIB),
        );
        let minute = now / MIN;
        if let Some(memory) = raw.private_bytes {
            if minute >= 10 && self.minutes.back().is_none_or(|&(m, _)| m != minute) {
                if self.minutes.len() == 6 {
                    self.minutes.pop_front();
                }
                self.minutes.push_back((minute, memory));
                self.growing = self.minutes.len() == 6
                    && self
                        .minutes
                        .iter()
                        .zip(self.minutes.iter().skip(1))
                        .all(|(a, b)| b.0 == a.0 + 1 && b.1 > a.1)
                    && memory.saturating_sub(self.minutes[0].1) >= 16 * MIB;
            }
        } else {
            self.minutes.clear();
            self.growing = false;
        }
        ObserverMetrics {
            cpu_percent: cpu,
            private_bytes: raw.private_bytes,
            write_bytes: raw.write_bytes,
            high_cpu: cpu_high,
            high_ram: ram_high,
            growing_ram: self.growing,
            recent_writes: self.io_until.is_some_and(|end| now < end),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sustained_growth_below_the_absolute_memory_budget_is_visible() {
        let mut health = Health::default();
        for now in (0..=15 * MIN).step_by(2000) {
            let mib = 40 + (now / MIN).saturating_sub(10) * 4;
            let metrics = health.observe(
                now,
                ObserverRaw {
                    private_bytes: Some(mib << 20),
                    ..Default::default()
                },
            );
            assert_eq!(metrics.alert(), now == 15 * MIN);
            assert_eq!(metrics.growing_ram, metrics.alert());
        }
    }

    #[test]
    fn sustained_cpu_and_write_episode_are_independent() {
        let mut health = Health::default();
        let input = |time, io| ObserverRaw {
            cpu_time_100ns: Some(time),
            cpu_count: 1,
            private_bytes: Some(1024),
            write_bytes: Some(io),
        };
        for n in 0..=31 {
            let metrics = health.observe(n * 2000, input(n * 400_000, 0));
            assert_eq!(metrics.alert(), n >= 31, "{metrics:?}");
        }
        let metrics = health.observe(64_000, input(31 * 400_000, 12));
        assert!(!metrics.alert() && metrics.recent_writes && !metrics.high_cpu);
        assert!(!health.observe(200_000, input(31 * 400_000, 12)).alert());
    }
}
