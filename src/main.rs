//! Anemon: A network monitor.
//!
//! Shows the current download and upload speed on the Windows taskbar, and
//! optionally the RAM and VRAM usage, the CPU and GPU usage and their
//! temperatures. Its tooltip has the details.

#![windows_subsystem = "windows"]

mod config;
mod direct;
mod format;
mod gpu;
mod net;
mod pawnio;
mod sensors;
mod settings;
mod sys;
mod widget;

use config::Config;
use format::{TYPICAL_CELSIUS, TYPICAL_PERCENT};
use net::NetMonitor;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant};
use sys::wide;
use widget::{Column, Stat, Widget};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    SHAppBarMessage, ABM_NEW, ABM_REMOVE, ABN_FULLSCREENAPP, APPBARDATA,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const HOST_CLASS: &str = "AnemonHost";
/// Resource ID of the icon embedded by `build.rs` (`assets/anemon.rc`).
pub const APP_ICON_ID: u16 = 1;
const TIMER_ID: usize = 1;
/// Watches the mouse while it is on the widget, for the tooltip.
const TIMER_HOVER: usize = 2;
/// How long the mouse rests on the widget before the tooltip shows.
const TOOLTIP_DELAY: Duration = Duration::from_millis(500);
const WM_SHOW_MENU: u32 = WM_APP + 1;
const WM_SHOW_SETTINGS: u32 = WM_APP + 2;
/// Appbar notifications from the shell (a full-screen window opened/closed).
const WM_APPBAR: u32 = WM_APP + 3;
/// The mouse came onto the widget.
const WM_REFRESH: u32 = WM_APP + 4;

const CMD_AUTOSTART: usize = 1;
const CMD_SETTINGS: usize = 2;
const CMD_EXIT: usize = 3;
const CMD_INTERVAL_BASE: usize = 100;

static HOST: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// The mouse was on the widget at the last tick.
static HOVERED: AtomicBool = AtomicBool::new(false);

struct App {
    instance: *mut c_void,
    host: HWND,
    config: Config,
    light_taskbar: bool,
    net: NetMonitor,
    cpu_load: sensors::CpuLoad,
    gpus: gpu::Monitor,
    sampled: Instant,
    /// Since when the mouse is on the widget.
    hover_since: Option<Instant>,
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
        let now = Instant::now();
        let seconds = now.duration_since(self.sampled).as_secs_f64().max(1e-3);
        self.sampled = now;
        let config = &self.config;
        let (received, sent) = self.net.poll();
        let base = config.unit_base as f64;
        let rate = |bytes: u64| format::format_rate(bytes as f64 / seconds, base);
        let mut columns = vec![Column::Network {
            up: rate(sent),
            down: rate(received),
        }];

        // The details are gathered only while the mouse is on the widget
        // (for its tooltip), or when the widget shows them.
        let hovered = HOVERED.load(Ordering::Relaxed);
        let memory = sensors::memory();
        let cpu_load = self.cpu_load.read();
        let cpu_temp = config
            .show_cpu_temp
            .then(sensors::cpu_temperature)
            .flatten();
        let want_vram = config.show_vram || hovered;
        let want_gpu_load = config.show_gpu_load || hovered;
        let gpus = if want_vram || want_gpu_load || config.show_gpu_temp {
            self.gpus.read(want_vram, want_gpu_load)
        } else {
            Vec::new()
        };
        let gpu_temp = gpu::hottest(&gpus);

        let percent = |p: Option<f32>| {
            p.map_or_else(
                || "--%".into(),
                |p| format::format_percent(p.round() as u32),
            )
        };
        let celsius = |c: Option<f32>| (format::format_celsius(c), TYPICAL_CELSIUS);
        let hot = |c: Option<f32>, limit: u32| c.is_some_and(|c| c >= limit as f32);
        let mut stats = Vec::new();
        let mut stat = |label, values: Vec<(String, &'static str)>, hot| {
            if !values.is_empty() {
                stats.push(Stat { label, values, hot });
            }
        };
        let ram = memory.as_ref().map(|m| m.percent as f32);
        let vram = gpu::fullest_vram(&gpus).map(|p| p as f32);
        stat(
            widget::LABEL_RAM,
            when(config.show_ram, || (percent(ram), TYPICAL_PERCENT)),
            false,
        );
        stat(
            widget::LABEL_CPU,
            [
                when(config.show_cpu_load, || {
                    (percent(cpu_load), TYPICAL_PERCENT)
                }),
                when(config.show_cpu_temp, || celsius(cpu_temp)),
            ]
            .concat(),
            config.show_cpu_temp && hot(cpu_temp, config.hot_cpu_celsius),
        );
        stat(
            widget::LABEL_VRAM,
            when(config.show_vram, || (percent(vram), TYPICAL_PERCENT)),
            false,
        );
        stat(
            widget::LABEL_GPU,
            [
                when(config.show_gpu_load, || {
                    (percent(gpu::busiest(&gpus)), TYPICAL_PERCENT)
                }),
                when(config.show_gpu_temp, || celsius(gpu_temp)),
            ]
            .concat(),
            config.show_gpu_temp && hot(gpu_temp, config.hot_gpu_celsius),
        );
        // Two lines per column, like the speeds.
        for lines in stats.chunks(2) {
            columns.push(Column::Stats(lines.to_vec()));
        }

        let adapters: Vec<(String, String, String)> = self
            .net
            .per_adapter()
            .iter()
            .map(|(name, rx, tx)| (name.clone(), rate(*rx), rate(*tx)))
            .collect();
        let tooltip = details(&Details {
            adapters: &adapters,
            memory: memory.as_ref().map(|m| (m.used, m.total, m.percent)),
            cpu_load,
            cpu_temp: config
                .show_cpu_temp
                .then(|| (cpu_temp, sensors::cpu_temperature_source())),
            gpus: &gpus,
        });

        if self.widget.is_none() {
            self.widget = Widget::new(self.instance, self.host);
        }
        let color = self.config.color(self.light_taskbar);
        if let Some(widget) = &mut self.widget {
            widget.set_tooltip(&tooltip);
            if !widget.update(&self.config, &columns, color) {
                self.widget = None;
            }
        }
    }

    /// The mouse came onto the widget: gather the details for the tooltip,
    /// and watch until the mouse leaves.
    fn hover_started(&mut self) {
        self.hover_since = Some(Instant::now());
        self.tick();
        unsafe { SetTimer(self.host, TIMER_HOVER, 100, None) };
    }

    /// Shows the tooltip once the mouse rested on the widget for a moment,
    /// hides it when the mouse left.
    fn check_hover(&mut self) {
        let since = self.hover_since;
        if let Some(widget) = self.widget.as_mut().filter(|w| w.hovered()) {
            if since.is_some_and(|t| t.elapsed() >= TOOLTIP_DELAY) {
                widget.show_tooltip(true);
            }
            return;
        }
        if let Some(widget) = &mut self.widget {
            widget.show_tooltip(false);
        }
        self.hover_since = None;
        HOVERED.store(false, Ordering::Relaxed);
        unsafe { KillTimer(self.host, TIMER_HOVER) };
    }

    fn apply_config(&mut self, config: Config) {
        if config.interval_ms != self.config.interval_ms {
            unsafe { SetTimer(self.host, TIMER_ID, config.interval_ms, None) };
        }
        self.net.set_interfaces(config.interfaces.clone());
        sensors::set_temperature_enabled(config.show_cpu_temp);
        self.config = config;
        if let Err(e) = config::save(&self.config) {
            debug!("saving settings failed: {e}");
        }
    }
}

/// `[f()]` if `on`, else nothing.
fn when<T>(on: bool, f: impl FnOnce() -> T) -> Vec<T> {
    if on {
        vec![f()]
    } else {
        Vec::new()
    }
}

/// What the tooltip shows.
struct Details<'a> {
    /// (name, download, upload) of each counted adapter.
    adapters: &'a [(String, String, String)],
    /// (used, total, percent).
    memory: Option<(u64, u64, u32)>,
    cpu_load: Option<f32>,
    /// The CPU temperature and where it comes from, when it is on.
    cpu_temp: Option<(Option<f32>, &'static str)>,
    gpus: &'a [gpu::Gpu],
}

/// The tooltip's text, one line per adapter, RAM, CPU and GPU.
fn details(d: &Details) -> String {
    let mut lines = Vec::new();
    for (name, down, up) in d.adapters {
        lines.push(format!("{name}: \u{2193} {down}   \u{2191} {up}"));
    }
    if d.adapters.is_empty() {
        lines.push("No network adapter connected".into());
    }
    if let Some((used, total, percent)) = d.memory {
        lines.push(format!(
            "RAM: {} of {} ({percent}%)",
            format::format_gigabytes(used),
            format::format_gigabytes(total)
        ));
    }
    let mut cpu = Vec::new();
    if let Some(load) = d.cpu_load {
        cpu.push(format!("{:.0}%", load));
    }
    match d.cpu_temp {
        Some((Some(c), source)) => {
            cpu.push(format!("{} ({source})", format::format_celsius(Some(c))))
        }
        Some((None, _)) => cpu.push("no temperature reading".into()),
        None => {}
    }
    if !cpu.is_empty() {
        lines.push(format!("CPU: {}", cpu.join(" \u{B7} ")));
    }
    for gpu in d.gpus {
        let mut parts = Vec::new();
        if let Some(load) = gpu.load {
            parts.push(format!("{:.0}%", load));
        }
        if gpu.temperature.is_some() {
            parts.push(format::format_celsius(gpu.temperature));
        }
        if let (Some(used), Some(percent)) = (gpu.vram_used, gpu.vram_percent()) {
            parts.push(format!(
                "VRAM {} of {} ({percent}%)",
                format::format_gigabytes(used),
                format::format_gigabytes(gpu.vram_total)
            ));
        }
        if parts.is_empty() {
            lines.push(gpu.name.clone());
        } else {
            lines.push(format!("{}: {}", gpu.name, parts.join(" \u{B7} ")));
        }
    }
    lines.join("\n")
}

/// Called by the Settings window on OK/Apply. Redraws right away, so the
/// change shows without waiting for the next tick.
fn apply_settings(config: &Config) {
    with_app(|app| {
        app.apply_config(config.clone());
        app.tick();
    });
}

fn open_settings() {
    if let Some((config, light)) = with_app(|app| (app.config.clone(), app.light_taskbar)) {
        settings::show(&config, light, apply_settings);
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
        WM_TIMER if wparam == TIMER_HOVER => {
            with_app(App::check_hover);
            0
        }
        WM_REFRESH => {
            with_app(App::hover_started);
            0
        }
        WM_APPBAR if wparam == ABN_FULLSCREENAPP as usize => {
            // Hide (or show) the widget right away, not at the next tick.
            with_app(App::tick);
            0
        }
        WM_SHOW_MENU => {
            show_menu(hwnd);
            0
        }
        WM_SHOW_SETTINGS => {
            open_settings();
            0
        }
        WM_SETTINGCHANGE => {
            with_app(|app| app.light_taskbar = sys::light_taskbar());
            0
        }
        WM_DESTROY => {
            let dialog = settings::dialog();
            if !dialog.is_null() {
                DestroyWindow(dialog);
            }
            with_app(|app| app.widget = None);
            appbar(hwnd, ABM_REMOVE);
            PostQuitMessage(0);
            0
        }
        _ => {
            let taskbar_created = with_app(|app| app.taskbar_created).unwrap_or(0);
            if msg != 0 && msg == taskbar_created {
                // Explorer restarted: rebuild the widget on the new taskbar.
                with_app(|app| app.widget = None);
                appbar(hwnd, ABM_NEW);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

/// Registers (`ABM_NEW`) or removes the host as an appbar. It reserves no
/// screen space; it only makes the shell send `ABN_FULLSCREENAPP`.
fn appbar(host: HWND, message: u32) {
    let mut data: APPBARDATA = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
    data.hWnd = host;
    data.uCallbackMessage = WM_APPBAR;
    unsafe { SHAppBarMessage(message, &mut data) };
}

unsafe extern "system" fn widget_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let host = HOST.load(Ordering::Relaxed);
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_MOUSEMOVE => {
            // Fresh details before the tooltip shows (it waits half a second).
            if !HOVERED.swap(true, Ordering::Relaxed) {
                PostMessageW(host, WM_REFRESH, 0, 0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_RBUTTONUP => {
            PostMessageW(host, WM_SHOW_MENU, 0, 0);
            0
        }
        WM_LBUTTONDBLCLK => {
            PostMessageW(host, WM_SHOW_SETTINGS, 0, 0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_menu(host: HWND) {
    let Some(current) = with_app(|app| app.config.interval_ms) else {
        return;
    };
    let checked = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };

    let menu = CreatePopupMenu();
    let intervals = CreatePopupMenu();
    for (i, ms) in config::INTERVAL_CHOICES_MS.iter().enumerate() {
        let label = wide(&config::interval_label(*ms));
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
    let settings = wide("Settings\u{2026}");
    let exit = wide("Exit");
    AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, title.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, CMD_SETTINGS, settings.as_ptr());
    AppendMenuW(menu, MF_POPUP, intervals as usize, interval.as_ptr());
    AppendMenuW(
        menu,
        MF_STRING | checked(sys::autostart_enabled()),
        CMD_AUTOSTART,
        autostart.as_ptr(),
    );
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
        CMD_SETTINGS => open_settings(),
        CMD_EXIT => {
            DestroyWindow(host);
        }
        c if (CMD_INTERVAL_BASE..CMD_INTERVAL_BASE + config::INTERVAL_CHOICES_MS.len())
            .contains(&c) =>
        {
            let ms = config::INTERVAL_CHOICES_MS[c - CMD_INTERVAL_BASE];
            with_app(|app| {
                let config = Config {
                    interval_ms: ms,
                    ..app.config.clone()
                };
                app.apply_config(config);
            });
        }
        _ => {}
    }
}

fn register_class(instance: *mut c_void, name: &[u16], style: u32, proc_: WNDPROC) {
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style,
            lpfnWndProc: proc_,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: LoadIconW(instance, APP_ICON_ID as usize as *const u16),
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
    match std::env::args().nth(1).as_deref() {
        Some(direct::HELPER_ARG) => return direct::run_helper(),
        Some(direct::INSTALL_ARG) => std::process::exit(direct::install_task() as i32),
        Some(direct::REMOVE_ARG) => std::process::exit(direct::remove_task() as i32),
        _ => {}
    }
    unsafe {
        let mutex_name = wide("Local\\Anemon.NetworkMonitor");
        let mutex = CreateMutexW(null(), 1, mutex_name.as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            // Already running (e.g. started again from the Start menu):
            // open the Settings window of the running instance.
            let host_class = wide(HOST_CLASS);
            let host = FindWindowW(host_class.as_ptr(), null());
            if !host.is_null() {
                AllowSetForegroundWindow(ASFW_ANY);
                PostMessageW(host, WM_SHOW_SETTINGS, 0, 0);
            }
            return;
        }

        settings::init_common_controls();
        let instance = GetModuleHandleW(null());
        let host_class = wide(HOST_CLASS);
        let widget_class = wide(widget::CLASS_NAME);
        register_class(instance, &host_class, 0, Some(host_proc));
        register_class(instance, &widget_class, CS_DBLCLKS, Some(widget_proc));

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
        appbar(host, ABM_NEW);

        let config = config::load();
        sensors::set_temperature_enabled(config.show_cpu_temp);
        let taskbar_created_name = wide("TaskbarCreated");
        let app = App {
            instance,
            host,
            light_taskbar: sys::light_taskbar(),
            net: NetMonitor::new(config.interfaces.clone()),
            cpu_load: sensors::CpuLoad::default(),
            gpus: gpu::Monitor::default(),
            sampled: Instant::now(),
            hover_since: None,
            widget: None,
            taskbar_created: RegisterWindowMessageW(taskbar_created_name.as_ptr()),
            config,
        };
        SetTimer(host, TIMER_ID, app.config.interval_ms, None);
        APP.with(|cell| *cell.borrow_mut() = Some(app));
        with_app(App::tick);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            let dialog = settings::dialog();
            if !dialog.is_null() && IsDialogMessageW(dialog, &msg) != 0 {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|cell| cell.borrow_mut().take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_lists_the_details() {
        let adapters = [(
            "Wi-Fi".to_string(),
            "5.51 MB/s".to_string(),
            "171 KB/s".to_string(),
        )];
        let gpus = [gpu::Gpu {
            name: "NVIDIA GeForce RTX 3060".into(),
            temperature: Some(61.0),
            vram_used: Some(3 << 30),
            vram_total: 12 << 30,
            load: Some(30.4),
        }];
        let text = details(&Details {
            adapters: &adapters,
            memory: Some((7 << 30, 16 << 30, 44)),
            cpu_load: Some(12.2),
            cpu_temp: Some((Some(52.0), "PawnIO")),
            gpus: &gpus,
        });
        assert_eq!(
            text,
            "Wi-Fi: \u{2193} 5.51 MB/s   \u{2191} 171 KB/s\n\
             RAM: 7.0 GB of 16.0 GB (44%)\n\
             CPU: 12% \u{B7} 52\u{B0}C (PawnIO)\n\
             NVIDIA GeForce RTX 3060: 30% \u{B7} 61\u{B0}C \u{B7} VRAM 3.0 GB of 12.0 GB (25%)"
        );
        // Nothing known, CPU temperature on but no reading.
        let text = details(&Details {
            adapters: &[],
            memory: None,
            cpu_load: None,
            cpu_temp: Some((None, "none")),
            gpus: &[],
        });
        assert_eq!(
            text,
            "No network adapter connected\nCPU: no temperature reading"
        );
    }
}
