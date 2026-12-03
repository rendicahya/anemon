# Anemon: A network monitor

Anemon shows your current **download and upload speed right on the Windows taskbar**, in the spirit of SoftPerfect NetWorx. It is a tiny native Win32 app written in Rust: a single ~600 KB `.exe`, no runtime, about 2 MB of private memory.

```
↑  171 KB/s
↓ 5.51 MB/s
```

- Refreshes every 250 ms by default (configurable).
- Units switch automatically: B/s → KB/s → MB/s → GB/s (bytes, 1 KB = 1024 bytes by default).
- Embedded in the taskbar next to the system tray, so it follows auto-hide and fullscreen apps.
- Text colour follows the taskbar theme (light/dark), or pick your own.
- Sums all physical adapters, or only the ones you choose.
- Recovers automatically when Explorer restarts.

## Install

With [Scoop](https://scoop.sh):

```powershell
scoop bucket add anemon https://github.com/rendicahya/anemon
scoop install anemon/anemon
```

Then start **Anemon** from the Start menu. Or download the zip from [Releases](https://github.com/rendicahya/anemon/releases) and run `anemon.exe`.

## Use

Right-click the speeds on the taskbar for:

- **Update interval**: 250 ms, 500 ms, 1 s, 2 s, 5 s
- **Start with Windows**
- **Edit settings…** (opens the config file in Notepad)
- **Exit**

## Settings

Settings live in `%APPDATA%\Anemon\config.toml` and are applied automatically when you save the file.

| Key | Default | Meaning |
| --- | --- | --- |
| `interval_ms` | `250` | Refresh interval in milliseconds (100–10000) |
| `font_family` | `"Segoe UI"` | Font |
| `font_size` | `9.0` | Font size in points |
| `bold` | `false` | Bold text |
| `text_color` | `"auto"` | `"auto"` follows the taskbar theme, or `"#RRGGBB"` |
| `unit_base` | `1024` | `1024` (1 KB = 1024 B) or `1000` |
| `position` | `"right"` | `"right"` (next to the tray) or `"left"` |
| `offset_x` | `0` | Extra horizontal shift in pixels |
| `interfaces` | `[]` | Adapter names to count, e.g. `["Wi-Fi"]`. Empty = all physical adapters |

## Build

```powershell
cargo build --release
```

Requires the Rust MSVC toolchain (Visual Studio Build Tools), or use the GNU toolchain: `cargo +stable-x86_64-pc-windows-gnu build --release`.

Set the environment variable `ANEMON_DEBUG=1` to write diagnostics to `%TEMP%\anemon-debug.log`, or `ANEMON_NO_EMBED=1` to show the widget as a floating window over the taskbar instead of embedding it.

## Release

1. Bump `version` in `Cargo.toml` and commit.
2. Tag and push: `git tag v0.1.0 && git push origin v0.1.0`.

The release workflow builds the zip, publishes the GitHub release, and updates `bucket/anemon.json` with the new version and hash.

## License

MIT
