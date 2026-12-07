use super::cpu_time;
use crate::types::{
    CycleSnapshot, DetailRequests, MAX_SAMPLE_GAP_MS, ProcRaw, ProcessCpu, ProcessDetails,
    ProcessKey,
};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::HANDLE,
    System::{
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        WindowsProgramming::QueryProcessCycleTime,
    },
};
use windows::core::{Owned, Result};

type Handles = BTreeMap<ProcessKey, Result<Owned<HANDLE>>>;

fn open(key: ProcessKey) -> (ProcessKey, Result<Owned<HANDLE>>) {
    (key, unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, key.0).map(|h| Owned::new(h))
    })
}

fn cycles(handle: HANDLE) -> Result<u64> {
    let mut total = 0;
    unsafe { QueryProcessCycleTime(handle, &mut total)? };
    Ok(total)
}

pub(super) fn open_cycle_snapshot(keys: Vec<ProcessKey>) -> Handles {
    keys.into_iter().map(open).collect()
}

pub(super) fn capture_cycles(mut handles: Handles, live: &[ProcRaw]) -> CycleSnapshot {
    let mut values = BTreeMap::new();
    let mut unavailable = 0;
    for row in live {
        let key = (row.pid, row.started);
        match handles
            .remove(&key)
            .and_then(|h| h.and_then(|h| cycles(*h)).ok())
        {
            Some(count) => {
                values.insert(key, count);
            }
            None => unavailable += 1,
        }
    }
    CycleSnapshot {
        at: Instant::now(),
        values,
        unavailable,
    }
}

struct Reading {
    at: Instant,
    cycles: u64,
    time_100ns: u64,
}

impl Reading {
    fn read(handle: HANDLE) -> Result<Self> {
        let cycles = cycles(handle)?;
        Ok(Self {
            at: Instant::now(),
            cycles,
            time_100ns: cpu_time(handle)?,
        })
    }

    fn metrics(&self, before: Option<&Self>, logical_processors: u32) -> ProcessCpu {
        let rates = before.and_then(|prev| {
            let dt = self.at.checked_duration_since(prev.at)?;
            if dt.is_zero() || dt > Duration::from_millis(MAX_SAMPLE_GAP_MS) {
                return None;
            }
            let seconds = dt.as_secs_f64();
            Some((
                self.cycles.checked_sub(prev.cycles)? as f64 / seconds,
                self.time_100ns.checked_sub(prev.time_100ns)? as f64 / (10_000_000.0 * seconds),
            ))
        });
        ProcessCpu {
            cycles: self.cycles,
            cycles_per_second: rates.map(|r| r.0),
            core_equivalents: rates.map(|r| r.1),
            logical_processors,
        }
    }
}

#[derive(Default)]
pub(super) struct DetailSampler {
    requests: DetailRequests,
    previous: BTreeMap<ProcessKey, Reading>,
}

impl DetailSampler {
    pub(super) fn watch(&mut self, requests: DetailRequests) {
        self.previous.retain(|key, _| {
            requests
                .get(key)
                .is_some_and(|id| Some(id) == self.requests.get(key))
        });
        self.requests = requests;
    }

    pub(super) fn active(&self) -> bool {
        !self.requests.is_empty()
    }

    pub(super) fn reset(&mut self) {
        self.previous.clear();
    }

    pub(super) fn open_processes(&self) -> Handles {
        self.requests.keys().copied().map(open).collect()
    }

    pub(super) fn measure(
        &mut self,
        mut handles: Handles,
        processes: &[ProcRaw],
        cpu_count: u32,
        inventory_note: Option<&str>,
    ) -> BTreeMap<ProcessKey, ProcessDetails> {
        let previous = std::mem::take(&mut self.previous);
        let mut details = BTreeMap::new();
        let mut parents = BTreeMap::new();
        for p in processes {
            let key = (p.pid, p.started);
            let Some(handle) = handles.remove(&key) else {
                continue;
            };
            let cpu = handle
                .and_then(|h| Reading::read(*h))
                .map(|now| {
                    let metrics = now.metrics(previous.get(&key), cpu_count);
                    self.previous.insert(key, now);
                    metrics
                })
                .map_err(|e| format!("Счётчики ЦП недоступны: {e}"));
            parents.insert(p.pid, key);
            details.insert(
                key,
                ProcessDetails {
                    requested_at: self.requests[&key],
                    cpu,
                    children: Vec::new(),
                    children_note: None,
                },
            );
        }
        let mut incomplete = false;
        for p in processes {
            let Some(pid) = p.creator_pid else {
                incomplete = true;
                continue;
            };
            if let Some(key) = parents.get(&pid)
                && pid != p.pid
                && key.1 <= p.started
                && let Some(parent) = details.get_mut(key)
            {
                parent.children.push(((p.pid, p.started), p.name.clone()));
            }
        }
        let note = inventory_note
            .or(incomplete.then_some("Не для всех процессов известен родительский PID."))
            .map(Arc::from);
        for detail in details.values_mut() {
            detail.children.sort_unstable_by_key(|child| child.0);
            detail.children_note = note.clone();
        }
        details
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_use_elapsed_time_not_cycles_and_require_a_contiguous_pair() {
        let at = Instant::now();
        let base = Reading {
            at,
            cycles: 100,
            time_100ns: 7,
        };
        let reading = |ms, cycles, time_100ns| Reading {
            at: at + Duration::from_millis(ms),
            cycles,
            time_100ns,
        };
        let busy = reading(2_000, 1100, 30_000_007);
        let cpu = busy.metrics(Some(&base), 8);
        assert_eq!(
            (cpu.cycles, cpu.cycles_per_second, cpu.core_equivalents),
            (1100, Some(500.0), Some(1.5))
        );
        assert_eq!(
            reading(2_000, 100, 7)
                .metrics(Some(&base), 8)
                .core_equivalents,
            Some(0.0)
        );
        for invalid in [
            busy.metrics(None, 8),
            base.metrics(Some(&base), 8),
            reading(2000, 90, 8).metrics(Some(&base), 8),
            reading(2000, 101, 2).metrics(Some(&base), 8),
            reading(MAX_SAMPLE_GAP_MS + 1, 2000, 80).metrics(Some(&base), 8),
        ] {
            assert!(invalid.cycles_per_second.is_none() && invalid.core_equivalents.is_none());
        }
    }

    #[test]
    fn detail_queries_are_lazy_and_children_cannot_follow_a_reused_parent_pid() {
        let mut sampler = DetailSampler::default();
        assert!(sampler.open_processes().is_empty());
        let pid = std::process::id();
        let key = (pid, 20);
        let opened = Instant::now();
        let raw = |pid, started, creator_pid| ProcRaw {
            pid,
            started,
            creator_pid,
            name: "test".into(),
            services: None,
            writes: 0,
        };
        let mut live = [
            raw(pid, 20, Some(0)),
            raw(2, 19, Some(pid)),
            raw(3, 21, Some(pid)),
            raw(4, 22, None),
        ];
        let watch = DetailRequests::from([(key, opened)]);
        sampler.watch(watch.clone());
        let sample = |sampler: &mut DetailSampler, live: &[ProcRaw]| {
            sampler.measure(sampler.open_processes(), live, 8, None)
        };
        let first = sample(&mut sampler, &live).remove(&key).unwrap();
        assert_eq!(first.children.len(), 1);
        assert_eq!(first.children[0].0, (3, 21));
        assert!(first.children_note.is_some());
        let cpu = first.cpu.unwrap();
        assert!(cpu.cycles > 0 && cpu.core_equivalents.is_none());
        live[3].creator_pid = Some(0);
        sampler.watch(watch.clone());
        let second = sample(&mut sampler, &live).remove(&key).unwrap();
        assert!(second.children_note.is_none() && second.cpu.unwrap().cycles_per_second.is_some());
        live[0].started += 1;
        assert!(sample(&mut sampler, &live).is_empty());
        assert!(sampler.previous.is_empty());
        live[0].started -= 1;
        sampler.watch(DetailRequests::new());
        assert!(sampler.open_processes().is_empty());
        sampler.watch(watch);
        assert!(
            sample(&mut sampler, &live)[&key]
                .cpu
                .as_ref()
                .unwrap()
                .cycles_per_second
                .is_none()
        );
    }
}
