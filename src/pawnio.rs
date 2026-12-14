//! Reads the CPU temperature straight from the processor through the PawnIO
//! driver, the same way LibreHardwareMonitor does, without any other program
//! running.
//!
//! PawnIO only serves administrators, so this runs in a small elevated helper
//! (see `direct.rs`), never in the taskbar process itself.
//!
//! Only Intel processors for now. The `IntelMSR` module (LGPL-2.1, from
//! <https://github.com/namazso/PawnIO.Modules>, signed by its author) is
//! embedded from `assets/pawnio`.

use crate::sys::wide;
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetCurrentThread, SetThreadAffinityMask,
};

const INTEL_MSR_MODULE: &[u8] = include_bytes!("../assets/pawnio/IntelMSR.bin");

const IA32_THERM_STATUS: u64 = 0x19C;
const IA32_TEMPERATURE_TARGET: u64 = 0x1A2;
const IA32_PACKAGE_THERM_STATUS: u64 = 0x1B1;
/// Used when the processor does not report its TjMax.
const DEFAULT_TJ_MAX: u32 = 100;

type OpenFn = unsafe extern "system" fn(*mut HANDLE) -> i32;
type LoadFn = unsafe extern "system" fn(HANDLE, *const u8, usize) -> i32;
type ExecuteFn = unsafe extern "system" fn(
    HANDLE,
    *const u8,
    *const u64,
    usize,
    *mut u64,
    usize,
    *mut usize,
) -> i32;
type CloseFn = unsafe extern "system" fn(HANDLE) -> i32;

/// Whether this is an Intel processor with digital thermal sensors.
pub fn supported_cpu() -> bool {
    cpu_features().is_some()
}

struct Features {
    /// Package thermal management: one sensor for the whole package.
    package_sensor: bool,
}

fn cpu_features() -> Option<Features> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        let vendor = __cpuid(0);
        let intel = vendor.ebx == u32::from_le_bytes(*b"Genu")
            && vendor.edx == u32::from_le_bytes(*b"ineI")
            && vendor.ecx == u32::from_le_bytes(*b"ntel");
        if !intel || vendor.eax < 6 {
            return None;
        }
        let thermal = __cpuid(6).eax;
        // Bit 0: digital temperature sensor. Bit 6: package thermal management.
        (thermal & 1 != 0).then_some(Features {
            package_sensor: thermal & (1 << 6) != 0,
        })
    }
    #[cfg(not(target_arch = "x86_64"))]
    None
}

/// The folder PawnIO is installed in, if it is installed.
fn install_dir() -> Option<std::path::PathBuf> {
    let subkey = wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PawnIO");
    let value = wide("InstallLocation");
    let mut buffer = [0u16; 520];
    let mut size = std::mem::size_of_val(&buffer) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr() as *mut c_void,
            &mut size,
        )
    };
    let from_registry = (status == 0).then(|| {
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        std::path::PathBuf::from(String::from_utf16_lossy(&buffer[..len]))
    });
    let fallback =
        std::env::var_os("ProgramFiles").map(|p| std::path::Path::new(&p).join("PawnIO"));
    [from_registry, fallback]
        .into_iter()
        .flatten()
        .find(|dir| dir.join("PawnIOLib.dll").is_file())
}

/// Whether the PawnIO driver is installed.
pub fn installed() -> bool {
    install_dir().is_some()
}

/// An open PawnIO executor with the Intel MSR module loaded.
pub struct Msr {
    library: HMODULE,
    handle: HANDLE,
    execute: ExecuteFn,
    close: CloseFn,
    package_sensor: bool,
    tj_max: u32,
}

// The handle is only used from the thread that owns the `Msr`.
unsafe impl Send for Msr {}

impl Msr {
    /// Opens PawnIO and loads the module. Fails without administrator rights.
    pub fn open() -> Result<Self, String> {
        let features = cpu_features().ok_or("not an Intel CPU with thermal sensors")?;
        let dll = install_dir()
            .ok_or("PawnIO is not installed")?
            .join("PawnIOLib.dll");
        let dll = wide(&dll.to_string_lossy());
        unsafe {
            let library = LoadLibraryExW(
                dll.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            );
            if library.is_null() {
                return Err("cannot load PawnIOLib.dll".into());
            }
            let symbol = |name: &[u8]| GetProcAddress(library, name.as_ptr());
            let (Some(open), Some(load), Some(execute), Some(close)) = (
                symbol(b"pawnio_open\0"),
                symbol(b"pawnio_load\0"),
                symbol(b"pawnio_execute\0"),
                symbol(b"pawnio_close\0"),
            ) else {
                FreeLibrary(library);
                return Err("PawnIOLib.dll lacks the expected functions".into());
            };
            let open: OpenFn = std::mem::transmute(open);
            let load: LoadFn = std::mem::transmute(load);
            let execute: ExecuteFn = std::mem::transmute(execute);
            let close: CloseFn = std::mem::transmute(close);

            let mut handle: HANDLE = std::ptr::null_mut();
            let hr = open(&mut handle);
            if hr < 0 || handle.is_null() {
                FreeLibrary(library);
                return Err(format!("pawnio_open failed (0x{:08X})", hr as u32));
            }
            let mut msr = Msr {
                library,
                handle,
                execute,
                close,
                package_sensor: features.package_sensor,
                tj_max: DEFAULT_TJ_MAX,
            };
            let hr = load(handle, INTEL_MSR_MODULE.as_ptr(), INTEL_MSR_MODULE.len());
            if hr < 0 {
                return Err(format!("pawnio_load failed (0x{:08X})", hr as u32));
            }
            msr.tj_max = msr
                .read(IA32_TEMPERATURE_TARGET)
                .map(tj_max)
                .unwrap_or(DEFAULT_TJ_MAX);
            Ok(msr)
        }
    }

    fn read(&self, index: u64) -> Option<u64> {
        let mut value = 0u64;
        let mut written = 0usize;
        let hr = unsafe {
            (self.execute)(
                self.handle,
                c"ioctl_read_msr".as_ptr().cast(),
                &index,
                1,
                &mut value,
                1,
                &mut written,
            )
        };
        (hr >= 0 && written == 1).then_some(value)
    }

    /// The CPU temperature in °C: the package sensor, else the hottest core.
    pub fn temperature(&self) -> Option<f32> {
        if self.package_sensor {
            if let Some(c) = self
                .read(IA32_PACKAGE_THERM_STATUS)
                .and_then(|v| celsius(self.tj_max, v, false))
            {
                return Some(c as f32);
            }
        }
        self.hottest_core().map(|c| c as f32)
    }

    /// Reads every core's own sensor, moving this thread from core to core.
    fn hottest_core(&self) -> Option<u32> {
        let count = unsafe { GetActiveProcessorCount(0) }.min(usize::BITS);
        let thread = unsafe { GetCurrentThread() };
        let mut hottest = None;
        let mut original = 0;
        for cpu in 0..count {
            let previous = unsafe { SetThreadAffinityMask(thread, 1 << cpu) };
            if previous == 0 {
                continue;
            }
            if original == 0 {
                original = previous;
            }
            let reading = self
                .read(IA32_THERM_STATUS)
                .and_then(|v| celsius(self.tj_max, v, true));
            hottest = hottest.max(reading);
        }
        if original != 0 {
            unsafe { SetThreadAffinityMask(thread, original) };
        }
        hottest
    }
}

impl Drop for Msr {
    fn drop(&mut self) {
        unsafe {
            (self.close)(self.handle);
            FreeLibrary(self.library);
        }
    }
}

/// TjMax from `IA32_TEMPERATURE_TARGET`, bits 23:16.
fn tj_max(value: u64) -> u32 {
    match (value >> 16) as u32 & 0xFF {
        0 => DEFAULT_TJ_MAX,
        t => t,
    }
}

/// The temperature from a thermal status MSR: bits 22:16 are the distance
/// below TjMax. Core status has a "reading valid" bit (31); package status
/// does not.
fn celsius(tj_max: u32, status: u64, needs_valid_bit: bool) -> Option<u32> {
    if needs_valid_bit && status & (1 << 31) == 0 {
        return None;
    }
    let below = (status >> 16) as u32 & 0x7F;
    tj_max.checked_sub(below).filter(|c| *c > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_thermal_msrs() {
        // i9-10900F: TjMax 100 °C.
        assert_eq!(tj_max(0x0064_0000), 100);
        assert_eq!(tj_max(0x0F5F_0000), 95);
        assert_eq!(tj_max(0), DEFAULT_TJ_MAX);
        // 48 °C below TjMax.
        assert_eq!(celsius(100, 0x8830_0000, true), Some(52));
        assert_eq!(celsius(100, 0x0830_0000, false), Some(52));
        // Core reading without the valid bit.
        assert_eq!(celsius(100, 0x0830_0000, true), None);
        // Nonsense: farther below TjMax than TjMax itself.
        assert_eq!(celsius(100, 0x007F_0000, false), None);
    }

    #[test]
    fn needs_admin_or_fails_cleanly() {
        // Without PawnIO, or without administrator rights, opening fails with a
        // reason instead of crashing. With both, it reads a sane value.
        match Msr::open() {
            Ok(msr) => {
                let c = msr.temperature().expect("a reading");
                assert!((1.0..150.0).contains(&c), "{c}");
            }
            Err(why) => assert!(!why.is_empty()),
        }
    }
}
