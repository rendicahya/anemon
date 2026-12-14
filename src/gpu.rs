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

#[cfg(test)]
mod tests {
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
