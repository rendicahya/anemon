//! The per-pixel-alpha window that shows the speeds on the taskbar.
//!
//! The window is embedded as a child of the taskbar (`Shell_TrayWnd`), so it
//! moves, hides and auto-hides together with it. If embedding fails it falls
//! back to a topmost popup laid over the taskbar.

use crate::config::Config;
use crate::format::widest_samples;
use crate::sys::wide;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const CLASS_NAME: &str = "AnemonWidget";
const ARROW_UP: &str = "\u{2191}";
const ARROW_DOWN: &str = "\u{2193}";

struct Font {
    handle: HFONT,
    key: (String, u32, bool, u32),
    line_height: i32,
    arrow_width: i32,
    value_width: i32,
    pad: i32,
}

pub struct Widget {
    hwnd: HWND,
    embedded: bool,
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u32,
    bitmap_size: (i32, i32),
    font: Option<Font>,
    placement: Option<(i32, i32, i32, i32)>,
    drawn: Option<(String, String, (u8, u8, u8))>,
    shown: bool,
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

fn scale(value: i32, dpi: u32) -> i32 {
    (value as i64 * dpi as i64 / 96) as i32
}

impl Widget {
    /// Creates the widget window. Returns `None` if there is no taskbar yet.
    pub fn new(instance: *mut c_void) -> Option<Self> {
        let taskbar = find_taskbar();
        if taskbar.is_null() {
            return None;
        }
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
                let previous = SetParent(hwnd, taskbar);
                crate::debug!(
                    "SetParent -> {previous:?}, error {}, parent {:?}, taskbar {taskbar:?}",
                    GetLastError(),
                    GetParent(hwnd)
                );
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

            Some(Self {
                hwnd,
                embedded,
                dc: CreateCompatibleDC(null_mut()),
                bitmap: null_mut(),
                bits: null_mut(),
                bitmap_size: (0, 0),
                font: None,
                placement: None,
                drawn: None,
                shown: false,
            })
        }
    }

    /// Positions and redraws the widget. Returns `false` if the widget lost
    /// its taskbar (e.g. Explorer restarted) and must be recreated.
    pub fn update(&mut self, config: &Config, up: &str, down: &str, color: (u8, u8, u8)) -> bool {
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

            let dpi = match GetDpiForWindow(taskbar) {
                0 => 96,
                dpi => dpi,
            };
            self.ensure_font(config, dpi);
            let Some((x, y, w, h)) = self.place(taskbar, config, dpi) else {
                return true;
            };
            if self.placement != Some((x, y, w, h)) {
                crate::debug!(
                    "place embedded={} dpi={dpi} at ({x},{y}) {w}x{h}",
                    self.embedded
                );
            }

            if self.bitmap_size != (w, h) {
                self.resize_bitmap(w, h);
            }

            let insert_after = if self.embedded {
                HWND_TOP
            } else {
                HWND_TOPMOST
            };
            if self.placement != Some((x, y, w, h)) {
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

            let wanted = (up.to_string(), down.to_string(), color);
            if self.drawn.as_ref() != Some(&wanted) && !self.bits.is_null() {
                self.draw(up, down, color);
                self.drawn = Some(wanted);
            }

            if !self.shown {
                ShowWindow(self.hwnd, SW_SHOWNA);
                self.shown = true;
            }
            true
        }
    }

    /// Target rectangle, in the coordinates `SetWindowPos` expects.
    fn place(&self, taskbar: HWND, config: &Config, dpi: u32) -> Option<(i32, i32, i32, i32)> {
        let font = self.font.as_ref()?;
        let content_w = font.pad * 2 + font.arrow_width + font.value_width;
        let content_h = font.line_height * 2;
        let bar = window_rect(taskbar)?;
        let notify_class = wide("TrayNotifyWnd");
        let notify = window_rect(unsafe {
            FindWindowExW(taskbar, null_mut(), notify_class.as_ptr(), null())
        })
        .filter(|r| r.right > r.left && r.bottom > r.top);
        let gap = scale(4, dpi);

        let (x, y, w, h) = if bar.right - bar.left >= bar.bottom - bar.top {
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

        if !self.embedded {
            return Some((x, y, w, h));
        }
        let mut origin = POINT { x, y };
        unsafe { ScreenToClient(taskbar, &mut origin) };
        Some((origin.x, origin.y, w, h))
    }

    fn ensure_font(&mut self, config: &Config, dpi: u32) {
        let key = (
            config.font_family.clone(),
            config.font_size.to_bits(),
            config.bold,
            dpi,
        );
        if self.font.as_ref().is_some_and(|f| f.key == key) {
            return;
        }
        unsafe {
            let face = wide(&config.font_family);
            let height = -((config.font_size * dpi as f32 / 72.0).round() as i32);
            let handle = CreateFontW(
                height,
                0,
                0,
                0,
                if config.bold { FW_BOLD } else { FW_NORMAL } as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                ANTIALIASED_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            );
            SelectObject(self.dc, handle);
            if let Some(old) = self.font.take() {
                DeleteObject(old.handle);
            }

            let mut metrics: TEXTMETRICW = std::mem::zeroed();
            GetTextMetricsW(self.dc, &mut metrics);
            let arrow_width = text_width(self.dc, &format!("{ARROW_UP} "))
                .max(text_width(self.dc, &format!("{ARROW_DOWN} ")));
            let value_width = widest_samples()
                .iter()
                .map(|s| text_width(self.dc, s))
                .max()
                .unwrap_or(0);

            self.font = Some(Font {
                handle,
                key,
                line_height: metrics.tmHeight,
                arrow_width,
                value_width,
                pad: scale(4, dpi),
            });
            self.drawn = None;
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
            if bitmap.is_null() || bits.is_null() {
                return;
            }
            SelectObject(self.dc, bitmap);
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            self.bitmap = bitmap;
            self.bits = bits as *mut u32;
            self.bitmap_size = (w, h);
            self.drawn = None;
        }
    }

    fn draw(&mut self, up: &str, down: &str, (r, g, b): (u8, u8, u8)) {
        let Some(font) = &self.font else { return };
        let (w, h) = self.bitmap_size;
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(self.bits, (w * h) as usize);
            pixels.fill(0);

            // Draw white-on-black, then turn brightness into alpha.
            SetBkMode(self.dc, TRANSPARENT as _);
            SetTextColor(self.dc, 0x00FF_FFFF);
            let top = (h - font.line_height * 2) / 2;
            for (i, (arrow, value)) in [(ARROW_UP, up), (ARROW_DOWN, down)].iter().enumerate() {
                let y = top + font.line_height * i as i32;
                text_out(self.dc, font.pad, y, arrow);
                text_out(self.dc, w - font.pad - text_width(self.dc, value), y, value);
            }
            GdiFlush();

            let (r, g, b) = (r as u32, g as u32, b as u32);
            for pixel in pixels.iter_mut() {
                let p = *pixel;
                // Alpha 1 instead of 0 keeps the whole widget clickable.
                let a = ((p >> 16) & 0xFF).max((p >> 8) & 0xFF).max(p & 0xFF).max(1);
                *pixel = (a << 24) | ((r * a / 255) << 16) | ((g * a / 255) << 8) | (b * a / 255);
            }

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
    }
}

impl Drop for Widget {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
            DeleteDC(self.dc);
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if let Some(font) = self.font.take() {
                DeleteObject(font.handle);
            }
        }
    }
}

fn text_width(dc: HDC, text: &str) -> i32 {
    let text: Vec<u16> = text.encode_utf16().collect();
    let mut size = SIZE { cx: 0, cy: 0 };
    unsafe { GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size) };
    size.cx
}

fn text_out(dc: HDC, x: i32, y: i32, text: &str) {
    let text: Vec<u16> = text.encode_utf16().collect();
    unsafe { TextOutW(dc, x, y, text.as_ptr(), text.len() as i32) };
}
