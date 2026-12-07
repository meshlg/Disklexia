use std::{borrow::Cow, cmp::Ordering, num::NonZeroU64, sync::Arc, time::Instant};

use crate::i18n::{Language, tr};
use crate::types::{
    DetailRequests, DiskWriteStatus, ObserverStatus, ProcessDetails, ProcessKey, Row, Snapshot,
    Totals,
};

const MISSING: &str = "—";
pub(super) const SUMMARY_ROWS: usize = 3;
pub(super) const CYCLES_COLUMN: usize = 2;

fn bytes(lang: Language, value: f64) -> String {
    let mut n = value;
    let units = tr!(lang, byte_units);
    let mut i = 0;
    while n >= 1000.0 && i + 1 < units.len() {
        n /= 1000.0;
        i += 1;
    }
    format!("{} {}", lang.decimal(n, usize::from(i != 0)), units[i])
}

fn coverage(lang: Language, ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0 if ms == 0 => MISSING.into(),
        0 => tr!(lang, subsecond).into(),
        1..60 => tr!(lang, seconds, secs),
        60..3600 => tr!(lang, minutes_seconds, secs / 60, secs % 60),
        _ => tr!(lang, hours_minutes, secs / 3600, secs / 60 % 60),
    }
}

pub(super) fn snapshot_age(lang: Language, at: Instant) -> String {
    coverage(lang, (at.elapsed().as_millis() as u64).max(1))
}

// The engine supplies measured volumes, not estimates for the missed intervals.
fn measured_volume(totals: &Totals, column: i32) -> Option<u64> {
    let (value, covered) = match column {
        1 => (totals.ten, totals.ten_ms),
        2 => (totals.hour, totals.hour_ms),
        3 => (totals.day, totals.covered_ms),
        _ => return None,
    };
    (covered != 0).then_some(value)
}

fn metric(lang: Language, totals: &Totals, column: i32) -> Cow<'static, str> {
    match column {
        0 => totals.rate.map_or(MISSING.into(), |rate| {
            tr!(lang, per_second, bytes(lang, rate)).into()
        }),
        1..=3 => {
            measured_volume(totals, column).map_or(MISSING.into(), |n| bytes(lang, n as f64).into())
        }
        _ => MISSING.into(),
    }
}

pub(super) fn summary_cell(lang: Language, s: &Snapshot, row: usize, column: i32) -> Cow<'_, str> {
    let rows: [_; SUMMARY_ROWS] = [
        (tr!(lang, disk_read), &s.disk_read),
        (tr!(lang, disk_write), &s.disk_write),
        (tr!(lang, net_send), &s.network_sent),
    ];
    let Some(&(label, totals)) = rows.get(row) else {
        return "".into();
    };
    match column {
        0 => label.into(),
        1..=4 => metric(lang, totals, column - 1),
        _ => "".into(),
    }
}

fn services(row: &Row) -> Option<&str> {
    row.services.as_deref().filter(|s| !s.is_empty())
}

pub(super) fn process_cell(lang: Language, row: &Row, column: i32) -> Cow<'_, str> {
    match column {
        0 => row.pid.to_string().into(),
        1 => row.name.as_ref().into(),
        3 => services(row).unwrap_or(MISSING).into(),
        4..=7 => metric(lang, &row.io, column - 4),
        8 => coverage(lang, row.io.covered_ms).into(),
        9 => lang.process_status(row.status).into(),
        _ => "".into(),
    }
}

fn io_line(lang: Language, label: &str, totals: &Totals) -> String {
    if totals.hour_ms == 0 {
        return tr!(lang, no_hour, label);
    }
    tr!(
        lang,
        io_line,
        label,
        metric(lang, totals, 0),
        bytes(lang, totals.hour as f64),
        coverage(lang, totals.hour_ms)
    )
}

fn disk_label(lang: Language, s: &Snapshot) -> String {
    tr!(
        lang,
        disk_label,
        s.selected.as_deref().unwrap_or(tr!(lang, not_selected))
    )
}

fn io_exceeds_disk_and_network(s: &Snapshot, row: &Row) -> bool {
    matches!((row.io.rate, s.disk_write.rate, s.network_sent.rate),
        (Some(io), Some(disk), Some(sent)) if io > disk && io > sent)
}

pub(super) fn io_report(lang: Language, s: &Snapshot, row: &Row) -> String {
    let mut report = tr!(
        lang,
        report_header,
        row.name,
        row.pid,
        io_line(lang, tr!(lang, process_io), &row.io),
        io_line(lang, &disk_label(lang, s), &s.disk_write),
        io_line(lang, tr!(lang, pc_network), &s.network_sent),
    );
    if row.io_above_baseline {
        report.push_str(tr!(lang, report_baseline));
    }
    if io_exceeds_disk_and_network(s, row) {
        report.push_str(tr!(lang, report_comparison));
    }
    report.push_str(tr!(lang, report_scope));
    if row.live {
        report.push_str(&tr!(lang, report_live, row.pid));
        if row.name.eq_ignore_ascii_case("code") || row.name.eq_ignore_ascii_case("code.exe") {
            report.push_str(tr!(lang, report_code));
        }
    } else {
        report.push_str(tr!(lang, report_inactive));
    }
    report
}

#[derive(Clone, Copy)]
pub(super) struct ProcessSort {
    pub column: usize,
    pub descending: bool,
}

impl Default for ProcessSort {
    fn default() -> Self {
        Self {
            column: 7, // «I/O за 24 ч»
            descending: true,
        }
    }
}

impl ProcessSort {
    pub(super) fn clicked(self, column: usize) -> Self {
        Self {
            column,
            descending: if column == self.column {
                !self.descending
            } else {
                matches!(column, CYCLES_COLUMN | 4..=8)
            },
        }
    }

    fn compare(self, lang: Language, a: &Row, b: &Row, snapshot: &Snapshot) -> Ordering {
        let text = |a: &&str, b: &&str| {
            a.chars()
                .flat_map(char::to_lowercase)
                .cmp(b.chars().flat_map(char::to_lowercase))
        };
        let order = match self.column {
            0 => self.values(Some(a.pid), Some(b.pid), u32::cmp),
            1 => self.values(Some(a.name.as_ref()), Some(b.name.as_ref()), text),
            CYCLES_COLUMN => {
                self.values(cycle_value(snapshot, a), cycle_value(snapshot, b), u64::cmp)
            }
            3 => self.values(services(a), services(b), text),
            4 => self.values(a.io.rate, b.io.rate, f64::total_cmp),
            5..=7 => {
                let column = self.column as i32 - 4;
                self.values(
                    measured_volume(&a.io, column),
                    measured_volume(&b.io, column),
                    u64::cmp,
                )
            }
            8 => self.values(
                NonZeroU64::new(a.io.covered_ms),
                NonZeroU64::new(b.io.covered_ms),
                NonZeroU64::cmp,
            ),
            9 => self.values(
                Some(lang.process_status(a.status)),
                Some(lang.process_status(b.status)),
                text,
            ),
            _ => Ordering::Equal,
        };
        order.then_with(|| (a.pid, a.started).cmp(&(b.pid, b.started)))
    }

    fn values<T>(
        self,
        a: Option<T>,
        b: Option<T>,
        cmp: impl FnOnce(&T, &T) -> Ordering,
    ) -> Ordering {
        match (a, b) {
            (Some(a), Some(b)) if self.descending => cmp(&b, &a),
            (Some(a), Some(b)) => cmp(&a, &b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
}

#[derive(Default)]
pub(super) struct ProcessTable {
    pub(super) language: Language,
    snapshot: Arc<Snapshot>,
    sort: ProcessSort,
    order: Vec<usize>,
    filter: String,
    expanded: DetailRequests,
    visible: Vec<Item>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Cpu,
    Cycles,
    ProcessIo,
    Disk,
    Network,
    Baseline,
    Comparison,
    Scope,
    Children,
    Child(ProcessKey),
    ChildrenNote,
}

struct Item {
    process: usize,
    line: Option<Line>,
    text: String,
}

fn cycle_value(snapshot: &Snapshot, row: &Row) -> Option<u64> {
    snapshot
        .cycle_snapshot
        .as_ref()?
        .values
        .get(&row.key())
        .copied()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Disclosure {
    Toggle,
    Open,
    Close,
}

fn grouped(lang: Language, n: u64) -> String {
    let digits = n.to_string();
    let mut result = String::new();
    for (i, digit) in digits.bytes().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(tr!(lang, group_separator));
        }
        result.push(char::from(digit));
    }
    result
}

fn detail_lines(
    lang: Language,
    s: &Snapshot,
    row: &Row,
    details: Option<&ProcessDetails>,
    mut add: impl FnMut(Line, String),
) {
    if row.live {
        match details.map(|d| d.cpu.as_ref()) {
            None => add(Line::Cpu, tr!(lang, cpu_wait).into()),
            Some(Err(message)) => add(Line::Cpu, tr!(lang, cpu_error, message)),
            Some(Ok(cpu)) => {
                let cores = cpu
                    .core_equivalents
                    .map(|v| lang.decimal(v, 2))
                    .unwrap_or_else(|| MISSING.into());
                let share = cpu
                    .core_equivalents
                    .filter(|_| cpu.logical_processors != 0)
                    .map(|v| {
                        format!(
                            "{}%",
                            lang.decimal(v * 100.0 / f64::from(cpu.logical_processors), 2)
                        )
                    })
                    .unwrap_or_else(|| MISSING.into());
                let count = if cpu.logical_processors == 0 {
                    MISSING.into()
                } else {
                    cpu.logical_processors.to_string()
                };
                add(Line::Cpu, tr!(lang, cpu_detail, share, cores, count));
                let rate = cpu
                    .cycles_per_second
                    .map(|v| grouped(lang, v.round() as u64))
                    .unwrap_or_else(|| MISSING.into());
                add(
                    Line::Cycles,
                    tr!(lang, cycles_detail, grouped(lang, cpu.cycles), rate),
                );
            }
        }
    } else {
        add(Line::Cpu, tr!(lang, inactive_detail).into());
    }
    add(
        Line::ProcessIo,
        io_line(lang, tr!(lang, process_io), &row.io),
    );
    add(
        Line::Disk,
        io_line(lang, &disk_label(lang, s), &s.disk_write),
    );
    add(
        Line::Network,
        io_line(lang, tr!(lang, pc_network), &s.network_sent),
    );
    if row.io_above_baseline {
        add(Line::Baseline, tr!(lang, baseline_detail).into());
    }
    if io_exceeds_disk_and_network(s, row) {
        add(Line::Comparison, tr!(lang, comparison_detail).into());
    }
    add(Line::Scope, tr!(lang, scope_detail).into());
    if row.live {
        if let Some(details) = details {
            let description = match (details.children.len(), details.children_note.is_some()) {
                (0, false) => tr!(lang, no_children).into(),
                (0, true) => tr!(lang, unknown_children).into(),
                (n, _) => tr!(lang, child_count, n),
            };
            add(Line::Children, tr!(lang, children, description));
            for (key, name) in &details.children {
                add(Line::Child(*key), format!("↳  {name}   ·   PID {}", key.0));
            }
            if let Some(note) = &details.children_note {
                add(
                    Line::ChildrenNote,
                    tr!(lang, children_note, lang.notice(note)),
                );
            }
        } else {
            add(Line::Children, tr!(lang, children_wait).into());
        }
    }
}

impl ProcessTable {
    pub(super) fn snapshot(&self) -> &Arc<Snapshot> {
        &self.snapshot
    }

    pub(super) fn sort(&self) -> ProcessSort {
        self.sort
    }

    pub(super) fn filtered_count(&self) -> Option<usize> {
        (!self.filter.is_empty()).then_some(self.order.len())
    }

    fn rebuild_order(&mut self) {
        let rows = &self.snapshot.processes;
        let query = self.filter.as_str();
        let pid = query.parse::<u32>().ok();
        self.order.clear();
        self.order.extend((0..rows.len()).filter(|&i| {
            let row = &rows[i];
            if query.is_empty() || pid == Some(row.pid) {
                return true;
            }
            let name = row.name.to_lowercase();
            name.contains(query)
                || query
                    .strip_suffix(".exe")
                    .is_some_and(|stem| !stem.is_empty() && name == stem)
        }));
        self.order.sort_unstable_by(|&a, &b| {
            self.sort
                .compare(self.language, &rows[a], &rows[b], &self.snapshot)
        });
    }

    pub(super) fn set_filter(&mut self, text: &str, selected: usize) -> Option<usize> {
        let selected = self.selection(selected);
        self.filter = text.trim().to_lowercase();
        self.rebuild_order();
        self.rebuild(selected)
    }

    pub(super) fn row(&self, index: usize) -> Option<&Row> {
        let process = if self.visible.is_empty() {
            *self.order.get(index)?
        } else {
            self.visible.get(index)?.process
        };
        self.snapshot.processes.get(process)
    }

    pub(super) fn len(&self) -> usize {
        if self.visible.is_empty() {
            self.order.len()
        } else {
            self.visible.len()
        }
    }

    pub(super) fn detail_text(&self, index: usize) -> Option<&str> {
        let item = self.visible.get(index)?;
        item.line.map(|_| item.text.as_str())
    }

    pub(super) fn cell(&self, index: usize, column: i32) -> Cow<'_, str> {
        let Some(row) = self.row(index) else {
            return "".into();
        };
        if let Some(text) = self.detail_text(index) {
            return if column == 0 { text } else { "" }.into();
        }
        if column == 0 {
            let arrow = if self.expanded.contains_key(&row.key()) {
                "▾"
            } else {
                "▸"
            };
            return format!("{arrow}  {}", row.pid).into();
        }
        if column == CYCLES_COLUMN as i32 {
            return cycle_value(&self.snapshot, row)
                .map_or(MISSING.into(), |v| grouped(self.language, v).into());
        }
        process_cell(self.language, row, column)
    }

    pub(super) fn requests(&self) -> DetailRequests {
        if self.expanded.is_empty() {
            return DetailRequests::new();
        }
        self.order
            .iter()
            .map(|&i| &self.snapshot.processes[i])
            .filter(|r| r.live)
            .filter_map(|r| {
                self.expanded
                    .get_key_value(&r.key())
                    .map(|(&key, &opened)| (key, opened))
            })
            .collect()
    }

    fn selection(&self, index: usize) -> Option<(ProcessKey, Option<Line>)> {
        Some((
            self.row(index)?.key(),
            self.visible.get(index).and_then(|i| i.line),
        ))
    }

    fn rebuild(&mut self, selected: Option<(ProcessKey, Option<Line>)>) -> Option<usize> {
        let mut next = None;
        self.visible.clear();
        if self.expanded.is_empty() {
            let (key, _) = selected?;
            return self
                .order
                .iter()
                .position(|&i| self.snapshot.processes[i].key() == key);
        }
        let mut present = 0;
        for &process in &self.order {
            let row = &self.snapshot.processes[process];
            let key = row.key();
            let selection = selected.filter(|s| s.0 == key);
            if selection.is_some() {
                next = Some(self.visible.len());
            }
            self.visible.push(Item {
                process,
                line: None,
                text: String::new(),
            });
            if let Some(opened) = self.expanded.get(&key) {
                present += 1;
                let details = self
                    .snapshot
                    .details
                    .get(&key)
                    .filter(|d| d.requested_at == *opened);
                detail_lines(self.language, &self.snapshot, row, details, |line, text| {
                    if selection.is_some_and(|s| s.1 == Some(line)) {
                        next = Some(self.visible.len());
                    }
                    self.visible.push(Item {
                        process,
                        line: Some(line),
                        text,
                    });
                });
            }
        }
        if present < self.expanded.len() {
            self.expanded.retain(|key, _| {
                self.order
                    .iter()
                    .any(|&i| self.snapshot.processes[i].key() == *key)
            });
        }
        next
    }

    pub(super) fn disclose(&mut self, index: usize, action: Disclosure) -> Option<usize> {
        let (key, line) = self.selection(index)?;
        if line.is_some() && action != Disclosure::Close {
            return None;
        }
        let open = self.expanded.contains_key(&key);
        match (action, open) {
            (Disclosure::Open, true) | (Disclosure::Close, false) => return None,
            (_, true) => {
                self.expanded.remove(&key);
            }
            (_, false) => {
                self.expanded.insert(key, Instant::now());
            }
        }
        self.rebuild(Some((key, None)))
    }

    pub(super) fn restart_details(&mut self, selected: usize) -> Option<usize> {
        let selected = self.selection(selected);
        let now = Instant::now();
        for id in self.expanded.values_mut() {
            *id = now;
        }
        self.rebuild(selected)
    }

    pub(super) fn update(
        &mut self,
        snapshot: Arc<Snapshot>,
        sort: ProcessSort,
        selected: usize,
    ) -> Option<usize> {
        let selected = self.selection(selected);
        self.snapshot = snapshot;
        self.sort = sort;
        self.rebuild_order();
        self.rebuild(selected)
    }
}

fn disk_message(lang: Language, s: &Snapshot) -> Cow<'static, str> {
    let (value, observed, window, limit) = match s.disk_status {
        DiskWriteStatus::Waiting => {
            return tr!(lang, disk_wait).into();
        }
        DiskWriteStatus::Unavailable => return tr!(lang, disk_unavailable).into(),
        DiskWriteStatus::WithinLimits if s.hourly_disk_alerts_only => {
            return tr!(lang, disk_ok_hour).into();
        }
        DiskWriteStatus::WithinLimits => {
            return tr!(lang, disk_ok).into();
        }
        DiskWriteStatus::OverTenMinutes => (
            s.disk_write.ten,
            s.disk_write.ten_ms,
            tr!(lang, last_ten),
            DiskWriteStatus::TEN_MIN_LIMIT,
        ),
        DiskWriteStatus::OverHour => (
            s.disk_write.hour,
            s.disk_write.hour_ms,
            tr!(lang, last_hour),
            DiskWriteStatus::HOUR_LIMIT,
        ),
    };
    let mut amount = bytes(lang, value as f64);
    let threshold = bytes(lang, limit as f64);
    if amount == threshold {
        amount = format!("{value} {}", tr!(lang, byte_units)[0]); // Do not display equal rounded numbers as an excess.
    }
    tr!(
        lang,
        disk_alert,
        amount,
        window,
        threshold,
        coverage(lang, observed)
    )
    .into()
}

fn observer_text(lang: Language, observer: &ObserverStatus) -> Cow<'static, str> {
    let m = match observer {
        ObserverStatus::Waiting => return tr!(lang, waiting).into(),
        ObserverStatus::Stopped => return tr!(lang, stopped).into(),
        ObserverStatus::Measured(m) => m,
    };
    let issues: Vec<_> = [
        (m.high_cpu, tr!(lang, high_cpu)),
        (m.high_ram, tr!(lang, high_ram)),
        (m.growing_ram, tr!(lang, growing_ram)),
    ]
    .into_iter()
    .filter_map(|(active, text)| active.then_some(text))
    .collect();
    let cpu = m.cpu_percent.map(|n| format!("{}%", lang.decimal(n, 2)));
    let memory = m.private_bytes.map(|n| {
        format!(
            "{} {}",
            lang.decimal(n as f64 / 1_048_576.0, 1),
            tr!(lang, mib)
        )
    });
    let io = m
        .write_bytes
        .map(|n| format!("{n} {}", tr!(lang, byte_units)[0]));
    tr!(
        lang,
        observer,
        cpu.as_deref().unwrap_or(MISSING),
        memory.as_deref().unwrap_or(MISSING),
        if issues.is_empty() {
            String::new()
        } else {
            format!(" · {}", issues.join("; "))
        },
        io.as_deref().unwrap_or(MISSING),
        if m.recent_writes {
            tr!(lang, recent_writes)
        } else {
            ""
        }
    )
    .into()
}

pub(super) fn status(lang: Language, s: &Snapshot, tray_available: bool) -> String {
    let mut text = tr!(
        lang,
        status_text,
        s.selected.as_deref().unwrap_or(tr!(lang, not_selected)),
        disk_message(lang, s),
        if s.observer.alert() {
            tr!(lang, warning)
        } else {
            ""
        },
        observer_text(lang, &s.observer),
    );
    if !s.notes.is_empty() {
        text.push_str(tr!(lang, notes));
        for (i, note) in s.notes.iter().enumerate() {
            if i != 0 {
                text.push_str("  ");
            }
            text.push_str(&lang.notice(note));
        }
    }
    if let Some(cycles) = &s.cycle_snapshot
        && cycles.unavailable > 0
    {
        text.push_str(&tr!(lang, missing_cycles, cycles.unavailable));
    }
    if !tray_available {
        text.push_str(tr!(lang, no_tray));
    }
    text
}

// List-view text buffers and shell tips both count UTF-16 units including the NUL.
pub(super) fn write_wide(dst: &mut [u16], text: &str) {
    let mut used = 0;
    for ch in text.chars() {
        let n = ch.len_utf16();
        if ch == '\0' || used + n >= dst.len() {
            break;
        }
        ch.encode_utf16(&mut dst[used..used + n]);
        used += n;
    }
    if let Some(end) = dst.get_mut(used) {
        *end = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ProcessStatus;
    use Language::{English, Russian};

    fn row(pid: u32, started: u64, io: Totals) -> Row {
        Row {
            pid,
            started,
            name: "writer".into(),
            services: None,
            io,
            io_above_baseline: false,
            status: ProcessStatus::Observed,
            live: true,
        }
    }

    fn snapshot(processes: Vec<Row>) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            processes,
            ..Default::default()
        })
    }

    fn pids(table: &ProcessTable) -> Vec<u32> {
        (0..table.snapshot().processes.len())
            .map(|index| table.row(index).unwrap().pid)
            .collect()
    }

    #[test]
    fn daily_volume_is_default_and_clicks_change_order() {
        let measured = |pid, day, rate| {
            row(
                pid,
                1,
                Totals {
                    day,
                    covered_ms: 2000,
                    rate: Some(rate),
                    ..Default::default()
                },
            )
        };
        let s = snapshot(vec![
            row(1, 1, Totals::default()),
            measured(9, 999, 499.5),
            measured(2, 0, 0.0),
            measured(12, 1001, 1.0),
        ]);
        let mut table = ProcessTable::default();
        table.update(s.clone(), table.sort(), usize::MAX);
        assert_eq!(pids(&table), [12, 9, 2, 1]);

        table.update(s.clone(), table.sort().clicked(7), usize::MAX);
        assert_eq!(pids(&table), [2, 9, 12, 1]);

        table.update(s, table.sort().clicked(4), usize::MAX);
        assert_eq!(pids(&table), [9, 12, 2, 1]);
    }

    #[test]
    fn sorting_recent_volume_keeps_a_measured_zero_above_missing_data() {
        let old = row(
            1,
            1,
            Totals {
                day: 9000,
                covered_ms: 2000,
                ..Default::default()
            },
        );
        let recent = |pid, bytes| {
            row(
                pid,
                1,
                Totals {
                    ten: bytes,
                    ten_ms: 2000,
                    day: bytes,
                    covered_ms: 2000,
                    ..Default::default()
                },
            )
        };
        let s = snapshot(vec![recent(3, 100), old, recent(2, 0)]);
        let mut table = ProcessTable::default();
        table.update(s.clone(), table.sort().clicked(5), usize::MAX);
        assert_eq!(pids(&table), [3, 2, 1]);

        table.update(s, table.sort().clicked(5), usize::MAX);
        assert_eq!(pids(&table), [2, 3, 1]);
    }

    #[test]
    fn cycles_sort_uses_exact_integers_and_never_ranks_a_reused_pid_on_old_cycles() {
        use crate::types::CycleSnapshot;
        let big = 1u64 << 54;
        let s = Arc::new(Snapshot {
            processes: (1..=4).map(|p| row(p, 20, Totals::default())).collect(),
            cycle_snapshot: Some(Arc::new(CycleSnapshot {
                at: Instant::now(),
                unavailable: 1,
                values: [
                    ((1, 20), big),
                    ((2, 20), big + 1),
                    ((3, 20), 0),
                    ((4, 10), u64::MAX),
                ]
                .into(),
            })),
            ..Default::default()
        });
        let mut table = ProcessTable::default();
        table.update(s.clone(), table.sort().clicked(CYCLES_COLUMN), usize::MAX);
        assert_eq!(pids(&table), [2, 1, 3, 4]);
        assert_eq!(table.cell(2, CYCLES_COLUMN as i32), "0");
        assert_eq!(table.cell(3, CYCLES_COLUMN as i32), "—");
        table.update(s, table.sort().clicked(CYCLES_COLUMN), usize::MAX);
        assert_eq!(pids(&table), [3, 1, 2, 4]);
    }

    #[test]
    fn selection_follows_the_same_process_instance_after_reordering() {
        let measured = |pid, started, day| {
            row(
                pid,
                started,
                Totals {
                    day,
                    covered_ms: 2000,
                    ..Default::default()
                },
            )
        };
        let s = snapshot(vec![
            measured(9, 1, 100),
            measured(12, 2, 400),
            measured(9, 2, 600),
        ]);
        let mut table = ProcessTable::default();
        table.update(s.clone(), table.sort(), usize::MAX);

        assert_eq!(table.update(s, table.sort().clicked(0), 0), Some(1));
        assert_eq!(pids(&table), [9, 9, 12]);
        assert_eq!(table.row(1).unwrap().started, 2);

        let s = snapshot(vec![
            measured(9, 2, 800),
            measured(3, 3, 1),
            measured(9, 1, 100),
        ]);
        assert_eq!(table.update(s, table.sort(), 1), Some(2));
        assert_eq!(pids(&table), [3, 9, 9]);
        assert_eq!(table.row(2).unwrap().started, 2);

        let s = snapshot(vec![measured(9, 1, 100)]);
        assert_eq!(table.update(s, table.sort(), 2), None);
    }

    #[test]
    fn open_blocks_follow_their_instances_and_inactive_rows_never_request_cpu() {
        let r = |pid, started| row(pid, started, Totals::default());
        let s = snapshot(vec![r(1, 10), r(2, 20)]);
        let mut table = ProcessTable {
            language: Russian,
            ..Default::default()
        };
        table.update(s.clone(), table.sort(), usize::MAX);
        assert!(table.requests().is_empty());
        table.disclose(0, Disclosure::Open).unwrap();
        let second = table.len() - 1;
        table.disclose(second, Disclosure::Open).unwrap();
        assert_eq!(table.requests().len(), 2);
        let by_pid = table.sort().clicked(0).clicked(0);
        let focus = table.update(s, by_pid, 1).unwrap();
        assert_eq!(table.row(0).unwrap().key(), (2, 20));
        assert_eq!(table.row(focus).unwrap().key(), (1, 10));
        assert!(table.detail_text(focus).unwrap().starts_with("ЦП"));

        let mut ended = r(1, 10);
        ended.live = false;
        let s = snapshot(vec![ended, r(1, 30)]);
        let focus = table.update(s, by_pid, focus).unwrap();
        assert!(table.requests().is_empty());
        assert!(
            table
                .detail_text(focus)
                .unwrap()
                .contains("не опрашиваются")
        );
        assert_eq!(table.cell(table.len() - 1, 0), "▸  1");
        assert_eq!(table.disclose(focus, Disclosure::Close), Some(0));
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn filtering_handles_names_pids_and_stops_observing_hidden_blocks() {
        let rows = || {
            let named = |pid, name: &str| {
                let mut r = row(pid, 1, Totals::default());
                r.name = name.into();
                r
            };
            vec![
                named(42, "Блокнот"),
                named(420, "Code"),
                named(52, "code-helper.exe"),
            ]
        };
        let mut table = ProcessTable::default();
        let view = snapshot(rows());
        table.update(view.clone(), table.sort(), usize::MAX);
        table.disclose(0, Disclosure::Open).unwrap();
        table.set_filter(" 42 ", 1);
        assert_eq!(table.filtered_count(), Some(1));
        assert_eq!(table.requests().len(), 1);
        assert!(table.detail_text(1).is_some());
        assert_eq!(table.set_filter("cOdE", 1), None);
        assert!(table.requests().is_empty());
        assert_eq!(
            (
                table.len(),
                table.row(0).unwrap().pid,
                table.row(1).unwrap().pid
            ),
            (2, 52, 420)
        );
        table.update(view.clone(), table.sort().clicked(0).clicked(0), usize::MAX);
        assert_eq!(table.row(0).unwrap().pid, 420);
        table.set_filter("code.exe", 0);
        assert_eq!(
            (table.filtered_count(), table.row(0).unwrap().pid),
            (Some(1), 420)
        );
        table.set_filter("ЛОКН", 0);
        assert_eq!((table.len(), table.row(0).unwrap().pid), (1, 42));
        table.set_filter("missing", 0);
        assert_eq!(table.filtered_count(), Some(0));
        assert!(table.row(0).is_none());
        table.update(view, table.sort(), usize::MAX);
        assert_eq!(table.len(), 0);
        table.set_filter("   ", usize::MAX);
        assert_eq!((table.filtered_count(), table.len()), (None, 3));
    }

    #[test]
    fn inline_metrics_are_scoped_and_old_detail_samples_do_not_survive_reopening() {
        use crate::types::ProcessCpu;
        let row = || row(8, 2, Totals::default());
        let mut table = ProcessTable {
            language: Russian,
            ..Default::default()
        };
        table.update(snapshot(vec![row()]), table.sort(), usize::MAX);
        table.disclose(0, Disclosure::Open).unwrap();
        let request = table.requests()[&(8, 2)];
        let s = Arc::new(Snapshot {
            details: [(
                (8, 2),
                ProcessDetails {
                    requested_at: request,
                    cpu: Ok(ProcessCpu {
                        cycles: 12345000,
                        cycles_per_second: Some(0.0),
                        core_equivalents: Some(1.0),
                        logical_processors: 8,
                    }),
                    children: vec![((9, 3), "child".into())],
                    children_note: None,
                },
            )]
            .into(),
            processes: vec![row()],
            ..Default::default()
        });
        table.update(s.clone(), table.sort(), 0);
        let text = |t: &ProcessTable| {
            (0..t.len())
                .filter_map(|i| t.detail_text(i))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let measured = text(&table);
        for expected in [
            "12,50% от всего ПК",
            "1,00 из 8",
            "12 345 000 с запуска",
            "0 циклов/с",
            "Общий I/O записи процесса",
            "Запись на диск",
            "Отправка в сеть со всего ПК",
            "child   ·   PID 9",
        ] {
            assert!(measured.contains(expected), "{measured}");
        }
        table.language = English;
        assert_eq!(table.update(s.clone(), table.sort(), 1), Some(1));
        let english = text(&table);
        assert!(
            english.contains("12.50% of the whole PC")
                && english.contains("12,345,000 since launch")
        );
        assert_eq!(table.requests()[&(8, 2)], request);
        table.disclose(0, Disclosure::Close).unwrap();
        table.disclose(0, Disclosure::Open).unwrap();
        table.update(s, table.sort(), 0);
        let reopened = text(&table);
        assert!(
            reopened.contains("waiting")
                && !reopened.contains("12,345,000")
                && !reopened.contains("PID 9")
        );
    }

    #[test]
    fn summary_separates_scopes_and_shows_only_measured_volumes() {
        let mut snap = Snapshot::default();
        assert_eq!(summary_cell(Russian, &snap, 0, 4), "—");
        snap.disk_read = Totals {
            covered_ms: 1200,
            ..Totals::default()
        };
        snap.network_sent = Totals {
            ten: 2_000_000,
            ten_ms: 600_000,
            ..Default::default()
        };
        assert_eq!(summary_cell(Russian, &snap, 0, 1), "—");
        assert_eq!(summary_cell(English, &snap, 0, 2), "—"); // No recent coverage, even with valid daily history.
        assert_eq!(summary_cell(Russian, &snap, 0, 4), "0 Б");
        assert_eq!(summary_cell(English, &snap, 0, 4), "0 B");
        assert_eq!(summary_cell(Russian, &snap, 1, 2), "—");
        assert_eq!(summary_cell(Russian, &snap, 2, 2), "2,0 МБ");
        assert_eq!(summary_cell(English, &snap, 2, 2), "2.0 MB");
    }

    #[test]
    fn process_shows_observation_time_only_in_the_coverage_column() {
        let process = row(
            123,
            1,
            Totals {
                ten: 124,
                ten_ms: 2_000,
                hour: 16_000_000_000,
                hour_ms: 33 * 60_000,
                day: 17_000_000_000,
                covered_ms: 2 * 3_600_000,
                ..Default::default()
            },
        );
        assert_eq!(process_cell(Russian, &process, 5), "124 Б");
        assert_eq!(process_cell(Russian, &process, 6), "16,0 ГБ");
        assert_eq!(process_cell(Russian, &process, 7), "17,0 ГБ");
        assert_eq!(process_cell(Russian, &process, 8), "2 ч 0 мин");
        assert_eq!(process_cell(English, &process, 7), "17.0 GB");
        assert_eq!(process_cell(English, &process, 8), "2 h 0 min");
    }

    #[test]
    fn warning_reports_measured_disk_volume_not_network_or_process_volume() {
        let mut snap = Snapshot {
            selected: Some("3 C:".into()),
            disk_write: Totals {
                ten: 133_400_000,
                ten_ms: 600_000,
                ..Default::default()
            },
            network_sent: Totals {
                ten: 9_000_000_000,
                ..Default::default()
            },
            disk_status: DiskWriteStatus::OverTenMinutes,
            processes: vec![row(
                42,
                1,
                Totals {
                    ten: 16_000_000_000,
                    ..Default::default()
                },
            )],
            ..Default::default()
        };
        let text = status(Russian, &snap, true);
        assert!(text.contains("3 C: — записано 133,4 МБ за последние 10 мин (порог 100,0 МБ"));
        assert!(!text.contains("ГБ"));
        snap.disk_status = DiskWriteStatus::OverHour;
        snap.disk_write.hour = 1_000_000_001;
        snap.disk_write.hour_ms = 1_980_000;
        assert!(
            status(Russian, &snap, true)
                .contains("1000000001 Б за последний час (порог 1,0 ГБ; наблюдение 33 мин")
        );
        assert!(status(English, &snap, true).contains(
            "1000000001 B written in the last hour (threshold 1.0 GB; observed for 33 min"
        ));
    }

    #[test]
    fn analysis_compares_separate_measurements_and_handles_inactive_rows() {
        let mut s = Snapshot {
            selected: Some("3 C:".into()),
            disk_write: Totals {
                rate: Some(0.0),
                hour_ms: 9_000,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut r = row(
            42,
            100,
            Totals {
                rate: Some(5_200_000.0),
                hour: 11_000_000_000,
                hour_ms: 1_980_000,
                ..Default::default()
            },
        );
        let report = io_report(Russian, &s, &r);
        assert!(report.contains("5,2 МБ/с сейчас; 11,0 ГБ за 33 мин 0 с"));
        assert!(report.contains("(3 C:): 0 Б/с сейчас; 0 Б за 9 с"));
        assert!(report.contains("Отправка в сеть со всего ПК: нет измерений"));
        assert!(!report.contains("не достигали"));
        s.network_sent = Totals {
            rate: Some(20_000.0),
            hour: 180_000,
            hour_ms: 9_000,
            ..Default::default()
        };
        assert!(io_report(Russian, &s, &r).contains("не достигали"));
        r.live = false;
        r.io.rate = None;
        let report = io_report(Russian, &s, &r);
        assert!(report.contains("20,0 кБ/с сейчас; 180,0 кБ за 9 с"));
        assert!(!report.contains("выберите PID"));
    }

    #[test]
    fn native_text_truncation_preserves_utf16_and_terminator() {
        let mut buf = [1; 3];
        write_wide(&mut buf, "Я😀");
        assert_eq!(&buf[..2], &[0x42f, 0]);
        write_wide(&mut buf, "😀Я");
        assert_eq!(&buf, &[0xd83d, 0xde00, 0]);
    }
}
