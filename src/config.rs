//! Settings, edited in the Settings window and stored as TOML in
//! `%APPDATA%\Anemon\config.toml`.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Refresh interval in milliseconds.
    pub interval_ms: u32,
    pub font_family: String,
    /// Font size in points.
    pub font_size: f32,
    /// 100 (thin) to 900 (black); 400 is regular, 700 bold.
    pub font_weight: i32,
    pub italic: bool,
    /// `"auto"` (follows the taskbar theme) or `"#RRGGBB"`.
    pub text_color: String,
    /// 1024 (KB = 1024 bytes) or 1000.
    pub unit_base: u32,
    /// `"right"` (next to the system tray) or `"left"`.
    pub position: String,
    /// Horizontal nudge in pixels (positive moves right).
    pub offset_x: i32,
    /// Adapter names to count (e.g. `["Wi-Fi"]`). Empty = all physical adapters.
    pub interfaces: Vec<String>,
    /// Show the RAM usage in percent next to the speeds.
    pub show_ram: bool,
    /// Show the CPU usage (utilization) in percent.
    pub show_cpu_load: bool,
    /// Show the GPU usage (utilization) in percent.
    pub show_gpu_load: bool,
    /// Show the CPU temperature in °C next to the speeds.
    pub show_cpu_temp: bool,
    /// Show the GPU temperature in °C next to the speeds.
    pub show_gpu_temp: bool,
    /// Show the dedicated GPU memory (VRAM) usage in percent.
    pub show_vram: bool,
    /// From this CPU temperature (°C) on, it is shown white on red.
    pub hot_cpu_celsius: u32,
    /// From this GPU temperature (°C) on, it is shown white on red.
    pub hot_gpu_celsius: u32,
}

pub const DEFAULT_FONT: &str = "Segoe UI";

impl Default for Config {
    fn default() -> Self {
        Self {
            interval_ms: 1000,
            font_family: DEFAULT_FONT.into(),
            font_size: 9.0,
            font_weight: 400,
            italic: false,
            text_color: "auto".into(),
            unit_base: 1024,
            position: "right".into(),
            offset_x: 0,
            interfaces: Vec::new(),
            show_ram: true,
            show_cpu_load: true,
            show_gpu_load: false,
            show_cpu_temp: true,
            show_gpu_temp: false,
            show_vram: false,
            hot_cpu_celsius: 90,
            hot_gpu_celsius: 85,
        }
    }
}

pub const MIN_INTERVAL_MS: u32 = 100;
pub const MAX_INTERVAL_MS: u32 = 10_000;
pub const MIN_FONT_SIZE: f32 = 5.0;
pub const MAX_FONT_SIZE: f32 = 30.0;
pub const MAX_OFFSET: i32 = 2000;
pub const MIN_HOT: u32 = 40;
pub const MAX_HOT: u32 = 150;

/// Update intervals offered in the menu and the Settings window.
pub const INTERVAL_CHOICES_MS: [u32; 6] = [100, 250, 500, 1000, 2000, 5000];

/// "250 ms", "1 s", "1.5 s".
pub fn interval_label(ms: u32) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{} s", ms as f64 / 1000.0)
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str::<Config>(text).map(Config::sanitized)
    }

    pub fn sanitized(mut self) -> Self {
        self.interval_ms = self.interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
        if !self.font_size.is_finite() {
            self.font_size = 9.0;
        }
        self.font_size = self.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        self.font_weight = self.font_weight.clamp(100, 900);
        if self.font_family.trim().is_empty() {
            self.font_family = DEFAULT_FONT.into();
        }
        if self.unit_base != 1000 {
            self.unit_base = 1024;
        }
        if !self.align_left() {
            self.position = "right".into();
        }
        self.offset_x = self.offset_x.clamp(-MAX_OFFSET, MAX_OFFSET);
        self.hot_cpu_celsius = self.hot_cpu_celsius.clamp(MIN_HOT, MAX_HOT);
        self.hot_gpu_celsius = self.hot_gpu_celsius.clamp(MIN_HOT, MAX_HOT);
        if self.custom_color().is_none() {
            self.text_color = "auto".into();
        }
        self
    }

    pub fn align_left(&self) -> bool {
        self.position.eq_ignore_ascii_case("left")
    }

    /// The fixed text colour, or `None` when it follows the taskbar theme.
    pub fn custom_color(&self) -> Option<(u8, u8, u8)> {
        parse_hex_color(&self.text_color)
    }

    pub fn set_custom_color(&mut self, color: Option<(u8, u8, u8)>) {
        self.text_color = match color {
            Some((r, g, b)) => format!("#{r:02X}{g:02X}{b:02X}"),
            None => "auto".into(),
        };
    }

    /// Text colour as (r, g, b) given whether the taskbar uses a light theme.
    pub fn color(&self, light_taskbar: bool) -> (u8, u8, u8) {
        self.custom_color().unwrap_or(if light_taskbar {
            (0, 0, 0)
        } else {
            (255, 255, 255)
        })
    }

    pub fn to_toml(&self) -> String {
        format!(
            "# Anemon settings. Use Settings in the right-click menu to change them.\n\n{}",
            toml::to_string(self).unwrap_or_default()
        )
    }
}

fn parse_hex_color(text: &str) -> Option<(u8, u8, u8)> {
    let hex = text.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some((byte(0)?, byte(2)?, byte(4)?))
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(PathBuf::from))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Anemon").join("config.toml")
}

/// Loads the settings; missing or unreadable files give the defaults.
pub fn load() -> Config {
    fs::read_to_string(path())
        .ok()
        .and_then(|text| Config::parse(&text).ok())
        .unwrap_or_default()
}

pub fn save(config: &Config) -> io::Result<()> {
    let path = path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, config.to_toml())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_toml() {
        let config = Config {
            font_family: "Cascadia \"Mono\"".into(),
            font_weight: 600,
            interfaces: vec!["Wi-Fi".into()],
            text_color: "#00FF80".into(),
            position: "left".into(),
            offset_x: -12,
            show_ram: false,
            show_gpu_load: true,
            ..Config::default()
        };
        assert_eq!(Config::parse(&config.to_toml()).unwrap(), config);
    }

    #[test]
    fn missing_keys_use_defaults_and_values_are_clamped() {
        let config =
            Config::parse("interval_ms = 5\nunit_base = 7\nposition = \"middle\"").unwrap();
        assert_eq!(config.interval_ms, MIN_INTERVAL_MS);
        assert_eq!(config.unit_base, 1024);
        assert_eq!(config.position, "right");
        assert_eq!(config.font_family, DEFAULT_FONT);
        assert_eq!(config.hot_cpu_celsius, 90);
        assert!(config.show_cpu_load && !config.show_gpu_load);
        let config = Config::parse("hot_cpu_celsius = 5\nhot_gpu_celsius = 500").unwrap();
        assert_eq!(config.hot_cpu_celsius, MIN_HOT);
        assert_eq!(config.hot_gpu_celsius, MAX_HOT);
    }

    #[test]
    fn interval_labels() {
        assert_eq!(interval_label(250), "250 ms");
        assert_eq!(interval_label(1000), "1 s");
        assert_eq!(interval_label(1500), "1.5 s");
    }

    #[test]
    fn colors() {
        let mut config = Config::default();
        assert_eq!(config.color(false), (255, 255, 255));
        assert_eq!(config.color(true), (0, 0, 0));
        config.set_custom_color(Some((255, 128, 0)));
        assert_eq!(config.text_color, "#FF8000");
        assert_eq!(config.color(false), (255, 128, 0));
        config.text_color = "#zz0000".into();
        assert_eq!(config.sanitized().text_color, "auto");
    }
}
