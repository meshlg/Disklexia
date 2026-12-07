use crate::types::{Notice, ProcRaw};
use std::{
    collections::HashMap,
    slice,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{ERROR_INVALID_DATA, ERROR_MORE_DATA},
    System::Services::{
        ENUM_SERVICE_STATUS_PROCESSW, EnumServicesStatusExW, OpenSCManagerW, SC_ENUM_PROCESS_INFO,
        SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ACTIVE, SERVICE_CONTINUE_PENDING,
        SERVICE_PAUSE_PENDING, SERVICE_PAUSED, SERVICE_RUNNING, SERVICE_WIN32,
    },
};
use windows::core::{Error, Owned, PCWSTR, Result};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const ENUM_BUFFER_BYTES: usize = 256 * 1024;
type ServiceNames = HashMap<u32, Vec<String>>;

#[derive(Default)]
pub(super) struct Services {
    next_refresh: Option<Instant>,
    labels: HashMap<(u32, u64), Arc<str>>,
    note: Option<Notice>,
}

impl Services {
    pub(super) fn annotate(&mut self, processes: &mut [ProcRaw]) -> Option<&Notice> {
        let now = Instant::now();
        if !processes.is_empty() && self.next_refresh.is_none_or(|next| now >= next) {
            self.next_refresh = Some(now + REFRESH_INTERVAL);
            self.replace_labels(processes, active_service_names());
        }
        for process in processes {
            process.services = self.labels.get(&(process.pid, process.started)).cloned();
        }
        self.note.as_ref()
    }

    fn replace_labels(&mut self, processes: &[ProcRaw], services: Result<ServiceNames>) {
        self.labels.clear();
        self.note = match services {
            Ok(mut by_pid) => {
                self.labels.extend(processes.iter().filter_map(|process| {
                    let mut names = by_pid.remove(&process.pid)?;
                    names.sort_unstable();
                    names.dedup();
                    Some(((process.pid, process.started), Arc::from(names.join(", "))))
                }));
                None
            }
            Err(error) => Some(Notice::ServicesUnavailable(error.to_string())),
        };
    }
}

fn active_service_names() -> Result<ServiceNames> {
    let scm = unsafe {
        Owned::new(OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_ENUMERATE_SERVICE,
        )?)
    };
    // The SCM writes aligned records followed by their UTF-16 strings.
    let mut storage = vec![0usize; ENUM_BUFFER_BYTES / size_of::<usize>()];
    let buffer =
        unsafe { slice::from_raw_parts_mut(storage.as_mut_ptr().cast(), ENUM_BUFFER_BYTES) };
    let mut by_pid = ServiceNames::new();
    let mut resume = 0;
    loop {
        let previous_resume = resume;
        let mut bytes_needed = 0;
        let mut count = 0;
        let result = unsafe {
            EnumServicesStatusExW(
                *scm,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_ACTIVE,
                Some(buffer),
                &mut bytes_needed,
                &mut count,
                Some(&mut resume),
                PCWSTR::null(),
            )
        };
        let more = match result {
            Ok(()) => false,
            Err(error)
                if error.code() == ERROR_MORE_DATA.to_hresult()
                    && count != 0
                    && resume != 0
                    && resume != previous_resume =>
            {
                true
            }
            Err(error) => return Err(error),
        };
        if count as usize > buffer.len() / size_of::<ENUM_SERVICE_STATUS_PROCESSW>() {
            return Err(Error::from_hresult(ERROR_INVALID_DATA.to_hresult()));
        }
        let records: &[ENUM_SERVICE_STATUS_PROCESSW] =
            unsafe { slice::from_raw_parts(buffer.as_ptr().cast(), count as usize) };
        for record in records {
            let status = &record.ServiceStatusProcess;
            if status.dwProcessId == 0
                || record.lpServiceName.is_null()
                || !matches!(
                    status.dwCurrentState,
                    SERVICE_RUNNING
                        | SERVICE_PAUSED
                        | SERVICE_PAUSE_PENDING
                        | SERVICE_CONTINUE_PENDING
                )
            {
                continue;
            }
            let name = String::from_utf16_lossy(unsafe { record.lpServiceName.as_wide() });
            by_pid.entry(status.dwProcessId).or_default().push(name);
        }
        if !more {
            return Ok(by_pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_services_stay_with_the_observed_process_instance() {
        let mut processes = [ProcRaw {
            pid: 42,
            started: 1,
            name: "svchost".into(),
            services: None,
            writes: 0,
            creator_pid: None,
        }];
        let mut services = Services {
            next_refresh: Some(Instant::now() + REFRESH_INTERVAL),
            ..Default::default()
        };
        services.replace_labels(
            &processes,
            Ok(HashMap::from([(42, vec!["Zeta".into(), "Alpha".into()])])),
        );
        services.annotate(&mut processes);
        assert_eq!(processes[0].services.as_deref(), Some("Alpha, Zeta"));

        processes[0].started = 2;
        services.annotate(&mut processes);
        assert!(processes[0].services.is_none());
    }

    #[test]
    #[ignore = "requires access to the local Windows Service Control Manager"]
    fn live_lookup_finds_active_services() {
        assert!(!active_service_names().unwrap().is_empty());
    }
}
