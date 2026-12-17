mod controls;
mod display;
mod path;
mod tray;

use std::cell::{Cell, OnceCell, RefCell};
use std::mem::size_of;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    ICC_LISTVIEW_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, LVN_COLUMNCLICK,
    LVN_GETDISPINFOW, LVN_GETINFOTIPW, NM_CUSTOMDRAW, NMCUSTOMDRAW, NMHDR, NMLISTVIEW,
    NMLVDISPINFOW, NMLVGETINFOTIPW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_F, VK_F5, VK_LEFT, VK_RETURN, VK_RIGHT,
    VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, HSTRING, PCWSTR, Result, w};

use crate::i18n::{Language, tr};
use crate::types::{Command, DetailRequests, ResetScope, Shared, Snapshot};
use controls::Controls;
use display::Disclosure;

const CLASS: PCWSTR = w!("Disklexia.MainWindow");
const SNAPSHOT_READY: u32 = WM_APP + 1;
const TRAY_MESSAGE: u32 = WM_APP + 2;
const DISCLOSE_PROCESS: u32 = WM_APP + 3;
const RESET_MENU_CLOSED: u32 = WM_APP + 4;
const ID_EXIT: usize = 101;
const ID_DISKS: usize = 103;
const ID_PATH: usize = 104;
const ID_RESET: usize = 105;
const ID_HOURLY_ONLY: usize = 106;
const ID_SEARCH: usize = 107;
const ID_LANGUAGE: usize = 108;
const RESET_ITEM_FIRST: usize = 200;
const RESET_ITEM_COUNT: usize = 5;
const REFRESH_TIMER: usize = 1;
const FRAME_INTERVAL: Duration = Duration::from_secs(1);

type ResetActions = [Option<(ResetScope, String)>; RESET_ITEM_COUNT];

struct PopupMenu(HMENU);
impl PopupMenu {
    fn new() -> Result<Self> {
        unsafe { CreatePopupMenu().map(Self) }
    }
}
impl Drop for PopupMenu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}

pub(super) fn message_box(
    hwnd: Option<HWND>,
    lang: Language,
    text: &str,
    title: &str,
    flags: MESSAGEBOX_STYLE,
) -> MESSAGEBOX_RESULT {
    unsafe {
        MessageBoxExW(
            hwnd,
            &HSTRING::from(text),
            &HSTRING::from(title),
            flags,
            lang.windows_id(),
        )
    }
}

pub fn notify(hwnd: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut _)),
            SNAPSHOT_READY,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

#[derive(Clone, Copy)]
struct Scale(i32);

impl Scale {
    fn system() -> Self {
        unsafe {
            let dc = GetDC(None);
            if dc.is_invalid() {
                return Self(96);
            }
            let dpi = GetDeviceCaps(Some(dc), LOGPIXELSX);
            ReleaseDC(None, dc);
            Self(if dpi > 0 { dpi } else { 96 })
        }
    }

    fn px(self, logical: i32) -> i32 {
        (logical * self.0 + 48) / 96
    }
}

// Win32 can synchronously reenter the parent while any child or the shell is called.
// The window borrows this stable, UI-thread-owned allocation; never borrow it mutably.
struct App {
    shared: Shared,
    commands: Sender<Command>,
    scale: Scale,
    controls: OnceCell<Controls>,
    tray: tray::Tray,
    taskbar_created: u32,
    last_frame: Cell<Option<Instant>>,
    minimized: Cell<bool>,
    timer: Cell<bool>,
    quitting: Cell<bool>,
    loop_started: Cell<bool>,
    watched: RefCell<DetailRequests>,
    reset_actions: RefCell<Option<ResetActions>>,
}

impl App {
    fn capture_cycles(&self, hwnd: HWND, ui: &Controls) {
        if let Some(keys) = ui.cycle_keys()
            && self.commands.send(Command::CaptureCycles(keys)).is_err()
        {
            let lang = ui.language();
            message_box(
                Some(hwnd),
                lang,
                tr!(lang, cycles_stopped),
                tr!(lang, title),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    fn pause_frames(&self, hwnd: HWND) {
        if self.timer.replace(false) {
            unsafe {
                let _ = KillTimer(Some(hwnd), REFRESH_TIMER);
            }
        }
    }

    fn frame(&self, hwnd: HWND, s: Arc<Snapshot>, immediate: bool) {
        let Some(ui) = self.controls.get() else {
            return;
        };
        if ui.shows(&s) {
            if immediate {
                ui.update_status(&s, self.tray.available());
            }
            return;
        }
        let now = Instant::now();
        if !immediate && let Some(last) = self.last_frame.get() {
            let remaining = FRAME_INTERVAL.saturating_sub(now.duration_since(last));
            if !remaining.is_zero() {
                if !self.timer.get() {
                    let ms = remaining.as_nanos().div_ceil(1_000_000) as u32;
                    self.timer
                        .set(unsafe { SetTimer(Some(hwnd), REFRESH_TIMER, ms, None) } != 0);
                }
                return;
            }
        }
        self.pause_frames(hwnd);
        self.last_frame.set(Some(now));
        ui.render(s, self.tray.available());
        self.sync_details(hwnd, true);
    }

    fn sync_details(&self, hwnd: HWND, visible: bool) {
        let Some(ui) = self.controls.get() else {
            return;
        };
        let next = if visible {
            ui.requests()
        } else {
            DetailRequests::new()
        };
        if *self.watched.borrow() == next {
            return;
        }
        if !visible {
            ui.restart_details();
        }
        self.watched.replace(next.clone());
        if self.commands.send(Command::WatchProcesses(next)).is_err() && visible {
            let lang = ui.language();
            message_box(
                Some(hwnd),
                lang,
                tr!(lang, details_stopped),
                tr!(lang, title),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    fn visible(hwnd: HWND) -> bool {
        unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
    }

    fn update(&self, hwnd: HWND, force_tray: bool, immediate_frame: bool) {
        let Some(ui) = self.controls.get() else {
            return;
        };
        if self.quitting.get() {
            return;
        }
        let s = self.shared.take();
        let usable = self.tray.sync(hwnd, ui.language(), &s, force_tray);
        let reveal = !usable && !unsafe { IsWindowVisible(hwnd) }.as_bool();
        if reveal {
            self.reveal(hwnd);
        }
        if Self::visible(hwnd) {
            self.frame(hwnd, s, immediate_frame || reveal);
        }
    }

    fn reveal(&self, hwnd: HWND) {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }

    fn open(&self, hwnd: HWND) {
        let reopening = !Self::visible(hwnd);
        self.reveal(hwnd);
        self.update(hwnd, false, reopening);
        self.sync_details(hwnd, Self::visible(hwnd));
    }

    fn close_to_tray(&self, hwnd: HWND) {
        let Some(ui) = self.controls.get() else {
            return;
        };
        let s = self.shared.take();
        // Reconfirm the icon before hiding, even if Explorer died between broadcasts.
        if self.tray.sync(hwnd, ui.language(), &s, true) {
            self.pause_frames(hwnd);
            self.sync_details(hwnd, false);
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        } else {
            self.reveal(hwnd);
            self.update(hwnd, false, true);
        }
    }

    fn show_path(&self, hwnd: HWND, ui: &Controls) {
        let lang = ui.language();
        let text = match ui.selected_pid() {
            None => tr!(lang, select_live).to_owned(),
            Some(pid) => match path::current_image(pid) {
                Ok(path) => tr!(lang, path_result, pid, path),
                Err(e) => tr!(lang, path_error, pid, e),
            },
        };
        message_box(
            Some(hwnd),
            lang,
            &text,
            tr!(lang, path_title),
            MB_OK | MB_ICONINFORMATION,
        );
    }

    fn show_reset_menu(&self, hwnd: HWND, ui: &Controls) -> Result<()> {
        if self.reset_actions.borrow().is_some() {
            return Ok(());
        }
        let lang = ui.language();
        let disk = ui.history_disk();
        // A modal menu can dispatch new snapshots. Keep the process selected at invocation.
        let process = ui.selected_process();
        let confirm = |name: &str| tr!(lang, reset_confirm_metric, name);
        let disk_item = |label, scope| {
            (
                label,
                disk.as_ref()
                    .map(|disk| (scope, confirm(&format!("{label} ({disk})")))),
            )
        };
        let options = [
            (
                tr!(lang, reset_all),
                Some((ResetScope::All, tr!(lang, reset_confirm_all).into())),
            ),
            disk_item(tr!(lang, disk_read), ResetScope::DiskRead),
            disk_item(tr!(lang, disk_write), ResetScope::DiskWrite),
            (
                tr!(lang, net_send),
                Some((ResetScope::NetworkSent, confirm(tr!(lang, net_send)))),
            ),
            (
                tr!(lang, reset_process),
                process.map(|(key, name)| {
                    (
                        ResetScope::Process(key),
                        confirm(&format!("{name} (PID {})", key.0)),
                    )
                }),
            ),
        ];
        let menu = PopupMenu::new()?;
        unsafe {
            for (index, (label, action)) in options.iter().enumerate() {
                let state = if action.is_some() {
                    MF_ENABLED
                } else {
                    MF_GRAYED
                };
                AppendMenuW(
                    menu.0,
                    MF_STRING | state,
                    RESET_ITEM_FIRST + index,
                    &HSTRING::from(*label),
                )?;
            }
            let mut rect = RECT::default();
            GetWindowRect(ui.reset, &mut rect)?;
            // Without TPM_RETURNCMD, dismissing the menu is not a tracking failure.
            self.reset_actions
                .replace(Some(options.map(|(_, action)| action)));
            let result = TrackPopupMenu(
                menu.0,
                TPM_LEFTBUTTON,
                rect.left,
                rect.bottom,
                None,
                hwnd,
                None,
            )
            .ok()
            // Windows queues the selected WM_COMMAND before this cleanup message.
            .and_then(|()| PostMessageW(Some(hwnd), RESET_MENU_CLOSED, WPARAM(0), LPARAM(0)));
            if result.is_err() {
                self.reset_actions.take();
            }
            result
        }
    }

    fn confirm_reset(&self, hwnd: HWND, lang: Language, index: usize) -> Result<()> {
        let (scope, mut text) = self
            .reset_actions
            .take()
            .and_then(|actions| actions.into_iter().nth(index).flatten())
            .ok_or_else(|| Error::new(E_FAIL, tr!(lang, reset_unavailable)))?;
        if matches!(scope, ResetScope::All | ResetScope::DiskWrite) {
            text.push_str(tr!(lang, reset_warning));
        }
        match message_box(
            Some(hwnd),
            lang,
            &text,
            tr!(lang, reset_title),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
        ) {
            IDYES => self
                .commands
                .send(Command::ResetHistory(scope))
                .map_err(|_| Error::new(E_FAIL, tr!(lang, reset_stopped))),
            IDNO => Ok(()),
            result if result.0 == 0 => {
                let error = Error::from_thread();
                Err(Error::new(
                    error.code(),
                    tr!(lang, reset_confirm_failed, error),
                ))
            }
            _ => Err(Error::new(E_FAIL, tr!(lang, reset_unavailable))),
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(l.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as _);
        }
        let Some(app) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const App).as_ref() else {
            return DefWindowProcW(hwnd, msg, w, l);
        };
        if msg != 0 && msg == app.taskbar_created {
            app.tray.lost();
            app.update(hwnd, true, true);
            return LRESULT(0);
        }
        match msg {
            WM_GETMINMAXINFO => {
                let constraints = &mut *(l.0 as *mut MINMAXINFO);
                constraints.ptMinTrackSize = POINT {
                    x: app.scale.px(690),
                    y: app.scale.px(470),
                };
            }
            WM_NOTIFYFORMAT => return LRESULT(NFR_UNICODE as isize),
            DISCLOSE_PROCESS => {
                if let Some(ui) = app.controls.get()
                    && ui.disclose(Some(w.0), Disclosure::Toggle)
                {
                    app.sync_details(hwnd, App::visible(hwnd));
                    return LRESULT(1);
                }
            }
            WM_NOTIFY if l.0 != 0 => {
                if let Some(ui) = app.controls.get() {
                    let hdr = &*(l.0 as *const NMHDR);
                    match hdr.code {
                        LVN_GETDISPINFOW => ui.provide_text(&mut *(l.0 as *mut NMLVDISPINFOW)),
                        LVN_COLUMNCLICK => {
                            if ui.sort_processes(&*(l.0 as *const NMLISTVIEW)) {
                                app.capture_cycles(hwnd, ui);
                            }
                        }
                        NM_CUSTOMDRAW if hdr.hwndFrom == ui.processes => {
                            return LRESULT(
                                ui.draw_process_item(&*(l.0 as *const NMCUSTOMDRAW)) as isize
                            );
                        }
                        LVN_GETINFOTIPW if hdr.hwndFrom == ui.processes => {
                            ui.detail_tip(&mut *(l.0 as *mut NMLVGETINFOTIPW))
                        }
                        _ => (),
                    }
                }
            }
            WM_SIZE => {
                let minimized = w.0 as u32 == SIZE_MINIMIZED;
                let was_minimized = app.minimized.replace(minimized);
                if minimized {
                    app.pause_frames(hwnd);
                    app.sync_details(hwnd, false);
                } else if let Some(ui) = app.controls.get() {
                    ui.layout(hwnd, app.scale);
                    if was_minimized && App::visible(hwnd) {
                        app.update(hwnd, false, true);
                        app.sync_details(hwnd, true);
                    }
                }
            }
            WM_SHOWWINDOW => {
                if w.0 == 0 {
                    app.pause_frames(hwnd);
                    app.sync_details(hwnd, false);
                } else if !app.minimized.get() {
                    app.sync_details(hwnd, true);
                }
            }
            SNAPSHOT_READY => app.update(hwnd, false, false),
            RESET_MENU_CLOSED => {
                app.reset_actions.take();
            }
            WM_TIMER if w.0 == REFRESH_TIMER => {
                if app.timer.get() {
                    app.pause_frames(hwnd);
                    app.update(hwnd, false, false);
                }
            }
            WM_POWERBROADCAST => {
                if matches!(
                    w.0 as u32,
                    PBT_APMRESUMEAUTOMATIC
                        | PBT_APMRESUMESUSPEND
                        | PBT_APMRESUMESTANDBY
                        | PBT_APMRESUMECRITICAL
                ) {
                    let _ = app.commands.send(Command::ResetBaseline);
                }
                return LRESULT(1);
            }
            TRAY_MESSAGE => {
                let Some(ui) = app.controls.get() else {
                    return LRESULT(0);
                };
                let action = match app.tray.action(w, l) {
                    Some(tray::Action::Menu(p)) => match tray::menu(hwnd, ui.language(), p) {
                        Ok(action) => action,
                        Err(_) => Some(tray::Action::Open),
                    },
                    action => action,
                };
                match action {
                    Some(tray::Action::Open) => app.open(hwnd),
                    Some(tray::Action::Exit) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => (),
                }
            }
            WM_COMMAND => {
                let id = w.0 & 0xffff;
                let code = (w.0 >> 16) as u32;
                match (id, code) {
                    (ID_EXIT, BN_CLICKED) => {
                        let _ = DestroyWindow(hwnd);
                    }
                    (ID_PATH, BN_CLICKED) => {
                        if let Some(ui) = app.controls.get() {
                            app.show_path(hwnd, ui);
                        }
                    }
                    (ID_RESET, BN_CLICKED) if l.0 != 0 => {
                        if let Some(ui) = app.controls.get()
                            && let Err(error) = app.show_reset_menu(hwnd, ui)
                        {
                            let lang = ui.language();
                            message_box(
                                Some(hwnd),
                                lang,
                                &tr!(lang, reset_menu_failed, error),
                                tr!(lang, reset_title),
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                    (id, 0)
                        if l.0 == 0
                            && (RESET_ITEM_FIRST..RESET_ITEM_FIRST + RESET_ITEM_COUNT)
                                .contains(&id) =>
                    {
                        if let Some(ui) = app.controls.get()
                            && let Err(error) =
                                app.confirm_reset(hwnd, ui.language(), id - RESET_ITEM_FIRST)
                        {
                            let lang = ui.language();
                            message_box(
                                Some(hwnd),
                                lang,
                                &tr!(lang, reset_failed, error),
                                tr!(lang, reset_title),
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                    (ID_SEARCH, EN_CHANGE) => {
                        if let Some(ui) = app.controls.get() {
                            ui.filter_processes();
                            app.sync_details(hwnd, App::visible(hwnd));
                        }
                    }
                    (ID_DISKS, CBN_SELCHANGE) => {
                        if let Some(ui) = app.controls.get()
                            && let Some(name) = ui.selected_disk()
                        {
                            let _ = app.commands.send(Command::SelectDisk(name));
                        }
                    }
                    (ID_LANGUAGE, CBN_SELCHANGE) => {
                        if let Some(ui) = app.controls.get()
                            && let Some(choice) = ui.selected_language()
                        {
                            let lang = choice.resolve(Language::system());
                            match ui.set_language(hwnd, lang, choice) {
                                Ok(()) => app.update(hwnd, true, true),
                                Err(e) => {
                                    message_box(
                                        Some(hwnd),
                                        lang,
                                        &e.to_string(),
                                        tr!(lang, title),
                                        MB_OK | MB_ICONERROR,
                                    );
                                }
                            }
                        }
                    }
                    (ID_HOURLY_ONLY, BN_CLICKED) => {
                        if let Some(ui) = app.controls.get() {
                            let enabled = ui.hourly_only();
                            if app
                                .commands
                                .send(Command::HourlyDiskAlertsOnly(enabled))
                                .is_err()
                            {
                                ui.set_hourly_only(!enabled);
                                let lang = ui.language();
                                message_box(
                                    Some(hwnd),
                                    lang,
                                    tr!(lang, alerts_stopped),
                                    tr!(lang, title),
                                    MB_OK | MB_ICONERROR,
                                );
                            }
                        }
                    }
                    (2, 0) if l.0 == 0 => app.close_to_tray(hwnd), // IsDialogMessage: Escape / IDCANCEL.
                    _ => return DefWindowProcW(hwnd, msg, w, l),
                }
            }
            WM_CLOSE => app.close_to_tray(hwnd),
            WM_ENDSESSION if w.0 != 0 => {
                let _ = DestroyWindow(hwnd);
            }
            WM_DESTROY => {
                app.quitting.set(true);
                app.pause_frames(hwnd);
                app.tray.remove(hwnd);
                if app.loop_started.get() {
                    PostQuitMessage(0);
                }
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, msg, w, l);
            }
            _ => return DefWindowProcW(hwnd, msg, w, l),
        }
        LRESULT(0)
    }
}

struct StopWorker(Sender<Command>);
impl Drop for StopWorker {
    fn drop(&mut self) {
        let _ = self.0.send(Command::Stop);
    }
}

struct Class(HINSTANCE);
impl Drop for Class {
    fn drop(&mut self) {
        unsafe {
            let _ = UnregisterClassW(CLASS, Some(self.0));
        }
    }
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.0)).as_bool() {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

pub fn run(
    language: Language,
    shared: Shared,
    commands: Sender<Command>,
    ready: impl FnOnce(isize),
) -> Result<()> {
    let _stop = StopWorker(commands.clone());
    unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES,
        })
        .ok()?;
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            hIcon: LoadIconW(None, IDI_APPLICATION)?,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(Error::from_thread());
        }
        let _class = Class(instance);
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        if taskbar_created == 0 {
            return Err(Error::from_thread());
        }
        let scale = Scale::system();
        let app = Box::new(App {
            shared,
            commands,
            scale,
            controls: OnceCell::new(),
            tray: Default::default(),
            taskbar_created,
            last_frame: Cell::new(None),
            minimized: Cell::new(false),
            timer: Cell::new(false),
            quitting: Cell::new(false),
            loop_started: Cell::new(false),
            watched: Default::default(),
            reset_actions: Default::default(),
        });
        let mut area = RECT::default();
        // Went with a standard window size of 1320×910 px so all the controls and tables fit on screen.
        let (mut width, mut height) = (scale.px(1320), scale.px(910));
        if SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut area).cast()),
            Default::default(),
        )
        .is_ok()
        {
            width = width.min(area.right - area.left);
            height = height.min(area.bottom - area.top);
        }
        let window = Window(CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            &HSTRING::from(tr!(language, title)),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            width,
            height,
            None,
            None,
            Some(instance),
            Some((&raw const *app).cast()),
        )?);
        let hwnd = window.0;
        let ui = Controls::new(hwnd, instance, scale, language)?;
        ui.layout(hwnd, scale);
        let _ = app.controls.set(ui);
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        app.update(hwnd, true, true);
        if let Some(ui) = app.controls.get() {
            let _ = SetFocus(Some(ui.disks));
        }
        app.loop_started.set(true);
        ready(hwnd.0 as isize);

        let mut msg = MSG::default();
        loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                -1 => return Err(Error::from_thread()),
                0 => return Ok(()),
                _ => {
                    if msg.message == WM_KEYDOWN
                        && let Some(ui) = app.controls.get()
                    {
                        if msg.wParam.0 == usize::from(VK_F5.0) {
                            if msg.lParam.0 & (1 << 30) == 0 {
                                app.capture_cycles(hwnd, ui);
                            }
                            continue;
                        }
                        if msg.wParam.0 == usize::from(VK_F.0)
                            && GetKeyState(i32::from(VK_CONTROL.0)) < 0
                        {
                            let _ = SetFocus(Some(ui.search));
                            controls::send(
                                ui.search,
                                windows::Win32::UI::Controls::EM_SETSEL,
                                0,
                                -1,
                            );
                            continue;
                        }
                        if msg.hwnd == ui.search
                            && msg.wParam.0 == usize::from(VK_ESCAPE.0)
                            && GetWindowTextLengthW(ui.search) > 0
                        {
                            let _ = SetWindowTextW(ui.search, w!(""));
                            continue;
                        }
                    }
                    if msg.message == WM_KEYDOWN
                        && let Some(ui) = app.controls.get()
                        && msg.hwnd == ui.processes
                    {
                        let action = match msg.wParam.0 as u16 {
                            k if k == VK_RIGHT.0 => Some(Disclosure::Open),
                            k if k == VK_LEFT.0 => Some(Disclosure::Close),
                            k if k == VK_RETURN.0 || k == VK_SPACE.0 => Some(Disclosure::Toggle),
                            _ => None,
                        };
                        if let Some(action) = action {
                            if msg.lParam.0 & (1 << 30) == 0 && ui.disclose(None, action) {
                                app.sync_details(hwnd, true);
                            }
                            continue;
                        }
                    }
                    if !(WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message)
                        || !IsDialogMessageW(hwnd, &msg).as_bool()
                    {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
    }
}
