//! Elevated background CPU telemetry daemon (`smooth --telemetry`) and Scheduled Task installer.
//! Uses PawnIO directly in pure Rust and publishes readings to lock-free Shared Memory (`Global\SmoothTelemetryV1`).
use smooth_platform::{pawnio, telemetry, util};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use windows::core::{w, Error, Result};
use windows::Win32::Foundation::{CloseHandle, GetLastError, E_FAIL, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, SetPriorityClass, SetProcessWorkingSetSize, ABOVE_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
};

const TASK_NAME: &str = "SmoothTelemetry";

/// Run the ultra-lightweight CPU telemetry collector loop (`smooth --telemetry`).
pub fn run() {
    unsafe {
        // Single instance guard.
        let mutex = CreateMutexW(None, false, w!("Global\\SmoothTelemetryDaemon"))
            .or_else(|_| CreateMutexW(None, false, w!("Local\\SmoothTelemetryDaemon")));
        let Ok(m) = mutex else { return };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(m);
            return;
        }
        // Stay responsive even when all CPU cores are pinned at 100% load.
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }

    let Ok(writer) = telemetry::Writer::create() else { return };
    let mut reader: Option<pawnio::CpuReader> = None;

    loop {
        if reader.is_none() {
            reader = pawnio::CpuReader::open();
            if reader.is_none() {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            // Prime the RAPL energy counter so the very next tick produces valid Watts.
            if let Some(r) = &mut reader {
                let first = r.sample();
                if first.temp.is_some() || first.power.is_some() {
                    writer.publish(first);
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }

        if let Some(r) = &mut reader {
            let sample = r.sample();
            if sample.temp.is_some() || sample.power.is_some() {
                writer.publish(sample);
            }
        }
        std::thread::sleep(Duration::from_millis(900));
    }
}

/// Register the `SmoothTelemetry` Scheduled Task (runs silently on logon with highest privileges,
/// works on battery, no time limit) and start it immediately.
pub fn install_task() -> Result<()> {
    let exe = std::env::current_exe().map_err(|e| Error::new(E_FAIL, e.to_string()))?;
    let exe_str = exe.to_string_lossy();
    let esc = exe_str.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Smooth pure-Rust CPU telemetry collector (PawnIO to Shared Memory)</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>6</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{esc}</Command>
      <Arguments>--telemetry</Arguments>
    </Exec>
  </Actions>
</Task>"#
    );

    let mut utf16 = Vec::with_capacity(xml.len() * 2 + 2);
    utf16.extend_from_slice(&[0xFF, 0xFE]); // UTF-16LE BOM for schtasks /XML
    for u in xml.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    let tmp = std::env::temp_dir().join(format!("smooth-telemetry-{}.xml", std::process::id()));
    std::fs::write(&tmp, &utf16).map_err(|e| Error::new(E_FAIL, e.to_string()))?;

    let _ = schtasks(&["/End", "/TN", TASK_NAME]);
    let created = schtasks(&["/Create", "/F", "/TN", TASK_NAME, "/XML", &tmp.to_string_lossy()]);
    let _ = std::fs::remove_file(&tmp);
    created?;
    schtasks(&["/Run", "/TN", TASK_NAME])
}

/// Stop and remove the `SmoothTelemetry` Scheduled Task.
pub fn uninstall_task() -> Result<()> {
    let _ = schtasks(&["/End", "/TN", TASK_NAME]);
    let _ = schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]);
    Ok(())
}

/// Prompt UAC once to register & start the background telemetry task from the non-admin Smooth UI.
pub fn launch_install() {
    if let Ok(exe) = std::env::current_exe() {
        util::run(&exe.to_string_lossy(), "--install-telemetry", true);
    }
}

fn schtasks(args: &[&str]) -> Result<()> {
    let out = Command::new("schtasks.exe")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .map_err(|e| Error::new(E_FAIL, e.to_string()))?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(Error::new(E_FAIL, if msg.is_empty() { format!("schtasks exited with {}", out.status) } else { msg }))
    }
}
