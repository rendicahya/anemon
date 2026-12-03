//! User configuration stored as TOML in `%APPDATA%\Anemon\config.toml`.

use serde::Deserialize;
use std::fs;
use std::io;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Refresh interval in milliseconds.
    pub interval_ms: u32,
    pub font_family: String,
    /// Font size in points.
    pub font_size: f32,
    pub bold: bool,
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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval_ms: 250,
            font_family: "Segoe UI".into(),
            font_size: 9.0,
            bold: false,
            text_color: "auto".into(),
            unit_base: 1024,
            position: "right".into(),
            offset_x: 0,
            interfaces: Vec::new(),
        }
    }
}

pub const MIN_INTERVAL_MS: u32 = 100;
pub const MAX_INTERVAL_MS: u32 = 10_000;

impl Config {
    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str::<Config>(text).map(Config::sanitized)
    }

    fn sanitized(mut self) -> Self {
        self.interval_ms = self.interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
        if !self.font_size.is_finite() {
            self.font_size = 9.0;
        }
        self.font_size = self.font_size.clamp(5.0, 30.0);
        if self.font_family.trim().is_empty() {
            self.font_family = "Segoe UI".into();
        }
        if self.unit_base != 1000 {
            self.unit_base = 1024;
        }
        self
    }

    pub fn align_left(&self) -> bool {
        self.position.eq_ignore_ascii_case("left")
    }

    /// Text colour as (r, g, b) given whether the taskbar uses a light theme.
    pub fn color(&self, light_taskbar: bool) -> (u8, u8, u8) {
        parse_hex_color(&self.text_color).unwrap_or(if light_taskbar {
            (0, 0, 0)
        } else {
            (255, 255, 255)
        })
    }

    pub fn to_toml(&self) -> String {
        let s = |v: &str| toml::Value::String(v.to_string()).to_string();
        let interfaces = toml::Value::Array(
            self.interfaces
                .iter()
                .map(|i| toml::Value::String(i.clone()))
                .collect(),
        );
        format!(
            r##"# Anemon configuration. Changes are applied automatically while Anemon runs.

# How often the speed is refreshed, in milliseconds ({min}-{max}).
interval_ms = {interval}

# Font used on the taskbar. font_size is in points.
font_family = {family}
font_size = {size:?}
bold = {bold}

# "auto" follows the taskbar theme (white on dark, black on light), or "#RRGGBB".
text_color = {color}

# 1024: 1 KB = 1024 bytes (like NetWorx). 1000: 1 KB = 1000 bytes.
unit_base = {base}

# "right" puts the widget next to the system tray, "left" at the left edge.
position = {position}
# Extra horizontal shift in pixels (negative = left, positive = right).
offset_x = {offset}

# Adapters to monitor by name as shown in Network Connections, e.g. ["Wi-Fi", "Ethernet"].
# Leave empty to sum all physical adapters.
interfaces = {interfaces}
"##,
            min = MIN_INTERVAL_MS,
            max = MAX_INTERVAL_MS,
            interval = self.interval_ms,
            family = s(&self.font_family),
            size = self.font_size,
            bold = self.bold,
            color = s(&self.text_color),
            base = self.unit_base,
            position = s(&self.position),
            offset = self.offset_x,
            interfaces = interfaces,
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

/// Loads the config, creating the file with defaults if it does not exist.
pub fn load() -> Result<Config, String> {
    let path = path();
    match fs::read_to_string(&path) {
        Ok(text) => Config::parse(&text).map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let config = Config::default();
            // Best effort: a read-only location just means no file to edit.
            let _ = save(&config);
            Ok(config)
        }
        Err(e) => Err(e.to_string()),
    }
}

pub fn save(config: &Config) -> io::Result<()> {
    let path = path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, config.to_toml())
}

pub fn modified() -> Option<std::time::SystemTime> {
    fs::metadata(path()).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roundtrips_through_template() {
        let config = Config {
            font_family: "Cascadia \"Mono\"".into(),
            interfaces: vec!["Wi-Fi".into()],
            text_color: "#00ff80".into(),
            ..Config::default()
        };
        assert_eq!(Config::parse(&config.to_toml()).unwrap(), config);
    }

    #[test]
    fn missing_keys_use_defaults_and_values_are_clamped() {
        let config = Config::parse("interval_ms = 5\nunit_base = 7").unwrap();
        assert_eq!(config.interval_ms, MIN_INTERVAL_MS);
        assert_eq!(config.unit_base, 1024);
        assert_eq!(config.font_family, "Segoe UI");
    }

    #[test]
    fn colors() {
        let mut config = Config::default();
        assert_eq!(config.color(false), (255, 255, 255));
        assert_eq!(config.color(true), (0, 0, 0));
        config.text_color = "#FF8000".into();
        assert_eq!(config.color(false), (255, 128, 0));
        config.text_color = "#zz0000".into();
        assert_eq!(config.color(true), (0, 0, 0));
    }
}
