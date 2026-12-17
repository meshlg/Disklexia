use std::cell::RefCell;
use std::mem::size_of;
use std::sync::Arc;

use windows::Win32::Foundation::{
    COLORREF, E_FAIL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::{
    Controls::*,
    Input::KeyboardAndMouse::SetFocus,
    Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
    WindowsAndMessaging::*,
};
use windows::core::{Error, HSTRING, PWSTR, Result, w};

use super::{
    DISCLOSE_PROCESS, ID_DISKS, ID_EXIT, ID_HOURLY_ONLY, ID_LANGUAGE, ID_PATH, ID_RESET, ID_SEARCH,
    Scale, display,
};
use crate::i18n::{Language, LanguageChoice, tr};
use crate::types::{DetailRequests, ProcessKey, Snapshot};
use display::{CYCLES_COLUMN, Disclosure, ProcessSort, ProcessTable};

pub(super) fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}

// Handle the disclosure cell before the list starts its native selection/drag gesture.
unsafe extern "system" fn process_input(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    parent: usize,
) -> LRESULT {
    unsafe {
        if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
            let mut hit = LVHITTESTINFO {
                pt: POINT {
                    x: l.0 as i16 as i32,
                    y: (l.0 >> 16) as i16 as i32,
                },
                ..Default::default()
            };
            let row = send(hwnd, LVM_SUBITEMHITTEST, 0, &raw mut hit as isize);
            if row >= 0 && hit.iSubItem == 0 {
                let _ = SetFocus(Some(hwnd));
                if msg == WM_LBUTTONDBLCLK
                    || send(HWND(parent as *mut _), DISCLOSE_PROCESS, row as usize, 0) != 0
                {
                    return LRESULT(0);
                }
            }
        } else if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(process_input), id);
        }
        DefSubclassProc(hwnd, msg, w, l)
    }
}

struct Font {
    handle: HFONT,
    owned: bool,
}

impl Font {
    fn system() -> Self {
        unsafe {
            let mut metrics = NONCLIENTMETRICSW {
                cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
                ..Default::default()
            };
            if SystemParametersInfoW(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                Some((&raw mut metrics).cast()),
                Default::default(),
            )
            .is_ok()
            {
                let handle = CreateFontIndirectW(&metrics.lfMessageFont);
                if !handle.is_invalid() {
                    return Self {
                        handle,
                        owned: true,
                    };
                }
            }
            Self {
                handle: HFONT(GetStockObject(DEFAULT_GUI_FONT).0),
                owned: false,
            }
        }
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        if self.owned {
            unsafe {
                let _ = DeleteObject(self.handle.into());
            }
        }
    }
}

const SUMMARY_WIDTHS: [i32; 5] = [148, 104, 146, 146, 146];
const PROCESS_WIDTHS: [i32; 10] = [80, 136, 150, 114, 96, 146, 146, 146, 110, 135];

pub(super) struct Controls {
    label: HWND,
    pub disks: HWND,
    pub(super) reset: HWND,
    path: HWND,
    exit: HWND,
    summary: HWND,
    hourly_only: HWND,
    language_label: HWND,
    language_box: HWND,
    status: HWND,
    caption: HWND,
    search_label: HWND,
    pub(super) search: HWND,
    pub(super) processes: HWND,
    note: HWND,
    _font: Font,
    scale: Scale,
    names: RefCell<Vec<String>>,
    last_status: RefCell<String>,
    last_caption: RefCell<String>,
    process_table: RefCell<ProcessTable>,
}

impl Controls {
    pub(super) fn new(
        parent: HWND,
        instance: HINSTANCE,
        scale: Scale,
        lang: Language,
    ) -> Result<Self> {
        let font = Font::system();
        let child = |class, id, style, ex| -> Result<HWND> {
            let hwnd = unsafe {
                CreateWindowExW(
                    ex,
                    class,
                    w!(""),
                    WS_CHILD | WS_VISIBLE | style,
                    0,
                    0,
                    1,
                    1,
                    Some(parent),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                )?
            };
            send(hwnd, WM_SETFONT, font.handle.0 as usize, 0);
            Ok(hwnd)
        };
        let label = child(WC_STATICW, 110usize, WS_GROUP, WINDOW_EX_STYLE(0))?;
        let disks = child(
            WC_COMBOBOXW,
            ID_DISKS,
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((CBS_DROPDOWNLIST | CBS_HASSTRINGS) as u32),
            WINDOW_EX_STYLE(0),
        )?;
        let reset = child(WC_BUTTONW, ID_RESET, WS_TABSTOP, WINDOW_EX_STYLE(0))?;
        let path = child(WC_BUTTONW, ID_PATH, WS_TABSTOP, WINDOW_EX_STYLE(0))?;
        let exit = child(WC_BUTTONW, ID_EXIT, WS_TABSTOP, WINDOW_EX_STYLE(0))?;
        let table = |id,
                     widths: &[i32],
                     labels: &[&str],
                     numeric: std::ops::RangeInclusive<usize>,
                     sortable: bool|
         -> Result<HWND> {
            let style = WINDOW_STYLE(
                LVS_REPORT
                    | LVS_OWNERDATA
                    | LVS_SINGLESEL
                    | LVS_SHOWSELALWAYS
                    | if sortable { 0 } else { LVS_NOSORTHEADER },
            );
            let hwnd = child(WC_LISTVIEWW, id, WS_TABSTOP | style, WS_EX_CLIENTEDGE)?;
            let flags = LVS_EX_FULLROWSELECT
                | LVS_EX_DOUBLEBUFFER
                | LVS_EX_LABELTIP
                | if sortable { LVS_EX_INFOTIP } else { 0 };
            send(
                hwnd,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                flags as usize,
                flags as isize,
            );
            send(hwnd, LVM_SETUNICODEFORMAT, 1, 0);
            // Text at insertion gives the native header HDF_STRING; a later rename alone does not.
            for (index, (&width, &label)) in widths.iter().zip(labels).enumerate() {
                let mut wide: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
                let column = LVCOLUMNW {
                    mask: LVCF_FMT | LVCF_WIDTH | LVCF_SUBITEM | LVCF_TEXT,
                    fmt: if numeric.contains(&index) || (sortable && index == CYCLES_COLUMN) {
                        LVCFMT_RIGHT
                    } else {
                        LVCFMT_LEFT
                    },
                    cx: scale.px(width),
                    pszText: PWSTR(wide.as_mut_ptr()),
                    iSubItem: index as i32,
                    ..Default::default()
                };
                if send(hwnd, LVM_INSERTCOLUMNW, index, &raw const column as isize) < 0 {
                    return Err(Error::new(E_FAIL, tr!(lang, column_failed)));
                }
            }
            Ok(hwnd)
        };
        let summary = table(
            111,
            &SUMMARY_WIDTHS,
            &tr!(lang, summary_columns),
            1..=4,
            false,
        )?;
        let hourly_only = child(
            WC_BUTTONW,
            ID_HOURLY_ONLY,
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            WINDOW_EX_STYLE(0),
        )?;
        let language_label = child(WC_STATICW, 117, WS_GROUP, WINDOW_EX_STYLE(0))?;
        let language_box = child(
            WC_COMBOBOXW,
            ID_LANGUAGE,
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((CBS_DROPDOWNLIST | CBS_HASSTRINGS) as u32),
            WINDOW_EX_STYLE(0),
        )?;
        let status = child(
            WC_EDITW,
            112,
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((ES_MULTILINE | ES_READONLY) as u32),
            WS_EX_CLIENTEDGE,
        )?;
        let caption = child(WC_STATICW, 113, WS_GROUP, WINDOW_EX_STYLE(0))?;
        let search_label = child(WC_STATICW, 116, WS_GROUP, WINDOW_EX_STYLE(0))?;
        let search = child(
            WC_EDITW,
            ID_SEARCH,
            WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            WS_EX_CLIENTEDGE,
        )?;
        let processes = table(
            114,
            &PROCESS_WIDTHS,
            &tr!(lang, process_columns),
            4..=8,
            true,
        )?;
        if !unsafe { SetWindowSubclass(processes, Some(process_input), 1, parent.0 as usize) }
            .as_bool()
        {
            return Err(Error::new(E_FAIL, tr!(lang, disclosure_failed)));
        }
        let note = child(WC_STATICW, 115, WINDOW_STYLE(0), WINDOW_EX_STYLE(0))?;
        send(summary, LVM_SETITEMCOUNT, display::SUMMARY_ROWS, 0);
        let ui = Self {
            label,
            disks,
            reset,
            path,
            exit,
            summary,
            hourly_only,
            language_label,
            language_box,
            status,
            caption,
            search_label,
            search,
            processes,
            note,
            _font: font,
            scale,
            names: RefCell::new(Vec::new()),
            last_status: Default::default(),
            last_caption: Default::default(),
            process_table: Default::default(),
        };
        ui.set_language(parent, lang, LanguageChoice::System)?;
        Ok(ui)
    }

    pub(super) fn language(&self) -> Language {
        self.process_table.borrow().language
    }

    pub(super) fn selected_language(&self) -> Option<LanguageChoice> {
        LanguageChoice::ALL
            .get(send(self.language_box, CB_GETCURSEL, 0, 0) as usize)
            .copied()
    }

    pub(super) fn set_language(
        &self,
        parent: HWND,
        lang: Language,
        choice: LanguageChoice,
    ) -> Result<()> {
        for (hwnd, text) in [
            (parent, tr!(lang, title)),
            (self.label, tr!(lang, disk)),
            (self.reset, tr!(lang, reset)),
            (self.path, tr!(lang, path)),
            (self.exit, tr!(lang, exit)),
            (self.summary, tr!(lang, summary_title)),
            (self.processes, tr!(lang, processes_title)),
            (self.hourly_only, tr!(lang, hourly_only)),
            (self.language_label, tr!(lang, language)),
            (self.search_label, tr!(lang, search)),
            (self.note, tr!(lang, footnote)),
        ] {
            unsafe { SetWindowTextW(hwnd, &HSTRING::from(text))? };
        }
        let failure = || Error::new(E_FAIL, tr!(lang, language_failed));
        if send(
            self.search,
            EM_SETCUEBANNER,
            1,
            HSTRING::from(tr!(lang, search_hint)).as_ptr() as isize,
        ) == 0
        {
            return Err(failure());
        }
        let summary_labels: [&str; SUMMARY_WIDTHS.len()] = tr!(lang, summary_columns);
        let process_labels: [&str; PROCESS_WIDTHS.len()] = tr!(lang, process_columns);
        for (hwnd, labels) in [
            (self.summary, summary_labels.as_slice()),
            (self.processes, process_labels.as_slice()),
        ] {
            for (index, label) in labels.iter().enumerate() {
                let mut wide: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
                let column = LVCOLUMNW {
                    mask: LVCF_TEXT,
                    pszText: PWSTR(wide.as_mut_ptr()),
                    ..Default::default()
                };
                if send(hwnd, LVM_SETCOLUMNW, index, &raw const column as isize) == 0 {
                    return Err(Error::new(E_FAIL, tr!(lang, column_failed)));
                }
            }
        }
        send(self.language_box, CB_RESETCONTENT, 0, 0);
        for option in LanguageChoice::ALL {
            let text = HSTRING::from(option.label(lang));
            let index = send(self.language_box, CB_ADDSTRING, 0, text.as_ptr() as isize);
            if index < 0
                || (option == choice
                    && send(self.language_box, CB_SETCURSEL, index as usize, 0) < 0)
            {
                return Err(failure());
            }
        }
        let (snapshot, sort) = {
            let mut table = self.process_table.borrow_mut();
            table.language = lang;
            (table.snapshot().clone(), table.sort())
        };
        self.update_processes(snapshot, sort);
        self.update_sort_header(None, sort);
        unsafe {
            let _ = InvalidateRect(Some(self.summary), None, false);
        }
        Ok(())
    }

    pub(super) fn layout(&self, parent: HWND, scale: Scale) {
        let mut rc = RECT::default();
        if unsafe { GetClientRect(parent, &mut rc) }.is_err() || rc.bottom <= 0 {
            return;
        }
        let x = |n| scale.px(n);
        let width = (rc.right - 2 * x(12)).max(1);
        let at = |hwnd, left, top, width: i32, height: i32| unsafe {
            let _ = MoveWindow(hwnd, left, top, width.max(1), height.max(1), true);
        };
        let exit_x = rc.right - x(12 + 82);
        let path_x = exit_x - x(8 + 128);
        let reset_x = path_x - x(8 + 112);
        at(self.label, x(12), x(15), x(118), x(22));
        at(self.disks, x(132), x(10), reset_x - x(140), x(250));
        at(self.reset, reset_x, x(8), x(112), x(28));
        at(self.path, path_x, x(8), x(128), x(28));
        at(self.exit, exit_x, x(8), x(82), x(28));

        // Use the actual header and row heights; system fonts can be larger than the default.
        let header = HWND(send(self.summary, LVM_GETHEADER, 0, 0) as *mut _);
        let mut hdr = RECT::default();
        let mut row = RECT::default();
        unsafe {
            let _ = GetWindowRect(header, &mut hdr);
        }
        send(self.summary, LVM_GETITEMRECT, 0, &raw mut row as isize);
        let columns: i32 = (0..SUMMARY_WIDTHS.len())
            .map(|i| send(self.summary, LVM_GETCOLUMNWIDTH, i, 0) as i32)
            .sum();
        let scrollbar = if columns + x(5) > width {
            unsafe { GetSystemMetrics(SM_CYHSCROLL) }
        } else {
            0
        };
        let summary_height =
            (hdr.bottom - hdr.top + display::SUMMARY_ROWS as i32 * (row.bottom - row.top) + x(9))
                .max(x(94))
                + scrollbar;
        let check_y = x(44) + summary_height + x(4);
        let language_y = if width < x(720) {
            check_y + x(24)
        } else {
            check_y
        };
        let status_y = language_y + x(30);
        let caption_y = status_y + x(76 + 9);
        let table_y = caption_y + x(30);
        let foot_y = rc.bottom - x(43);
        at(self.summary, x(12), x(44), width, summary_height);
        let language_x = rc.right - x(12 + 132);
        let label_x = language_x - x(70);
        at(
            self.hourly_only,
            x(12),
            check_y,
            if language_y == check_y {
                label_x - x(20)
            } else {
                width
            },
            x(20),
        );
        at(
            self.language_label,
            label_x,
            language_y + x(2),
            x(68),
            x(21),
        );
        at(self.language_box, language_x, language_y, x(132), x(120));
        at(self.status, x(12), status_y, width, x(76));
        let search_width = (width / 3).clamp(x(180), x(288));
        let search_x = rc.right - x(12) - search_width;
        at(
            self.caption,
            x(12),
            caption_y + x(3),
            search_x - x(80),
            x(21),
        );
        at(
            self.search_label,
            search_x - x(52),
            caption_y + x(3),
            x(50),
            x(21),
        );
        at(self.search, search_x, caption_y - x(1), search_width, x(24));
        at(
            self.processes,
            x(12),
            table_y,
            width,
            foot_y - table_y - x(6),
        );
        at(self.note, x(12), foot_y, width, x(38));
    }

    pub(super) fn selected_disk(&self) -> Option<String> {
        let index = send(self.disks, CB_GETCURSEL, 0, 0);
        self.names.borrow().get(index as usize).cloned()
    }

    pub(super) fn hourly_only(&self) -> bool {
        send(self.hourly_only, BM_GETCHECK, 0, 0) == BST_CHECKED.0 as isize
    }

    pub(super) fn set_hourly_only(&self, enabled: bool) {
        let state = if enabled { BST_CHECKED } else { BST_UNCHECKED };
        send(self.hourly_only, BM_SETCHECK, state.0 as usize, 0);
    }

    fn selected_row(&self) -> usize {
        send(
            self.processes,
            LVM_GETNEXTITEM,
            usize::MAX,
            LVNI_SELECTED as isize,
        ) as usize
    }

    pub(super) fn selected_pid(&self) -> Option<u32> {
        let index = self.selected_row();
        self.process_table
            .borrow()
            .row(index)
            .filter(|row| row.live)
            .map(|row| row.pid)
    }

    pub(super) fn history_disk(&self) -> Option<String> {
        self.selected_disk()
            .or_else(|| self.process_table.borrow().snapshot().selected.clone())
    }

    pub(super) fn selected_process(&self) -> Option<(ProcessKey, Arc<str>)> {
        let index = self.selected_row();
        self.process_table
            .borrow()
            .row(index)
            .map(|row| (row.key(), row.name.clone()))
    }

    pub(super) fn shows(&self, s: &Arc<Snapshot>) -> bool {
        Arc::ptr_eq(self.process_table.borrow().snapshot(), s)
    }

    pub(super) fn requests(&self) -> DetailRequests {
        self.process_table.borrow().requests()
    }

    pub(super) fn filter_processes(&self) {
        let mut buf = vec![0u16; unsafe { GetWindowTextLengthW(self.search) } as usize + 1];
        let len = unsafe { GetWindowTextW(self.search, &mut buf) } as usize;
        let text = String::from_utf16_lossy(&buf[..len]);
        let selected = self.selected_row();
        let (old, count, next) = {
            let mut table = self.process_table.borrow_mut();
            let old = table.len();
            let next = table.set_filter(&text, selected);
            (old, table.len(), next)
        };
        self.apply_process_items(old, count, selected, next);
        if count > 0 {
            send(self.processes, LVM_ENSUREVISIBLE, next.unwrap_or(0), 0);
        }
    }

    pub(super) fn restart_details(&self) {
        let selected = self.selected_row();
        let (old_count, count, next) = {
            let mut table = self.process_table.borrow_mut();
            let old = table.len();
            let next = table.restart_details(selected);
            (old, table.len(), next)
        };
        self.apply_process_items(old_count, count, selected, next);
    }

    pub(super) fn disclose(&self, clicked: Option<usize>, action: Disclosure) -> bool {
        let selected = self.selected_row();
        let (old_count, count, next) = {
            let mut table = self.process_table.borrow_mut();
            let old = table.len();
            let Some(next) = table.disclose(clicked.unwrap_or(selected), action) else {
                return false;
            };
            (old, table.len(), next)
        };
        self.apply_process_items(old_count, count, selected, Some(next));
        if action != Disclosure::Close
            && self.process_table.borrow().detail_text(next + 1).is_some()
        {
            send(self.processes, LVM_ENSUREVISIBLE, next + 1, 0);
        }
        send(self.processes, LVM_ENSUREVISIBLE, next, 0);
        true
    }

    pub(super) fn sort_processes(&self, click: &NMLISTVIEW) -> bool {
        let column = click.iSubItem as usize;
        if click.hdr.hwndFrom != self.processes || column >= PROCESS_WIDTHS.len() {
            return false;
        }
        let (snapshot, previous) = {
            let table = self.process_table.borrow();
            (table.snapshot().clone(), table.sort())
        };
        let next = previous.clicked(column);
        self.update_processes(snapshot, next);
        self.update_sort_header(Some(previous), next);
        send(self.processes, LVM_ENSUREVISIBLE, 0, 0);
        column == CYCLES_COLUMN && previous.column != CYCLES_COLUMN
    }

    pub(super) fn cycle_keys(&self) -> Option<Vec<ProcessKey>> {
        let table = self.process_table.borrow();
        (table.sort().column == CYCLES_COLUMN).then(|| {
            table
                .snapshot()
                .processes
                .iter()
                .filter(|r| r.live)
                .map(|r| r.key())
                .collect()
        })
    }

    fn update_sort_header(&self, previous: Option<ProcessSort>, sort: ProcessSort) {
        let header = HWND(send(self.processes, LVM_GETHEADER, 0, 0) as *mut _);
        let set_arrow = |column, arrow| {
            let mut item = HDITEMW {
                mask: HDI_FORMAT,
                ..Default::default()
            };
            if send(header, HDM_GETITEMW, column, &raw mut item as isize) != 0 {
                item.fmt.0 = (item.fmt.0 & !(HDF_SORTUP.0 | HDF_SORTDOWN.0)) | arrow;
                send(header, HDM_SETITEMW, column, &raw const item as isize);
            }
        };
        if let Some(previous) = previous
            && previous.column != sort.column
        {
            set_arrow(previous.column, 0);
        }
        let arrow = if sort.descending {
            HDF_SORTDOWN
        } else {
            HDF_SORTUP
        };
        set_arrow(sort.column, arrow.0);
    }

    pub(super) fn update_status(&self, s: &Snapshot, tray_available: bool) {
        let text = display::status(self.language(), s, tray_available);
        if *self.last_status.borrow() == text {
            return;
        }
        self.last_status.replace(text.clone());
        let line = send(self.status, EM_GETFIRSTVISIBLELINE, 0, 0);
        unsafe {
            let _ = SetWindowTextW(self.status, &HSTRING::from(text));
        }
        if line > 0 {
            send(self.status, EM_LINESCROLL, 0, line);
        }
    }

    pub(super) fn render(&self, s: Arc<Snapshot>, tray_available: bool) {
        self.update_status(&s, tray_available);
        let names_changed = *self.names.borrow() != s.disks;
        let (sort, disk_changed) = {
            let table = self.process_table.borrow();
            (table.sort(), table.snapshot().selected != s.selected)
        };
        if names_changed {
            send(self.disks, CB_RESETCONTENT, 0, 0);
            let mut names = Vec::with_capacity(s.disks.len());
            for disk in &s.disks {
                let text = HSTRING::from(disk);
                if send(self.disks, CB_ADDSTRING, 0, text.as_ptr() as isize) >= 0 {
                    names.push(disk.clone());
                }
            }
            self.names.replace(names);
        }
        if names_changed || disk_changed {
            let selected = self
                .names
                .borrow()
                .iter()
                .position(|name| Some(name) == s.selected.as_ref());
            send(self.disks, CB_SETCURSEL, selected.unwrap_or(usize::MAX), 0);
        }

        self.update_processes(s, sort);
        unsafe {
            let _ = InvalidateRect(Some(self.summary), None, false);
        }
    }

    fn update_processes(&self, s: Arc<Snapshot>, sort: ProcessSort) {
        let selected = self.selected_row();
        let (old_count, count, next_selection) = {
            let mut table = self.process_table.borrow_mut();
            let old_count = table.len();
            let next = table.update(s, sort, selected);
            (old_count, table.len(), next)
        };
        self.apply_process_items(old_count, count, selected, next_selection);
    }

    fn apply_process_items(
        &self,
        old_count: usize,
        count: usize,
        selected: usize,
        next_selection: Option<usize>,
    ) {
        if old_count != count {
            send(
                self.processes,
                LVM_SETITEMCOUNT,
                count,
                (LVSICF_NOSCROLL | LVSICF_NOINVALIDATEALL) as isize,
            );
        }

        let caption = {
            let table = self.process_table.borrow();
            let lang = self.language();
            let prefix = match table.filtered_count() {
                Some(0) => tr!(lang, no_matches).into(),
                Some(n) => tr!(lang, count_processes, n),
                None => tr!(lang, processes).into(),
            };
            if table.sort().column == CYCLES_COLUMN {
                match &table.snapshot().cycle_snapshot {
                    Some(s) => tr!(
                        lang,
                        snapshot_caption,
                        prefix,
                        display::snapshot_age(lang, s.at)
                    ),
                    None => tr!(lang, getting_cycles, prefix),
                }
            } else if table.filtered_count().is_none() {
                tr!(lang, process_caption).into()
            } else {
                tr!(lang, details_caption, prefix)
            }
        };
        if *self.last_caption.borrow() != caption {
            self.last_caption.replace(caption.clone());
            unsafe {
                let _ = SetWindowTextW(self.caption, &HSTRING::from(caption));
            }
        }

        let actual_selection = if old_count != count {
            self.selected_row()
        } else {
            selected
        };
        if next_selection.unwrap_or(usize::MAX) != actual_selection {
            let mask = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);
            let mut state = LVITEMW {
                stateMask: mask,
                ..Default::default()
            };
            if actual_selection != usize::MAX {
                send(
                    self.processes,
                    LVM_SETITEMSTATE,
                    actual_selection,
                    &raw mut state as isize,
                );
            }
            if let Some(index) = next_selection {
                state.state = mask;
                send(
                    self.processes,
                    LVM_SETITEMSTATE,
                    index,
                    &raw mut state as isize,
                );
            }
        }
        unsafe {
            let _ = InvalidateRect(Some(self.processes), None, false);
        }
    }

    // Keep native selection and accessible text; paint only details and the selected item.
    pub(super) fn draw_process_item(&self, draw: &NMCUSTOMDRAW) -> u32 {
        if draw.dwDrawStage == CDDS_PREPAINT {
            return CDRF_NOTIFYITEMDRAW;
        }
        if draw.dwDrawStage != CDDS_ITEMPREPAINT {
            return CDRF_DODEFAULT;
        }
        let index = draw.dwItemSpec;
        let table = self.process_table.borrow();
        let detail = table.detail_text(index);
        let selected = draw.uItemState.contains(CDIS_SELECTED);
        if detail.is_none() && !selected {
            return CDRF_DODEFAULT;
        }
        let (bg, fg) = if detail.is_some() {
            (COLOR_BTNFACE, COLOR_BTNTEXT)
        } else {
            (COLOR_WINDOW, COLOR_WINDOWTEXT)
        };
        unsafe {
            let mut rect = RECT::default();
            if GetClientRect(self.processes, &mut rect).is_err() {
                return CDRF_DODEFAULT;
            }
            rect.top = draw.rc.top;
            rect.bottom = draw.rc.bottom;
            let dc = draw.hdc;
            let saved = SaveDC(dc);
            if saved == 0 {
                return CDRF_DODEFAULT;
            }
            FillRect(dc, &rect, GetSysColorBrush(bg));
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(GetSysColor(fg)));
            let draw_text = |text: &str, mut area: RECT, align| {
                DrawTextW(
                    dc,
                    &mut text.encode_utf16().collect::<Vec<_>>(),
                    &mut area,
                    align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            };
            if let Some(text) = detail {
                draw_text(
                    text,
                    RECT {
                        left: self.scale.px(26),
                        right: rect.right - self.scale.px(6),
                        ..rect
                    },
                    DT_LEFT,
                );
            } else {
                let mut left = draw.rc.left;
                for column in 0..PROCESS_WIDTHS.len() {
                    let right = left + send(self.processes, LVM_GETCOLUMNWIDTH, column, 0) as i32;
                    if right > 0 && left < rect.right {
                        draw_text(
                            &table.cell(index, column as i32),
                            RECT {
                                left: left + self.scale.px(6),
                                right: right - self.scale.px(6),
                                ..rect
                            },
                            if matches!(column, CYCLES_COLUMN | 4..=8) {
                                DT_RIGHT
                            } else {
                                DT_LEFT
                            },
                        );
                    }
                    left = right;
                }
            }
            let left = if detail.is_some() {
                self.scale.px(14)
            } else {
                0
            };
            let guide = RECT {
                left,
                right: left + self.scale.px(if selected { 3 } else { 1 }).max(1),
                ..rect
            };
            FillRect(
                dc,
                &guide,
                GetSysColorBrush(if selected {
                    COLOR_HIGHLIGHT
                } else {
                    COLOR_3DSHADOW
                }),
            );
            if draw.uItemState.contains(CDIS_FOCUS) {
                let _ = DrawFocusRect(dc, &rect);
            }
            let _ = RestoreDC(dc, saved);
        }
        CDRF_SKIPDEFAULT
    }

    pub(super) unsafe fn detail_tip(&self, info: &mut NMLVGETINFOTIPW) {
        if !info.pszText.is_null()
            && info.cchTextMax > 0
            && let Some(text) = self.process_table.borrow().detail_text(info.iItem as usize)
        {
            let dst =
                unsafe { std::slice::from_raw_parts_mut(info.pszText.0, info.cchTextMax as usize) };
            display::write_wide(dst, text);
        }
    }
    // The list control owns this synchronous notification and its output buffer.
    pub(super) unsafe fn provide_text(&self, info: &mut NMLVDISPINFOW) {
        let i = &info.item;
        if !i.mask.contains(LVIF_TEXT) || i.pszText.is_null() || i.cchTextMax <= 0 {
            return;
        }
        let table = self.process_table.borrow();
        let n = i.iItem as usize;
        let text = if info.hdr.hwndFrom == self.summary {
            display::summary_cell(self.language(), table.snapshot(), n, i.iSubItem)
        } else if info.hdr.hwndFrom == self.processes {
            table.cell(n, i.iSubItem)
        } else {
            return;
        };
        let buffer = unsafe { std::slice::from_raw_parts_mut(i.pszText.0, i.cchTextMax as usize) };
        display::write_wide(buffer, &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Window;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    fn create_controls() -> Result<(Window, Controls)> {
        let instance = unsafe { GetModuleHandleW(None)? }.into();
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES,
            })
            .ok()?;
        }
        let window = Window(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                WC_STATICW,
                w!(""),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                800,
                600,
                None,
                None,
                Some(instance),
                None,
            )?
        });
        let ui = Controls::new(window.0, instance, Scale(96), Language::English)?;
        Ok((window, ui))
    }

    #[test]
    fn reset_path_and_exit_follow_toolbar_and_tab_order() -> Result<()> {
        let (window, ui) = create_controls()?;
        let scale = ui.scale;
        ui.layout(window.0, scale);
        let mut reset = RECT::default();
        let mut path = RECT::default();
        let mut exit = RECT::default();
        unsafe {
            assert_eq!(
                GetNextDlgTabItem(window.0, Some(ui.disks), false)?,
                ui.reset
            );
            assert_eq!(GetNextDlgTabItem(window.0, Some(ui.reset), false)?, ui.path);
            assert_eq!(GetWindow(ui.path, GW_HWNDNEXT)?, ui.exit);
            assert_eq!(GetNextDlgTabItem(window.0, Some(ui.path), false)?, ui.exit);
            GetWindowRect(ui.reset, &mut reset)?;
            GetWindowRect(ui.path, &mut path)?;
            GetWindowRect(ui.exit, &mut exit)?;
        }
        assert_eq!(path.left - reset.right, scale.px(8));
        assert_eq!(exit.left - path.right, scale.px(8));
        Ok(())
    }

    #[test]
    fn process_reset_updates_the_table_without_losing_filter_selection_or_details() -> Result<()> {
        use crate::types::{CycleSnapshot, ProcRaw, RawSample, ResetScope};
        use disklexia::Engine;
        use std::time::Instant;

        let (_window, ui) = create_controls()?;
        let mut engine = Engine::default();
        let key = (123, 1);
        let cycles = Arc::new(CycleSnapshot {
            at: Instant::now(),
            values: [(key, 1234)].into(),
            unavailable: 0,
        });
        let sample = |writes| RawSample {
            processes: [(123, "writer.exe"), (456, "other.exe")]
                .into_iter()
                .map(|(pid, name)| ProcRaw {
                    pid,
                    started: key.1,
                    name: name.into(),
                    services: None,
                    writes,
                    creator_pid: None,
                })
                .collect(),
            cycle_snapshot: Some(cycles.clone()),
            ..Default::default()
        };
        engine.sample(0, sample(100));
        ui.render(Arc::new(engine.sample(2000, sample(300))), true);
        unsafe { SetWindowTextW(ui.search, w!("writer"))? };
        ui.filter_processes();
        assert!(ui.selected_process().is_none());
        assert!(ui.disclose(Some(0), Disclosure::Open));
        let request = ui.requests()[&key];
        assert_eq!(ui.process_table.borrow().cell(0, 7), "200 B");

        engine.reset_history(ResetScope::Process(ui.selected_process().unwrap().0));
        ui.render(Arc::new(engine.sample(4000, sample(500))), true);

        assert_eq!(ui.selected_process().unwrap().0, key);
        assert_eq!(ui.requests()[&key], request);
        let table = ui.process_table.borrow();
        assert_eq!(table.filtered_count(), Some(1));
        assert_eq!(table.cell(0, 7), "—");
        assert_eq!(table.cell(0, CYCLES_COLUMN as i32), "1,234");
        Ok(())
    }

    #[test]
    fn both_native_headers_display_the_new_labels_after_each_language_switch() -> Result<()> {
        let (window, ui) = create_controls()?;
        send(ui.processes, LVM_SETCOLUMNWIDTH, 1, 180);
        for choice in [
            LanguageChoice::Russian,
            LanguageChoice::English,
            LanguageChoice::System,
        ] {
            let lang = choice.resolve(Language::Russian);
            ui.set_language(window.0, lang, choice)?;
            for (list, labels) in [
                (ui.summary, tr!(lang, summary_columns).as_slice()),
                (ui.processes, tr!(lang, process_columns).as_slice()),
            ] {
                let header = HWND(send(list, LVM_GETHEADER, 0, 0) as *mut _);
                for (i, &label) in labels.iter().enumerate() {
                    let mut buf = [0u16; 64];
                    let mut item = HDITEMW {
                        mask: HDI_TEXT | HDI_FORMAT,
                        pszText: PWSTR(buf.as_mut_ptr()),
                        cchTextMax: buf.len() as i32,
                        ..Default::default()
                    };
                    assert_ne!(send(header, HDM_GETITEMW, i, &raw mut item as isize), 0);
                    let len = buf.iter().position(|&c| c == 0).unwrap();
                    assert_eq!(
                        String::from_utf16_lossy(&buf[..len]),
                        label,
                        "column {i}: {:?}",
                        item.fmt
                    );
                    assert_ne!(item.fmt.0 & HDF_STRING.0, 0, "{label} is not drawn");
                    if list == ui.processes && i == ui.process_table.borrow().sort().column {
                        assert_ne!(item.fmt.0 & HDF_SORTDOWN.0, 0, "lost the sort arrow");
                    }
                }
            }
            assert_eq!(send(ui.processes, LVM_GETCOLUMNWIDTH, 1, 0), 180);
        }
        Ok(())
    }
}
