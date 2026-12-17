use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Default)]
pub struct RawSample {
    pub disks: Vec<DiskRaw>,
    pub network_sent: BTreeMap<u64, u64>, // Interface LUID -> cumulative outbound octets.
    pub processes: Vec<ProcRaw>,
    pub details: BTreeMap<ProcessKey, ProcessDetails>,
    pub cycle_snapshot: Option<Arc<CycleSnapshot>>,
    pub observer: ObserverRaw,
    pub disk_error: Option<Notice>,
    pub network_error: Option<Notice>,
    pub process_error: Option<Notice>,
    pub service_note: Option<Notice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Pdh(String),
    NetworkQuery(String),
    NoInterfaceTable,
    NoPhysicalAdapters,
    NetworkOverflow,
    DiskReadWriteIncomplete,
    NoDiskInstances,
    MissingDiskNumber,
    DuplicateDiskNumber,
    DiskHistoryRestarted,
    ProcessSamplesIncomplete,
    InvalidProcessId,
    NoProcessSamples,
    ProcessHistoryTrimmed,
    ServicesUnavailable(String),
    MissingParentPid,
}

pub struct DiskRaw {
    pub name: String,
    pub read: Option<u64>,
    pub write: Option<u64>,
}

pub fn disk_number(instance: &str) -> Option<u32> {
    instance.split_whitespace().next()?.parse().ok()
}

pub struct ProcRaw {
    pub pid: u32,
    pub started: u64,
    pub name: Arc<str>,
    pub services: Option<Arc<str>>,
    pub writes: u64,
    pub creator_pid: Option<u32>,
}

pub type ProcessKey = (u32, u64);
pub type DetailRequests = BTreeMap<ProcessKey, Instant>;
pub const MAX_SAMPLE_GAP_MS: u64 = 10_000;

pub struct CycleSnapshot {
    pub at: Instant,
    pub values: BTreeMap<ProcessKey, u64>,
    pub unavailable: usize,
}

pub struct ProcessCpu {
    pub cycles: u64,
    pub cycles_per_second: Option<f64>,
    pub core_equivalents: Option<f64>,
    pub logical_processors: u32,
}

pub struct ProcessDetails {
    pub requested_at: Instant,
    pub cpu: Result<ProcessCpu, String>,
    pub children: Vec<(ProcessKey, Arc<str>)>,
    pub children_note: Option<Arc<Notice>>,
}

#[derive(Default)]
pub struct ObserverRaw {
    pub cpu_time_100ns: Option<u64>,
    pub cpu_count: u32,
    pub private_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
}

#[derive(Debug, Default)]
pub struct ObserverMetrics {
    pub cpu_percent: Option<f64>,
    pub private_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    pub high_cpu: bool,
    pub high_ram: bool,
    pub growing_ram: bool,
    pub recent_writes: bool,
}

impl ObserverMetrics {
    pub fn alert(&self) -> bool {
        self.high_cpu || self.high_ram || self.growing_ram
    }
}

#[derive(Default)]
pub enum ObserverStatus {
    #[default]
    Waiting,
    Measured(ObserverMetrics),
    Stopped,
}

impl ObserverStatus {
    pub fn alert(&self) -> bool {
        match self {
            Self::Waiting => false,
            Self::Measured(m) => m.alert(),
            Self::Stopped => true,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Totals {
    pub rate: Option<f64>,
    pub ten: u64,
    pub hour: u64,
    pub day: u64,
    pub ten_ms: u64,
    pub hour_ms: u64,
    pub covered_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessStatus {
    Ended,
    NoSample,
    System,
    Observed,
}

pub struct Row {
    pub pid: u32,
    pub started: u64,
    pub name: Arc<str>,
    pub services: Option<Arc<str>>,
    pub io: Totals,
    pub io_above_baseline: bool,
    pub status: ProcessStatus,
    pub live: bool,
}

impl Row {
    pub fn key(&self) -> ProcessKey {
        (self.pid, self.started)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DiskWriteStatus {
    #[default]
    Waiting,
    Unavailable,
    WithinLimits,
    OverTenMinutes,
    OverHour,
}

impl DiskWriteStatus {
    pub const TEN_MIN_LIMIT: u64 = 100_000_000;
    pub const HOUR_LIMIT: u64 = 1_000_000_000;

    pub(crate) fn measured(writes: &Totals, available: bool, hourly_only: bool) -> Self {
        if !available {
            Self::Unavailable
        } else if writes.hour_ms != 0 && writes.hour > Self::HOUR_LIMIT {
            Self::OverHour
        } else if !hourly_only && writes.ten_ms != 0 && writes.ten > Self::TEN_MIN_LIMIT {
            Self::OverTenMinutes
        } else if writes.rate.is_none() {
            Self::Waiting
        } else {
            Self::WithinLimits
        }
    }
}

#[derive(Default)]
pub struct Snapshot {
    pub sampled_at: Option<Instant>,
    pub disks: Vec<String>,
    pub selected: Option<String>,
    pub disk_read: Totals,
    pub disk_write: Totals,
    pub network_sent: Totals,
    pub disk_status: DiskWriteStatus,
    pub hourly_disk_alerts_only: bool,
    pub observer: ObserverStatus,
    pub notes: Vec<Notice>,
    pub processes: Vec<Row>,
    pub details: BTreeMap<ProcessKey, ProcessDetails>,
    pub cycle_snapshot: Option<Arc<CycleSnapshot>>,
}

#[derive(Clone, Copy)]
pub enum ResetScope {
    All,
    DiskRead,
    DiskWrite,
    NetworkSent,
    Process(ProcessKey),
}

pub enum Command {
    SelectDisk(String),
    HourlyDiskAlertsOnly(bool),
    WatchProcesses(DetailRequests),
    CaptureCycles(Vec<ProcessKey>),
    ResetHistory(ResetScope),
    ResetBaseline,
    Stop,
}

#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<Mailbox>>);

#[derive(Default)]
struct Mailbox {
    data: Arc<Snapshot>,
    pending: bool,
}

impl Shared {
    pub fn publish(&self, snapshot: Snapshot) -> bool {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.data = Arc::new(snapshot);
        !std::mem::replace(&mut slot.pending, true)
    }

    pub fn take(&self) -> Arc<Snapshot> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.pending = false;
        slot.data.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_window_only_receives_the_latest_snapshot() {
        let mailbox = Shared::default();
        let offer = |msg: &str| {
            mailbox.publish(Snapshot {
                selected: Some(msg.into()),
                ..Default::default()
            })
        };
        assert!(offer("first"));
        assert!(!offer("second"));
        assert!(!offer("latest"));
        assert_eq!(mailbox.take().selected.as_deref(), Some("latest"));
        assert!(offer("next tick"));
    }
}
