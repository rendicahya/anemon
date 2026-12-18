//! The per-pixel-alpha window that shows the speeds on the taskbar.
//!
//! The window is embedded as a child of the taskbar (`Shell_TrayWnd`), so it
//! moves, hides and auto-hides together with it. If embedding fails it falls
//! back to a topmost popup laid over the taskbar. Either way it hides while a
//! full-screen window covers the taskbar's monitor.
//!
//! Text is drawn with Direct2D/DirectWrite into a premultiplied BGRA bitmap,
//! which gives properly antialiased text with real per-pixel alpha.

use crate::config::{Config, DEFAULT_FONT};
use crate::format::widest_samples;
use crate::sys::wide;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows::core::{w, PCWSTR};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_METRICS, DWRITE_FONT_STRETCH, DWRITE_FONT_STYLE, DWRITE_FONT_WEIGHT,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::LOGFONTW;
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const CLASS_NAME: &str = "AnemonWidget";
const ARROW_UP: &str = "\u{2191}";
const ARROW_DOWN: &str = "\u{2193}";
pub const LABEL_RAM: &str = "RAM";
pub const LABEL_CPU: &str = "CPU";
pub const LABEL_GPU: &str = "GPU";
pub const LABEL_VRAM: &str = "VRAM";

/// One line of a stats column, e.g. "CPU 12% 52°C".
#[derive(Clone, Debug, PartialEq)]
pub struct Stat {
    pub label: &'static str,
    /// The values, each with a sample that reserves its width ("88%").
    pub values: Vec<(String, &'static str)>,
    /// Too hot a temperature: the line is drawn white on red.
    pub hot: bool,
}

/// One column of text on the widget. Speeds are right-aligned; stat values
/// sit right after their label. Every column has a fixed width so it does not
/// jitter.
#[derive(Clone, Debug, PartialEq)]
pub enum Column {
    /// Upload and download speed.
    Network { up: String, down: String },
    /// RAM usage, CPU usage and temperature, ...
    Stats(Vec<Stat>),
}

impl Column {
    fn line_count(&self) -> usize {
        match self {
            Column::Network { .. } => 2,
            Column::Stats(lines) => lines.len(),
        }
    }
}

/// Background and text colour of a hot line.
const HOT_BACKGROUND: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.8,
    g: 0.1,
    b: 0.1,
    a: 1.0,
};
const HOT_TEXT: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
};

type FontKey = (String, u32, i32, bool, u32);

struct Fonts {
    key: FontKey,
    arrows: IDWriteTextFormat,
    values: IDWriteTextFormat,
    line_height: f32,
    arrow_width: f32,
    value_width: f32,
    /// (label, its width incl. a trailing space).
    label_widths: Vec<(&'static str, f32)>,
    /// Width of each stat value slot, by (label, position in the line,
    /// sample): the sample's width, or the widest value seen since, see
    /// `fit_stats`.
    slots: Vec<(SlotKey, f32)>,
    /// Space between two values on a line.
    space: f32,
    pad: f32,
}

type SlotKey = (&'static str, usize, &'static str);

impl Fonts {
    fn slot(&self, key: SlotKey) -> f32 {
        self.slots
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(0.0, |(_, w)| *w)
    }

    fn label_width(&self, label: &str) -> f32 {
        self.label_widths
            .iter()
            .find(|(l, _)| *l == label)
            .map_or(0.0, |(_, w)| *w)
    }

    /// Width of a stat line's values, the spaces between them included.
    fn values_width(&self, stat: &Stat) -> f32 {
        let slots: f32 = stat
            .values
            .iter()
            .enumerate()
            .map(|(i, (_, sample))| self.slot((stat.label, i, sample)))
            .sum();
        slots + self.space * stat.values.len().saturating_sub(1) as f32
    }

    /// (label width, value width) of a column. A stats column is only as wide
    /// as its own labels and values need, so "RAM 45%" has no "VRAM"/"°C" gap.
    fn widths(&self, column: &Column) -> (f32, f32) {
        match column {
            Column::Network { .. } => (self.arrow_width, self.value_width),
            Column::Stats(lines) => lines.iter().fold((0.0, 0.0), |(lw, vw), stat| {
                (
                    f32::max(lw, self.label_width(stat.label)),
                    f32::max(vw, self.values_width(stat)),
                )
            }),
        }
    }

    /// Space between two columns.
    fn gap(&self) -> f32 {
        self.pad * 2.0
    }

    /// Width of the columns laid out side by side, without the outer padding.
    fn row_width(&self, columns: &[Column]) -> f32 {
        let widths: f32 = columns
            .iter()
            .map(|c| {
                let (label, value) = self.widths(c);
                label + value
            })
            .sum();
        widths + self.gap() * columns.len().saturating_sub(1) as f32
    }
}

struct Renderer {
    _factory: ID2D1Factory,
    target: ID2D1DCRenderTarget,
    dwrite: IDWriteFactory,
}

impl Renderer {
    fn new() -> windows::core::Result<Self> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                // 96 DPI: one DIP is one pixel, we scale fonts ourselves.
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let target = factory.CreateDCRenderTarget(&properties)?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(Self {
                _factory: factory,
                target,
                dwrite,
            })
        }
    }

    /// Maps a GDI-style font choice (as returned by the font dialog) to a
    /// DirectWrite family, weight, style and stretch.
    fn resolve_font(
        &self,
        face: &str,
        weight: i32,
        italic: bool,
    ) -> windows::core::Result<(
        Vec<u16>,
        DWRITE_FONT_WEIGHT,
        DWRITE_FONT_STYLE,
        DWRITE_FONT_STRETCH,
        DWRITE_FONT_METRICS,
    )> {
        unsafe {
            let mut logfont = LOGFONTW {
                lfWeight: weight,
                lfItalic: italic as u8,
                ..Default::default()
            };
            for (dst, src) in logfont.lfFaceName[..31].iter_mut().zip(face.encode_utf16()) {
                *dst = src;
            }
            let font = self
                .dwrite
                .GetGdiInterop()?
                .CreateFontFromLOGFONT(&logfont)?;
            let names = font.GetFontFamily()?.GetFamilyNames()?;
            let mut family = vec![0u16; names.GetStringLength(0)? as usize + 1];
            names.GetString(0, &mut family)?;
            let mut metrics = DWRITE_FONT_METRICS::default();
            font.GetMetrics(&mut metrics);
            Ok((
                family,
                font.GetWeight(),
                font.GetStyle(),
                font.GetStretch(),
                metrics,
            ))
        }
    }

    /// Width of `text` in `format`, trailing spaces included.
    fn measure(&self, format: &IDWriteTextFormat, text: &str) -> f32 {
        let text: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let mut m = DWRITE_TEXT_METRICS::default();
            match self
                .dwrite
                .CreateTextLayout(&text, format, 10_000.0, 1_000.0)
            {
                Ok(layout) if layout.GetMetrics(&mut m).is_ok() => {
                    m.widthIncludingTrailingWhitespace
                }
                _ => 0.0,
            }
        }
    }

    fn create_fonts(&self, config: &Config, dpi: u32) -> windows::core::Result<Fonts> {
        let (family, weight, style, stretch, metrics) = self
            .resolve_font(&config.font_family, config.font_weight, config.italic)
            .or_else(|_| self.resolve_font(DEFAULT_FONT, config.font_weight, config.italic))?;
        let size = config.font_size * dpi as f32 / 72.0;
        let format = |alignment: DWRITE_TEXT_ALIGNMENT| unsafe {
            let format = self.dwrite.CreateTextFormat(
                PCWSTR(family.as_ptr()),
                None,
                weight,
                style,
                stretch,
                size,
                w!(""),
            )?;
            format.SetTextAlignment(alignment)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            windows::core::Result::Ok(format)
        };
        let arrows = format(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        let values = format(DWRITE_TEXT_ALIGNMENT_TRAILING)?;

        let measure = |text: &str| self.measure(&arrows, text);
        let arrow_width = measure(&format!("{ARROW_UP} ")).max(measure(&format!("{ARROW_DOWN} ")));
        let value_width = widest_samples()
            .iter()
            .map(|s| measure(s))
            .fold(0.0, f32::max);
        let label_widths = [LABEL_RAM, LABEL_VRAM, LABEL_CPU, LABEL_GPU]
            .iter()
            .map(|&label| (label, measure(&format!("{label} "))))
            .collect();
        let space = measure(" ");
        let em = metrics.designUnitsPerEm.max(1) as f32;
        let line_height = (metrics.ascent + metrics.descent) as f32 / em * size;

        Ok(Fonts {
            key: font_key(config, dpi),
            arrows,
            values,
            line_height: line_height.ceil(),
            arrow_width,
            value_width,
            label_widths,
            slots: Vec::new(),
            space,
            pad: (4 * dpi / 96) as f32,
        })
    }
}

fn font_key(config: &Config, dpi: u32) -> FontKey {
    (
        config.font_family.clone(),
        config.font_size.to_bits(),
        config.font_weight,
        config.italic,
        dpi,
    )
}

pub struct Widget {
    hwnd: HWND,
    embedded: bool,
    dc: HDC,
    bitmap: HBITMAP,
    bitmap_size: (i32, i32),
    renderer: Renderer,
    fonts: Option<Fonts>,
    placement: Option<(i32, i32, i32, i32)>,
    /// The taskbar is vertical (Windows 10 docked left/right).
    vertical: bool,
    drawn: Option<(Vec<Column>, (u8, u8, u8))>,
    shown: bool,
    /// The tooltip with the details, and its current text (NUL-terminated).
    tooltip: HWND,
    tooltip_text: Vec<u16>,
    tooltip_shown: bool,
}

/// The tooltip's one tool. It is a tracking tool, shown and placed by us:
/// a tooltip that watches the mouse itself does not show for a window inside
/// the taskbar (another process's window).
unsafe fn tool_info(widget: HWND, text: *mut u16) -> windows_sys::Win32::UI::Controls::TTTOOLINFOW {
    use windows_sys::Win32::UI::Controls::*;
    TTTOOLINFOW {
        cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
        uFlags: TTF_TRACK | TTF_ABSOLUTE,
        hwnd: widget,
        uId: 1,
        lpszText: text,
        ..std::mem::zeroed()
    }
}

/// Creates the tooltip with the details. It is owned by `owner` (our own
/// top-level window), not by the taskbar.
unsafe fn create_tooltip(
    instance: *mut c_void,
    widget: HWND,
    owner: HWND,
    text: &mut [u16],
) -> HWND {
    use windows_sys::Win32::UI::Controls::*;
    let tooltip = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        TOOLTIPS_CLASSW,
        null(),
        WS_POPUP | TTS_NOPREFIX | TTS_ALWAYSTIP,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        owner,
        null_mut(),
        instance,
        null(),
    );
    if tooltip.is_null() {
        return tooltip;
    }
    let tool = tool_info(widget, text.as_mut_ptr());
    SendMessageW(tooltip, TTM_ADDTOOLW, 0, &tool as *const _ as isize);
    // A maximum width makes "\r\n" start a new line.
    SendMessageW(tooltip, TTM_SETMAXTIPWIDTH, 0, 1000);
    tooltip
}

/// Height of all columns stacked on top of each other.
fn stacked_height(fonts: &Fonts, columns: &[Column]) -> f32 {
    let lines: usize = columns.iter().map(Column::line_count).sum();
    fonts.line_height * lines as f32 + fonts.gap() * columns.len().saturating_sub(1) as f32
}

pub fn find_taskbar() -> HWND {
    let class = wide("Shell_TrayWnd");
    unsafe { FindWindowW(class.as_ptr(), null()) }
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    (!hwnd.is_null() && unsafe { GetWindowRect(hwnd, &mut rect) } != 0).then_some(rect)
}

/// Whether the taskbar is hidden or covered by a full-screen window (a video,
/// a game, a presentation) on its monitor, so the widget must not show.
fn taskbar_covered(taskbar: HWND) -> bool {
    unsafe {
        if IsWindowVisible(taskbar) == 0 {
            return true;
        }
        let foreground = GetForegroundWindow();
        if foreground.is_null() {
            return false;
        }
        // Explorer's own windows (desktop, Task View, Alt+Tab) and ours
        // cover the screen without hiding the taskbar.
        let mut shell_pid = 0;
        let mut pid = 0;
        GetWindowThreadProcessId(taskbar, &mut shell_pid);
        GetWindowThreadProcessId(foreground, &mut pid);
        if pid == shell_pid || pid == std::process::id() {
            return false;
        }
        // A maximized window with a title bar covers the whole monitor when
        // the taskbar auto-hides, but the taskbar still pops up over it.
        let captioned = GetWindowLongW(foreground, GWL_STYLE) as u32 & WS_CAPTION == WS_CAPTION;
        if captioned && IsZoomed(foreground) != 0 {
            return false;
        }
        let monitor = MonitorFromWindow(taskbar, MONITOR_DEFAULTTONEAREST);
        if MonitorFromWindow(foreground, MONITOR_DEFAULTTONULL) != monitor {
            return false;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let Some(rect) = window_rect(foreground) else {
            return false;
        };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return false;
        }
        let m = info.rcMonitor;
        rect.left <= m.left && rect.top <= m.top && rect.right >= m.right && rect.bottom >= m.bottom
    }
}

impl Widget {
    /// Creates the widget window. Returns `None` if there is no taskbar yet.
    pub fn new(instance: *mut c_void, owner: HWND) -> Option<Self> {
        let taskbar = find_taskbar();
        if taskbar.is_null() {
            return None;
        }
        let renderer = match Renderer::new() {
            Ok(renderer) => renderer,
            Err(e) => {
                crate::debug!("Direct2D init failed: {e}");
                return None;
            }
        };
        let class = wide(CLASS_NAME);
        let title = wide("Anemon");
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                class.as_ptr(),
                title.as_ptr(),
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
            if hwnd.is_null() {
                crate::debug!("CreateWindowExW failed: {}", GetLastError());
                return None;
            }

            let embedded = std::env::var_os("ANEMON_NO_EMBED").is_none() && {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_CHILD | WS_CLIPSIBLINGS) as isize);
                SetWindowLongPtrW(
                    hwnd,
                    GWL_EXSTYLE,
                    (WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize,
                );
                SetParent(hwnd, taskbar);
                GetParent(hwnd) == taskbar
            };
            if !embedded {
                SetParent(hwnd, null_mut());
                SetWindowLongPtrW(hwnd, GWL_STYLE, WS_POPUP as isize);
                SetWindowLongPtrW(
                    hwnd,
                    GWL_EXSTYLE,
                    (WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST) as isize,
                );
            }
            crate::debug!("widget created, embedded={embedded}");

            Some(Self {
                hwnd,
                embedded,
                dc: CreateCompatibleDC(null_mut()),
                bitmap: null_mut(),
                bitmap_size: (0, 0),
                renderer,
                fonts: None,
                placement: None,
                vertical: false,
                drawn: None,
                shown: false,
                tooltip: create_tooltip(instance, hwnd, owner, &mut [0]),
                tooltip_text: vec![0],
                tooltip_shown: false,
            })
        }
    }

    /// Sets the tooltip's text; lines are separated by "\n".
    pub fn set_tooltip(&mut self, text: &str) {
        let text = wide(&text.replace('\n', "\r\n"));
        if self.tooltip.is_null() || text == self.tooltip_text {
            return;
        }
        self.tooltip_text = text;
        unsafe {
            use windows_sys::Win32::UI::Controls::*;
            let tool = tool_info(self.hwnd, self.tooltip_text.as_mut_ptr());
            SendMessageW(
                self.tooltip,
                TTM_UPDATETIPTEXTW,
                0,
                &tool as *const _ as isize,
            );
        }
        if self.tooltip_shown {
            // Its size may have changed.
            self.place_tooltip();
        }
    }

    /// Shows or hides the tooltip.
    pub fn show_tooltip(&mut self, show: bool) {
        if self.tooltip.is_null() || show == self.tooltip_shown {
            return;
        }
        self.tooltip_shown = show;
        if show {
            self.place_tooltip();
        }
        unsafe {
            use windows_sys::Win32::UI::Controls::*;
            let tool = tool_info(self.hwnd, null_mut());
            SendMessageW(
                self.tooltip,
                TTM_TRACKACTIVATE,
                show as usize,
                &tool as *const _ as isize,
            );
        }
    }

    /// Puts the tooltip next to the taskbar, over the widget, inside the
    /// monitor.
    fn place_tooltip(&self) {
        use windows_sys::Win32::UI::Controls::*;
        let Some(widget) = window_rect(self.hwnd) else {
            return;
        };
        unsafe {
            let tool = tool_info(self.hwnd, null_mut());
            let size = SendMessageW(
                self.tooltip,
                TTM_GETBUBBLESIZE,
                0,
                &tool as *const _ as isize,
            ) as u32;
            let (w, h) = ((size & 0xFFFF) as i32, (size >> 16) as i32);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            GetMonitorInfoW(
                MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
                &mut info,
            );
            let m = info.rcMonitor;
            let gap = 8;
            let (x, y) = if self.vertical {
                // Beside a vertical taskbar, on the screen side.
                let x = if widget.left - m.left > m.right - widget.right {
                    widget.left - w - gap
                } else {
                    widget.right + gap
                };
                (x, widget.top)
            } else {
                // Above a bottom taskbar, below a top one.
                let y = if widget.top - m.top > m.bottom - widget.bottom {
                    widget.top - h - gap
                } else {
                    widget.bottom + gap
                };
                ((widget.left + widget.right - w) / 2, y)
            };
            let x = x.clamp(m.left, (m.right - w).max(m.left));
            let y = y.clamp(m.top, (m.bottom - h).max(m.top));
            SendMessageW(
                self.tooltip,
                TTM_TRACKPOSITION,
                0,
                (x as u16 as isize) | ((y as u16 as isize) << 16),
            );
        }
    }

    /// Whether the mouse is on the widget.
    pub fn hovered(&self) -> bool {
        let mut cursor = POINT { x: 0, y: 0 };
        unsafe {
            self.shown
                && GetCursorPos(&mut cursor) != 0
                && window_rect(self.hwnd).is_some_and(|r| {
                    (r.left..r.right).contains(&cursor.x) && (r.top..r.bottom).contains(&cursor.y)
                })
        }
    }

    /// Positions and redraws the widget. Returns `false` if the widget lost
    /// its taskbar (e.g. Explorer restarted) and must be recreated.
    pub fn update(&mut self, config: &Config, columns: &[Column], color: (u8, u8, u8)) -> bool {
        unsafe {
            if IsWindow(self.hwnd) == 0 {
                return false;
            }
            let taskbar = find_taskbar();
            if taskbar.is_null() {
                return !self.embedded;
            }
            if self.embedded && GetParent(self.hwnd) != taskbar {
                crate::debug!("lost taskbar parent");
                return false;
            }

            if taskbar_covered(taskbar) {
                self.show_tooltip(false);
                if self.shown {
                    ShowWindow(self.hwnd, SW_HIDE);
                    self.shown = false;
                }
                return true;
            }

            let dpi = match GetDpiForWindow(taskbar) {
                0 => 96,
                dpi => dpi,
            };
            self.ensure_fonts(config, dpi);
            self.fit_stats(columns);
            let Some((x, y, w, h)) = self.place(taskbar, config, columns, dpi) else {
                return true;
            };

            if self.bitmap_size != (w, h) {
                self.resize_bitmap(w, h);
            }

            let insert_after = if self.embedded {
                HWND_TOP
            } else {
                HWND_TOPMOST
            };
            if self.placement != Some((x, y, w, h)) {
                crate::debug!(
                    "place embedded={} dpi={dpi} at ({x},{y}) {w}x{h}",
                    self.embedded
                );
                SetWindowPos(self.hwnd, insert_after, x, y, w, h, SWP_NOACTIVATE);
                self.placement = Some((x, y, w, h));
            } else {
                // Keep the widget above the taskbar's own content.
                SetWindowPos(
                    self.hwnd,
                    insert_after,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }

            let wanted = (columns.to_vec(), color);
            if self.drawn.as_ref() != Some(&wanted) && !self.bitmap.is_null() {
                match self.draw(columns, color) {
                    Ok(()) => self.drawn = Some(wanted),
                    Err(e) => crate::debug!("draw failed: {e}"),
                }
            }

            if !self.shown {
                ShowWindow(self.hwnd, SW_SHOWNA);
                self.shown = true;
            }
            true
        }
    }

    /// Widens a stat value's slot when a value is wider than reserved
    /// ("100%", "105°C"). It never shrinks back (until the font changes), so
    /// the widget does not jitter around 99/100.
    fn fit_stats(&mut self, columns: &[Column]) {
        let Some(fonts) = self.fonts.as_mut() else {
            return;
        };
        let measure = |text: &str| self.renderer.measure(&fonts.arrows, text);
        for column in columns {
            let Column::Stats(lines) = column else {
                continue;
            };
            for stat in lines {
                if !fonts.label_widths.iter().any(|(l, _)| *l == stat.label) {
                    let width = measure(&format!("{} ", stat.label));
                    fonts.label_widths.push((stat.label, width));
                }
                for (i, (value, sample)) in stat.values.iter().enumerate() {
                    let key = (stat.label, i, *sample);
                    let width = measure(value);
                    match fonts.slots.iter_mut().find(|(k, _)| *k == key) {
                        Some((_, slot)) => *slot = slot.max(width),
                        None => fonts.slots.push((key, measure(sample).max(width))),
                    }
                }
            }
        }
    }

    /// Target rectangle, in the coordinates `SetWindowPos` expects.
    fn place(
        &mut self,
        taskbar: HWND,
        config: &Config,
        columns: &[Column],
        dpi: u32,
    ) -> Option<(i32, i32, i32, i32)> {
        let fonts = self.fonts.as_ref()?;
        let content_w = (fonts.pad * 2.0 + fonts.row_width(columns)).ceil() as i32;
        let content_h = stacked_height(fonts, columns).ceil() as i32;
        let bar = window_rect(taskbar)?;
        let notify_class = wide("TrayNotifyWnd");
        let notify = window_rect(unsafe {
            FindWindowExW(taskbar, null_mut(), notify_class.as_ptr(), null())
        })
        .filter(|r| r.right > r.left && r.bottom > r.top);
        let gap = (4 * dpi / 96) as i32;

        let vertical = bar.right - bar.left < bar.bottom - bar.top;
        let (x, y, w, h) = if !vertical {
            let x = match notify {
                _ if config.align_left() => bar.left + gap,
                Some(n) => n.left - content_w - gap,
                None => bar.right - content_w - gap,
            };
            (
                x + config.offset_x,
                bar.top,
                content_w,
                bar.bottom - bar.top,
            )
        } else {
            // Vertical taskbar (Windows 10): full width, stacked above the tray.
            let h = content_h + gap * 2;
            let y = match notify {
                _ if config.align_left() => bar.top + gap,
                Some(n) => n.top - h,
                None => bar.bottom - h,
            };
            (bar.left, y, bar.right - bar.left, h)
        };
        if self.vertical != vertical {
            self.vertical = vertical;
            self.drawn = None;
        }

        if !self.embedded {
            return Some((x, y, w, h));
        }
        let mut origin = POINT { x, y };
        unsafe { ScreenToClient(taskbar, &mut origin) };
        Some((origin.x, origin.y, w, h))
    }

    fn ensure_fonts(&mut self, config: &Config, dpi: u32) {
        if self
            .fonts
            .as_ref()
            .is_some_and(|f| f.key == font_key(config, dpi))
        {
            return;
        }
        match self.renderer.create_fonts(config, dpi) {
            Ok(fonts) => {
                self.fonts = Some(fonts);
                self.drawn = None;
            }
            Err(e) => crate::debug!("font creation failed: {e}"),
        }
    }

    fn resize_bitmap(&mut self, w: i32, h: i32) {
        unsafe {
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = -h; // top-down
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut c_void = null_mut();
            let bitmap = CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() {
                return;
            }
            SelectObject(self.dc, bitmap);
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            self.bitmap = bitmap;
            self.bitmap_size = (w, h);
            self.drawn = None;
        }
    }

    fn draw(&mut self, columns: &[Column], (r, g, b): (u8, u8, u8)) -> windows::core::Result<()> {
        let Some(fonts) = &self.fonts else {
            return Ok(());
        };
        let (w, h) = self.bitmap_size;
        let target = &self.renderer.target;
        unsafe {
            let bounds = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            target.BindDC(windows::Win32::Graphics::Gdi::HDC(self.dc), &bounds)?;
            target.BeginDraw();
            // Alpha 1/255 instead of 0 keeps the whole widget clickable.
            target.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0 / 255.0,
            }));
            let brush = target.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: r as f32 / 255.0,
                    g: g as f32 / 255.0,
                    b: b as f32 / 255.0,
                    a: 1.0,
                },
                None,
            )?;
            let hot_background = target.CreateSolidColorBrush(&HOT_BACKGROUND, None)?;
            let hot_text = target.CreateSolidColorBrush(&HOT_TEXT, None)?;
            let text_at =
                |text: &str,
                 rect: &D2D_RECT_F,
                 format: &IDWriteTextFormat,
                 brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush| {
                    let text: Vec<u16> = text.encode_utf16().collect();
                    target.DrawText(
                        &text,
                        format,
                        rect,
                        brush,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                };
            // Speeds are right-aligned so their digits line up; stats sit
            // right after their label ("RAM 47%"), the column width stays fixed.
            let draw_line = |rect: &D2D_RECT_F, column: &Column, line: usize| {
                let hot = match column {
                    Column::Network { .. } => false,
                    Column::Stats(lines) => lines[line].hot,
                };
                let brush = if hot {
                    // Half the padding on each side: columns are two apart.
                    let margin = fonts.pad / 2.0;
                    let radius = (fonts.line_height / 5.0).round();
                    target.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: rect.left - margin,
                                right: rect.right + margin,
                                ..*rect
                            },
                            radiusX: radius,
                            radiusY: radius,
                        },
                        &hot_background,
                    );
                    &hot_text
                } else {
                    &brush
                };
                match column {
                    Column::Network { up, down } => {
                        let (arrow, value) = if line == 0 {
                            (ARROW_UP, up)
                        } else {
                            (ARROW_DOWN, down)
                        };
                        text_at(arrow, rect, &fonts.arrows, brush);
                        text_at(value, rect, &fonts.values, brush);
                    }
                    Column::Stats(lines) => {
                        let stat = &lines[line];
                        text_at(stat.label, rect, &fonts.arrows, brush);
                        let mut x = rect.left + fonts.widths(column).0;
                        for (i, (value, sample)) in stat.values.iter().enumerate() {
                            let width = fonts.slot((stat.label, i, sample));
                            let slot = D2D_RECT_F {
                                left: x,
                                right: x + width,
                                ..*rect
                            };
                            text_at(value, &slot, &fonts.arrows, brush);
                            x += width + fonts.space;
                        }
                    }
                }
            };
            let lh = fonts.line_height;
            if self.vertical {
                // Narrow (vertical) taskbar: columns stacked, full width.
                let mut y = ((h as f32 - stacked_height(fonts, columns)) / 2.0).round();
                for column in columns {
                    for line in 0..column.line_count() {
                        let rect = D2D_RECT_F {
                            left: fonts.pad,
                            top: y,
                            right: w as f32 - fonts.pad,
                            bottom: y + lh,
                        };
                        draw_line(&rect, column, line);
                        y += lh;
                    }
                    y += fonts.gap();
                }
            } else {
                // Columns side by side, each centred vertically.
                let mut x = fonts.pad;
                for column in columns {
                    let (label_w, value_w) = fonts.widths(column);
                    let lines = column.line_count();
                    let mut y = ((h as f32 - lh * lines as f32) / 2.0).round();
                    for line in 0..lines {
                        let rect = D2D_RECT_F {
                            left: x,
                            top: y,
                            right: x + label_w + value_w,
                            bottom: y + lh,
                        };
                        draw_line(&rect, column, line);
                        y += lh;
                    }
                    x += label_w + value_w + fonts.gap();
                }
            }
            target.EndDraw(None, None)?;

            let size = SIZE { cx: w, cy: h };
            let source = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                null(),
                &size,
                self.dc,
                &source,
                0,
                &blend,
                ULW_ALPHA,
            );
        }
        Ok(())
    }
}

impl Drop for Widget {
    fn drop(&mut self) {
        unsafe {
            if !self.tooltip.is_null() && IsWindow(self.tooltip) != 0 {
                DestroyWindow(self.tooltip);
            }
            if IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
            DeleteDC(self.dc);
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
        }
    }
}
