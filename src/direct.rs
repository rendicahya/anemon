//! Direct CPU temperature readings through PawnIO, without LibreHardwareMonitor.
//!
//! PawnIO only serves administrators, but the taskbar widget must not run
//! elevated (Explorer would ignore an elevated child window). So the reading
//! happens in a small helper: `anemon.exe --sensors`, run elevated by a Task
//! Scheduler task. The task is registered once (one UAC prompt, from
//! Settings); after that the widget starts it whenever it needs to, with no
//! prompt.
//!
//! The helper publishes the temperature in a small shared memory block, and
//! exits shortly after the widget does, or when the CPU temperature is turned
//! off. Nothing asks for admin rights while the CPU temperature is off.

use crate::sys::wide;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
    FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetExitCodeProcess, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SW_HIDE};

pub const HELPER_ARG: &str = "--sensors";
pub const INSTALL_ARG: &str = "--install-sensor-task";
pub const REMOVE_ARG: &str = "--remove-sensor-task";

const TASK_NAME: &str = "Anemon CPU temperature";
const MAPPING_NAME: &str = "Local\\Anemon.CpuTemperature";
const HELPER_MUTEX: &str = "Local\\Anemon.Sensors";
const READ_EVERY: Duration = Duration::from_secs(2);
/// A value older than this means the helper is gone.
const STALE_AFTER_MS: u64 = 10_000;
const NO_READING: i32 = i32::MIN;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What lives in the shared memory block.
#[repr(C)]
struct Block {
    /// Tenths of a degree Celsius, or `NO_READING`.
    tenths: AtomicI32,
    _reserved: u32,
    /// `GetTickCount64` of the last reading.
    updated: AtomicU64,
}

// ---------------------------------------------------------------------------
// Setup (Settings window)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// Neither an Intel nor an AMD Zen CPU, so no direct reading.
    UnsupportedCpu,
    /// PawnIO is not installed.
    NoDriver,
    /// Possible, but the task is not registered yet.
    Available,
    /// The task is registered.
    Enabled,
}

pub fn status() -> Status {
    if !crate::pawnio::supported_cpu() {
        Status::UnsupportedCpu
    } else if !crate::pawnio::installed() {
        Status::NoDriver
    } else if task_runs_this_exe() {
        Status::Enabled
    } else {
        Status::Available
    }
}

fn schtasks(args: &[&str]) -> bool {
    Command::new("schtasks.exe")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|s| s.success())
}

fn task_registered() -> bool {
    schtasks(&["/Query", "/TN", TASK_NAME])
}

/// Whether the task is registered and runs this very program (not, say, an
/// older copy in another folder).
fn task_runs_this_exe() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Ok(output) = Command::new("schtasks.exe")
        .args(["/Query", "/TN", TASK_NAME, "/XML"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    let xml = String::from_utf8_lossy(&output.stdout).to_lowercase();
    let command = format!("<command>{}</command>", xml_escape(&exe.to_string_lossy()));
    output.status.success() && xml.contains(&command.to_lowercase())
}

/// Why turning direct readings on or off failed.
pub fn describe_exit_code(code: u32) -> &'static str {
    match code {
        EXIT_NO_PAWNIO => "PawnIO could not read the CPU temperature.",
        EXIT_TASK_FAILED => "The scheduled task could not be changed.",
        EXIT_CANCELLED => "Administrator approval was not given.",
        _ => "Something went wrong.",
    }
}

const EXIT_NO_PAWNIO: u32 = 2;
const EXIT_TASK_FAILED: u32 = 3;
/// Not a real exit code: the UAC prompt was declined.
const EXIT_CANCELLED: u32 = 1223;

/// Runs this program elevated with `arg` (`INSTALL_ARG` or `REMOVE_ARG`),
/// which asks for approval. Blocks until it finishes; returns its exit code.
pub fn run_elevated(arg: &str) -> u32 {
    let Ok(exe) = std::env::current_exe() else {
        return u32::MAX;
    };
    let exe = wide(&exe.to_string_lossy());
    let verb = wide("runas");
    let parameters = wide(arg);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: parameters.as_ptr(),
        nShow: SW_HIDE,
        ..unsafe { std::mem::zeroed() }
    };
    unsafe {
        if ShellExecuteExW(&mut info) == 0 {
            return EXIT_CANCELLED;
        }
        if info.hProcess.is_null() {
            return u32::MAX;
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = u32::MAX;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        code
    }
}

/// Elevated: checks that PawnIO works, then registers the task.
pub fn install_task() -> u32 {
    if let Err(why) = crate::pawnio::Sensor::open().and_then(|sensor| {
        sensor
            .temperature()
            .map(|_| ())
            .ok_or_else(|| "no reading".to_string())
    }) {
        crate::debug!("PawnIO check failed: {why}");
        return EXIT_NO_PAWNIO;
    }
    let Ok(exe) = std::env::current_exe() else {
        return EXIT_TASK_FAILED;
    };
    let path = std::env::temp_dir().join("anemon-sensor-task.xml");
    let xml = task_xml(&exe.to_string_lossy(), &current_user());
    // schtasks wants the XML as UTF-16 with a byte order mark.
    let bytes: Vec<u8> = std::iter::once(0xFEFF)
        .chain(xml.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    if std::fs::write(&path, bytes).is_err() {
        return EXIT_TASK_FAILED;
    }
    let registered = schtasks(&[
        "/Create",
        "/TN",
        TASK_NAME,
        "/XML",
        &path.to_string_lossy(),
        "/F",
    ]);
    let _ = std::fs::remove_file(&path);
    if registered {
        0
    } else {
        EXIT_TASK_FAILED
    }
}

/// Elevated: stops the helper and removes the task.
pub fn remove_task() -> u32 {
    let _ = schtasks(&["/End", "/TN", TASK_NAME]);
    if schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]) || !task_registered() {
        0
    } else {
        EXIT_TASK_FAILED
    }
}

fn current_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// No trigger: the widget starts the task when it needs a reading.
fn task_xml(exe: &str, user: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Reads the CPU temperature for Anemon through the PawnIO driver.</Description>
  </RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>{arg}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        user = xml_escape(user),
        exe = xml_escape(exe),
        arg = HELPER_ARG,
    )
}

// ---------------------------------------------------------------------------
// The elevated helper
// ---------------------------------------------------------------------------

/// Owns a mapped view of the shared block.
struct View {
    mapping: HANDLE,
    block: *const Block,
}

impl View {
    fn block(&self) -> &Block {
        unsafe { &*self.block }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.block as *mut _,
            });
            CloseHandle(self.mapping);
        }
    }
}

fn create_block(name: &str) -> Option<View> {
    // SYSTEM and Administrators: full access. Signed-in users: read, so the
    // non-elevated widget can read it.
    let sddl = wide("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;AU)");
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return None;
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let name = wide(name);
        let mapping = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            &attributes,
            PAGE_READWRITE,
            0,
            std::mem::size_of::<Block>() as u32,
            name.as_ptr(),
        );
        LocalFree(descriptor as _);
        if mapping.is_null() {
            return None;
        }
        map(mapping, FILE_MAP_READ | FILE_MAP_WRITE)
    }
}

unsafe fn map(mapping: HANDLE, access: u32) -> Option<View> {
    let view = MapViewOfFile(mapping, access, 0, 0, std::mem::size_of::<Block>());
    if view.Value.is_null() {
        CloseHandle(mapping);
        return None;
    }
    Some(View {
        mapping,
        block: view.Value as *const Block,
    })
}

fn widget_running() -> bool {
    let class = wide(crate::HOST_CLASS);
    !unsafe { FindWindowW(class.as_ptr(), null()) }.is_null()
}

/// `anemon.exe --sensors`: reads the temperature until the widget exits.
pub fn run_helper() {
    let name = wide(HELPER_MUTEX);
    let mutex = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
    if mutex.is_null()
        || unsafe { windows_sys::Win32::Foundation::GetLastError() }
            == windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS
    {
        return;
    }
    let sensor = match crate::pawnio::Sensor::open() {
        Ok(sensor) => sensor,
        Err(why) => {
            crate::debug!("sensor helper: {why}");
            return;
        }
    };
    let Some(view) = create_block(MAPPING_NAME) else {
        crate::debug!("sensor helper: cannot create the shared block");
        return;
    };
    let mut missed = 0;
    loop {
        let tenths = sensor
            .temperature()
            .map_or(NO_READING, |c| (c * 10.0).round() as i32);
        let block = view.block();
        block.tenths.store(tenths, Ordering::Relaxed);
        block
            .updated
            .store(unsafe { GetTickCount64() }, Ordering::Release);
        // Allow for the widget being rebuilt (e.g. Explorer restarting).
        missed = if widget_running() { 0 } else { missed + 1 };
        // The user turned the CPU temperature off.
        if !crate::config::load().show_cpu_temp {
            missed = 3;
        }
        if missed >= 3 {
            // Tell a reader that still has the block open that it is stale.
            block.updated.store(0, Ordering::Release);
            return;
        }
        std::thread::sleep(READ_EVERY);
    }
}

// ---------------------------------------------------------------------------
// The widget's side
// ---------------------------------------------------------------------------

/// Reads the helper's values; starts the helper when there are none.
#[derive(Default)]
pub struct Client {
    view: Option<View>,
    /// `GetTickCount64` of the last attempt to start the helper.
    started: Option<u64>,
    /// The task was not there last time; checked again after a while.
    no_task_until: Option<u64>,
    /// Whether this machine can read directly at all (supported CPU, PawnIO).
    possible: Option<bool>,
}

// Only used from the sensors thread.
unsafe impl Send for View {}

/// How long to wait for a started helper before starting it again.
const RESTART_AFTER_MS: u64 = 30_000;
/// How often to look for the task again when it is not registered.
const RECHECK_TASK_MS: u64 = 60_000;

impl Client {
    /// The latest reading, in °C, if the helper is running.
    pub fn read(&mut self) -> Option<f32> {
        let now = unsafe { GetTickCount64() };
        if self.view.is_none() {
            self.view = open_block(MAPPING_NAME);
        }
        if let Some(view) = &self.view {
            let block = view.block();
            let updated = block.updated.load(Ordering::Acquire);
            if now.saturating_sub(updated) < STALE_AFTER_MS {
                let tenths = block.tenths.load(Ordering::Relaxed);
                return (tenths != NO_READING).then_some(tenths as f32 / 10.0);
            }
            // The helper is gone.
            self.view = None;
        }
        self.start_helper(now);
        None
    }

    /// Forget that the task was missing (it was just registered).
    pub fn recheck(&mut self) {
        self.no_task_until = None;
        self.started = None;
        self.possible = None;
        self.view = None;
    }

    fn start_helper(&mut self, now: u64) {
        let possible = *self
            .possible
            .get_or_insert_with(|| crate::pawnio::supported_cpu() && crate::pawnio::installed());
        if !possible {
            return;
        }
        if self.no_task_until.is_some_and(|until| now < until) {
            return;
        }
        if self
            .started
            .is_some_and(|at| now.saturating_sub(at) < RESTART_AFTER_MS)
        {
            return;
        }
        self.started = Some(now);
        if schtasks(&["/Run", "/TN", TASK_NAME]) {
            crate::debug!("started the sensor helper task");
            self.no_task_until = None;
        } else {
            self.no_task_until = Some(now + RECHECK_TASK_MS);
        }
    }
}

fn open_block(name: &str) -> Option<View> {
    let name = wide(name);
    unsafe {
        let mapping = OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr());
        if mapping.is_null() {
            return None;
        }
        map(mapping, FILE_MAP_READ)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_escapes_and_names_the_helper() {
        let xml = task_xml(r"C:\A & B\anemon.exe", r"PC\Randy");
        assert!(xml.contains(r"<Command>C:\A &amp; B\anemon.exe</Command>"));
        assert!(xml.contains("<Arguments>--sensors</Arguments>"));
        assert!(xml.contains(r"<UserId>PC\Randy</UserId>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
    }

    #[test]
    fn shared_block_round_trip() {
        // Creating the block needs no elevation; reading it back works too.
        let name = "Local\\Anemon.Test.CpuTemperature";
        let Some(writer) = create_block(name) else {
            panic!("create the shared block");
        };
        writer.block().tenths.store(523, Ordering::Relaxed);
        writer
            .block()
            .updated
            .store(unsafe { GetTickCount64() }, Ordering::Release);
        let reader = open_block(name).expect("open the shared block");
        assert_eq!(reader.block().tenths.load(Ordering::Relaxed), 523);
    }
}
