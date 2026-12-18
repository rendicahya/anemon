//! RAM usage, CPU utilization and CPU temperature.
//!
//! Windows has no user-mode API for the real CPU temperature: reading the
//! sensors needs a kernel driver. So the temperature comes, in order of
//! preference, from:
//!
//! 1. The PawnIO driver, read by Anemon's own elevated helper (`direct.rs`),
//!    once it is set up in Settings. Intel and AMD Zen CPUs.
//! 2. LibreHardwareMonitor's Remote Web Server (`data.json` on port 8085).
//!    LHM 0.9.6 and later no longer publish their sensors over WMI.
//! 3. LibreHardwareMonitor (older versions) or OpenHardwareMonitor over WMI.
//!
//! Without any of them there is no reading. The ACPI thermal zone is not used:
//! many desktop boards report a fixed value there (often 28 °C), which looks
//! like a real reading but is not.
//!
//! These reads can take tens of milliseconds, so the temperature is read on a
//! background thread and the UI thread only reads the latest value.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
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
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetSystemTimes;

pub struct Memory {
    /// Physical memory in use, in percent.
    pub percent: u32,
    /// Bytes in use and installed.
    pub used: u64,
    pub total: u64,
}

pub fn memory() -> Option<Memory> {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then(|| Memory {
        percent: status.dwMemoryLoad,
        used: status.ullTotalPhys.saturating_sub(status.ullAvailPhys),
        total: status.ullTotalPhys,
    })
}

/// The CPU utilization over all cores since the previous read, from the
/// system's idle and busy times (as Task Manager shows it).
#[derive(Default)]
pub struct CpuLoad {
    /// (idle, total) times at the previous read, in 100 ns.
    previous: Option<(u64, u64)>,
}

impl CpuLoad {
    /// In percent; `None` at the first read.
    pub fn read(&mut self) -> Option<f32> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut idle, mut kernel, mut user) = (zero, zero, zero);
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return None;
        }
        let time = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
        // Kernel time includes the idle time.
        let now = (time(idle), time(kernel) + time(user));
        let previous = self.previous.replace(now)?;
        load_between(previous, now)
    }
}

fn load_between((idle0, total0): (u64, u64), (idle1, total1): (u64, u64)) -> Option<f32> {
    let total = total1.checked_sub(total0).filter(|&t| t > 0)?;
    let idle = idle1.saturating_sub(idle0).min(total);
    Some(((total - idle) as f64 / total as f64 * 100.0) as f32)
}

const READ_EVERY: Duration = Duration::from_secs(2);
/// Stored in `TEMPERATURE` while no reading is available.
const NO_READING: i32 = i32::MIN;

struct Shared {
    enabled: AtomicBool,
    /// Direct readings were just set up or turned off.
    recheck_direct: AtomicBool,
    /// Latest CPU temperature in tenths of a degree Celsius.
    tenths: AtomicI32,
    /// Where it came from: an index into `SOURCES`.
    source: AtomicU8,
}

static SHARED: Shared = Shared {
    enabled: AtomicBool::new(false),
    recheck_direct: AtomicBool::new(false),
    tenths: AtomicI32::new(NO_READING),
    source: AtomicU8::new(0),
};

/// Where a CPU temperature can come from, for the tooltip and the log.
const SOURCES: [&str; 4] = [
    "none",
    "PawnIO",
    "LibreHardwareMonitor",
    "hardware monitor (WMI)",
];

/// Where the latest CPU temperature came from.
pub fn cpu_temperature_source() -> &'static str {
    SOURCES[(SHARED.source.load(Ordering::Relaxed) as usize).min(SOURCES.len() - 1)]
}
static WORKER: OnceLock<Thread> = OnceLock::new();

/// Starts or pauses the background temperature readings.
pub fn set_temperature_enabled(enabled: bool) {
    SHARED.enabled.store(enabled, Ordering::Relaxed);
    if !enabled {
        SHARED.tenths.store(NO_READING, Ordering::Relaxed);
        return;
    }
    // Start the helper right away, not only after its retry delay.
    SHARED.recheck_direct.store(true, Ordering::Relaxed);
    let worker = WORKER.get_or_init(|| {
        thread::Builder::new()
            .name("anemon-sensors".into())
            .spawn(worker)
            .map(|handle| handle.thread().clone())
            .unwrap_or_else(|_| thread::current())
    });
    worker.unpark();
}

/// Look again for the direct-reading helper task, and read soon.
pub fn recheck_direct() {
    SHARED.recheck_direct.store(true, Ordering::Relaxed);
    if let Some(worker) = WORKER.get() {
        worker.unpark();
    }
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
    direct: crate::direct::Client,
    locator: Option<IWbemLocator>,
    monitor: Option<IWbemServices>,
    logged: Option<u8>,
}

const MONITOR_NAMESPACES: [&str; 2] = [r"root\LibreHardwareMonitor", r"root\OpenHardwareMonitor"];

impl Reader {
    fn read(&mut self) -> Option<f32> {
        if SHARED.recheck_direct.swap(false, Ordering::Relaxed) {
            self.direct.recheck();
        }
        if let Some(c) = self.direct.read() {
            self.log_source(1);
            return Some(c);
        }
        if let Some(c) = web_server_cpu_temperature() {
            self.log_source(2);
            return Some(c);
        }
        if let Some(c) = self.read_monitor() {
            self.log_source(3);
            return Some(c);
        }
        self.log_source(0);
        None
    }

    fn log_source(&mut self, source: u8) {
        SHARED.source.store(source, Ordering::Relaxed);
        if self.logged != Some(source) {
            crate::debug!("CPU temperature source: {}", SOURCES[source as usize]);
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
}

fn plausible(celsius: f64) -> bool {
    (1.0..150.0).contains(&celsius)
}

/// LibreHardwareMonitor's default Remote Web Server port.
const WEB_SERVER_PORT: u16 = 8085;
const WEB_SERVER_TIMEOUT: Duration = Duration::from_millis(1500);

/// The CPU temperature from LibreHardwareMonitor's Remote Web Server, if it
/// is running.
fn web_server_cpu_temperature() -> Option<f32> {
    let body = http_get(WEB_SERVER_PORT, "/data.json")?;
    let tree: Value = serde_json::from_slice(&body).ok()?;
    let mut sensors = Vec::new();
    collect_cpu_temperatures(&tree, false, &mut sensors);
    pick_cpu_sensor(&sensors).map(|c| c as f32)
}

/// A minimal HTTP GET to localhost. Returns the body of a 200 response.
fn http_get(port: u16, path: &str) -> Option<Vec<u8>> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, WEB_SERVER_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(WEB_SERVER_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(WEB_SERVER_TIMEOUT)).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = Vec::new();
    // A read timeout after the whole body arrived still leaves a usable body.
    let _ = stream.read_to_end(&mut response);
    http_body(&response)
}

/// The body of a raw HTTP 200 response, de-chunked if needed.
fn http_body(response: &[u8]) -> Option<Vec<u8>> {
    let split = response.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&response[..split])
        .ok()?
        .to_ascii_lowercase();
    let body = &response[split + 4..];
    let status = head.lines().next()?;
    if status.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    let chunked = head
        .lines()
        .any(|l| l.starts_with("transfer-encoding:") && l.contains("chunked"));
    if !chunked {
        return Some(body.to_vec());
    }
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let line_end = rest.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&rest[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

/// Walks LHM's sensor tree, collecting `(name, °C)` for the CPU temperature
/// sensors. `in_cpu` says whether an ancestor is a CPU node (older LHM
/// versions give no `SensorId`, only the hardware icon).
fn collect_cpu_temperatures(node: &Value, in_cpu: bool, out: &mut Vec<(String, f64)>) {
    let text = |key: &str| node.get(key).and_then(Value::as_str).unwrap_or_default();
    let in_cpu = in_cpu || text("ImageURL").ends_with("/cpu.png");
    let sensor_id = text("SensorId");
    let is_cpu_sensor = if sensor_id.is_empty() {
        in_cpu
    } else {
        sensor_id.starts_with("/intelcpu/") || sensor_id.starts_with("/amdcpu/")
    };
    let is_temperature = match text("Type") {
        "" => sensor_id.contains("/temperature/") || text("Value").trim_end().ends_with("°C"),
        kind => kind == "Temperature",
    };
    if is_cpu_sensor && is_temperature && is_cpu_temperature_name(text("Text")) {
        let value = [text("RawValue"), text("Value")]
            .into_iter()
            .find_map(parse_celsius);
        if let Some(c) = value.filter(|c| plausible(*c)) {
            out.push((text("Text").to_string(), c));
        }
    }
    if let Some(children) = node.get("Children").and_then(Value::as_array) {
        for child in children {
            collect_cpu_temperatures(child, in_cpu, out);
        }
    }
}

/// Leaves out sensors that are temperatures in name only ("Distance to TjMax"
/// is the headroom, not the temperature).
fn is_cpu_temperature_name(name: &str) -> bool {
    !name.to_ascii_lowercase().contains("distance")
}

/// Parses LHM's formatted value, e.g. "52.0 °C" or "52,0 °C" (it uses the
/// user's locale).
fn parse_celsius(value: &str) -> Option<f64> {
    let number: String = value
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-'))
        .map(|c| if c == ',' { '.' } else { c })
        .collect();
    number.parse().ok()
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
        .filter(|(name, _)| is_cpu_temperature_name(name))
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
    fn parses_localized_values() {
        assert_eq!(parse_celsius("52.0 °C"), Some(52.0));
        assert_eq!(parse_celsius("49,5 °C"), Some(49.5));
        assert_eq!(parse_celsius(" 61 °C"), Some(61.0));
        assert_eq!(parse_celsius("-"), None);
        assert_eq!(parse_celsius(""), None);
    }

    #[test]
    fn reads_http_bodies() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        assert_eq!(http_body(plain).as_deref(), Some(&b"{\"a\":1}"[..]));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(http_body(chunked).as_deref(), Some(&b"{\"a\":1}"[..]));
        assert_eq!(http_body(b"HTTP/1.1 401 Unauthorized\r\n\r\n"), None);
        assert_eq!(http_body(b"garbage"), None);
    }

    /// Trimmed from a real LibreHardwareMonitor 0.9.6 `data.json`.
    const LHM_DATA: &str = r#"{"id":0,"Text":"Sensor","Children":[{"id":1,"Text":"PC","ImageURL":"images_icon/computer.png","Children":[
        {"id":2,"Text":"MSI B560M","ImageURL":"images_icon/mainboard.png","HardwareId":"/motherboard","Children":[
            {"id":3,"Text":"Nuvoton NCT6687D","ImageURL":"images_icon/chip.png","Children":[
                {"id":4,"Text":"Temperatures","ImageURL":"images_icon/temperature.png","Children":[
                    {"id":5,"Text":"CPU","Value":"49,0 °C","SensorId":"/lpc/nct6687d/0/temperature/0","Type":"Temperature","RawValue":"49,0 °C","Children":[]}]}]}]},
        {"id":6,"Text":"Intel Core i9-10900F","ImageURL":"images_icon/cpu.png","HardwareId":"/intelcpu/0","Children":[
            {"id":7,"Text":"Temperatures","ImageURL":"images_icon/temperature.png","Children":[
                {"id":8,"Text":"Core Max","Value":"51,0 °C","SensorId":"/intelcpu/0/temperature/0","Type":"Temperature","RawValue":"51,0 °C","Children":[]},
                {"id":9,"Text":"CPU Core #1","Value":"48,0 °C","SensorId":"/intelcpu/0/temperature/2","Type":"Temperature","RawValue":"48,0 °C","Children":[]},
                {"id":10,"Text":"CPU Package","Value":"52,0 °C","SensorId":"/intelcpu/0/temperature/12","Type":"Temperature","RawValue":"52,0 °C","Children":[]},
                {"id":11,"Text":"CPU Core #1 Distance to TjMax","Value":"54,0 °C","SensorId":"/intelcpu/0/temperature/13","Type":"Temperature","RawValue":"54,0 °C","Children":[]}]},
            {"id":12,"Text":"Load","Children":[
                {"id":13,"Text":"CPU Total","Value":"12,0 %","SensorId":"/intelcpu/0/load/0","Type":"Load","RawValue":"12,0 %","Children":[]}]}]},
        {"id":14,"Text":"NVIDIA GeForce RTX 3060","ImageURL":"images_icon/nvidia.png","Children":[
            {"id":15,"Text":"Temperatures","Children":[
                {"id":16,"Text":"GPU Core","Value":"57,0 °C","SensorId":"/gpu-nvidia/0/temperature/0","Type":"Temperature","RawValue":"57,0 °C","Children":[]}]}]}]}]}"#;

    fn cpu_sensors(json: &str) -> Vec<(String, f64)> {
        let mut out = Vec::new();
        collect_cpu_temperatures(&serde_json::from_str(json).unwrap(), false, &mut out);
        out
    }

    #[test]
    fn reads_the_cpu_package_from_lhm_json() {
        let found = cpu_sensors(LHM_DATA);
        let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
        // Only the CPU's own temperatures: not the board's "CPU" sensor, the
        // GPU, a load sensor or the TjMax headroom.
        assert_eq!(names, ["Core Max", "CPU Core #1", "CPU Package"]);
        assert_eq!(pick_cpu_sensor(&found), Some(52.0));
    }

    #[test]
    fn reads_lhm_json_without_sensor_ids() {
        // Older versions give only the hardware icon and the text.
        let json = r#"{"Text":"Sensor","Children":[{"Text":"AMD Ryzen 7 5800X","ImageURL":"images_icon/cpu.png","Children":[
            {"Text":"Temperatures","Children":[
                {"Text":"Core (Tctl/Tdie)","Value":"61.3 °C","Children":[]},
                {"Text":"CCD1 (Tdie)","Value":"58.0 °C","Children":[]}]}]},
            {"Text":"GPU","ImageURL":"images_icon/ati.png","Children":[{"Text":"GPU Core","Value":"70.0 °C","Children":[]}]}]}"#;
        assert_eq!(pick_cpu_sensor(&cpu_sensors(json)), Some(61.3));
    }

    #[test]
    fn ram_is_a_percentage() {
        let ram = memory().expect("GlobalMemoryStatusEx");
        assert!((1..=100).contains(&ram.percent));
        assert!(ram.used > 0 && ram.used <= ram.total);
    }

    #[test]
    fn cpu_load() {
        assert_eq!(load_between((0, 0), (750, 1000)), Some(25.0));
        assert_eq!(load_between((0, 0), (1000, 1000)), Some(0.0));
        // No time passed, or the counters went backwards.
        assert_eq!(load_between((5, 10), (5, 10)), None);
        assert_eq!(load_between((5, 10), (0, 0)), None);
        let mut load = CpuLoad::default();
        assert_eq!(load.read(), None);
        std::thread::sleep(Duration::from_millis(100));
        let percent = load.read().expect("a second read");
        assert!((0.0..=100.0).contains(&percent));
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
