//! RAM usage and CPU temperature.
//!
//! Windows has no user-mode API for the real CPU temperature: reading the
//! sensors needs a kernel driver. So the temperature comes, in order of
//! preference, from:
//!
//! 1. LibreHardwareMonitor (or OpenHardwareMonitor) when it is running: it
//!    publishes its sensors over WMI.
//! 2. The ACPI thermal zone. Accurate on many laptops, but some desktop
//!    boards report a fixed value there.
//!
//! WMI queries can take tens of milliseconds, so the temperature is read on a
//! background thread and the UI thread only reads the latest value.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::OnceLock;
use std::thread::{self, Thread};
use std::time::Duration;
use windows::core::{BSTR, VARIANT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_INFINITE,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// Physical memory in use, in percent.
pub fn ram_percent() -> Option<u32> {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.dwMemoryLoad)
}

const READ_EVERY: Duration = Duration::from_secs(2);
/// Stored in `TEMPERATURE` while no reading is available.
const NO_READING: i32 = i32::MIN;

struct Shared {
    enabled: AtomicBool,
    /// Latest CPU temperature in tenths of a degree Celsius.
    tenths: AtomicI32,
}

static SHARED: Shared = Shared {
    enabled: AtomicBool::new(false),
    tenths: AtomicI32::new(NO_READING),
};
static WORKER: OnceLock<Thread> = OnceLock::new();

/// Starts or pauses the background temperature readings.
pub fn set_temperature_enabled(enabled: bool) {
    SHARED.enabled.store(enabled, Ordering::Relaxed);
    if !enabled {
        SHARED.tenths.store(NO_READING, Ordering::Relaxed);
        return;
    }
    let worker = WORKER.get_or_init(|| {
        thread::Builder::new()
            .name("anemon-sensors".into())
            .spawn(worker)
            .map(|handle| handle.thread().clone())
            .unwrap_or_else(|_| thread::current())
    });
    worker.unpark();
}

/// The latest CPU temperature in °C, if there is one.
pub fn cpu_temperature() -> Option<f32> {
    match SHARED.tenths.load(Ordering::Relaxed) {
        NO_READING => None,
        tenths => Some(tenths as f32 / 10.0),
    }
}

fn worker() {
    let mut reader = Reader::default();
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    loop {
        if SHARED.enabled.load(Ordering::Relaxed) {
            let reading = reader.read();
            let tenths = reading.map_or(NO_READING, |c| (c * 10.0).round() as i32);
            // A reading that finished after the user turned it off is stale.
            if SHARED.enabled.load(Ordering::Relaxed) {
                SHARED.tenths.store(tenths, Ordering::Relaxed);
            }
            thread::park_timeout(READ_EVERY);
        } else {
            thread::park();
        }
    }
}

#[derive(Default)]
struct Reader {
    locator: Option<IWbemLocator>,
    monitor: Option<IWbemServices>,
    cimv2: Option<IWbemServices>,
    /// The thermal zone gave nothing: stop asking (it does not come back).
    no_thermal_zone: bool,
    logged: Option<&'static str>,
}

const MONITOR_NAMESPACES: [&str; 2] = [r"root\LibreHardwareMonitor", r"root\OpenHardwareMonitor"];

impl Reader {
    fn read(&mut self) -> Option<f32> {
        if let Some(c) = self.read_monitor() {
            self.log_source("hardware monitor");
            return Some(c);
        }
        if let Some(c) = self.read_thermal_zone() {
            self.log_source("ACPI thermal zone");
            return Some(c);
        }
        self.log_source("none");
        None
    }

    fn log_source(&mut self, source: &'static str) {
        if self.logged != Some(source) {
            crate::debug!("CPU temperature source: {source}");
            self.logged = Some(source);
        }
    }

    fn locator(&mut self) -> Option<IWbemLocator> {
        if self.locator.is_none() {
            self.locator = unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| crate::debug!("WbemLocator: {e}"))
                .ok();
        }
        self.locator.clone()
    }

    fn connect(&mut self, namespace: &str) -> Option<IWbemServices> {
        let locator = self.locator()?;
        unsafe {
            let services = locator
                .ConnectServer(
                    &BSTR::from(namespace),
                    &BSTR::new(),
                    &BSTR::new(),
                    &BSTR::new(),
                    0,
                    &BSTR::new(),
                    None,
                )
                .ok()?;
            CoSetProxyBlanket(
                &services,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                None,
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
            .ok()?;
            Some(services)
        }
    }

    fn read_monitor(&mut self) -> Option<f32> {
        if let Some(services) = &self.monitor {
            match monitor_cpu_temperature(services) {
                Ok(reading) => return reading,
                // The monitor was closed; look for it again below.
                Err(_) => self.monitor = None,
            }
        }
        for namespace in MONITOR_NAMESPACES {
            if let Some(services) = self.connect(namespace) {
                if let Ok(reading) = monitor_cpu_temperature(&services) {
                    self.monitor = Some(services);
                    return reading;
                }
            }
        }
        None
    }

    fn read_thermal_zone(&mut self) -> Option<f32> {
        if self.no_thermal_zone {
            return None;
        }
        if self.cimv2.is_none() {
            self.cimv2 = self.connect(r"root\cimv2");
        }
        let rows = query(
            self.cimv2.as_ref()?,
            "SELECT HighPrecisionTemperature FROM Win32_PerfFormattedData_Counters_ThermalZoneInformation",
        );
        let hottest = rows
            .ok()?
            .iter()
            .filter_map(|row| number(row, "HighPrecisionTemperature"))
            // Tenths of a kelvin.
            .map(|dk| dk / 10.0 - 273.15)
            .filter(|c| plausible(*c))
            .fold(None, |max: Option<f64>, c| {
                Some(max.map_or(c, |m| m.max(c)))
            });
        if hottest.is_none() {
            self.no_thermal_zone = true;
        }
        hottest.map(|c| c as f32)
    }
}

fn plausible(celsius: f64) -> bool {
    (1.0..150.0).contains(&celsius)
}

/// The CPU temperature from a hardware monitor's `Sensor` class.
/// `Err` means the monitor is not running.
fn monitor_cpu_temperature(services: &IWbemServices) -> windows::core::Result<Option<f32>> {
    let rows = query(
        services,
        "SELECT Name, Parent, Value FROM Sensor WHERE SensorType = 'Temperature'",
    )?;
    let sensors: Vec<(String, f64)> = rows
        .iter()
        .filter(|row| {
            let parent = string(row, "Parent")
                .unwrap_or_default()
                .to_ascii_lowercase();
            parent.contains("cpu")
        })
        .filter_map(|row| Some((string(row, "Name")?, number(row, "Value")?)))
        .filter(|(_, c)| plausible(*c))
        .collect();
    Ok(pick_cpu_sensor(&sensors).map(|c| c as f32))
}

/// Picks the sensor that best stands for "the CPU temperature": the package
/// sensor (Intel), Tctl/Tdie (AMD), else the hottest core.
fn pick_cpu_sensor(sensors: &[(String, f64)]) -> Option<f64> {
    const PREFERRED: [&str; 5] = [
        "CPU Package",
        "Core (Tctl/Tdie)",
        "Core (Tdie)",
        "Core (Tctl)",
        "Core Max",
    ];
    PREFERRED
        .iter()
        .find_map(|name| {
            sensors
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, c)| *c)
        })
        .or_else(|| {
            sensors
                .iter()
                .map(|(_, c)| *c)
                .fold(None, |max: Option<f64>, c| {
                    Some(max.map_or(c, |m| m.max(c)))
                })
        })
}

fn query(services: &IWbemServices, wql: &str) -> windows::core::Result<Vec<IWbemClassObject>> {
    let mut rows = Vec::new();
    unsafe {
        let results = services.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from(wql),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )?;
        loop {
            let mut row = [None];
            let mut returned = 0;
            results.Next(WBEM_INFINITE, &mut row, &mut returned).ok()?;
            match row {
                [Some(row)] if returned == 1 => rows.push(row),
                _ => break,
            }
        }
    }
    Ok(rows)
}

fn property(row: &IWbemClassObject, name: &str) -> Option<VARIANT> {
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut value = VARIANT::default();
    unsafe {
        row.Get(
            windows::core::PCWSTR(name.as_ptr()),
            0,
            &mut value,
            None,
            None,
        )
    }
    .ok()?;
    (!value.is_empty()).then_some(value)
}

fn number(row: &IWbemClassObject, name: &str) -> Option<f64> {
    f64::try_from(&property(row, name)?).ok()
}

fn string(row: &IWbemClassObject, name: &str) -> Option<String> {
    BSTR::try_from(&property(row, name)?)
        .ok()
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sensors(list: &[(&str, f64)]) -> Vec<(String, f64)> {
        list.iter().map(|(n, c)| (n.to_string(), *c)).collect()
    }

    #[test]
    fn prefers_the_package_sensor() {
        let list = sensors(&[("CPU Core #1", 70.0), ("CPU Package", 55.0)]);
        assert_eq!(pick_cpu_sensor(&list), Some(55.0));
        let list = sensors(&[("Core (Tctl/Tdie)", 61.5), ("CCD1 (Tdie)", 58.0)]);
        assert_eq!(pick_cpu_sensor(&list), Some(61.5));
    }

    #[test]
    fn falls_back_to_the_hottest_sensor() {
        let list = sensors(&[("CPU Core #1", 48.0), ("CPU Core #2", 52.0)]);
        assert_eq!(pick_cpu_sensor(&list), Some(52.0));
        assert_eq!(pick_cpu_sensor(&[]), None);
    }

    #[test]
    fn ram_is_a_percentage() {
        let ram = ram_percent().expect("GlobalMemoryStatusEx");
        assert!((1..=100).contains(&ram));
    }

    #[test]
    fn wmi_queries_work() {
        // Exercises the COM/WMI plumbing on a class every machine has.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut reader = Reader::default();
        let services = reader
            .connect(r"root\cimv2")
            .expect("connect to root\\cimv2");
        let rows = query(
            &services,
            "SELECT Name, NumberOfLogicalProcessors FROM Win32_Processor",
        )
        .expect("query");
        assert!(!rows.is_empty());
        assert!(string(&rows[0], "Name").is_some_and(|n| !n.is_empty()));
        assert!(number(&rows[0], "NumberOfLogicalProcessors").is_some_and(|n| n >= 1.0));
        // A namespace that does not exist fails to connect instead of hanging.
        assert!(reader.connect(r"root\AnemonDoesNotExist").is_none());
    }
}
