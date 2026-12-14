# Anemon: A network monitor

Anemon shows your current **download and upload speed right on the Windows taskbar**, along with RAM usage and CPU temperature, in the spirit of SoftPerfect NetWorx. It is a tiny native Win32 app written in Rust: a single ~600 KB `.exe`, no runtime, about 2 MB of private memory.

```
↑  171 KB/s  RAM  45%
↓ 5.51 MB/s  CPU  52°C
```

- Also shows the RAM usage and CPU temperature (each can be hidden in Settings).
- Refreshes every second by default (configurable).
- Units switch automatically: B/s → KB/s → MB/s → GB/s (bytes, 1 KB = 1024 bytes by default).
- Embedded in the taskbar next to the system tray, so it follows auto-hide and fullscreen apps.
- Text colour follows the taskbar theme (light/dark), or pick your own.
- Sums all physical adapters, or only the ones you choose.
- Recovers automatically when Explorer restarts.

## Install

With [Scoop](https://scoop.sh):

```powershell
scoop bucket add personal https://github.com/rendicahya/scoop-bucket
scoop install personal/anemon
```

Then start **Anemon** from the Start menu. Or download the zip from [Releases](https://github.com/rendicahya/anemon/releases) and run `anemon.exe`.

## Use

Right-click the speeds on the taskbar for:

- **Settings…**
- **Update interval**: 100 ms, 250 ms, 500 ms, 1 s, 2 s, 5 s
- **Start with Windows**
- **Exit**

## Settings

Open the Settings window by double-clicking the speeds, choosing **Settings…** from the right-click menu, or starting Anemon again from the Start menu while it is running. It lets you change:

- Update interval: 100 ms, 250 ms, 500 ms, 1 s, 2 s or 5 s
- Font (family, size, weight, italic) and text color (follows the taskbar theme by default)
- Units: 1 KB = 1024 bytes or 1000 bytes
- Position: next to the system tray or at the left edge, plus a pixel shift
- Which network adapters are counted (default: all physical adapters)
- Whether the RAM usage and CPU temperature are shown
- Start with Windows

Settings are saved to `%APPDATA%\Anemon\config.toml`.

## CPU temperature

Windows has no API for the real CPU temperature without a kernel driver, and Anemon does not install one. It reads the temperature from:

[LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) while it is running: the CPU package sensor on Intel, Tctl/Tdie on AMD. Anemon reads it from LHM's Remote Web Server on its default port, `http://localhost:8085/data.json`. Older LHM versions and OpenHardwareMonitor are also read over WMI.

Anemon does not fall back to the ACPI thermal zone: many desktop boards report a fixed value there (often 28 °C), which looks like a reading but is not one.

To set up LibreHardwareMonitor:

1. Install it: `scoop install extras/librehardwaremonitor`. Recent versions read sensors through the [PawnIO](https://pawnio.eu) driver, so install that too (`winget install namazso.PawnIO`), or LHM reports "PawnIO is not installed" and shows no CPU temperature.
2. Run LHM as administrator.
3. In its Options menu, turn on "Remote Web Server → Run" (LHM 0.9.6 and later no longer publish sensors over WMI), "Run On Windows Startup", "Start Minimized" and "Minimize To Tray".

`CPU -` means there is no reading: LibreHardwareMonitor is not running, or its web server is off.

## Build

```powershell
cargo build --release
```

Requires the Rust MSVC toolchain (Visual Studio Build Tools), or use the GNU toolchain: `cargo +stable-x86_64-pc-windows-gnu build --release`.

Set the environment variable `ANEMON_DEBUG=1` to write diagnostics to `%TEMP%\anemon-debug.log`, or `ANEMON_NO_EMBED=1` to show the widget as a floating window over the taskbar instead of embedding it.

## Release

1. Bump `version` in `Cargo.toml` and commit.
2. Tag and push: `git tag v0.1.0 && git push origin v0.1.0`.

The release workflow builds the zip and publishes the GitHub release. The Scoop manifest lives in [rendicahya/scoop-bucket](https://github.com/rendicahya/scoop-bucket); its Excavator workflow updates `bucket/anemon.json` within about 4 hours (or run it now with `gh workflow run excavator.yml -R rendicahya/scoop-bucket`).

## License

MIT
