//! Anemon: A network monitor.
//!
//! Shows the current download and upload speed on the Windows taskbar.

#![windows_subsystem = "windows"]

mod config;
mod format;
mod net;
mod sys;
mod widget;

use config::Config;
use net::NetMonitor;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::{Duration, Instant, SystemTime};
use sys::wide;
use widget::Widget;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const HOST_CLASS: &str = "AnemonHost";
const TIMER_ID: usize = 1;
const WM_SHOW_MENU: u32 = WM_APP + 1;

const CMD_AUTOSTART: usize = 1;
const CMD_SETTINGS: usize = 2;
const CMD_EXIT: usize = 3;
const CMD_INTERVAL_BASE: usize = 100;
const INTERVALS_MS: [u32; 5] = [250, 500, 1000, 2000, 5000];

static HOST: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

struct App {
    instance: *mut c_void,
    host: HWND,
    config: Config,
    config_modified: Option<SystemTime>,
    config_checked: Instant,
    light_taskbar: bool,
    net: NetMonitor,
    sampled: Instant,
    widget: Option<Widget>,
    taskbar_created: u32,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state unless it is already borrowed (re-entrant
/// message), in which case the message is simply skipped.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

impl App {
    fn tick(&mut self) {
        if self.config_checked.elapsed() >= Duration::from_secs(1) {
            self.config_checked = Instant::now();
            let modified = config::modified();
            if modified != self.config_modified {
                self.config_modified = modified;
                if let Ok(config) = config::load() {
                    self.apply_config(config);
                }
            }
        }

        let now = Instant::now();
        let seconds = now.duration_since(self.sampled).as_secs_f64().max(1e-3);
        self.sampled = now;
        let (received, sent) = self.net.poll();
        let base = self.config.unit_base as f64;
        let down = format::format_rate(received as f64 / seconds, base);
        let up = format::format_rate(sent as f64 / seconds, base);

        if self.widget.is_none() {
            self.widget = Widget::new(self.instance);
        }
        let color = self.config.color(self.light_taskbar);
        if let Some(widget) = &mut self.widget {
            if !widget.update(&self.config, &up, &down, color) {
                self.widget = None;
            }
        }
    }

    fn apply_config(&mut self, config: Config) {
        if config.interval_ms != self.config.interval_ms {
            unsafe { SetTimer(self.host, TIMER_ID, config.interval_ms, None) };
        }
        self.net.set_interfaces(config.interfaces.clone());
        self.config = config;
    }

    fn save_config(&mut self) {
        let _ = config::save(&self.config);
        self.config_modified = config::modified();
    }
}

unsafe extern "system" fn host_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam == TIMER_ID => {
            with_app(App::tick);
            0
        }
        WM_SHOW_MENU => {
            show_menu(hwnd);
            0
        }
        WM_SETTINGCHANGE => {
            with_app(|app| app.light_taskbar = sys::light_taskbar());
            0
        }
        WM_DESTROY => {
            with_app(|app| app.widget = None);
            PostQuitMessage(0);
            0
        }
        _ => {
            let taskbar_created = with_app(|app| app.taskbar_created).unwrap_or(0);
            if msg != 0 && msg == taskbar_created {
                // Explorer restarted: rebuild the widget on the new taskbar.
                with_app(|app| app.widget = None);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

unsafe extern "system" fn widget_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_RBUTTONUP => {
            PostMessageW(HOST.load(Ordering::Relaxed), WM_SHOW_MENU, 0, 0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn interval_label(ms: u32) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{} s", ms / 1000)
    }
}

unsafe fn show_menu(host: HWND) {
    let Some(current) = with_app(|app| app.config.interval_ms) else {
        return;
    };
    let checked = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };

    let menu = CreatePopupMenu();
    let intervals = CreatePopupMenu();
    for (i, ms) in INTERVALS_MS.iter().enumerate() {
        let label = wide(&interval_label(*ms));
        AppendMenuW(
            intervals,
            MF_STRING | checked(*ms == current),
            CMD_INTERVAL_BASE + i,
            label.as_ptr(),
        );
    }
    let title = wide(concat!("Anemon ", env!("CARGO_PKG_VERSION")));
    let interval = wide("Update interval");
    let autostart = wide("Start with Windows");
    let settings = wide("Edit settings\u{2026}");
    let exit = wide("Exit");
    AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, title.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_POPUP, intervals as usize, interval.as_ptr());
    AppendMenuW(
        menu,
        MF_STRING | checked(sys::autostart_enabled()),
        CMD_AUTOSTART,
        autostart.as_ptr(),
    );
    AppendMenuW(menu, MF_STRING, CMD_SETTINGS, settings.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, CMD_EXIT, exit.as_ptr());

    let mut cursor = POINT { x: 0, y: 0 };
    GetCursorPos(&mut cursor);
    SetForegroundWindow(host);
    let command = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        cursor.x,
        cursor.y,
        0,
        host,
        null(),
    ) as usize;
    PostMessageW(host, WM_NULL, 0, 0);
    DestroyMenu(menu);

    match command {
        CMD_AUTOSTART => {
            sys::set_autostart(!sys::autostart_enabled());
        }
        CMD_SETTINGS => {
            let path = config::path();
            if !path.exists() {
                with_app(App::save_config);
            }
            let (verb, editor, file) = (
                wide("open"),
                wide("notepad.exe"),
                wide(&format!("\"{}\"", path.display())),
            );
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                editor.as_ptr(),
                file.as_ptr(),
                null(),
                SW_SHOWNORMAL,
            );
        }
        CMD_EXIT => {
            DestroyWindow(host);
        }
        c if (CMD_INTERVAL_BASE..CMD_INTERVAL_BASE + INTERVALS_MS.len()).contains(&c) => {
            let ms = INTERVALS_MS[c - CMD_INTERVAL_BASE];
            with_app(|app| {
                let mut config = app.config.clone();
                config.interval_ms = ms;
                app.apply_config(config);
                app.save_config();
            });
        }
        _ => {}
    }
}

fn register_class(instance: *mut c_void, name: &[u16], proc_: WNDPROC) {
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: proc_,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: name.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&class);
    }
}

fn main() {
    unsafe {
        let mutex_name = wide("Local\\Anemon.NetworkMonitor");
        let mutex = CreateMutexW(null(), 1, mutex_name.as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            return; // Already running.
        }

        let instance = GetModuleHandleW(null());
        let host_class = wide(HOST_CLASS);
        let widget_class = wide(widget::CLASS_NAME);
        register_class(instance, &host_class, Some(host_proc));
        register_class(instance, &widget_class, Some(widget_proc));

        // A hidden top-level window: receives timers, menu commands and the
        // broadcasts (theme changes, TaskbarCreated) that child windows miss.
        let host = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            host_class.as_ptr(),
            host_class.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if host.is_null() {
            return;
        }
        HOST.store(host, Ordering::Relaxed);

        let config = config::load().unwrap_or_default();
        let taskbar_created_name = wide("TaskbarCreated");
        let app = App {
            instance,
            host,
            config_modified: config::modified(),
            config_checked: Instant::now(),
            light_taskbar: sys::light_taskbar(),
            net: NetMonitor::new(config.interfaces.clone()),
            sampled: Instant::now(),
            widget: None,
            taskbar_created: RegisterWindowMessageW(taskbar_created_name.as_ptr()),
            config,
        };
        SetTimer(host, TIMER_ID, app.config.interval_ms, None);
        APP.with(|cell| *cell.borrow_mut() = Some(app));
        with_app(App::tick);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|cell| cell.borrow_mut().take());
    }
}
