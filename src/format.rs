//! Human-readable formatting of transfer rates (bytes per second).

pub const UNITS: [&str; 5] = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"];

/// Formats a rate in bytes per second, picking the unit automatically so the
/// number never has more than three significant digits (e.g. `512 B/s`,
/// `1.23 KB/s`, `45.6 MB/s`, `789 KB/s`).
///
/// `base` is the multiplier between units, normally 1024 (or 1000 for SI).
pub fn format_rate(bytes_per_sec: f64, base: f64) -> String {
    let mut value = if bytes_per_sec.is_finite() {
        bytes_per_sec.max(0.0)
    } else {
        0.0
    };
    let mut unit = 0;
    // 999.5 rounds to "1000", so switch to the next unit before that happens.
    while value >= 999.5 && unit < UNITS.len() - 1 {
        value /= base;
        unit += 1;
    }

    if unit == 0 {
        format!("{value:.0} {}", UNITS[0])
    } else if value < 9.995 {
        format!("{value:.2} {}", UNITS[unit])
    } else if value < 99.95 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// Strings that are at least as wide as any string `format_rate` can produce,
/// used to give the widget a fixed width so it does not jitter.
pub fn widest_samples() -> Vec<String> {
    UNITS
        .iter()
        .enumerate()
        .flat_map(|(i, unit)| {
            if i == 0 {
                vec![format!("888 {unit}")]
            } else {
                vec![
                    format!("8.88 {unit}"),
                    format!("88.8 {unit}"),
                    format!("888 {unit}"),
                ]
            }
        })
        .collect()
}

/// `"45%"`.
pub fn format_percent(percent: u32) -> String {
    format!("{}%", percent.min(100))
}

/// `"52°C"`, or `"-"` when there is no reading.
pub fn format_celsius(celsius: Option<f32>) -> String {
    match celsius {
        Some(c) if c.is_finite() => format!("{:.0}\u{B0}C", c.clamp(-99.0, 999.0)),
        _ => "-".into(),
    }
}

/// "7.2 GB": bytes in binary gigabytes (as Task Manager shows memory).
pub fn format_gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
}

/// Width reserved for a `format_percent` output; "100%" widens the column.
pub const TYPICAL_PERCENT: &str = "88%";
/// Width reserved for a `format_celsius` output; "100°C" widens the column.
pub const TYPICAL_CELSIUS: &str = "88\u{B0}C";

#[cfg(test)]
mod tests {
    use super::{format_celsius, format_gigabytes, format_percent, format_rate};

    #[test]
    fn stats() {
        assert_eq!(format_percent(45), "45%");
        assert_eq!(format_percent(250), "100%");
        assert_eq!(format_celsius(Some(52.4)), "52\u{B0}C");
        assert_eq!(format_celsius(Some(52.6)), "53\u{B0}C");
        assert_eq!(format_celsius(None), "-");
        assert_eq!(format_celsius(Some(f32::NAN)), "-");
        assert_eq!(format_gigabytes(3 << 29), "1.5 GB");
    }

    #[test]
    fn bytes() {
        assert_eq!(format_rate(0.0, 1024.0), "0 B/s");
        assert_eq!(format_rate(512.4, 1024.0), "512 B/s");
        assert_eq!(format_rate(999.0, 1024.0), "999 B/s");
    }

    #[test]
    fn switches_unit_before_four_digits() {
        assert_eq!(format_rate(999.6, 1024.0), "0.98 KB/s");
        assert_eq!(format_rate(1024.0, 1024.0), "1.00 KB/s");
        assert_eq!(format_rate(1000.0 * 1024.0, 1024.0), "0.98 MB/s");
    }

    #[test]
    fn precision_follows_magnitude() {
        assert_eq!(format_rate(1.5 * 1024.0, 1024.0), "1.50 KB/s");
        assert_eq!(format_rate(45.67 * 1024.0 * 1024.0, 1024.0), "45.7 MB/s");
        assert_eq!(format_rate(789.0 * 1024.0, 1024.0), "789 KB/s");
        assert_eq!(format_rate(9.999 * 1024.0, 1024.0), "10.0 KB/s");
        assert_eq!(format_rate(99.96 * 1024.0, 1024.0), "100 KB/s");
    }

    #[test]
    fn si_base() {
        assert_eq!(format_rate(1500.0, 1000.0), "1.50 KB/s");
        assert_eq!(format_rate(2_000_000.0, 1000.0), "2.00 MB/s");
    }

    #[test]
    fn weird_input() {
        assert_eq!(format_rate(-5.0, 1024.0), "0 B/s");
        assert_eq!(format_rate(f64::NAN, 1024.0), "0 B/s");
        assert_eq!(format_rate(f64::INFINITY, 1024.0), "0 B/s");
    }
}
