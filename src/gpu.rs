//! GPU temperature from the graphics kernel (D3DKMT), the same source Task
//! Manager uses. No admin rights or extra drivers are needed. Usually only
//! discrete GPUs report a temperature; integrated ones report 0.

use std::ffi::c_void;
use std::sync::OnceLock;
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

/// The hottest GPU temperature in °C, if any GPU reports one.
pub fn temperature() -> Option<f32> {
    let api = api()?;
    let mut adapters = [AdapterInfo::default(); MAX_ADAPTERS];
    let mut list = EnumAdapters2 {
        count: MAX_ADAPTERS as u32,
        adapters: adapters.as_mut_ptr(),
    };
    if unsafe { (api.enumerate)(&mut list) } != 0 {
        return None;
    }
    let mut hottest: Option<f32> = None;
    for info in &adapters[..(list.count as usize).min(MAX_ADAPTERS)] {
        let mut perf = PerfData::default();
        let query = QueryAdapterInfo {
            adapter: info.adapter,
            kind: ADAPTER_PERF_DATA,
            data: (&mut perf as *mut PerfData).cast(),
            size: std::mem::size_of::<PerfData>() as u32,
        };
        if unsafe { (api.query)(&query) } == 0 {
            let celsius = perf.temperature as f32 / 10.0;
            if (1.0..150.0).contains(&celsius) {
                hottest = Some(hottest.map_or(celsius, |h| h.max(celsius)));
            }
        }
        unsafe { (api.close)(&info.adapter) };
    }
    hottest
}

/// `KMTQAITYPE_GETSEGMENTSIZE`.
const SEGMENT_SIZE: u32 = 3;

/// `D3DKMT_SEGMENTSIZEINFO`.
#[repr(C)]
#[derive(Default)]
struct SegmentSize {
    dedicated_video: u64,
    dedicated_system: u64,
    shared_system: u64,
}

/// LUID and dedicated VRAM size of each adapter that has its own VRAM.
fn adapters_with_vram() -> Vec<(String, u64)> {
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
    let mut found = Vec::new();
    for info in &adapters[..(list.count as usize).min(MAX_ADAPTERS)] {
        let mut size = SegmentSize::default();
        let query = QueryAdapterInfo {
            adapter: info.adapter,
            kind: SEGMENT_SIZE,
            data: (&mut size as *mut SegmentSize).cast(),
            size: std::mem::size_of::<SegmentSize>() as u32,
        };
        if unsafe { (api.query)(&query) } == 0 && size.dedicated_video > 0 {
            // Same spelling as the PDH instance names.
            let luid = format!(
                "luid_0x{:08x}_0x{:08x}",
                info.luid_high as u32, info.luid_low
            );
            found.push((luid, size.dedicated_video));
        }
        unsafe { (api.close)(&info.adapter) };
    }
    found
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

        /// Every instance's current value, by instance name.
        pub fn read(&self) -> Vec<(String, u64)> {
            unsafe {
                if PdhCollectQueryData(self.query) != 0 {
                    return Vec::new();
                }
                let (mut bytes, mut count) = (0u32, 0u32);
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_LARGE,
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
                    PDH_FMT_LARGE,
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
                        (name, item.FmtValue.Anonymous.largeValue.max(0) as u64)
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

/// Dedicated VRAM in use, as a percentage, on the fullest GPU (the
/// "Dedicated GPU memory" figure in Task Manager).
pub fn vram_percent() -> Option<u32> {
    use std::time::{Duration, Instant};
    /// Right after boot the GPU driver may not be ready yet: try again later.
    const RETRY_EVERY: Duration = Duration::from_secs(30);
    type Ready = (pdh::Counter, Vec<(String, u64)>);
    thread_local! {
        static STATE: std::cell::RefCell<(Option<Ready>, Option<Instant>)> =
            const { std::cell::RefCell::new((None, None)) };
    }
    STATE.with(|state| {
        let mut state = state.try_borrow_mut().ok()?;
        let (ready, tried) = &mut *state;
        if ready.is_none() && tried.is_none_or(|t| t.elapsed() >= RETRY_EVERY) {
            *tried = Some(Instant::now());
            let adapters = adapters_with_vram();
            if !adapters.is_empty() {
                *ready = pdh::Counter::open("\\GPU Adapter Memory(*)\\Dedicated Usage")
                    .map(|counter| (counter, adapters));
            }
        }
        let (counter, adapters) = ready.as_ref()?;
        let readings = counter.read();
        adapters
            .iter()
            .filter_map(|(luid, total)| {
                let used: Vec<u64> = readings
                    .iter()
                    .filter(|(name, _)| name.to_ascii_lowercase().starts_with(luid))
                    .map(|(_, used)| *used)
                    .collect();
                let used: u64 = (!used.is_empty()).then(|| used.iter().sum())?;
                Some(((used as f64 / *total as f64) * 100.0).round().min(100.0) as u32)
            })
            .max()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_vram_without_failing() {
        println!("VRAM: {:?}", super::vram_percent());
    }

    #[test]
    fn perf_data_layout_matches_the_sdk() {
        assert_eq!(std::mem::size_of::<super::PerfData>(), 64);
        assert_eq!(std::mem::size_of::<super::AdapterInfo>(), 20);
    }

    #[test]
    fn reads_without_failing() {
        // Prints the reading for a manual check; None is fine on CI.
        println!("GPU: {:?}", super::temperature());
    }
}
