use super::*;
use std::{thread, time::Duration};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[test]
fn network_send_excludes_virtual_filter_and_loopback_interfaces() {
    use windows::Win32::NetworkManagement::{IpHelper::MIB_IF_ROW2_0, Ndis::NET_LUID_LH};
    let interface = |id, flags, kind| MIB_IF_ROW2 {
        InterfaceLuid: NET_LUID_LH { Value: id },
        Type: kind,
        InterfaceAndOperStatusFlags: MIB_IF_ROW2_0 { _bitfield: flags },
        OutOctets: 10 * id,
        InOctets: 900,
        ..Default::default()
    };
    let rows = [
        interface(1, 1, 6),
        interface(2, 5, 71),
        interface(3, 0, 6),
        interface(4, 3, 6),
        interface(5, 1, IF_TYPE_SOFTWARE_LOOPBACK),
    ];
    assert_eq!(hardware_sent(&rows), BTreeMap::from([(1, 10), (2, 20)]));
}

#[test]
fn disks_join_by_instance_and_keep_missing_directions() {
    let names = ["0", "1 C:", "2", "_Всего"].map(wide);
    let [a, b, c, aggregate] = names.each_ref().map(Vec::as_slice);
    let joined = pdh::join([
        vec![(a, Some(19)), (b, None), (aggregate, Some(900))],
        vec![(c, Some(0)), (aggregate, Some(990)), (b, Some(23))],
    ]);
    let mut error = None;
    let mut rows = disk_rows(joined, &mut error);
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(rows.len(), 3);
    assert_eq!((rows[0].read, rows[0].write), (Some(19), None));
    assert_eq!((rows[1].read, rows[1].write), (None, Some(23)));
    assert_eq!((rows[2].read, rows[2].write), (None, Some(0)));
    assert!(error.is_some());
}

#[test]
fn process_identity_uses_all_three_columns_not_array_order_or_image_name() {
    let instances = [
        "service:37",
        "service:81",
        "System:4",
        "old:33",
        "_Всего",
        "Idle:0",
        "mixed:51",
    ]
    .map(wide);
    let [a, b, system, missing, aggregate, idle, mixed] = instances.each_ref().map(Vec::as_slice);
    let joined = pdh::join([
        vec![
            (a, Some(37)),
            (mixed, Some(15)),
            (b, Some(81)),
            (aggregate, Some(0)),
            (missing, Some(33)),
            (system, Some(4)),
            (idle, Some(0)),
        ],
        vec![
            (b, Some(1005)),
            (system, Some(2)),
            (idle, Some(2)),
            (a, Some(991)),
            (aggregate, Some(0)),
            (mixed, Some(1030)),
        ],
        vec![
            (missing, Some(21)),
            (aggregate, Some(999)),
            (a, Some(11)),
            (idle, Some(0)),
            (system, Some(40)),
            (b, Some(12)),
            (mixed, Some(10)),
        ],
    ]);
    let mut names = Names::default();
    let mut error = None;
    let mut rows = process_rows(joined, &mut names, &mut error);
    assert!(error.is_some());
    rows.sort_by_key(|p| p.pid);
    let values: Vec<_> = rows
        .iter()
        .map(|p| (p.pid, p.started, p.writes, &*p.name))
        .collect();
    assert_eq!(
        values,
        [
            (4, 2, 40, "System"),
            (37, 991, 11, "service"),
            (81, 1005, 12, "service")
        ]
    );
    assert!(Arc::ptr_eq(&rows[1].name, &rows[2].name));
    let next = process_rows(
        HashMap::from([(a, ([Some(37), Some(1870), Some(0)], None))]),
        &mut names,
        &mut None,
    );
    assert_eq!(next[0].started, 1870);
    assert!(Arc::ptr_eq(&rows[1].name, &next[0].name));
    assert_eq!(names.0.len(), 1);
}

#[test]
#[ignore = "requires accessible Windows 11 PhysicalDisk and Process V2 performance providers"]
fn live_local_disk_and_own_process_survive_process_provider_failure() {
    let mut sampler = Sampler::new();
    let first = sampler.sample();
    let disk = first
        .disks
        .iter()
        .find(|d| d.read.is_some() && d.write.is_some())
        .unwrap_or_else(|| panic!("no valid disk pair: {:?}", first.disk_error));
    let own = first
        .processes
        .iter()
        .find(|p| p.pid == std::process::id())
        .unwrap_or_else(|| panic!("no test-process row: {:?}", first.process_error));
    assert!(first.observer.private_bytes.is_some_and(|bytes| bytes > 0));
    assert!(first.observer.cpu_count > 0 && first.observer.cpu_time_100ns.is_some());
    assert!(
        first
            .observer
            .write_bytes
            .is_some_and(|bytes| bytes >= own.writes)
    );
    let valid = std::mem::replace(
        &mut sampler.processes,
        Query::new(
            "Test",
            [
                ("Process ID", w!(r"\Process V2(*)\Process ID")),
                ("Elapsed Time", w!(r"\Process V2(*)\Elapsed Time")),
                (
                    "Unavailable",
                    w!(r"\Process V2(*)\Disklexia missing test counter"),
                ),
            ],
        ),
    );
    thread::sleep(Duration::from_millis(1050));
    let partial = sampler.sample();
    assert!(partial.process_error.is_some() && partial.processes.is_empty());
    let next = partial
        .disks
        .iter()
        .find(|d| d.name == disk.name)
        .expect("disk disappeared");
    assert!(next.read >= disk.read && next.write >= disk.write);
    assert!(partial.observer.cpu_time_100ns >= first.observer.cpu_time_100ns);
    assert!(partial.observer.write_bytes >= first.observer.write_bytes);
    sampler.processes = valid;
    let recovered = sampler.sample();
    assert!(
        recovered
            .processes
            .iter()
            .any(|p| p.pid == own.pid && p.started == own.started && p.writes >= own.writes),
        "no consistent second own-process row: {:?}",
        recovered.process_error
    );
}

#[test]
#[ignore = "requires the Windows 11 Process V2 performance provider"]
fn live_expansion_only_samples_the_open_process_and_finds_its_direct_child() {
    use std::{
        process::{Command, Stdio},
        time::Instant,
    };
    let mut sampler = Sampler::new();
    let raw = sampler.sample();
    assert!(raw.details.is_empty() && raw.processes.iter().all(|p| p.creator_pid.is_none()));
    let own = raw
        .processes
        .iter()
        .find(|p| p.pid == std::process::id())
        .unwrap();
    let key = (own.pid, own.started);
    sampler.watch(DetailRequests::from([(key, Instant::now())]));
    // Keep a child alive deterministically while the provider takes its snapshot.
    let mut child = Command::new(std::env::var_os("ComSpec").unwrap())
        .args(["/d", "/q"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let raw = sampler.sample();
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(status.success());
    assert_eq!(raw.details.len(), 1);
    let first = &raw.details[&key];
    let cpu = first.cpu.as_ref().unwrap();
    assert!(cpu.cycles > 0 && cpu.cycles_per_second.is_none());
    assert!(
        first.children.iter().any(|(key, _)| key.0 == child.id()),
        "children: {:?}, note: {:?}",
        first.children,
        first.children_note
    );
    let next = sampler.sample();
    assert!(
        next.details[&key]
            .cpu
            .as_ref()
            .unwrap()
            .core_equivalents
            .is_some()
    );
    sampler.watch(DetailRequests::new());
    sampler.request_cycles(vec![key]);
    let raw = sampler.sample();
    assert!(raw.details.is_empty() && raw.processes.iter().all(|p| p.creator_pid.is_none()));
    let captured = raw
        .cycle_snapshot
        .expect("cycle sort should work with every row collapsed");
    assert!(captured.values[&key] >= cpu.cycles);
    let next = sampler.sample().cycle_snapshot.unwrap();
    assert!(
        Arc::ptr_eq(&captured, &next),
        "no implicit refresh on the next tick"
    );
    sampler.request_cycles(vec![(key.0, key.1 - 1)]);
    let refreshed = sampler.sample().cycle_snapshot.unwrap();
    assert!(!Arc::ptr_eq(&next, &refreshed));
    assert!(refreshed.values.is_empty() && refreshed.unavailable > 0);
}
