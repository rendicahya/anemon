# Anemon: A network monitor

Anemon shows your current **download and upload speed right on the Windows taskbar**, along with RAM and VRAM usage and CPU and GPU usage and temperature, in the spirit of SoftPerfect NetWorx. It is a tiny native Win32 app written in Rust: a single ~600 KB `.exe`, no runtime, about 2 MB of private memory.

```
↑  171 KB/s  RAM 45%
↓ 5.51 MB/s  CPU 12%  52°C
```

- Also shows the RAM usage, VRAM usage, CPU usage, GPU usage, CPU temperature and GPU temperature (each can be turned on or off in Settings; VRAM, GPU usage and GPU temperature are off by default). A CPU's or GPU's usage and temperature share a line: `CPU 12% 52°C`.
- Rest the mouse on the speeds for the details: the speed of each adapter, RAM in GB, the CPU usage and where its temperature comes from, and each GPU by name with its usage, temperature and VRAM in GB.
- A temperature turns white on red when it gets too hot (CPU from 90 °C, GPU from 85 °C by default).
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
- Whether the RAM usage, VRAM usage, CPU usage, GPU usage, CPU temperature and GPU temperature are shown
- Hot warning at: the CPU and GPU temperature (°C) from which they are shown white on red
- Start with Windows

Settings are saved to `%APPDATA%\Anemon\config.toml`.

## GPU usage, temperature and VRAM

The GPU temperature comes from Windows itself (the graphics kernel, D3DKMT), the same source as Task Manager's "GPU temperature": no admin rights, driver or other app needed. If Task Manager shows a GPU temperature, so does Anemon; with several GPUs, it shows the hottest. Integrated GPUs usually report none, which shows as "GPU -".

The GPU usage is Task Manager's figure too: the busiest kind of engine (3D, video decoding, copying, ...) over all programs, from the "GPU Engine" performance counter. With several GPUs, it shows the busiest.

VRAM is the dedicated GPU memory in use, as a percentage of the GPU's own memory, the same figure as Task Manager's "Dedicated GPU memory" (from the "GPU Adapter Memory" performance counter). With several GPUs, it shows the fullest one. GPUs without their own memory, such as most integrated ones, are skipped.

## CPU temperature

Windows has no API for the real CPU temperature: reading the sensors needs a kernel driver. Anemon uses, in order:

1. **The [PawnIO](https://pawnio.eu) driver, directly** (Intel CPUs, and AMD Ryzen and other Zen CPUs). No other program has to run. See below.
2. **[LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor)** while it is running: the CPU package sensor on Intel, Tctl/Tdie on AMD. Anemon reads it from LHM's Remote Web Server on its default port, `http://localhost:8085/data.json`. Older LHM versions and OpenHardwareMonitor are also read over WMI.

Anemon does not fall back to the ACPI thermal zone: many desktop boards report a fixed value there (often 28 °C), which looks like a reading but is not one.

`CPU -` means there is no reading.

### Directly through PawnIO (Intel, AMD Zen)

1. Install PawnIO once: `winget install namazso.PawnIO`. It is a signed driver with no window or tray icon; Windows loads it when needed.
2. In Anemon's Settings, check "CPU temp.", click **Apply** or **OK**, and approve the administrator prompt. Nothing asks for admin rights while the CPU temperature is unchecked.

PawnIO only serves administrators, but the taskbar widget runs as you. So Setup registers a Task Scheduler task, "Anemon CPU temperature", that runs `anemon.exe --sensors` elevated: a small helper with no window that reads the processor's thermal sensor (`IA32_PACKAGE_THERM_STATUS`, the same one LHM shows as "CPU Package") and hands the value to the widget. On AMD Zen CPUs (Ryzen 1000 and later, families 17h to 1Ah) it reads Tctl from the SMN register `THM_TCON_CUR_TMP` instead, the value LHM shows as "Core (Tctl/Tdie)", corrected for the early Ryzens that report it too high. Anemon starts the task when it needs a reading, without a prompt, and the helper exits a few seconds after Anemon does, or after the CPU temperature is unchecked. **Remove…** in Settings deletes the task. If Anemon moves to another folder, the next Apply sets it up again.

Without PawnIO (or on a CPU it does not cover, such as an AMD CPU older than Ryzen), nothing asks for admin rights: Anemon reads LibreHardwareMonitor if it runs, else shows `CPU -`.

Note that the task lets `anemon.exe` start elevated without a prompt. With a per-user install (such as Scoop's), a program running as you could replace `anemon.exe` first. Remove the task if that matters to you. Remove it too before uninstalling Anemon: `schtasks /Delete /TN "Anemon CPU temperature" /F` from an administrator prompt.

The PawnIO `IntelMSR` and `AMDFamily17` modules embedded in Anemon come from [PawnIO.Modules](https://github.com/namazso/PawnIO.Modules) (LGPL-2.1, see `assets/pawnio/COPYING`).

### Through LibreHardwareMonitor

For older AMD CPUs, or without the direct setup:

1. Install it: `scoop install extras/librehardwaremonitor`. Recent versions read sensors through PawnIO, so install that too (`winget install namazso.PawnIO`), or LHM reports "PawnIO is not installed" and shows no CPU temperature.
2. Run LHM as administrator.
3. In its Options menu, turn on "Remote Web Server → Run" (LHM 0.9.6 and later no longer publish sensors over WMI), "Run On Windows Startup", "Start Minimized" and "Minimize To Tray".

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

MIT. The embedded PawnIO `IntelMSR` and `AMDFamily17` modules are LGPL-2.1 (`assets/pawnio/COPYING`).
