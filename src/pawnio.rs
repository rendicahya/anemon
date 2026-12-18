//! Reads the CPU temperature straight from the processor through the PawnIO
//! driver, the same way LibreHardwareMonitor does, without any other program
//! running.
//!
//! PawnIO only serves administrators, so this runs in a small elevated helper
//! (see `direct.rs`), never in the taskbar process itself.
//!
//! Intel processors with digital thermal sensors, and AMD Zen processors
//! (families 17h to 1Ah, Ryzen 1000 and later). The `IntelMSR` and
//! `AMDFamily17` modules (LGPL-2.1, from
//! <https://github.com/namazso/PawnIO.Modules>, signed by their author) are
//! embedded from `assets/pawnio`.

use crate::sys::wide;
use std::ffi::{c_void, CStr};
use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, HMODULE, WAIT_ABANDONED};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetActiveProcessorCount, GetCurrentThread, ReleaseMutex, SetThreadAffinityMask,
    WaitForSingleObject,
};

const INTEL_MSR_MODULE: &[u8] = include_bytes!("../assets/pawnio/IntelMSR.bin");
const AMD_FAMILY_17_MODULE: &[u8] = include_bytes!("../assets/pawnio/AMDFamily17.bin");

const IA32_THERM_STATUS: u64 = 0x19C;
const IA32_TEMPERATURE_TARGET: u64 = 0x1A2;
const IA32_PACKAGE_THERM_STATUS: u64 = 0x1B1;
/// Used when the processor does not report its TjMax.
const DEFAULT_TJ_MAX: u32 = 100;

/// `THM_TCON_CUR_TMP`, the SMN register with Tctl on AMD Zen (as read by
/// Linux's k10temp and by LibreHardwareMonitor).
const AMD_CUR_TEMP: u64 = 0x0005_9800;
/// Every tool that reaches the PCI config space through ports 0xCF8/0xCFC
/// (which the SMN read does) takes this mutex first.
const PCI_MUTEX: &str = "Global\\Access_PCI";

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

/// Whether PawnIO can read this processor's temperature: an Intel processor
/// with digital thermal sensors, or an AMD Zen processor.
pub fn supported_cpu() -> bool {
    cpu_kind().is_some()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CpuKind {
    Intel {
        /// Package thermal management: one sensor for the whole package.
        package_sensor: bool,
    },
    Amd {
        /// Subtracted from Tctl to get the real temperature (Tdie).
        tctl_offset: f32,
    },
}

fn cpu_kind() -> Option<CpuKind> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        let vendor = __cpuid(0);
        let is = |name: &[u8; 12]| {
            let word =
                |i: usize| u32::from_le_bytes([name[i], name[i + 1], name[i + 2], name[i + 3]]);
            vendor.ebx == word(0) && vendor.edx == word(4) && vendor.ecx == word(8)
        };
        if is(b"GenuineIntel") {
            if vendor.eax < 6 {
                return None;
            }
            let thermal = __cpuid(6).eax;
            // Bit 0: digital temperature sensor. Bit 6: package thermal management.
            (thermal & 1 != 0).then_some(CpuKind::Intel {
                package_sensor: thermal & (1 << 6) != 0,
            })
        } else if is(b"AuthenticAMD") {
            // The AMDFamily17 module serves families 17h to 1Ah.
            (0x17..=0x1A)
                .contains(&family(__cpuid(1).eax))
                .then(|| CpuKind::Amd {
                    tctl_offset: amd_tctl_offset(&brand()),
                })
        } else {
            None
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    None
}

/// The display family from CPUID leaf 1.
fn family(eax: u32) -> u32 {
    let base = (eax >> 8) & 0xF;
    if base == 0xF {
        base + ((eax >> 20) & 0xFF)
    } else {
        base
    }
}

/// The processor's brand string, e.g. "AMD Ryzen 7 1800X Eight-Core Processor".
fn brand() -> String {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        if __cpuid(0x8000_0000).eax < 0x8000_0004 {
            return String::new();
        }
        let bytes: Vec<u8> = (0x8000_0002..=0x8000_0004)
            .flat_map(|leaf| {
                let r = __cpuid(leaf);
                [r.eax, r.ebx, r.ecx, r.edx]
            })
            .flat_map(u32::to_le_bytes)
            .take_while(|&b| b != 0)
            .collect();
        String::from_utf8_lossy(&bytes).trim().to_string()
    }
    #[cfg(not(target_arch = "x86_64"))]
    String::new()
}

/// Some early Ryzens report Tctl above the real temperature (Linux k10temp's
/// `tctl_offset_table`).
fn amd_tctl_offset(brand: &str) -> f32 {
    const OFFSETS: [(&str, f32); 6] = [
        ("AMD Ryzen 5 1600X", 20.0),
        ("AMD Ryzen 7 1700X", 20.0),
        ("AMD Ryzen 7 1800X", 20.0),
        ("AMD Ryzen 7 2700X", 10.0),
        ("AMD Ryzen Threadripper 19", 27.0),
        ("AMD Ryzen Threadripper 29", 27.0),
    ];
    OFFSETS
        .iter()
        .find(|(model, _)| brand.contains(model))
        .map_or(0.0, |&(_, offset)| offset)
}

/// The temperature in `THM_TCON_CUR_TMP`: bits 31:21 in eighths of a degree,
/// 49 °C lower in the extended range (bit 19, or bits 17:16 both set).
fn amd_celsius(register: u32, tctl_offset: f32) -> Option<f32> {
    let mut celsius = (register >> 21) as f32 * 0.125;
    if register & (1 << 19) != 0 || (register >> 16) & 3 == 3 {
        celsius -= 49.0;
    }
    Some(celsius - tctl_offset).filter(|c| (1.0..150.0).contains(c))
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

enum Reading {
    Intel { package_sensor: bool, tj_max: u32 },
    Amd { tctl_offset: f32, pci_mutex: HANDLE },
}

/// An open PawnIO executor with the module for this processor loaded.
pub struct Sensor {
    library: HMODULE,
    handle: HANDLE,
    execute: ExecuteFn,
    close: CloseFn,
    reading: Reading,
}

// The handles are only used from the thread that owns the `Sensor`.
unsafe impl Send for Sensor {}

impl Sensor {
    /// Opens PawnIO and loads the module. Fails without administrator rights.
    pub fn open() -> Result<Self, String> {
        let kind = cpu_kind().ok_or("not an Intel or AMD Zen CPU with thermal sensors")?;
        let module = match kind {
            CpuKind::Intel { .. } => INTEL_MSR_MODULE,
            CpuKind::Amd { .. } => AMD_FAMILY_17_MODULE,
        };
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
            let mut sensor = Sensor {
                library,
                handle,
                execute,
                close,
                reading: Reading::Intel {
                    package_sensor: false,
                    tj_max: DEFAULT_TJ_MAX,
                },
            };
            let hr = load(handle, module.as_ptr(), module.len());
            if hr < 0 {
                return Err(format!("pawnio_load failed (0x{:08X})", hr as u32));
            }
            sensor.reading = match kind {
                CpuKind::Intel { package_sensor } => Reading::Intel {
                    package_sensor,
                    tj_max: sensor
                        .call(c"ioctl_read_msr", IA32_TEMPERATURE_TARGET)
                        .map(tj_max)
                        .unwrap_or(DEFAULT_TJ_MAX),
                },
                CpuKind::Amd { tctl_offset } => {
                    let name = wide(PCI_MUTEX);
                    Reading::Amd {
                        tctl_offset,
                        pci_mutex: CreateMutexW(std::ptr::null(), 0, name.as_ptr()),
                    }
                }
            };
            Ok(sensor)
        }
    }

    /// Runs one of the module's functions with one input and one output.
    fn call(&self, function: &CStr, input: u64) -> Option<u64> {
        let mut value = 0u64;
        let mut written = 0usize;
        let hr = unsafe {
            (self.execute)(
                self.handle,
                function.as_ptr().cast(),
                &input,
                1,
                &mut value,
                1,
                &mut written,
            )
        };
        (hr >= 0 && written == 1).then_some(value)
    }

    fn read_msr(&self, index: u64) -> Option<u64> {
        self.call(c"ioctl_read_msr", index)
    }

    /// The CPU temperature in °C. Intel: the package sensor, else the hottest
    /// core. AMD: Tctl, less the model's offset.
    pub fn temperature(&self) -> Option<f32> {
        match self.reading {
            Reading::Intel {
                package_sensor,
                tj_max,
            } => {
                if package_sensor {
                    if let Some(c) = self
                        .read_msr(IA32_PACKAGE_THERM_STATUS)
                        .and_then(|v| celsius(tj_max, v, false))
                    {
                        return Some(c as f32);
                    }
                }
                self.hottest_core(tj_max).map(|c| c as f32)
            }
            Reading::Amd {
                tctl_offset,
                pci_mutex,
            } => {
                let register =
                    self.with_pci(pci_mutex, || self.call(c"ioctl_read_smn", AMD_CUR_TEMP))?;
                amd_celsius(register as u32, tctl_offset)
            }
        }
    }

    /// Runs `f` holding the PCI mutex, so no other monitoring tool moves the
    /// SMN index in between. Gives up if it stays taken.
    fn with_pci<T>(&self, mutex: HANDLE, f: impl FnOnce() -> Option<T>) -> Option<T> {
        if mutex.is_null() {
            return f();
        }
        match unsafe { WaitForSingleObject(mutex, 200) } {
            0 | WAIT_ABANDONED => {
                let result = f();
                unsafe { ReleaseMutex(mutex) };
                result
            }
            _ => None,
        }
    }

    /// Reads every core's own sensor, moving this thread from core to core.
    fn hottest_core(&self, tj_max: u32) -> Option<u32> {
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
                .read_msr(IA32_THERM_STATUS)
                .and_then(|v| celsius(tj_max, v, true));
            hottest = hottest.max(reading);
        }
        if original != 0 {
            unsafe { SetThreadAffinityMask(thread, original) };
        }
        hottest
    }
}

impl Drop for Sensor {
    fn drop(&mut self) {
        unsafe {
            if let Reading::Amd { pci_mutex, .. } = self.reading {
                if !pci_mutex.is_null() {
                    CloseHandle(pci_mutex);
                }
            }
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
    fn decodes_amd_temperatures() {
        // 52.5 °C: 420 eighths of a degree.
        assert_eq!(amd_celsius(420 << 21, 0.0), Some(52.5));
        // Extended range: 49 °C lower.
        assert_eq!(amd_celsius(808 << 21 | 1 << 19, 0.0), Some(52.0));
        assert_eq!(amd_celsius(808 << 21 | 3 << 16, 0.0), Some(52.0));
        // A 1800X reports 20 °C too much.
        let offset = amd_tctl_offset("AMD Ryzen 7 1800X Eight-Core Processor");
        assert_eq!(offset, 20.0);
        assert_eq!(amd_celsius(576 << 21, offset), Some(52.0));
        assert_eq!(amd_tctl_offset("AMD Ryzen 7 5800X 8-Core Processor"), 0.0);
        // Nothing read.
        assert_eq!(amd_celsius(0, 0.0), None);
    }

    #[test]
    fn decodes_cpu_families() {
        // Ryzen 5000 (Zen 3): base family 0xF + extended 0xA = 0x19.
        assert_eq!(family(0x00A2_0F10), 0x19);
        // Intel Comet Lake: family 6.
        assert_eq!(family(0x000A_0655), 6);
    }

    #[test]
    fn needs_admin_or_fails_cleanly() {
        // Without PawnIO, or without administrator rights, opening fails with a
        // reason instead of crashing. With both, it reads a sane value.
        match Sensor::open() {
            Ok(msr) => {
                let c = msr.temperature().expect("a reading");
                assert!((1.0..150.0).contains(&c), "{c}");
            }
            Err(why) => assert!(!why.is_empty()),
        }
    }
}
