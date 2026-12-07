use std::cell::{Cell, RefCell};
use std::mem::size_of;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::{Shell::*, WindowsAndMessaging::*};
use windows::core::{PCWSTR, Result, w};

use super::display::write_wide;
use super::{ID_EXIT, TRAY_MESSAGE};
use crate::types::{DiskWriteStatus, Snapshot};

const ICON_ID: u32 = 1;
const ID_OPEN: usize = 102;
const KEY_SELECT: u32 = NIN_SELECT | NINF_KEY;

#[derive(Clone, Copy, PartialEq, Eq)]
struct State {
    disk: DiskWriteStatus,
    observer: bool,
}

impl State {
    fn from(s: &Snapshot) -> Self {
        Self {
            disk: s.disk_status,
            observer: s.observer_alert,
        }
    }

    fn icon(self) -> PCWSTR {
        match self.disk {
            DiskWriteStatus::OverHour => IDI_ERROR,
            DiskWriteStatus::OverTenMinutes => IDI_WARNING,
            _ if self.observer => IDI_WARNING,
            DiskWriteStatus::Waiting | DiskWriteStatus::Unavailable => IDI_QUESTION,
            DiskWriteStatus::WithinLimits => IDI_APPLICATION,
        }
    }

    fn tooltip(self, name: Option<&str>) -> String {
        let disk = match self.disk {
            DiskWriteStatus::Waiting => "ожидание отсчётов диска",
            DiskWriteStatus::Unavailable => "нет текущих данных о записи на диск",
            DiskWriteStatus::WithinLimits => "запись на диск в пределах порогов",
            DiskWriteStatus::OverTenMinutes => "запись на диск > 100 МБ за 10 мин",
            DiskWriteStatus::OverHour => "запись на диск > 1 ГБ за час",
        };
        let observer = if self.observer {
            " · предупреждение наблюдателя"
        } else {
            ""
        };
        let mut tip = format!("Disklexia: {disk}{observer}");
        if let Some(name) = name {
            tip.push_str("\nФизический диск: ");
            tip.push_str(name);
        }
        tip
    }
}

#[derive(Default)]
pub(super) struct Tray {
    // Cache attempted states too: no shell polling on every worker notification.
    last: RefCell<Option<(State, Option<String>)>>,
    installed: Cell<bool>,
    version4: Cell<bool>,
}

pub(super) enum Action {
    Open,
    Menu(POINT),
    Exit,
}

impl Tray {
    pub(super) fn available(&self) -> bool {
        self.installed.get()
    }

    fn data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    pub(super) fn sync(&self, hwnd: HWND, s: &Snapshot, force: bool) -> bool {
        let state = State::from(s);
        if !force
            && self
                .last
                .borrow()
                .as_ref()
                .is_some_and(|(old, name)| *old == state && *name == s.selected)
        {
            return self.available();
        }
        self.last.replace(Some((state, s.selected.clone())));
        let mut data = Self::data(hwnd);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = TRAY_MESSAGE;
        let Ok(icon) = (unsafe { LoadIconW(None, state.icon()) }) else {
            self.remove(hwnd);
            return false;
        };
        data.hIcon = icon; // Shared system icon; the caller must not destroy it.
        let mut tip = [0; 128];
        write_wide(&mut tip, &state.tooltip(s.selected.as_deref()));
        data.szTip = tip;
        unsafe {
            if self.available() && Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() {
                return true;
            }
            let added = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
            self.installed.set(added);
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            self.version4
                .set(added && Shell_NotifyIconW(NIM_SETVERSION, &data).as_bool());
            added
        }
    }

    pub(super) fn lost(&self) {
        self.installed.set(false);
        self.version4.set(false);
        self.last.take();
    }

    pub(super) fn remove(&self, hwnd: HWND) {
        if self.installed.replace(false) {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &Self::data(hwnd));
            }
        }
    }

    pub(super) fn action(&self, w: WPARAM, l: LPARAM) -> Option<Action> {
        if !self.available() {
            return None;
        }
        let event = l.0 as u32 & 0xffff;
        let v4 = self.version4.get();
        if (v4 && (l.0 as u32 >> 16) != ICON_ID) || (!v4 && w.0 != ICON_ID as usize) {
            return None;
        }
        match event {
            NIN_SELECT | KEY_SELECT => Some(Action::Open),
            WM_LBUTTONUP if !v4 => Some(Action::Open),
            msg if msg == WM_CONTEXTMENU || (!v4 && msg == WM_RBUTTONUP) => {
                let mut p = POINT {
                    x: w.0 as i16 as i32,
                    y: (w.0 >> 16) as i16 as i32,
                };
                if !v4 || (p.x == -1 && p.y == -1) {
                    unsafe {
                        let _ = GetCursorPos(&mut p);
                    }
                }
                Some(Action::Menu(p))
            }
            _ => None,
        }
    }
}

pub(super) fn menu(hwnd: HWND, p: POINT) -> Result<Option<Action>> {
    struct Menu(HMENU);
    impl Drop for Menu {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
    unsafe {
        let menu = Menu(CreatePopupMenu()?);
        AppendMenuW(menu.0, MF_STRING, ID_OPEN, w!("&Открыть Disklexia"))?;
        AppendMenuW(menu.0, MF_STRING, ID_EXIT, w!("В&ыход"))?;
        let _ = SetMenuDefaultItem(menu.0, ID_OPEN as u32, 0);
        let _ = SetForegroundWindow(hwnd);
        let id = TrackPopupMenu(
            menu.0,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            p.x,
            p.y,
            None,
            hwnd,
            None,
        )
        .0 as usize;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        Ok(match id {
            ID_OPEN => Some(Action::Open),
            ID_EXIT => Some(Action::Exit),
            _ => {
                let _ = Shell_NotifyIconW(NIM_SETFOCUS, &Tray::data(hwnd));
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_activation_matches_only_the_registered_icon() {
        let tray = Tray::default();
        tray.installed.set(true);
        tray.version4.set(true);
        let select = LPARAM(((ICON_ID << 16) | NIN_SELECT) as isize);
        assert!(matches!(tray.action(WPARAM(0), select), Some(Action::Open)));
        assert!(
            tray.action(WPARAM(0), LPARAM(NIN_SELECT as isize))
                .is_none()
        );
        tray.version4.set(false);
        assert!(matches!(
            tray.action(WPARAM(ICON_ID as usize), LPARAM(WM_LBUTTONUP as isize)),
            Some(Action::Open)
        ));
        tray.lost();
        assert!(
            tray.action(WPARAM(ICON_ID as usize), LPARAM(WM_LBUTTONUP as isize))
                .is_none()
        );
    }

    #[test]
    fn tooltip_keeps_disk_and_observer_warnings_independent() {
        let mut s = Snapshot {
            observer_alert: true,
            ..Snapshot::default()
        };
        let missing = State::from(&s);
        assert!(missing.tooltip(None).contains("ожидание отсчётов"));
        assert!(missing.tooltip(None).contains("наблюдателя"));
        s.disk_status = DiskWriteStatus::OverHour;
        let both = State::from(&s);
        assert!(
            both.icon() == IDI_ERROR && both.tooltip(None).contains("запись на диск > 1 ГБ за час")
        );
        assert!(both.tooltip(None).contains("наблюдателя"));
    }
}
