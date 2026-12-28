//! GPU temperature from the graphics kernel (D3DKMT), the same source Task
//! Manager uses. No admin rights or extra drivers are needed. Usually only
//! discrete GPUs report a temperature; integrated ones report 0.
//!
//! VRAM usage and utilization come from the performance counters Task
//! Manager shows (\"GPU Adapter Memory\", \"GPU Engine\").

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

/// `KMTQAITYPE_ADAPTERPERFDATA`.
const ADAPTER_PERF_DATA: u32 = 62;
const MAX_ADAPTERS: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AdapterInfo {
    adapter: u32,
    luid_low: u32,
    luid_high: i32,
    num_sources: u32,
    precise_present_regions: i32,
}

#[repr(C)]
struct EnumAdapters2 {
    count: u32,
    adapters: *mut AdapterInfo,
}

#[repr(C)]
struct QueryAdapterInfo {
    adapter: u32,
    kind: u32,
    data: *mut c_void,
    size: u32,
}

/// `D3DKMT_ADAPTER_PERFDATA`.
#[repr(C)]
#[derive(Default)]
struct PerfData {
    physical_adapter_index: u32,
    memory_frequency: u64,
    max_memory_frequency: u64,
    max_memory_frequency_oc: u64,
    memory_bandwidth: u64,
    pcie_bandwidth: u64,
    fan_rpm: u32,
    power: u32,
    /// Tenths of a degree Celsius; 0 when not reported.
    temperature: u32,
    power_state_override: u8,
}

type Status = i32;
struct Api {
    enumerate: unsafe extern "system" fn(*mut EnumAdapters2) -> Status,
    query: unsafe extern "system" fn(*const QueryAdapterInfo) -> Status,
    close: unsafe extern "system" fn(*const u32) -> Status,
}

// The targets are the `Api` field types, which name the signatures.
#[allow(clippy::missing_transmute_annotations)]
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let name: Vec<u16> = "gdi32.dll\0".encode_utf16().collect();
        let lib = LoadLibraryW(name.as_ptr());
        if lib.is_null() {
            return None;
        }
        let f = |n: &[u8]| GetProcAddress(lib, n.as_ptr());
        Some(Api {
            enumerate: std::mem::transmute(f(b"D3DKMTEnumAdapters2\0")?),
            query: std::mem::transmute(f(b"D3DKMTQueryAdapterInfo\0")?),
            close: std::mem::transmute(f(b"D3DKMTCloseAdapter\0")?),
        })
    })
    .as_ref()
}

/// `KMTQAITYPE_GETSEGMENTSIZE`.
const SEGMENT_SIZE: u32 = 3;
/// `KMTQAITYPE_ADAPTERREGISTRYINFO`.
const ADAPTER_REGISTRY_INFO: u32 = 8;

/// `D3DKMT_SEGMENTSIZEINFO`.
#[repr(C)]
#[derive(Default)]
struct SegmentSize {
    dedicated_video: u64,
    dedicated_system: u64,
    shared_system: u64,
}

/// `D3DKMT_ADAPTERREGISTRYINFO`.
#[repr(C)]
struct RegistryInfo {
    adapter_string: [u16; 260],
    bios_string: [u16; 260],
    dac_type: [u16; 260],
    chip_type: [u16; 260],
}

/// Runs a `D3DKMTQueryAdapterInfo` query into `T`.
fn query<T>(api: &Api, adapter: u32, kind: u32, out: &mut T) -> bool {
    let query = QueryAdapterInfo {
        adapter,
        kind,
        data: (out as *mut T).cast(),
        size: std::mem::size_of::<T>() as u32,
    };
    unsafe { (api.query)(&query) == 0 }
}

/// What does not change while an adapter exists: its name and VRAM size.
struct Fixed {
    name: String,
    vram_total: u64,
}

fn fixed(api: &Api, adapter: u32) -> Fixed {
    let mut size = SegmentSize::default();
    let vram_total = if query(api, adapter, SEGMENT_SIZE, &mut size) {
        size.dedicated_video
    } else {
        0
    };
    let mut info = RegistryInfo {
        adapter_string: [0; 260],
        bios_string: [0; 260],
        dac_type: [0; 260],
        chip_type: [0; 260],
    };
    let name = if query(api, adapter, ADAPTER_REGISTRY_INFO, &mut info) {
        let s = &info.adapter_string;
        let len = s.iter().position(|&c| c == 0).unwrap_or(s.len());
        String::from_utf16_lossy(&s[..len]).trim().to_string()
    } else {
        String::new()
    };
    Fixed { name, vram_total }
}

/// One GPU's readings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Gpu {
    pub name: String,
    pub temperature: Option<f32>,
    /// Dedicated VRAM in use, in bytes.
    pub vram_used: Option<u64>,
    /// Dedicated VRAM, in bytes; 0 for GPUs without their own memory.
    pub vram_total: u64,
    /// Utilization in percent, like Task Manager's: the busiest engine type.
    pub load: Option<f32>,
}

impl Gpu {
    pub fn vram_percent(&self) -> Option<u32> {
        let used = self.vram_used?;
        (self.vram_total > 0).then(|| {
            ((used as f64 / self.vram_total as f64) * 100.0)
                .round()
                .min(100.0) as u32
        })
    }
}

/// The hottest temperature of all GPUs.
pub fn hottest(gpus: &[Gpu]) -> Option<f32> {
    gpus.iter().filter_map(|g| g.temperature).reduce(f32::max)
}

/// The fullest VRAM of all GPUs, in percent.
pub fn fullest_vram(gpus: &[Gpu]) -> Option<u32> {
    gpus.iter().filter_map(Gpu::vram_percent).max()
}

/// The busiest of all GPUs, in percent.
pub fn busiest(gpus: &[Gpu]) -> Option<f32> {
    gpus.iter().filter_map(|g| g.load).reduce(f32::max)
}

/// Reads the GPUs. Lives on the UI thread; keeps the performance counters
/// open between reads (a utilization needs two samples).
#[derive(Default)]
pub struct Monitor {
    /// Name and VRAM size by LUID.
    fixed: Vec<(String, Fixed)>,
    vram: Option<pdh::Counter>,
    vram_tried: Option<Instant>,
    engines: Option<pdh::Counter>,
    engines_tried: Option<Instant>,
    /// When the engines were last sampled.
    engines_read: Option<Instant>,
}

/// Right after boot the GPU driver may not be ready yet: try again later.
const RETRY_EVERY: Duration = Duration::from_secs(30);
/// A utilization over a longer span than this is too old to show.
const STALE_LOAD: Duration = Duration::from_secs(5);

impl Monitor {
    /// Every GPU that has a name, with the readings asked for.
    pub fn read(&mut self, want_vram: bool, want_load: bool) -> Vec<Gpu> {
        let Some(api) = api() else {
            return Vec::new();
        };
        let mut adapters = [AdapterInfo::default(); MAX_ADAPTERS];
        let mut list = EnumAdapters2 {
            count: MAX_ADAPTERS as u32,
            adapters: adapters.as_mut_ptr(),
        };
        if unsafe { (api.enumerate)(&mut list) } != 0 {
            return Vec::new();
        }
        let mut gpus = Vec::new();
        for info in &adapters[..(list.count as usize).min(MAX_ADAPTERS)] {
            // Same spelling as the PDH instance names.
            let luid = format!(
                "luid_0x{:08x}_0x{:08x}",
                info.luid_high as u32, info.luid_low
            );
            if !self.fixed.iter().any(|(l, _)| *l == luid) {
                self.fixed.push((luid.clone(), fixed(api, info.adapter)));
            }
            let mut perf = PerfData::default();
            let temperature = query(api, info.adapter, ADAPTER_PERF_DATA, &mut perf)
                .then_some(perf.temperature as f32 / 10.0)
                .filter(|c| (1.0..150.0).contains(c));
            unsafe { (api.close)(&info.adapter) };
            let Some((_, fixed)) = self.fixed.iter().find(|(l, _)| *l == luid) else {
                continue;
            };
            // The software renderer is not a GPU.
            if fixed.name.is_empty() || fixed.name.contains("Basic Render") {
                continue;
            }
            gpus.push((
                luid,
                Gpu {
                    name: fixed.name.clone(),
                    temperature,
                    vram_total: fixed.vram_total,
                    ..Gpu::default()
                },
            ));
        }

        if want_vram && gpus.iter().any(|(_, g)| g.vram_total > 0) {
            let readings = open_lazily(
                &mut self.vram,
                &mut self.vram_tried,
                "\\GPU Adapter Memory(*)\\Dedicated Usage",
            )
            .map(pdh::Counter::read)
            .unwrap_or_default();
            for (luid, gpu) in &mut gpus {
                gpu.vram_used = sum_for(&readings, luid).map(|used| used as u64);
            }
        }

        if want_load {
            let fresh = self.engines_read.is_some_and(|t| t.elapsed() <= STALE_LOAD);
            let readings = open_lazily(
                &mut self.engines,
                &mut self.engines_tried,
                "\\GPU Engine(*)\\Utilization Percentage",
            )
            .map(pdh::Counter::read);
            if readings.is_some() {
                self.engines_read = Some(Instant::now());
            }
            if let (Some(readings), true) = (readings, fresh) {
                for (luid, gpu) in &mut gpus {
                    gpu.load = engine_load(&readings, luid);
                }
            }
        }
        gpus.into_iter().map(|(_, gpu)| gpu).collect()
    }
}

/// Opens a counter the first time it is needed, retrying now and then.
fn open_lazily<'a>(
    counter: &'a mut Option<pdh::Counter>,
    tried: &mut Option<Instant>,
    path: &str,
) -> Option<&'a pdh::Counter> {
    if counter.is_none() && tried.is_none_or(|t| t.elapsed() >= RETRY_EVERY) {
        *tried = Some(Instant::now());
        *counter = pdh::Counter::open(path);
    }
    counter.as_ref()
}

/// The sum of the instances of one adapter, e.g. `luid_0x..._phys_0`.
fn sum_for(readings: &[(String, f64)], luid: &str) -> Option<f64> {
    let mut values = readings
        .iter()
        .filter(|(name, _)| name.to_ascii_lowercase().starts_with(luid))
        .map(|(_, v)| *v)
        .peekable();
    values.peek()?;
    Some(values.sum())
}

/// Task Manager's GPU utilization: the engines of each type (3D, Copy,
/// VideoDecode, ...) are added up over all processes, and the busiest type
/// counts. Instances look like `pid_1234_luid_0x..._0x..._phys_0_eng_0_engtype_3D`.
fn engine_load(readings: &[(String, f64)], luid: &str) -> Option<f32> {
    let mut by_type: Vec<(String, f64)> = Vec::new();
    for (name, value) in readings {
        let name = name.to_ascii_lowercase();
        let Some(rest) = name.find(luid).map(|i| &name[i + luid.len()..]) else {
            continue;
        };
        let kind = rest
            .split_once("engtype_")
            .map_or("", |(_, kind)| kind)
            .to_string();
        match by_type.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, sum)) => *sum += value,
            None => by_type.push((kind, *value)),
        }
    }
    by_type
        .iter()
        .map(|(_, sum)| sum.clamp(0.0, 100.0) as f32)
        .reduce(f32::max)
}

mod pdh {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Performance::*;

    pub struct Counter {
        query: isize,
        counter: isize,
    }

    impl Counter {
        pub fn open(path: &str) -> Option<Counter> {
            let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
            let mut query = Default::default();
            let mut counter = Default::default();
            unsafe {
                if PdhOpenQueryW(null(), 0, &mut query) != 0 {
                    return None;
                }
                if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0 {
                    PdhCloseQuery(query);
                    return None;
                }
            }
            Some(Counter { query, counter })
        }

        /// Every instance's current value, by instance name. Rates (like a
        /// utilization) have no value at the first read.
        pub fn read(&self) -> Vec<(String, f64)> {
            unsafe {
                if PdhCollectQueryData(self.query) != 0 {
                    return Vec::new();
                }
                let (mut bytes, mut count) = (0u32, 0u32);
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut count,
                    null_mut(),
                );
                if bytes == 0 {
                    return Vec::new();
                }
                let mut buffer = vec![0u64; (bytes as usize).div_ceil(8)];
                let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
                if PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut count,
                    items,
                ) != 0
                {
                    return Vec::new();
                }
                std::slice::from_raw_parts(items, count as usize)
                    .iter()
                    .filter(|item| item.FmtValue.CStatus == 0)
                    .map(|item| {
                        let name = item.szName;
                        let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                        let name = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
                        (name, item.FmtValue.Anonymous.doubleValue.max(0.0))
                    })
                    .collect()
            }
        }
    }

    impl Drop for Counter {
        fn drop(&mut self) {
            unsafe { PdhCloseQuery(self.query) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_the_sdk() {
        assert_eq!(std::mem::size_of::<PerfData>(), 64);
        assert_eq!(std::mem::size_of::<AdapterInfo>(), 20);
        assert_eq!(std::mem::size_of::<RegistryInfo>(), 4 * 260 * 2);
    }

    #[test]
    fn reads_without_failing() {
        // Prints the readings for a manual check; nothing is fine on CI.
        let mut monitor = Monitor::default();
        monitor.read(true, true);
        std::thread::sleep(Duration::from_millis(1000));
        let started = Instant::now();
        let gpus = monitor.read(true, true);
        println!("read in {:?}: {gpus:#?}", started.elapsed());
    }

    #[test]
    fn adds_up_engines_like_task_manager() {
        let luid = "luid_0x00000000_0x0000d3b5";
        let readings: Vec<(String, f64)> = [
            (
                "pid_100_luid_0x00000000_0x0000D3B5_phys_0_eng_0_engtype_3D",
                30.0,
            ),
            (
                "pid_200_luid_0x00000000_0x0000D3B5_phys_0_eng_0_engtype_3D",
                25.0,
            ),
            (
                "pid_200_luid_0x00000000_0x0000D3B5_phys_0_eng_3_engtype_VideoDecode",
                40.0,
            ),
            (
                "pid_300_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D",
                99.0,
            ),
        ]
        .iter()
        .map(|(n, v)| (n.to_string(), *v))
        .collect();
        assert_eq!(engine_load(&readings, luid), Some(55.0));
        assert_eq!(engine_load(&readings, "luid_0x00000000_0x0000ffff"), None);
        let memory = [("luid_0x00000000_0x0000d3b5_phys_0".to_string(), 1024.0)];
        assert_eq!(sum_for(&memory, luid), Some(1024.0));
    }

    #[test]
    fn picks_the_extremes() {
        let gpus = [
            Gpu {
                temperature: Some(60.0),
                vram_used: Some(1 << 30),
                vram_total: 4 << 30,
                load: Some(10.0),
                ..Gpu::default()
            },
            Gpu {
                temperature: Some(70.0),
                vram_used: Some(1 << 30),
                vram_total: 2 << 30,
                ..Gpu::default()
            },
        ];
        assert_eq!(hottest(&gpus), Some(70.0));
        assert_eq!(fullest_vram(&gpus), Some(50));
        assert_eq!(busiest(&gpus), Some(10.0));
        assert_eq!(hottest(&[]), None);
    }
}
