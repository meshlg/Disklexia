#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
use disklexia::types;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn collect(shared: types::Shared, rx: std::sync::mpsc::Receiver<types::Command>, window: isize) {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    let mut sampler = sampler::Sampler::new();
    let mut engine = disklexia::Engine::default();
    let origin = Instant::now();
    let mut next = origin;
    let period = Duration::from_secs(2);
    loop {
        let now = Instant::now();
        if now >= next {
            let raw = sampler.sample();
            let snapshot = engine.sample(origin.elapsed().as_millis() as u64, raw);
            if shared.publish(snapshot) {
                ui::notify(window);
            }
            next = now + period;
            if next <= Instant::now() {
                next = Instant::now() + period;
            }
        }
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(types::Command::SelectDisk(name)) => engine.select_disk(name),
            Ok(types::Command::HourlyDiskAlertsOnly(enabled)) => {
                engine.set_hourly_disk_alerts_only(enabled)
            }
            Ok(types::Command::WatchProcesses(requests)) => sampler.watch(requests),
            Ok(types::Command::CaptureCycles(keys)) => sampler.request_cycles(keys),
            Ok(types::Command::ResetBaseline) => {
                engine.reset_baseline();
                sampler.reset_details();
            }
            Ok(types::Command::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => (),
        }
    }
}

#[cfg(windows)]
fn main() {
    use std::sync::mpsc;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::{HSTRING, w};

    let shared = types::Shared::default();
    let (tx, rx) = mpsc::channel();
    let mut worker = None;
    let outcome = ui::run(shared.clone(), tx.clone(), |window| {
        let unavailable = shared.clone();
        let report = move || {
            let error = types::Snapshot {
                sampled_at: Some(std::time::Instant::now()),
                disk_status: types::DiskWriteStatus::Unavailable,
                observer: "Сбор остановлен из-за внутренней ошибки. Перезапустите наблюдатель."
                    .into(),
                observer_alert: true,
                ..Default::default()
            };
            if unavailable.publish(error) {
                ui::notify(window);
            }
        };
        let on_panic = report.clone();
        match std::thread::Builder::new()
            .name("Disklexia counters".into())
            .spawn(move || {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    collect(shared, rx, window)
                }))
                .is_err()
                {
                    on_panic();
                }
            }) {
            Ok(thread) => worker = Some(thread),
            Err(_) => report(),
        }
    });
    let _ = tx.send(types::Command::Stop);
    if let Some(thread) = worker {
        let _ = thread.join();
    }
    if let Err(error) = outcome {
        let message = HSTRING::from(format!("Не удалось открыть окно Disklexia: {error}"));
        let _ = unsafe { MessageBoxW(None, &message, w!("Disklexia"), MB_OK | MB_ICONERROR) };
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Disklexia: для наблюдения требуется Windows 11.");
}
