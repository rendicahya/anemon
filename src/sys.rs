//! Small Win32 helpers: wide strings, registry, theme, autostart.

use std::ffi::c_void;
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ,
};

/// Appends a line to `%TEMP%\anemon-debug.log` when `ANEMON_DEBUG` is set.
pub fn debug_log(message: std::fmt::Arguments) {
    use std::io::Write;
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("ANEMON_DEBUG").is_some()) {
        return;
    }
    let path = std::env::temp_dir().join("anemon-debug.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{message}");
    }
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::sys::debug_log(format_args!($($arg)*)) };
}

/// UTF-16, NUL-terminated.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

const PERSONALIZE_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Anemon";

fn read_dword(subkey: &str, value: &str) -> Option<u32> {
    let (subkey, value) = (wide(subkey), wide(value));
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut c_void,
            &mut size,
        )
    };
    (status == 0).then_some(data)
}

/// Whether the taskbar (the "system" part of the theme) is light.
pub fn light_taskbar() -> bool {
    read_dword(PERSONALIZE_KEY, "SystemUsesLightTheme").unwrap_or(0) != 0
}

pub fn autostart_enabled() -> bool {
    let (subkey, value) = (wide(RUN_KEY), wide(RUN_VALUE));
    let mut size = 0u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    status == 0
}

pub fn set_autostart(enable: bool) -> bool {
    let (subkey, value) = (wide(RUN_KEY), wide(RUN_VALUE));
    let status = unsafe {
        if enable {
            let Ok(exe) = std::env::current_exe() else {
                return false;
            };
            let command = wide(&format!("\"{}\"", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                REG_SZ,
                command.as_ptr() as *const c_void,
                (command.len() * 2) as u32,
            )
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, subkey.as_ptr(), value.as_ptr())
        }
    };
    status == 0
}
