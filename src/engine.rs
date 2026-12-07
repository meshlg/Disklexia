use crate::health::Health;
use crate::history::{DAY, MIN, Series};
use crate::types::{DiskWriteStatus, ProcessKey, RawSample, Row, Snapshot, disk_number};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Instant,
};

const MAX_FINISHED: usize = 128;

struct Process {
    name: Arc<str>,
    services: Option<Arc<str>>,
    io: Series,
    last_seen: u64,
    generation: u64,
    ended: bool,
    anomaly: bool,
    anomaly_minute: Option<u64>,
}

struct DiskSelection {
    number: u32,
    label: String,
}

#[derive(Default)]
pub struct Engine {
    selected: Option<DiskSelection>,
    hourly_disk_alerts_only: bool,
    disk_absence_confirmed: bool,
    reads: Series,
    writes: Series,
    network_sent: Series,
    last_adapters: BTreeMap<u64, u64>,
    last_disk_values: (Option<u64>, Option<u64>),
    processes: HashMap<ProcessKey, Process>,
    generation: u64,
    trimmed_until: u64,
    health: Health,
}

impl Engine {
    pub fn set_hourly_disk_alerts_only(&mut self, enabled: bool) {
        self.hourly_disk_alerts_only = enabled;
    }

    pub fn select_disk(&mut self, label: String) {
        let Some(number) = disk_number(&label) else {
            return;
        };
        if self.selected.as_ref().map(|disk| disk.number) != Some(number) {
            self.selected = Some(DiskSelection { number, label });
            self.clear_disk();
        }
    }

    fn clear_disk(&mut self) {
        self.reads = Series::default();
        self.writes = Series::default();
        self.last_disk_values = (None, None);
        self.disk_absence_confirmed = false;
    }

    pub fn reset_baseline(&mut self) {
        self.reads.reset();
        self.writes.reset();
        self.network_sent.reset();
        self.health.reset();
        for process in self.processes.values_mut() {
            process.io.reset();
        }
    }

    fn observe_network(&mut self, now: u64, adapters: BTreeMap<u64, u64>, notes: &mut Vec<String>) {
        let previous = std::mem::replace(&mut self.last_adapters, adapters);
        if self.last_adapters.is_empty() {
            self.network_sent.reset();
            return;
        }
        // A new adapter or one resetting can be masked by traffic on another.
        if previous.len() != self.last_adapters.len()
            || !self
                .last_adapters
                .iter()
                .all(|(id, n)| previous.get(id).is_some_and(|old| n >= old))
        {
            self.network_sent.reset();
        }
        let total = self
            .last_adapters
            .values()
            .copied()
            .try_fold(0u64, u64::checked_add);
        if total.is_none() {
            notes.push("Сеть: переполнение суммы счётчиков; отсчёт пропущен.".into());
        }
        self.network_sent.observe(now, total);
    }

    pub fn sample(&mut self, now: u64, raw: RawSample) -> Snapshot {
        let mut notes = Vec::new();
        if let Some(error) = raw.network_error {
            notes.push(error);
            self.network_sent.reset();
        } else {
            self.observe_network(now, raw.network_sent, &mut notes);
        }
        let mut inventory = BTreeMap::new();
        let mut missing_number = false;
        for disk in &raw.disks {
            let Some(number) = disk_number(&disk.name) else {
                missing_number = true;
                continue;
            };
            inventory
                .entry(number)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(disk));
        }
        if missing_number {
            notes.push("PDH: экземпляры без номера физического диска пропущены.".to_owned());
        }
        let duplicate_number = inventory.values().any(Option::is_none);
        if duplicate_number {
            notes.push(
                "PDH: несколько экземпляров с одним номером диска; их отсчёты пропущены."
                    .to_owned(),
            );
        }
        let disks: Vec<_> = inventory
            .values()
            .flatten()
            .map(|d| d.name.clone())
            .collect();
        if self.selected.is_none() {
            self.selected = inventory
                .iter()
                .filter_map(|(&number, disk)| disk.map(|disk| (number, disk)))
                .min_by_key(|&(number, disk)| {
                    let has_c = disk
                        .name
                        .split_whitespace()
                        .skip(1)
                        .any(|volume| volume.eq_ignore_ascii_case("C:"));
                    (!has_c, number)
                })
                .map(|(number, disk)| DiskSelection {
                    number,
                    label: disk.name.clone(),
                });
        }
        let selected = self.selected.as_mut().and_then(|selected| {
            let disk = inventory.get(&selected.number).copied().flatten()?;
            selected.label.clone_from(&disk.name);
            Some(disk)
        });
        let mut have_write_counter = false;
        if let Some(disk) = selected {
            let decreased = |now, old| matches!((now, old), (Some(n), Some(o)) if n < o);
            if (self.disk_absence_confirmed && self.last_disk_values != (None, None))
                || decreased(disk.read, self.last_disk_values.0)
                || decreased(disk.write, self.last_disk_values.1)
            {
                self.clear_disk();
                notes.push(
                    "Диск появился заново или счётчик сброшен; начата новая история.".to_owned(),
                );
            }
            self.disk_absence_confirmed = false;
            self.last_disk_values = (
                disk.read.or(self.last_disk_values.0),
                disk.write.or(self.last_disk_values.1),
            );
            self.reads.observe(now, disk.read);
            self.writes.observe(now, disk.write);
            have_write_counter = disk.write.is_some();
        } else {
            // An empty or incomplete PDH list does not prove the selected disk disappeared.
            self.disk_absence_confirmed |= raw.disk_error.is_none()
                && !inventory.is_empty()
                && !missing_number
                && !duplicate_number;
            self.reads.reset();
            self.writes.reset();
        }
        if let Some(e) = raw.disk_error {
            notes.push(e);
        }
        let disk_read = self.reads.totals(now);
        let disk_write = self.writes.totals(now);
        let disk_status = DiskWriteStatus::measured(
            &disk_write,
            have_write_counter,
            self.hourly_disk_alerts_only,
        );
        let proc_unavailable = raw.process_error.is_some();
        if let Some(e) = raw.process_error {
            notes.push(e);
        }
        if let Some(note) = raw.service_note {
            notes.push(note);
        }
        self.generation += 1;
        for p in raw.processes {
            let proc = self
                .processes
                .entry((p.pid, p.started))
                .or_insert_with(|| Process {
                    name: p.name.clone(),
                    services: None,
                    io: Series::default(),
                    last_seen: now,
                    generation: 0,
                    ended: false,
                    anomaly: false,
                    anomaly_minute: None,
                });
            proc.generation = self.generation;
            proc.ended = false;
            proc.last_seen = now;
            proc.services = p.services;
            proc.io.observe(now, Some(p.writes));
            if proc.anomaly_minute != Some(now / MIN) {
                proc.anomaly = proc.io.anomalous(now / MIN);
                proc.anomaly_minute = Some(now / MIN);
            }
        }
        let mut inactive = Vec::new();
        self.processes.retain(|&key, p| {
            if p.generation == self.generation {
                return true;
            }
            p.io.reset();
            p.ended |= !proc_unavailable;
            if now.saturating_sub(p.last_seen) >= DAY || p.io.totals(now).day == 0 {
                return false;
            }
            inactive.push((p.last_seen, key));
            true
        });
        if inactive.len() > MAX_FINISHED {
            inactive.sort_unstable();
            for &(_, key) in &inactive[..inactive.len() - MAX_FINISHED] {
                self.processes.remove(&key);
            }
            self.trimmed_until = now + DAY;
        }
        if now < self.trimmed_until {
            notes.push("История завершившихся процессов неполна (лимит RAM).".into());
        }
        let processes = self
            .processes
            .iter()
            .map(|(&(pid, started), p)| {
                let io = p.io.totals(now);
                let live = p.generation == self.generation;
                let status = if p.ended {
                    "Завершён"
                } else if !live || io.rate.is_none() {
                    "Нет отсчёта"
                } else if pid == 4 {
                    "Системный процесс"
                } else {
                    "Наблюдается"
                };
                Row {
                    pid,
                    started,
                    name: p.name.clone(),
                    services: p.services.clone(),
                    io_above_baseline: live && io.rate.is_some() && p.anomaly,
                    io,
                    status,
                    live,
                }
            })
            .collect();
        let (observer, observer_alert) = self.health.observe(now, raw.observer);
        Snapshot {
            sampled_at: Some(Instant::now()),
            selected: self.selected.as_ref().map(|disk| disk.label.clone()),
            disks,
            disk_read,
            disk_write,
            network_sent: self.network_sent.totals(now),
            disk_status,
            hourly_disk_alerts_only: self.hourly_disk_alerts_only,
            observer,
            observer_alert,
            notes: notes.join("  "),
            processes,
            details: raw.details,
            cycle_snapshot: raw.cycle_snapshot,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DiskRaw, ProcRaw};
    fn disks(read: u64, write: u64, other: u64) -> Vec<DiskRaw> {
        [("0 C:", read, write), ("1 D:", 0, other)]
            .into_iter()
            .map(|(n, r, w)| DiskRaw {
                name: n.into(),
                read: Some(r),
                write: Some(w),
            })
            .collect()
    }
    fn process(started: u64, writes: u64) -> ProcRaw {
        ProcRaw {
            pid: 123,
            started,
            name: "writer".into(),
            services: None,
            writes,
            creator_pid: None,
        }
    }

    #[test]
    fn network_counts_only_comparable_intervals_and_never_raises_disk_alarms() {
        let mut e = Engine::default();
        let mut tick = |now, adapters: &[(u64, u64)], failed: bool| {
            e.sample(
                now,
                RawSample {
                    disks: disks(0, 10, 0),
                    network_sent: adapters.iter().copied().collect(),
                    network_error: failed.then(|| "Сеть недоступна".into()),
                    ..Default::default()
                },
            )
        };
        let first = tick(0, &[(1, 90), (2, 100)], false);
        assert_eq!(
            (first.network_sent.rate, first.network_sent.hour_ms),
            (None, 0)
        );
        let busy = tick(2000, &[(2, 1_200_000_100), (1, 90)], false);
        assert_eq!(
            (busy.network_sent.rate, busy.network_sent.hour),
            (Some(600_000_000.0), 1_200_000_000)
        );
        assert_eq!(busy.disk_status, DiskWriteStatus::WithinLimits);

        // The aggregate still grows, despite a reset and then a replacement at equal count.
        let reset = tick(4000, &[(2, 1_400_000_100), (1, 5)], false);
        let swapped = tick(6000, &[(2, 1_400_000_100), (3, 900)], false);
        let failed = tick(8000, &[], true);
        assert!(failed.notes.contains("Сеть недоступна"));
        let recovered = tick(10000, &[(2, 1_500_000_100), (3, 1300)], false);
        for s in [reset, swapped, failed, recovered] {
            assert_eq!(
                (
                    s.network_sent.rate,
                    s.network_sent.hour_ms,
                    s.network_sent.hour
                ),
                (None, 2000, 1_200_000_000)
            );
            assert_eq!(s.disk_write.rate, Some(0.0));
        }
        let fresh = tick(12000, &[(2, 1_500_000_130), (3, 1370)], false);
        assert_eq!(
            (fresh.network_sent.rate, fresh.network_sent.hour),
            (Some(50.0), 1_200_000_100)
        );
    }

    #[test]
    fn alarming_disk_does_not_require_or_infer_a_process() {
        let mut e = Engine::default();
        e.sample(
            0,
            RawSample {
                disks: disks(0, 30, 0),
                processes: vec![process(1, 0)],
                ..Default::default()
            },
        );
        let unattributed_io = e.sample(
            2000,
            RawSample {
                disks: disks(2_000_000_000, 30, 2_000_000_000),
                processes: vec![process(1, 16_000_000_000)],
                ..Default::default()
            },
        );
        assert_eq!(unattributed_io.disk_status, DiskWriteStatus::WithinLimits);
        assert_eq!(unattributed_io.processes[0].io.hour, 16_000_000_000);
        assert_eq!(unattributed_io.processes[0].status, "Наблюдается");
        assert_eq!(unattributed_io.disk_write.hour, 0);
        let burst = e.sample(
            4000,
            RawSample {
                disks: disks(2_000_000_000, 1_010_000_030, 2_000_000_000),
                process_error: Some("Недоступно".into()),
                ..Default::default()
            },
        );
        assert_eq!(burst.disk_status, DiskWriteStatus::OverHour);
        assert_eq!(burst.disk_write.rate, Some(505_000_000.0));
        assert!(!burst.processes[0].live);
    }

    #[test]
    fn hourly_only_mutes_short_warnings_without_resetting_measurements() {
        use DiskWriteStatus::{OverHour, OverTenMinutes, Waiting, WithinLimits};
        let mut e = Engine::default();
        let sample = |n| RawSample {
            disks: disks(0, n, 0),
            ..Default::default()
        };
        assert_eq!(e.sample(0, sample(0)).disk_status, Waiting);
        assert_eq!(
            e.sample(2000, sample(100_000_000)).disk_status,
            WithinLimits
        );
        assert_eq!(
            e.sample(4000, sample(133_400_000)).disk_status,
            OverTenMinutes
        );
        e.set_hourly_disk_alerts_only(true);
        let quiet = e.sample(6000, sample(133_400_000));
        assert_eq!(quiet.disk_status, WithinLimits);
        assert_eq!(
            (quiet.disk_write.ten, quiet.disk_write.ten_ms),
            (133_400_000, 6000)
        );
        e.set_hourly_disk_alerts_only(false);
        assert_eq!(
            e.sample(8000, sample(133_400_000)).disk_status,
            OverTenMinutes
        );
        e.set_hourly_disk_alerts_only(true);
        assert_eq!(
            e.sample(10000, sample(1_000_000_000)).disk_status,
            WithinLimits
        );
        assert_eq!(e.sample(12000, sample(1_000_000_001)).disk_status, OverHour);
    }

    #[test]
    fn resume_ignores_unobserved_bytes_without_discarding_recent_history() {
        let mut e = Engine::default();
        let sample = |n| RawSample {
            disks: disks(0, n, 0),
            processes: vec![process(1, n)],
            ..Default::default()
        };
        e.sample(0, sample(40));
        e.sample(2000, sample(50));
        e.reset_baseline();
        let resumed = e.sample(4000, sample(2_000_000_000));
        assert_eq!(resumed.disk_status, DiskWriteStatus::Waiting);
        assert_eq!(
            (resumed.disk_write.day, resumed.processes[0].io.rate),
            (10, None)
        );
        let fresh = e.sample(6000, sample(2_000_000_020));
        assert_eq!((fresh.disk_write.day, fresh.processes[0].io.day), (30, 30));
    }

    #[test]
    fn disk_history_survives_an_unavailable_or_ambiguous_pdh_inventory() {
        let sample = |read, write| RawSample {
            disks: disks(read, write, 0),
            ..Default::default()
        };
        let mut ambiguous = disks(5000, 500_000_000, 0);
        ambiguous.push(DiskRaw {
            name: "0 E:".into(),
            read: Some(6000),
            write: Some(600_000_000),
        });
        for (visible_disks, error) in [
            (ambiguous, None),
            (Vec::new(), Some("PDH: нет отсчётов")),
            (Vec::new(), None),
            (
                vec![DiskRaw {
                    name: "1 D:".into(),
                    read: None,
                    write: Some(0),
                }],
                Some("PDH: неполные данные"),
            ),
        ] {
            let mut e = Engine::default();
            e.sample(0, sample(10, 0));
            e.sample(2000, sample(110, 200_000_000));
            let missed = e.sample(
                4000,
                RawSample {
                    disks: visible_disks,
                    disk_error: error.map(str::to_owned),
                    ..Default::default()
                },
            );
            assert_eq!(
                (missed.disk_write.ten, missed.disk_write.rate),
                (200_000_000, None)
            );
            assert_eq!(missed.disk_status, DiskWriteStatus::Unavailable);

            let recovered = e.sample(6000, sample(1010, 300_000_000));
            assert_eq!(
                (recovered.disk_read.rate, recovered.disk_write.rate),
                (None, None)
            );
            assert_eq!(recovered.disk_read.day, 100);
            assert_eq!(recovered.disk_write.ten, 200_000_000);
            assert_eq!(recovered.disk_status, DiskWriteStatus::OverTenMinutes);

            let fresh = e.sample(8000, sample(1050, 302_000_000));
            assert_eq!(fresh.disk_read.day, 140);
            assert_eq!(fresh.disk_write.ten, 202_000_000);
            assert_eq!(fresh.disk_write.ten_ms, 4000);
            assert_eq!(fresh.disk_write.rate, Some(1_000_000.0));
        }
    }

    #[test]
    fn disk_history_restarts_after_confirmed_absence_or_counter_rollback() {
        let sample = |write| RawSample {
            disks: disks(0, write, 0),
            ..Default::default()
        };
        for (confirmed_absence, returned_counter) in [(true, 300_000_000), (false, 100_000_000)] {
            let mut e = Engine::default();
            e.sample(0, sample(0));
            e.sample(2000, sample(200_000_000));
            if confirmed_absence {
                let mut missing = sample(0);
                missing.disks.retain(|d| d.name == "1 D:");
                e.sample(4000, missing);
            }
            e.sample(
                6000,
                RawSample {
                    disk_error: Some("PDH: нет отсчётов".into()),
                    ..Default::default()
                },
            );

            let returned = e.sample(8000, sample(returned_counter));
            assert_eq!(
                (returned.disk_write.ten, returned.disk_write.rate),
                (0, None)
            );
        }
    }

    #[test]
    fn churn_does_not_keep_finished_histories_indefinitely() {
        let mut e = Engine::default();
        for (t, count) in [(0, 0), (2000, 50)] {
            let processes = (1..=200)
                .map(|i| ProcRaw {
                    pid: i,
                    ..process(1, count)
                })
                .collect();
            e.sample(
                t,
                RawSample {
                    processes,
                    ..Default::default()
                },
            );
        }
        let s = e.sample(4000, RawSample::default());
        assert_eq!(s.processes.len(), MAX_FINISHED);
        assert!(s.notes.contains("неполна"));
        assert!(
            e.sample(4000 + DAY, RawSample::default())
                .processes
                .is_empty()
        );
    }

    #[test]
    fn defaults_to_the_physical_disk_with_c_and_does_not_follow_the_letter() {
        let mut e = Engine::default();
        let sample = |zero_label: &str, twelve_label: &str, writes| RawSample {
            disks: vec![
                DiskRaw {
                    name: twelve_label.into(),
                    read: Some(0),
                    write: Some(writes),
                },
                DiskRaw {
                    name: zero_label.into(),
                    read: Some(0),
                    write: Some(9_000_000_000),
                },
            ],
            ..Default::default()
        };
        let first = e.sample(0, sample("0 D:", "12 E: c:", 0));
        assert_eq!(first.selected.as_deref(), Some("12 E: c:"));
        assert_eq!(first.disks, ["0 D:", "12 E: c:"]);

        let next = e.sample(2000, sample("0 C: D:", "12 E:", 200_000_000));
        assert_eq!(next.selected.as_deref(), Some("12 E:"));
        assert_eq!(next.disk_write.ten, 200_000_000);
    }

    #[test]
    fn defaults_to_the_lowest_available_disk_number_without_c() {
        let mut e = Engine::default();
        let mut disks = disks(0, 0, 0);
        disks[0].name = "12 D:".into();
        disks[1].name = "2".into();
        let s = e.sample(
            0,
            RawSample {
                disks,
                ..Default::default()
            },
        );
        assert_eq!(s.selected.as_deref(), Some("2"));
    }

    #[test]
    fn selected_disk_keeps_history_when_its_volume_letters_change() {
        let mut e = Engine::default();
        e.select_disk("1 D:".into());
        let sample = |other_label: &str, label: &str, read, write| {
            let mut disks = disks(0, 9_000_000_000, write);
            disks[0].name = other_label.into();
            disks[1].name = label.into();
            disks[1].read = Some(read);
            RawSample {
                disks,
                ..Default::default()
            }
        };
        e.sample(0, sample("0 C:", "1 D:", 0, 0));
        e.sample(2000, sample("0 C:", "1 D:", 500, 200_000_000));

        let renamed = e.sample(4000, sample("0 C: D:", "1 E:", 1000, 202_000_000));
        assert_eq!(renamed.selected.as_deref(), Some("1 E:"));
        assert_eq!(renamed.disks, ["0 C: D:", "1 E:"]);
        assert_eq!(renamed.disk_read.day, 1000);
        assert_eq!(renamed.disk_write.ten, 202_000_000);
        assert_eq!(renamed.disk_write.rate, Some(1_000_000.0));
        assert_eq!(renamed.disk_status, DiskWriteStatus::OverTenMinutes);

        e.select_disk("1 D:".into()); // A selection made before the label was refreshed.
        let unlettered = e.sample(6000, sample("0 C: D:", "1", 1000, 204_000_000));
        assert_eq!(unlettered.selected.as_deref(), Some("1"));
        assert_eq!(unlettered.disk_write.ten, 204_000_000);
    }

    #[test]
    fn switching_disks_and_reusing_a_pid_never_inherit_old_deltas() {
        let mut e = Engine::default();
        e.sample(
            0,
            RawSample {
                disks: disks(0, 10, 440),
                processes: vec![process(1, 0)],
                ..Default::default()
            },
        );
        e.sample(
            2000,
            RawSample {
                disks: disks(0, 70, 460),
                processes: vec![process(1, 42)],
                ..Default::default()
            },
        );
        e.select_disk("1 D:".into());
        let s = e.sample(
            4000,
            RawSample {
                disks: disks(0, 90, 900),
                processes: vec![process(2, 1000)],
                ..Default::default()
            },
        );
        assert_eq!((s.disk_write.rate, s.disk_write.day), (None, 0));
        assert_eq!(s.processes.iter().find(|r| r.live).unwrap().io.day, 0);
        assert_eq!(s.processes.iter().find(|r| !r.live).unwrap().io.day, 42);
    }
}
