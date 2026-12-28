//! Reads per-adapter byte counters via the IP Helper API.

use std::collections::HashMap;
use windows_sys::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};

const IF_OPER_STATUS_UP: i32 = 1;
const FLAG_HARDWARE_INTERFACE: u8 = 0x01;
const FLAG_FILTER_INTERFACE: u8 = 0x02;

/// Cumulative (received, sent) bytes keyed by interface LUID.
type Counters = HashMap<u64, (u64, u64)>;

pub struct NetMonitor {
    previous: Counters,
    interfaces: Vec<String>,
}

impl NetMonitor {
    pub fn new(interfaces: Vec<String>) -> Self {
        let mut monitor = Self {
            previous: HashMap::new(),
            interfaces,
        };
        monitor.previous = monitor.read();
        monitor
    }

    pub fn set_interfaces(&mut self, interfaces: Vec<String>) {
        if self.interfaces != interfaces {
            self.interfaces = interfaces;
            self.previous = self.read();
        }
    }

    /// Bytes (received, sent) since the previous call.
    pub fn poll(&mut self) -> (u64, u64) {
        let current = self.read();
        let delta = delta(&self.previous, &current);
        self.previous = current;
        delta
    }

    fn wanted(&self, flags: u8, alias: &[u16]) -> bool {
        // Filter interfaces (e.g. "Wi-Fi-WFP Native MAC Layer ...") mirror the
        // traffic of the adapter they sit on, so counting them would double it.
        if flags & FLAG_FILTER_INTERFACE != 0 {
            return false;
        }
        if self.interfaces.is_empty() {
            return flags & FLAG_HARDWARE_INTERFACE != 0;
        }
        let alias = String::from_utf16_lossy(until_nul(alias));
        self.interfaces
            .iter()
            .any(|name| name.trim().eq_ignore_ascii_case(alias.trim()))
    }

    fn read(&self) -> Counters {
        let mut counters = HashMap::new();
        unsafe {
            let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
            if GetIfTable2(&mut table) != 0 || table.is_null() {
                return counters;
            }
            let rows =
                std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
            for row in rows {
                if row.OperStatus != IF_OPER_STATUS_UP {
                    continue;
                }
                if !self.wanted(row.InterfaceAndOperStatusFlags._bitfield, &row.Alias) {
                    continue;
                }
                counters.insert(row.InterfaceLuid.Value, (row.InOctets, row.OutOctets));
            }
            FreeMibTable(table as *const _);
        }
        counters
    }
}

pub struct Adapter {
    pub name: String,
    pub description: String,
    pub physical: bool,
    pub connected: bool,
}

const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;

/// Adapters worth offering in the Settings window: physical ones plus any
/// connected virtual adapter (VPN, Hyper-V switch, ...). Sorted by name.
pub fn list_adapters() -> Vec<Adapter> {
    let mut adapters = Vec::new();
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut table) != 0 || table.is_null() {
            return adapters;
        }
        let rows =
            std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        for row in rows {
            let flags = row.InterfaceAndOperStatusFlags._bitfield;
            let physical = flags & FLAG_HARDWARE_INTERFACE != 0;
            let connected = row.OperStatus == IF_OPER_STATUS_UP;
            if flags & FLAG_FILTER_INTERFACE != 0
                || row.Type == IF_TYPE_SOFTWARE_LOOPBACK
                || !(physical || connected)
            {
                continue;
            }
            let name = String::from_utf16_lossy(until_nul(&row.Alias));
            if name.is_empty() || adapters.iter().any(|a: &Adapter| a.name == name) {
                continue;
            }
            adapters.push(Adapter {
                name,
                description: String::from_utf16_lossy(until_nul(&row.Description)),
                physical,
                connected,
            });
        }
        FreeMibTable(table as *const _);
    }
    adapters.sort_by_key(|a| a.name.to_lowercase());
    adapters
}

fn until_nul(s: &[u16]) -> &[u16] {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    &s[..end]
}

/// Sums per-interface increases. Interfaces that appeared, vanished or whose
/// counters went backwards (adapter reset) contribute nothing.
fn delta(previous: &Counters, current: &Counters) -> (u64, u64) {
    current
        .iter()
        .filter_map(|(luid, &(rx, tx))| {
            let &(prx, ptx) = previous.get(luid)?;
            Some((rx.saturating_sub(prx), tx.saturating_sub(ptx)))
        })
        .fold((0, 0), |(a, b), (rx, tx)| (a + rx, b + tx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_ignores_new_and_reset_interfaces() {
        let previous = HashMap::from([(1, (100, 50)), (2, (1000, 1000)), (3, (5, 5))]);
        let current = HashMap::from([(1, (150, 80)), (2, (10, 10)), (4, (999, 999))]);
        assert_eq!(delta(&previous, &current), (50, 30));
    }

    #[test]
    fn reads_some_interfaces_without_crashing() {
        let mut monitor = NetMonitor::new(Vec::new());
        let _ = monitor.poll();
    }
}
