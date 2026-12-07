mod details;
mod pdh;
mod services;

use crate::types::{
    CycleSnapshot, DetailRequests, DiskRaw, ObserverRaw, ProcRaw, ProcessKey, RawSample,
    disk_number,
};
use details::DetailSampler;
use pdh::{Joined, Query};
use services::Services;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use windows::Win32::{
    Foundation::{FILETIME, HANDLE},
    NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, MIB_IF_ROW2,
    },
    System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::{
            ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentProcess, GetProcessIoCounters,
            GetProcessTimes, IO_COUNTERS,
        },
    },
};
use windows::core::{Error, Result as WinResult, w};

pub struct Sampler {
    disks: Query<2>,
    processes: Query<3>,
    names: Names,
    services: Services,
    details: DetailSampler,
    pending_cycles: Option<Vec<ProcessKey>>,
    cycle_snapshot: Option<Arc<CycleSnapshot>>,
}

impl Sampler {
    pub fn new() -> Self {
        Self {
            disks: Query::new(
                "PhysicalDisk",
                [
                    (
                        "Disk Read Bytes/sec",
                        w!(r"\PhysicalDisk(*)\Disk Read Bytes/sec"),
                    ),
                    (
                        "Disk Write Bytes/sec",
                        w!(r"\PhysicalDisk(*)\Disk Write Bytes/sec"),
                    ),
                ],
            ),
            processes: Query::new(
                "Process V2",
                [
                    ("Process ID", w!(r"\Process V2(*)\Process ID")),
                    ("Elapsed Time", w!(r"\Process V2(*)\Elapsed Time")),
                    (
                        "IO Write Bytes/sec",
                        w!(r"\Process V2(*)\IO Write Bytes/sec"),
                    ),
                ],
            ),
            names: Names::default(),
            services: Services::default(),
            details: DetailSampler::default(),
            pending_cycles: None,
            cycle_snapshot: None,
        }
    }

    pub fn watch(&mut self, requests: DetailRequests) {
        self.details.watch(requests);
        self.processes
            .set_optional(self.details.active().then_some((
                "Creating Process ID",
                w!(r"\Process V2(*)\Creating Process ID"),
            )));
    }

    pub fn reset_details(&mut self) {
        self.details.reset();
    }

    pub fn request_cycles(&mut self, keys: Vec<ProcessKey>) {
        self.pending_cycles = Some(keys);
    }

    pub fn sample(&mut self) -> RawSample {
        let mut sample = RawSample {
            disk_error: self.disks.collect().base,
            ..Default::default()
        };
        sample.disks = disk_rows(self.disks.joined(), &mut sample.disk_error);
        match network_sent() {
            Ok(sent) => sample.network_sent = sent,
            Err(error) => sample.network_error = Some(error),
        }
        // Holding these handles across the PDH sample prevents PID reuse between the two APIs.
        let handles = self.details.open_processes();
        let cycle_handles = self.pending_cycles.take().map(details::open_cycle_snapshot);
        let errors = self.processes.collect();
        sample.process_error = errors.base;
        sample.processes = process_rows(
            self.processes.joined(),
            &mut self.names,
            &mut sample.process_error,
        );
        if let Some(handles) = cycle_handles {
            if handles.is_empty() && !sample.processes.is_empty() {
                // A click can precede the UI's first process inventory. Pin these keys next tick.
                self.request_cycles(
                    sample
                        .processes
                        .iter()
                        .map(|p| (p.pid, p.started))
                        .collect(),
                );
            } else {
                self.cycle_snapshot = Some(Arc::new(details::capture_cycles(
                    handles,
                    &sample.processes,
                )));
            }
        }
        sample.cycle_snapshot = self.cycle_snapshot.clone();
        sample.service_note = self
            .services
            .annotate(&mut sample.processes)
            .map(str::to_owned);
        sample.observer = observer();
        if self.details.active() {
            sample.details = self.details.measure(
                handles,
                &sample.processes,
                sample.observer.cpu_count,
                errors
                    .optional
                    .as_deref()
                    .or(sample.process_error.as_deref()),
            );
        }
        sample
    }
}

fn hardware_sent(rows: &[MIB_IF_ROW2]) -> BTreeMap<u64, u64> {
    // netioapi.h: HardwareInterface and FilterInterface are bits 0 and 1.
    const HARDWARE: u8 = 1;
    const FILTER: u8 = 2;
    rows.iter()
        .filter(|r| {
            r.Type != IF_TYPE_SOFTWARE_LOOPBACK
                && r.InterfaceAndOperStatusFlags._bitfield & (HARDWARE | FILTER) == HARDWARE
        })
        .map(|r| (unsafe { r.InterfaceLuid.Value }, r.OutOctets))
        .collect()
}

fn network_sent() -> Result<BTreeMap<u64, u64>, String> {
    let mut table = std::ptr::null_mut();
    let status = unsafe { GetIfTable2(&mut table) };
    status.ok().map_err(|e| format!("Сеть: GetIfTable2: {e}"))?;
    if table.is_null() {
        return Err("Сеть: Windows не вернула таблицу интерфейсов.".into());
    }
    // GetIfTable2 allocates a variable-length table with NumEntries initialized rows.
    let sent = unsafe {
        let rows = std::slice::from_raw_parts(
            (&raw const (*table).Table).cast(),
            (*table).NumEntries as usize,
        );
        let sent = hardware_sent(rows);
        FreeMibTable(table.cast());
        sent
    };
    if sent.is_empty() {
        Err("Сеть: нет физических адаптеров с доступным счётчиком отправки.".into())
    } else {
        Ok(sent)
    }
}

fn disk_rows(joined: Joined<'_, 2>, error: &mut Option<String>) -> Vec<DiskRaw> {
    let mut rows = Vec::new();
    for (instance, ([read, write], _)) in joined {
        let name = String::from_utf16_lossy(instance);
        // The aggregate label is localized and has no physical disk number.
        if disk_number(&name).is_none() {
            continue;
        }
        if read.is_none() || write.is_none() {
            error.get_or_insert_with(|| "PDH PhysicalDisk: неполные данные чтения/записи.".into());
        }
        rows.push(DiskRaw { name, read, write });
    }
    if rows.is_empty() {
        error.get_or_insert_with(|| "PDH PhysicalDisk: нет экземпляров физических дисков.".into());
    }
    rows
}

#[derive(Default)]
struct Names(HashMap<Box<[u16]>, (Arc<str>, bool)>);

impl Names {
    fn intern(&mut self, image: &[u16]) -> Arc<str> {
        if let Some((name, seen)) = self.0.get_mut(image) {
            *seen = true;
            return Arc::clone(name);
        }
        let name: Arc<str> = String::from_utf16_lossy(image).into();
        self.0.insert(image.into(), (name.clone(), true));
        name
    }

    fn finish_tick(&mut self) {
        self.0.retain(|_, (_, seen)| std::mem::take(seen));
    }
}

fn process_instance(instance: &[u16]) -> Option<(&[u16], u32)> {
    // Win11 Process V2 includes the decimal PID in each real image:PID name.
    // The localized aggregate has no PID suffix. Check against the PID counter below.
    let colon = instance.iter().rposition(|&c| c == b':' as u16)?;
    let (image, suffix) = (&instance[..colon], &instance[colon + 1..]);
    if image.is_empty() || suffix.is_empty() {
        return None;
    }
    let pid = suffix.iter().try_fold(0u32, |pid, &c| {
        let digit = c.checked_sub(b'0' as u16).filter(|&d| d <= 9)?;
        pid.checked_mul(10)?.checked_add(u32::from(digit))
    })?;
    Some((image, pid))
}

fn process_rows(
    joined: Joined<'_, 3>,
    names: &mut Names,
    error: &mut Option<String>,
) -> Vec<ProcRaw> {
    let mut rows = Vec::with_capacity(joined.len());
    for (instance, ([pid, started, writes], parent)) in joined {
        let Some((image, suffix)) = process_instance(instance) else {
            continue;
        };
        // Idle is not a writer; the aggregate is not a process either.
        if suffix == 0 {
            continue;
        }
        let (Some(pid), Some(started), Some(writes)) =
            (pid.and_then(|v| u32::try_from(v).ok()), started, writes)
        else {
            error.get_or_insert_with(|| "PDH Process V2: часть отсчётов недоступна.".into());
            continue;
        };
        if pid != suffix || started == 0 {
            error.get_or_insert_with(|| {
                "PDH Process V2: недостоверный идентификатор процесса.".into()
            });
            continue;
        }
        // FirstValue of PERF_ELAPSED_TIME is the raw start tick, NOT a duration.
        rows.push(ProcRaw {
            pid,
            started,
            writes,
            creator_pid: parent.and_then(|p| p.try_into().ok()),
            name: names.intern(image),
            services: None,
        });
    }
    names.finish_tick();
    if rows.is_empty() {
        error.get_or_insert_with(|| "PDH Process V2: нет достоверных отсчётов.".into());
    }
    rows
}

fn cpu_time(process: HANDLE) -> WinResult<u64> {
    fn ticks(t: FILETIME) -> u64 {
        (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
    }
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user)? };
    ticks(kernel).checked_add(ticks(user)).ok_or_else(|| {
        Error::new(
            windows::Win32::Foundation::E_FAIL,
            "Переполнение счётчика времени ЦП.",
        )
    })
}

fn observer() -> ObserverRaw {
    let process = unsafe { GetCurrentProcess() }; // Borrowed pseudo-handle for this process only.
    let cpu_time_100ns = cpu_time(process).ok();
    let cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let mut memory = PROCESS_MEMORY_COUNTERS_EX {
        cb,
        ..Default::default()
    };
    let private_bytes = unsafe { K32GetProcessMemoryInfo(process, (&raw mut memory).cast(), cb) }
        .as_bool()
        .then_some(memory.PrivateUsage as u64);
    let mut io = IO_COUNTERS::default();
    let write_bytes = unsafe { GetProcessIoCounters(process, &mut io) }
        .ok()
        .map(|()| io.WriteTransferCount);
    ObserverRaw {
        cpu_time_100ns,
        cpu_count: unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) },
        private_bytes,
        write_bytes,
    }
}

#[cfg(test)]
mod tests;
