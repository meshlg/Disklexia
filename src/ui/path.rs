use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{Owned, PWSTR, Result};

pub(super) fn current_image(pid: u32) -> Result<String> {
    let process =
        unsafe { Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?) };
    let mut path = vec![0u16; 32_768];
    let mut length = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            *process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )?;
    }
    Ok(String::from_utf16_lossy(&path[..length as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn resolves_the_running_image_but_rejects_an_invalid_pid() {
        let actual = current_image(std::process::id()).unwrap();
        let actual = Path::new(&actual);
        assert!(actual.is_absolute());
        assert_eq!(
            actual.file_name(),
            std::env::current_exe().unwrap().file_name()
        );
        assert!(current_image(0).is_err());
    }
}
