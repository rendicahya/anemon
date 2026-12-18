//! The Settings window: a native dialog built from an in-memory template, so
//! Windows lays it out in dialog units and rescales it per monitor DPI.

use crate::config::{self, Config};
use crate::direct::{self, Status};
use crate::net;
use crate::sys::{self, wide};
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const ID_INTERVAL: u16 = 1001;
const ID_FONT_LABEL: u16 = 1003;
const ID_FONT: u16 = 1004;
const ID_AUTO_COLOR: u16 = 1005;
const ID_SWATCH: u16 = 1006;
const ID_COLOR: u16 = 1007;
const ID_UNITS: u16 = 1008;
const ID_POSITION: u16 = 1009;
const ID_OFFSET: u16 = 1010;
const ID_OFFSET_SPIN: u16 = 1011;
const ID_ADAPTERS: u16 = 1012;
const ID_AUTOSTART: u16 = 1013;
const ID_APPLY: u16 = 1014;
const ID_SHOW_RAM: u16 = 1015;
const ID_SHOW_CPU: u16 = 1016;
const ID_CPU_NOTE: u16 = 1017;
const ID_DIRECT: u16 = 1018;
const ID_SHOW_GPU: u16 = 1019;
const ID_SHOW_VRAM: u16 = 1020;
const ID_HOT_CPU: u16 = 1021;
const ID_HOT_CPU_SPIN: u16 = 1022;
const ID_HOT_GPU: u16 = 1023;
const ID_HOT_GPU_SPIN: u16 = 1024;
const ID_SHOW_CPU_LOAD: u16 = 1025;
const ID_SHOW_GPU_LOAD: u16 = 1026;
/// Posted to the dialog when the elevated setup finished; `wparam` is its
/// exit code.
const WM_DIRECT_DONE: u32 = WM_APP + 10;
const ID_STATIC: u16 = 0xFFFF;

// Static control styles (windows-sys keeps these in SystemServices).
const SS_LEFT: u32 = 0x0000;
const SS_ENDELLIPSIS: u32 = 0x4000;

static DIALOG: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

struct State {
    /// Working copy, updated by the font and colour pickers.
    config: Config,
    light_taskbar: bool,
    color: (u8, u8, u8),
    brush: HBRUSH,
    custom_colors: [u32; 16],
    adapters: Vec<String>,
    /// Values behind the interval drop-down's entries.
    intervals: Vec<u32>,
    direct: Status,
    /// Direct readings were already offered (with an admin prompt) while this
    /// window is open: do not ask again on every Apply.
    offered: bool,
    on_apply: fn(&Config),
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

/// The open Settings window, if any (for `IsDialogMessageW`).
pub fn dialog() -> HWND {
    DIALOG.load(Ordering::Relaxed)
}

/// Opens the Settings window, or brings it to the front if already open.
pub fn show(config: &Config, light_taskbar: bool, on_apply: fn(&Config)) {
    unsafe {
        let existing = dialog();
        if !existing.is_null() {
            ShowWindow(existing, SW_RESTORE);
            SetForegroundWindow(existing);
            return;
        }
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                config: config.clone(),
                light_taskbar,
                color: config.color(light_taskbar),
                brush: null_mut(),
                custom_colors: [0x00FF_FFFF; 16],
                adapters: Vec::new(),
                intervals: Vec::new(),
                direct: Status::UnsupportedCpu,
                offered: false,
                on_apply,
            })
        });
        let template = template();
        let hwnd = CreateDialogIndirectParamW(
            GetModuleHandleW(null()),
            template.as_ptr() as *const DLGTEMPLATE,
            null_mut(),
            Some(dialog_proc),
            0,
        );
        if hwnd.is_null() {
            crate::debug!("CreateDialogIndirectParamW failed");
            STATE.with(|s| s.borrow_mut().take());
            return;
        }
        DIALOG.store(hwnd, Ordering::Relaxed);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
}

/// Shows the app icon in the title bar and the Alt+Tab / taskbar button.
unsafe fn set_icons(hwnd: HWND) {
    let instance = GetModuleHandleW(null());
    for (kind, metric_x, metric_y) in [
        (ICON_SMALL, SM_CXSMICON, SM_CYSMICON),
        (ICON_BIG, SM_CXICON, SM_CYICON),
    ] {
        // Shared icons are owned by the system: no DestroyIcon needed.
        let icon = LoadImageW(
            instance,
            crate::APP_ICON_ID as usize as *const u16,
            IMAGE_ICON,
            GetSystemMetrics(metric_x),
            GetSystemMetrics(metric_y),
            LR_SHARED,
        );
        if !icon.is_null() {
            SendMessageW(hwnd, WM_SETICON, kind as WPARAM, icon as LPARAM);
        }
    }
}

// ---------------------------------------------------------------------------
// Dialog template
// ---------------------------------------------------------------------------

enum Class {
    Button,
    Edit,
    Static,
    ComboBox,
    Named(&'static str),
}

struct Template {
    words: Vec<u16>,
    items: u16,
}

impl Template {
    fn new(title: &str, cx: i16, cy: i16) -> Self {
        let mut t = Self {
            words: Vec::new(),
            items: 0,
        };
        let style = DS_SETFONT as u32
            | DS_MODALFRAME as u32
            | DS_CENTER as u32
            | WS_POPUP
            | WS_CAPTION
            | WS_SYSMENU
            | WS_MINIMIZEBOX;
        t.dword(style);
        t.dword(0);
        t.word(0); // item count, patched in finish()
        for v in [0, 0, cx, cy] {
            t.word(v as u16);
        }
        t.word(0); // no menu
        t.word(0); // default class
        t.string(title);
        t.word(9);
        t.string("Segoe UI");
        t
    }

    fn word(&mut self, w: u16) {
        self.words.push(w);
    }

    fn dword(&mut self, d: u32) {
        self.word(d as u16);
        self.word((d >> 16) as u16);
    }

    fn string(&mut self, s: &str) {
        self.words.extend(s.encode_utf16());
        self.word(0);
    }

    #[allow(clippy::too_many_arguments)]
    fn item(
        &mut self,
        class: Class,
        text: &str,
        id: u16,
        style: u32,
        x: i16,
        y: i16,
        cx: i16,
        cy: i16,
    ) {
        if self.words.len() % 2 == 1 {
            self.word(0); // DWORD alignment
        }
        self.dword(style | WS_CHILD | WS_VISIBLE);
        self.dword(0);
        for v in [x, y, cx, cy] {
            self.word(v as u16);
        }
        self.word(id);
        let atom = match class {
            Class::Button => 0x80,
            Class::Edit => 0x81,
            Class::Static => 0x82,
            Class::ComboBox => 0x85,
            Class::Named(name) => {
                self.string(name);
                0
            }
        };
        if atom != 0 {
            self.word(0xFFFF);
            self.word(atom);
        }
        self.string(text);
        self.word(0); // no creation data
        self.items += 1;
    }

    fn label(&mut self, text: &str, x: i16, y: i16, cx: i16) {
        self.item(Class::Static, text, ID_STATIC, SS_LEFT, x, y, cx, 8);
    }

    fn finish(mut self) -> Vec<u32> {
        self.words[4] = self.items;
        if self.words.len() % 2 == 1 {
            self.word(0);
        }
        self.words
            .chunks(2)
            .map(|c| c[0] as u32 | (c[1] as u32) << 16)
            .collect()
    }
}

fn template() -> Vec<u32> {
    let tab = WS_TABSTOP;
    let spin = UDS_AUTOBUDDY | UDS_SETBUDDYINT | UDS_ALIGNRIGHT | UDS_ARROWKEYS | UDS_NOTHOUSANDS;
    let edit = WS_BORDER | tab | ES_AUTOHSCROLL as u32;
    let button = BS_PUSHBUTTON as u32 | tab;
    let check = BS_AUTOCHECKBOX as u32 | tab;
    let combo = CBS_DROPDOWNLIST as u32 | WS_VSCROLL | tab;

    let mut t = Template::new("Anemon Settings", 280, 352);

    t.item(
        Class::Button,
        "Display",
        ID_STATIC,
        BS_GROUPBOX as u32,
        7,
        4,
        266,
        174,
    );
    t.label("Update every:", 16, 20, 70);
    t.item(Class::ComboBox, "", ID_INTERVAL, combo, 90, 18, 70, 100);

    t.label("Font:", 16, 39, 70);
    t.item(
        Class::Static,
        "",
        ID_FONT_LABEL,
        SS_LEFT | SS_ENDELLIPSIS,
        90,
        39,
        120,
        8,
    );
    t.item(
        Class::Button,
        "Change\u{2026}",
        ID_FONT,
        button,
        213,
        36,
        52,
        14,
    );

    t.label("Text color:", 16, 58, 70);
    t.item(
        Class::Button,
        "Follow taskbar theme",
        ID_AUTO_COLOR,
        check,
        90,
        57,
        95,
        10,
    );
    t.item(
        Class::Static,
        "",
        ID_SWATCH,
        SS_LEFT | WS_BORDER,
        190,
        56,
        18,
        12,
    );
    t.item(
        Class::Button,
        "Choose\u{2026}",
        ID_COLOR,
        button,
        213,
        55,
        52,
        14,
    );

    t.label("Units:", 16, 77, 70);
    t.item(Class::ComboBox, "", ID_UNITS, combo, 90, 75, 120, 60);

    t.label("Position:", 16, 96, 70);
    t.item(Class::ComboBox, "", ID_POSITION, combo, 90, 94, 100, 60);
    t.label("Shift:", 196, 96, 22);
    t.item(Class::Edit, "", ID_OFFSET, edit, 218, 94, 47, 13);
    t.item(
        Class::Named("msctls_updown32"),
        "",
        ID_OFFSET_SPIN,
        spin,
        0,
        0,
        0,
        0,
    );

    // Memory, usage and temperature columns; the CPU row, then the GPU row.
    t.label("Also show:", 16, 115, 70);
    for (text, id, x, y) in [
        ("RAM", ID_SHOW_RAM, 90, 114),
        ("CPU usage", ID_SHOW_CPU_LOAD, 146, 114),
        ("CPU temp.", ID_SHOW_CPU, 208, 114),
        ("VRAM", ID_SHOW_VRAM, 90, 127),
        ("GPU usage", ID_SHOW_GPU_LOAD, 146, 127),
        ("GPU temp.", ID_SHOW_GPU, 208, 127),
    ] {
        t.item(Class::Button, text, id, check, x, y, 56, 10);
    }
    t.item(Class::Static, "", ID_CPU_NOTE, SS_LEFT, 16, 140, 192, 16);
    t.item(
        Class::Button,
        "Set up\u{2026}",
        ID_DIRECT,
        button,
        213,
        140,
        52,
        14,
    );

    // Temperatures from these limits on are drawn white on red.
    t.label("Hot warning at:", 16, 162, 70);
    let number = edit | ES_NUMBER as u32;
    for (name, x, id, spin_id) in [
        ("CPU", 90, ID_HOT_CPU, ID_HOT_CPU_SPIN),
        ("GPU", 172, ID_HOT_GPU, ID_HOT_GPU_SPIN),
    ] {
        t.label(name, x, 162, 18);
        t.item(Class::Edit, "", id, number, x + 18, 160, 40, 13);
        t.item(
            Class::Named("msctls_updown32"),
            "",
            spin_id,
            spin,
            0,
            0,
            0,
            0,
        );
        t.label("\u{B0}C", x + 61, 162, 14);
    }

    t.item(
        Class::Button,
        "Network adapters",
        ID_STATIC,
        BS_GROUPBOX as u32,
        7,
        184,
        266,
        126,
    );
    t.item(
        Class::Static,
        "Only checked adapters are counted. If none is checked, all physical adapters are.",
        ID_STATIC,
        SS_LEFT,
        16,
        197,
        249,
        16,
    );
    t.item(
        Class::Named("SysListView32"),
        "",
        ID_ADAPTERS,
        LVS_REPORT | LVS_NOSORTHEADER | LVS_SINGLESEL | LVS_SHOWSELALWAYS | WS_BORDER | tab,
        16,
        216,
        249,
        86,
    );

    t.item(
        Class::Button,
        "Start with Windows",
        ID_AUTOSTART,
        check,
        9,
        318,
        120,
        10,
    );
    t.item(
        Class::Button,
        "OK",
        IDOK as u16,
        BS_DEFPUSHBUTTON as u32 | tab,
        115,
        332,
        50,
        14,
    );
    t.item(
        Class::Button,
        "Cancel",
        IDCANCEL as u16,
        button,
        169,
        332,
        50,
        14,
    );
    t.item(Class::Button, "Apply", ID_APPLY, button, 223, 332, 50, 14);
    t.finish()
}

// ---------------------------------------------------------------------------
// Dialog behaviour
// ---------------------------------------------------------------------------

unsafe fn item(hwnd: HWND, id: u16) -> HWND {
    GetDlgItem(hwnd, id as i32)
}

unsafe fn send(hwnd: HWND, id: u16, msg: u32, wparam: WPARAM, lparam: LPARAM) -> isize {
    SendDlgItemMessageW(hwnd, id as i32, msg, wparam, lparam)
}

unsafe fn set_text(hwnd: HWND, id: u16, text: &str) {
    let text = wide(text);
    SetDlgItemTextW(hwnd, id as i32, text.as_ptr());
}

fn colorref((r, g, b): (u8, u8, u8)) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn weight_name(weight: i32) -> &'static str {
    match (weight + 50) / 100 {
        ..=1 => " Thin",
        2 => " Extra Light",
        3 => " Light",
        4 => "",
        5 => " Medium",
        6 => " Semibold",
        7 => " Bold",
        8 => " Extra Bold",
        _ => " Black",
    }
}

fn font_description(config: &Config) -> String {
    format!(
        "{}, {} pt{}{}",
        config.font_family,
        config.font_size,
        weight_name(config.font_weight),
        if config.italic { " Italic" } else { "" }
    )
}

unsafe fn set_swatch(hwnd: HWND, color: (u8, u8, u8)) {
    with_state(|s| {
        s.color = color;
        if !s.brush.is_null() {
            DeleteObject(s.brush);
        }
        s.brush = CreateSolidBrush(colorref(color));
    });
    InvalidateRect(item(hwnd, ID_SWATCH), null(), 1);
}

unsafe fn init(hwnd: HWND) {
    let Some((config, light, color)) = with_state(|s| (s.config.clone(), s.light_taskbar, s.color))
    else {
        return;
    };

    // A value set outside the usual choices (e.g. in the file) stays selectable.
    let mut intervals = config::INTERVAL_CHOICES_MS.to_vec();
    if !intervals.contains(&config.interval_ms) {
        intervals.push(config.interval_ms);
        intervals.sort_unstable();
    }
    for ms in &intervals {
        let text = wide(&config::interval_label(*ms));
        send(hwnd, ID_INTERVAL, CB_ADDSTRING, 0, text.as_ptr() as isize);
    }
    let selected = intervals.iter().position(|&ms| ms == config.interval_ms);
    send(hwnd, ID_INTERVAL, CB_SETCURSEL, selected.unwrap_or(0), 0);
    with_state(|s| s.intervals = intervals);

    let offset_spin = item(hwnd, ID_OFFSET_SPIN);
    SendMessageW(
        offset_spin,
        UDM_SETRANGE32,
        (-config::MAX_OFFSET) as usize,
        config::MAX_OFFSET as isize,
    );
    SendMessageW(offset_spin, UDM_SETPOS32, 0, config.offset_x as isize);
    for (spin, celsius) in [
        (ID_HOT_CPU_SPIN, config.hot_cpu_celsius),
        (ID_HOT_GPU_SPIN, config.hot_gpu_celsius),
    ] {
        let spin = item(hwnd, spin);
        SendMessageW(
            spin,
            UDM_SETRANGE32,
            config::MIN_HOT as usize,
            config::MAX_HOT as isize,
        );
        SendMessageW(spin, UDM_SETPOS32, 0, celsius as isize);
    }

    set_text(hwnd, ID_FONT_LABEL, &font_description(&config));

    let auto = config.custom_color().is_none();
    CheckDlgButton(
        hwnd,
        ID_AUTO_COLOR as i32,
        if auto { BST_CHECKED } else { BST_UNCHECKED },
    );
    EnableWindow(item(hwnd, ID_COLOR), (!auto) as i32);
    set_swatch(hwnd, if auto { config.color(light) } else { color });

    for (id, options, selected) in [
        (
            ID_UNITS,
            ["1 KB = 1024 bytes", "1 KB = 1000 bytes"],
            (config.unit_base == 1000) as usize,
        ),
        (
            ID_POSITION,
            ["Next to the system tray", "Left edge of the taskbar"],
            config.align_left() as usize,
        ),
    ] {
        for option in options {
            let text = wide(option);
            send(hwnd, id, CB_ADDSTRING, 0, text.as_ptr() as isize);
        }
        send(hwnd, id, CB_SETCURSEL, selected, 0);
    }

    for (id, on) in [
        (ID_SHOW_RAM, config.show_ram),
        (ID_SHOW_CPU_LOAD, config.show_cpu_load),
        (ID_SHOW_GPU_LOAD, config.show_gpu_load),
        (ID_SHOW_CPU, config.show_cpu_temp),
        (ID_SHOW_GPU, config.show_gpu_temp),
        (ID_SHOW_VRAM, config.show_vram),
    ] {
        CheckDlgButton(
            hwnd,
            id as i32,
            if on { BST_CHECKED } else { BST_UNCHECKED },
        );
    }

    enable_hot_limits(hwnd);
    fill_adapters(hwnd, &config);
    show_direct_status(hwnd, direct::status(), None);

    CheckDlgButton(
        hwnd,
        ID_AUTOSTART as i32,
        if sys::autostart_enabled() {
            BST_CHECKED
        } else {
            BST_UNCHECKED
        },
    );

    // Filling the controls above sent change notifications; nothing has
    // been changed by the user yet.
    set_dirty(hwnd, false);
}

/// Describes how the CPU temperature is read, with the button to set up (or
/// remove) direct readings through PawnIO.
unsafe fn show_direct_status(hwnd: HWND, status: Status, problem: Option<&str>) {
    with_state(|s| s.direct = status);
    let (note, button) = match status {
        Status::UnsupportedCpu => (
            "For an accurate CPU temperature, keep LibreHardwareMonitor running.",
            None,
        ),
        Status::NoDriver => (
            "Install the PawnIO driver to read the CPU temperature directly, or keep LibreHardwareMonitor running.",
            None,
        ),
        Status::Available => (
            "With CPU temperature on, Apply or OK sets up direct readings through PawnIO (asks for admin approval once).",
            None,
        ),
        Status::Enabled => (
            "The CPU temperature is read directly through PawnIO.",
            Some("Remove\u{2026}"),
        ),
    };
    let note = match problem {
        Some(problem) => format!("{problem} {note}"),
        None => note.to_string(),
    };
    set_text(hwnd, ID_CPU_NOTE, &note);
    let control = item(hwnd, ID_DIRECT);
    if let Some(label) = button {
        set_text(hwnd, ID_DIRECT, label);
    }
    EnableWindow(control, 1);
    ShowWindow(control, if button.is_some() { SW_SHOW } else { SW_HIDE });
}

/// Registers or removes the elevated helper task, which asks for approval.
/// Runs on another thread so the dialog stays responsive meanwhile (and so it
/// still finishes when OK closed the window).
unsafe fn toggle_direct(hwnd: HWND) {
    let Some(status) = with_state(|s| s.direct) else {
        return;
    };
    let arg = match status {
        Status::Available => direct::INSTALL_ARG,
        Status::Enabled => direct::REMOVE_ARG,
        _ => return,
    };
    with_state(|s| s.offered = true);
    EnableWindow(item(hwnd, ID_DIRECT), 0);
    set_text(
        hwnd,
        ID_CPU_NOTE,
        "Waiting for administrator approval\u{2026}",
    );
    let target = hwnd as isize;
    std::thread::spawn(move || {
        let code = direct::run_elevated(arg);
        crate::sensors::recheck_direct();
        PostMessageW(target as HWND, WM_DIRECT_DONE, code as usize, 0);
    });
}

/// Enables Apply when there are unapplied changes. Disabling it while it has
/// the keyboard focus would strand the focus, so it moves to OK first.
unsafe fn set_dirty(hwnd: HWND, dirty: bool) {
    let apply = item(hwnd, ID_APPLY);
    if !dirty && GetFocus() == apply {
        SendMessageW(hwnd, WM_NEXTDLGCTL, item(hwnd, IDOK as u16) as usize, 1);
    }
    EnableWindow(apply, dirty as i32);
}

unsafe fn fill_adapters(hwnd: HWND, config: &Config) {
    let list = item(hwnd, ID_ADAPTERS);
    SendMessageW(
        list,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        0,
        (LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT) as isize,
    );

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    GetClientRect(list, &mut rect);
    let width = rect.right - rect.left - GetSystemMetrics(SM_CXVSCROLL);
    for (i, (title, cx)) in [
        ("Adapter", width * 2 / 5),
        ("Description", width - width * 2 / 5),
    ]
    .into_iter()
    .enumerate()
    {
        let mut text = wide(title);
        let column = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH,
            cx,
            pszText: text.as_mut_ptr(),
            ..std::mem::zeroed()
        };
        SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as isize);
    }

    let mut rows: Vec<(String, String)> = net::list_adapters()
        .into_iter()
        .map(|a| {
            let mut description = a.description;
            if !a.connected {
                description.push_str(" (disconnected)");
            } else if !a.physical {
                description.push_str(" (virtual)");
            }
            (a.name, description)
        })
        .collect();
    // Keep chosen adapters that are not present right now.
    for name in &config.interfaces {
        if !rows.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            rows.push((name.clone(), "(not present)".into()));
        }
    }

    for (i, (name, description)) in rows.iter().enumerate() {
        let mut name_w = wide(name);
        let mut description_w = wide(description);
        let mut row = LVITEMW {
            mask: LVIF_TEXT,
            iItem: i as i32,
            pszText: name_w.as_mut_ptr(),
            ..std::mem::zeroed()
        };
        SendMessageW(list, LVM_INSERTITEMW, 0, &row as *const _ as isize);
        row.iSubItem = 1;
        row.pszText = description_w.as_mut_ptr();
        SendMessageW(list, LVM_SETITEMTEXTW, i, &row as *const _ as isize);
        if config
            .interfaces
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
        {
            let state = LVITEMW {
                stateMask: LVIS_STATEIMAGEMASK,
                state: 2 << 12, // checked
                ..std::mem::zeroed()
            };
            SendMessageW(list, LVM_SETITEMSTATE, i, &state as *const _ as isize);
        }
    }
    with_state(|s| s.adapters = rows.into_iter().map(|(name, _)| name).collect());
}

/// A temperature limit is only editable while that temperature is shown.
unsafe fn enable_hot_limits(hwnd: HWND) {
    for (check, ids) in [
        (ID_SHOW_CPU, [ID_HOT_CPU, ID_HOT_CPU_SPIN]),
        (ID_SHOW_GPU, [ID_HOT_GPU, ID_HOT_GPU_SPIN]),
    ] {
        let on = IsDlgButtonChecked(hwnd, check as i32) == BST_CHECKED;
        for id in ids {
            EnableWindow(item(hwnd, id), on as i32);
        }
    }
}

unsafe fn apply(hwnd: HWND) {
    let Some(mut config) = with_state(|s| s.config.clone()) else {
        return;
    };
    let selected = send(hwnd, ID_INTERVAL, CB_GETCURSEL, 0, 0);
    if let Some(Some(ms)) = with_state(|s| s.intervals.get(selected as usize).copied()) {
        config.interval_ms = ms;
    }
    let mut ok = 0;
    let offset = GetDlgItemInt(hwnd, ID_OFFSET as i32, &mut ok, 1) as i32;
    if ok != 0 {
        config.offset_x = offset;
    }
    for (id, celsius) in [
        (ID_HOT_CPU, &mut config.hot_cpu_celsius),
        (ID_HOT_GPU, &mut config.hot_gpu_celsius),
    ] {
        let value = GetDlgItemInt(hwnd, id as i32, &mut ok, 0);
        if ok != 0 {
            *celsius = value;
        }
    }
    config.unit_base = if send(hwnd, ID_UNITS, CB_GETCURSEL, 0, 0) == 1 {
        1000
    } else {
        1024
    };
    config.position = if send(hwnd, ID_POSITION, CB_GETCURSEL, 0, 0) == 1 {
        "left".into()
    } else {
        "right".into()
    };
    config.show_ram = IsDlgButtonChecked(hwnd, ID_SHOW_RAM as i32) == BST_CHECKED;
    config.show_cpu_load = IsDlgButtonChecked(hwnd, ID_SHOW_CPU_LOAD as i32) == BST_CHECKED;
    config.show_gpu_load = IsDlgButtonChecked(hwnd, ID_SHOW_GPU_LOAD as i32) == BST_CHECKED;
    config.show_cpu_temp = IsDlgButtonChecked(hwnd, ID_SHOW_CPU as i32) == BST_CHECKED;
    config.show_gpu_temp = IsDlgButtonChecked(hwnd, ID_SHOW_GPU as i32) == BST_CHECKED;
    config.show_vram = IsDlgButtonChecked(hwnd, ID_SHOW_VRAM as i32) == BST_CHECKED;
    let auto = IsDlgButtonChecked(hwnd, ID_AUTO_COLOR as i32) == BST_CHECKED;
    let color = with_state(|s| s.color).unwrap_or((255, 255, 255));
    config.set_custom_color(if auto { None } else { Some(color) });

    let list = item(hwnd, ID_ADAPTERS);
    let adapters = with_state(|s| s.adapters.clone()).unwrap_or_default();
    config.interfaces = adapters
        .into_iter()
        .enumerate()
        .filter(|(i, _)| {
            SendMessageW(list, LVM_GETITEMSTATE, *i, LVIS_STATEIMAGEMASK as isize) >> 12 == 2
        })
        .map(|(_, name)| name)
        .collect();

    let config = config.sanitized();
    // Show the values that were actually applied (after clamping).
    SendMessageW(
        item(hwnd, ID_OFFSET_SPIN),
        UDM_SETPOS32,
        0,
        config.offset_x as isize,
    );
    for (spin, celsius) in [
        (ID_HOT_CPU_SPIN, config.hot_cpu_celsius),
        (ID_HOT_GPU_SPIN, config.hot_gpu_celsius),
    ] {
        SendMessageW(item(hwnd, spin), UDM_SETPOS32, 0, celsius as isize);
    }

    let autostart = IsDlgButtonChecked(hwnd, ID_AUTOSTART as i32) == BST_CHECKED;
    if autostart != sys::autostart_enabled() {
        sys::set_autostart(autostart);
    }

    if let Some(on_apply) = with_state(|s| {
        s.config = config.clone();
        s.on_apply
    }) {
        on_apply(&config);
    }
    set_dirty(hwnd, false);

    // The admin prompt only comes when the CPU temperature is wanted, and
    // direct readings are possible but not set up yet.
    let offer = with_state(|s| s.direct == Status::Available && !s.offered).unwrap_or(false);
    if config.show_cpu_temp && offer {
        toggle_direct(hwnd);
    }
}

unsafe fn choose_font(hwnd: HWND) {
    let Some(config) = with_state(|s| s.config.clone()) else {
        return;
    };
    let dc = GetDC(null_mut());
    let dpi = GetDeviceCaps(dc, LOGPIXELSY as _);
    ReleaseDC(null_mut(), dc);

    let mut logfont: LOGFONTW = std::mem::zeroed();
    logfont.lfHeight = -((config.font_size * dpi as f32 / 72.0).round() as i32);
    logfont.lfWeight = config.font_weight;
    logfont.lfItalic = config.italic as u8;
    logfont.lfCharSet = DEFAULT_CHARSET as _;
    for (dst, src) in logfont.lfFaceName[..31]
        .iter_mut()
        .zip(config.font_family.encode_utf16())
    {
        *dst = src;
    }

    let mut dialog: CHOOSEFONTW = std::mem::zeroed();
    dialog.lStructSize = std::mem::size_of::<CHOOSEFONTW>() as u32;
    dialog.hwndOwner = hwnd;
    dialog.lpLogFont = &mut logfont;
    dialog.Flags = CF_INITTOLOGFONTSTRUCT
        | CF_SCREENFONTS
        | CF_NOVERTFONTS
        | CF_LIMITSIZE
        | CF_FORCEFONTEXIST
        | CF_NOSCRIPTSEL;
    dialog.nSizeMin = config::MIN_FONT_SIZE as i32;
    dialog.nSizeMax = config::MAX_FONT_SIZE as i32;
    if ChooseFontW(&mut dialog) == 0 {
        return;
    }

    let end = logfont
        .lfFaceName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(32);
    let description = with_state(|s| {
        s.config.font_family = String::from_utf16_lossy(&logfont.lfFaceName[..end]);
        s.config.font_size = dialog.iPointSize as f32 / 10.0;
        s.config.font_weight = logfont.lfWeight;
        s.config.italic = logfont.lfItalic != 0;
        s.config = s.config.clone().sanitized();
        font_description(&s.config)
    });
    if let Some(description) = description {
        set_text(hwnd, ID_FONT_LABEL, &description);
        set_dirty(hwnd, true);
    }
}

unsafe fn choose_color(hwnd: HWND) {
    let Some((color, mut custom)) = with_state(|s| (s.color, s.custom_colors)) else {
        return;
    };
    let mut dialog: CHOOSECOLORW = std::mem::zeroed();
    dialog.lStructSize = std::mem::size_of::<CHOOSECOLORW>() as u32;
    dialog.hwndOwner = hwnd;
    dialog.rgbResult = colorref(color);
    dialog.lpCustColors = custom.as_mut_ptr();
    dialog.Flags = CC_RGBINIT | CC_FULLOPEN;
    let chosen = ChooseColorW(&mut dialog) != 0;
    with_state(|s| s.custom_colors = custom);
    if chosen {
        let c = dialog.rgbResult;
        set_swatch(hwnd, (c as u8, (c >> 8) as u8, (c >> 16) as u8));
        set_dirty(hwnd, true);
    }
}

unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    match msg {
        WM_INITDIALOG => {
            set_icons(hwnd);
            init(hwnd);
            1
        }
        WM_CTLCOLORSTATIC if lparam as HWND == item(hwnd, ID_SWATCH) => {
            with_state(|s| s.brush as isize).unwrap_or(0)
        }
        WM_NOTIFY => {
            let header = &*(lparam as *const NMHDR);
            if header.idFrom == ID_ADAPTERS as usize && header.code == LVN_ITEMCHANGED {
                let change = &*(lparam as *const NMLISTVIEW);
                if change.uChanged & LVIF_STATE != 0
                    && (change.uNewState ^ change.uOldState) & LVIS_STATEIMAGEMASK != 0
                {
                    set_dirty(hwnd, true);
                }
            }
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u16;
            let code = (wparam >> 16 & 0xFFFF) as u32;
            match id {
                ID_INTERVAL | ID_UNITS | ID_POSITION if code == CBN_SELCHANGE => {
                    set_dirty(hwnd, true)
                }
                ID_OFFSET | ID_HOT_CPU | ID_HOT_GPU if code == EN_CHANGE => set_dirty(hwnd, true),
                ID_SHOW_CPU | ID_SHOW_GPU => {
                    enable_hot_limits(hwnd);
                    set_dirty(hwnd, true)
                }
                ID_AUTOSTART | ID_SHOW_RAM | ID_SHOW_VRAM | ID_SHOW_CPU_LOAD | ID_SHOW_GPU_LOAD => {
                    set_dirty(hwnd, true)
                }
                _ if id == IDOK as u16 => {
                    apply(hwnd);
                    DestroyWindow(hwnd);
                }
                _ if id == IDCANCEL as u16 => {
                    DestroyWindow(hwnd);
                }
                ID_APPLY => apply(hwnd),
                ID_DIRECT => toggle_direct(hwnd),
                ID_FONT => choose_font(hwnd),
                ID_COLOR => choose_color(hwnd),
                ID_AUTO_COLOR => {
                    let auto = IsDlgButtonChecked(hwnd, ID_AUTO_COLOR as i32) == BST_CHECKED;
                    EnableWindow(item(hwnd, ID_COLOR), (!auto) as i32);
                    if auto {
                        let light = with_state(|s| s.light_taskbar).unwrap_or(false);
                        set_swatch(hwnd, Config::default().color(light));
                    }
                    set_dirty(hwnd, true);
                }
                _ => return 0,
            }
            1
        }
        WM_DIRECT_DONE => {
            let code = wparam as u32;
            let problem = (code != 0).then(|| direct::describe_exit_code(code));
            show_direct_status(hwnd, direct::status(), problem);
            1
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            1
        }
        WM_DESTROY => {
            DIALOG.store(null_mut(), Ordering::Relaxed);
            if let Some(state) = STATE.with(|s| s.borrow_mut().take()) {
                if !state.brush.is_null() {
                    DeleteObject(state.brush);
                }
            }
            1
        }
        _ => 0,
    }
}

/// Registers the common controls used by the dialog (list view, spinners).
pub fn init_common_controls() {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_LISTVIEW_CLASSES | ICC_UPDOWN_CLASS | ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
    };
    unsafe { InitCommonControlsEx(&icc) };
}
