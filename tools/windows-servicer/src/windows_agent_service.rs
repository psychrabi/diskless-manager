//! Persistent `DisklessManagerAgent` Windows service.
//!
//! `service install` registers this executable as a delayed automatic
//! LocalSystem service that uploads one client report at service start and
//! then on the configured interval. It complements, and never replaces, the
//! one-shot `DisklessManagerReporter` service that prepared images register.
//!
//! The service control manager calls the control handler on its own thread;
//! the report loop runs on the dispatcher thread and observes a manual-reset
//! stop event, so a stop request is never lost while a report retries.

use std::path::Path;

use anyhow::Result;

use crate::service_config::AgentServiceStatus;

#[cfg(all(windows, feature = "service"))]
mod supported {
    use super::*;
    use anyhow::{anyhow, bail, Context};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use windows_sys::Win32::Foundation::{GetLastError, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR};
    use windows_sys::Win32::System::EventLog::{EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE};
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
        CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx,
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        StartServiceW, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SC_STATUS_PROCESS_INFO,
        SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
        SERVICE_CONFIG_DELAYED_AUTO_START_INFO, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_STOP,
        SERVICE_DELAYED_AUTO_START_INFO, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL,
        SERVICE_NO_CHANGE, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
        SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_PROCESS, SERVICE_STOP,
        SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

    use crate::service_config::{self, ServiceConfig, ServiceStatusRecord};
    use crate::windows_client_report::{
        format_utc, ClientLog, ReporterConfig, REPORT_ATTEMPTS, REPORT_RETRY_DELAY,
    };
    use crate::windows_event_log::write_event;

    pub const SERVICE_NAME: &str = "DisklessManagerAgent";
    const DISPLAY_NAME: &str = "Diskless Manager Windows Agent";
    const DESCRIPTION: &str = "Uploads this client's boot-NIC driver report to Diskless Manager.";
    /// `WaitForSingleObject` sentinels, named here so this module does not
    /// depend on where the SDK surface re-exports them.
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    /// `StartServiceW` reports this when another start already won the race.
    const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
    /// `OpenServiceW` reports this when the service is not installed.
    const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
    /// `StartServiceCtrlDispatcherW` reports this when the process was not
    /// started by the service control manager.
    const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: u32 = 1063;
    /// `SERVICE_DELETE`, which this windows-sys version does not export.
    const SERVICE_DELETE_ACCESS: u32 = 0x0001_0000;

    type ScHandle = *mut c_void;

    static CONFIG_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
    static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
    static STOP_EVENT: AtomicUsize = AtomicUsize::new(0);

    pub fn install(config_path: &Path) -> Result<()> {
        let executable = std::env::current_exe()
            .context("failed to locate the Diskless Manager Windows agent executable")?;
        let image_path = format!(
            "\"{}\" service run \"{}\"",
            executable.display(),
            config_path.display()
        );
        let name = wide(SERVICE_NAME);
        let display = wide(DISPLAY_NAME);
        let image = wide(&image_path);

        let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
        let existing = unsafe { OpenServiceW(scm.0, name.as_ptr(), SERVICE_ALL_ACCESS) };
        let service = if existing.is_null() {
            let created = unsafe {
                CreateServiceW(
                    scm.0,
                    name.as_ptr(),
                    display.as_ptr(),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    image.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if created.is_null() {
                bail!(
                    "failed to create the {SERVICE_NAME} service (Windows error {})",
                    last_error()
                );
            }
            ServiceHandle(created)
        } else {
            let service = ServiceHandle(existing);
            let changed = unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_NO_CHANGE,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    image.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    display.as_ptr(),
                )
            };
            if changed == 0 {
                bail!(
                    "failed to update the {SERVICE_NAME} service (Windows error {})",
                    last_error()
                );
            }
            service
        };

        // Delayed start keeps boot-time reporting behind the network stack and
        // the iSCSI session the report validates.
        let delayed = SERVICE_DELAYED_AUTO_START_INFO {
            fDelayedAutostart: 1,
        };
        let configured = unsafe {
            ChangeServiceConfig2W(
                service.0,
                SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                (&delayed as *const SERVICE_DELAYED_AUTO_START_INFO).cast(),
            )
        };
        if configured == 0 {
            bail!(
                "failed to enable delayed automatic start for {SERVICE_NAME} (Windows error {})",
                last_error()
            );
        }

        let description = wide(DESCRIPTION);
        let description_info = SERVICE_DESCRIPTIONW {
            lpDescription: description.as_ptr().cast_mut(),
        };
        let described = unsafe {
            ChangeServiceConfig2W(
                service.0,
                SERVICE_CONFIG_DESCRIPTION,
                (&description_info as *const SERVICE_DESCRIPTIONW).cast(),
            )
        };
        if described == 0 {
            bail!(
                "failed to set the {SERVICE_NAME} description (Windows error {})",
                last_error()
            );
        }
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        let scm = open_scm(SC_MANAGER_CONNECT)?;
        let service = open_service(
            scm.0,
            SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_DELETE_ACCESS,
        )?;
        stop_service(service.0)?;
        if unsafe { DeleteService(service.0) } == 0 {
            bail!(
                "failed to delete the {SERVICE_NAME} service (Windows error {})",
                last_error()
            );
        }
        Ok(())
    }

    pub fn start() -> Result<()> {
        let scm = open_scm(SC_MANAGER_CONNECT)?;
        let service = open_service(scm.0, SERVICE_START | SERVICE_QUERY_STATUS)?;
        start_service(service.0)
    }

    pub fn stop() -> Result<()> {
        let scm = open_scm(SC_MANAGER_CONNECT)?;
        let service = open_service(scm.0, SERVICE_STOP | SERVICE_QUERY_STATUS)?;
        stop_service(service.0)
    }

    pub fn restart() -> Result<()> {
        let scm = open_scm(SC_MANAGER_CONNECT)?;
        let service = open_service(scm.0, SERVICE_START | SERVICE_STOP | SERVICE_QUERY_STATUS)?;
        stop_service(service.0)?;
        start_service(service.0)
    }

    pub fn status(config_path: &Path) -> Result<AgentServiceStatus> {
        let record = service_config::read_status_record(config_path);
        let scm = open_scm(SC_MANAGER_CONNECT)?;
        let name = wide(SERVICE_NAME);
        let handle = unsafe { OpenServiceW(scm.0, name.as_ptr(), SERVICE_QUERY_STATUS) };
        if handle.is_null() {
            let error = last_error();
            if error == ERROR_SERVICE_DOES_NOT_EXIST {
                return Ok(AgentServiceStatus::from_record(
                    false,
                    "not-installed",
                    0,
                    record,
                ));
            }
            bail!("failed to open the {SERVICE_NAME} service (Windows error {error})");
        }
        let service = ServiceHandle(handle);
        let status = query_status(service.0)?;
        Ok(AgentServiceStatus::from_record(
            true,
            state_name(status.dwCurrentState),
            status.dwProcessId,
            record,
        ))
    }

    pub fn run(config_path: &Path) -> Result<()> {
        CONFIG_PATH
            .set(config_path.to_path_buf())
            .map_err(|_| anyhow!("the {SERVICE_NAME} service was already initialized"))?;
        let name = wide(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name.as_ptr().cast_mut(),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW::default(),
        ];
        // The Windows service dispatcher invokes service_main on this process
        // thread. SAFETY: the null-terminated name and table live through this
        // blocking call.
        let started = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if started == 0 {
            let error = last_error();
            if error == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
                bail!("`service run` must be started by the Windows service control manager; use `service start`");
            }
            bail!("service dispatcher failed with Windows error {error}");
        }
        Ok(())
    }

    struct ServiceHandle(ScHandle);

    impl Drop for ServiceHandle {
        fn drop(&mut self) {
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }

    fn open_scm(access: u32) -> Result<ServiceHandle> {
        let handle = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
        if handle.is_null() {
            bail!(
                "failed to open the service control manager (Windows error {})",
                last_error()
            );
        }
        Ok(ServiceHandle(handle))
    }

    fn open_service(scm: ScHandle, access: u32) -> Result<ServiceHandle> {
        let name = wide(SERVICE_NAME);
        let handle = unsafe { OpenServiceW(scm, name.as_ptr(), access) };
        if handle.is_null() {
            let error = last_error();
            if error == ERROR_SERVICE_DOES_NOT_EXIST {
                bail!("the {SERVICE_NAME} service is not installed; run `service install` first");
            }
            bail!("failed to open the {SERVICE_NAME} service (Windows error {error})");
        }
        Ok(ServiceHandle(handle))
    }

    fn query_status(service: ScHandle) -> Result<SERVICE_STATUS_PROCESS> {
        let mut buffer = [0u8; std::mem::size_of::<SERVICE_STATUS_PROCESS>()];
        let mut needed = 0u32;
        let queried = unsafe {
            QueryServiceStatusEx(
                service,
                SC_STATUS_PROCESS_INFO,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut needed,
            )
        };
        if queried == 0 {
            bail!(
                "failed to query the {SERVICE_NAME} service (Windows error {})",
                last_error()
            );
        }
        // SAFETY: QueryServiceStatusEx initialized a SERVICE_STATUS_PROCESS in
        // the buffer it was given.
        Ok(unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<SERVICE_STATUS_PROCESS>()) })
    }

    fn start_service(service: ScHandle) -> Result<()> {
        if query_status(service)?.dwCurrentState == SERVICE_RUNNING {
            return Ok(());
        }
        if unsafe { StartServiceW(service, 0, std::ptr::null()) } == 0 {
            let error = last_error();
            if error != ERROR_SERVICE_ALREADY_RUNNING {
                bail!("failed to start the {SERVICE_NAME} service (Windows error {error})");
            }
        }
        wait_for_running(service)
    }

    fn wait_for_running(service: ScHandle) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match query_status(service)?.dwCurrentState {
                SERVICE_RUNNING => return Ok(()),
                SERVICE_STOPPED => bail!(
                    "the {SERVICE_NAME} service stopped during startup; see the Application event log"
                ),
                _ => {}
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for the {SERVICE_NAME} service to start");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn stop_service(service: ScHandle) -> Result<()> {
        match query_status(service)?.dwCurrentState {
            SERVICE_STOPPED => return Ok(()),
            SERVICE_STOP_PENDING => {}
            _ => {
                let mut status = SERVICE_STATUS::default();
                let controlled =
                    unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) };
                if controlled == 0 {
                    let error = last_error();
                    // 1061: the service cannot accept control messages right
                    // now; a stop may already be in progress.
                    if error != 1061 {
                        bail!("failed to stop the {SERVICE_NAME} service (Windows error {error})");
                    }
                }
            }
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if query_status(service)?.dwCurrentState == SERVICE_STOPPED {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for the {SERVICE_NAME} service to stop");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
        let name = wide(SERVICE_NAME);
        // SAFETY: the service name is null-terminated and the handler has the
        // SCM ABI.
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(service_control), std::ptr::null())
        };
        if handle.is_null() {
            return;
        }
        STATUS_HANDLE.store(handle as usize, Ordering::SeqCst);
        set_status(handle, SERVICE_START_PENDING, NO_ERROR, 0, 30_000);

        // Manual-reset: a stop request stays signaled while the current report
        // finishes, so the loop cannot miss it. The handle intentionally lives
        // until process exit so a late control cannot race a close.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            set_status(handle, SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR, 3, 0);
            return;
        }
        STOP_EVENT.store(event as usize, Ordering::SeqCst);

        let result = match CONFIG_PATH.get() {
            Some(config_path) => run_service(config_path, handle),
            None => Err(anyhow!("service configuration path was not initialized")),
        };
        match result {
            Ok(()) => set_status(handle, SERVICE_STOPPED, NO_ERROR, 0, 0),
            Err(error) => {
                write_event(
                    SERVICE_NAME,
                    EVENTLOG_ERROR_TYPE,
                    &format!("The {SERVICE_NAME} service stopped: {error:#}"),
                );
                set_status(handle, SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR, 1, 0);
            }
        }
    }

    unsafe extern "system" fn service_control(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        if control == SERVICE_CONTROL_STOP {
            let handle = STATUS_HANDLE.load(Ordering::SeqCst) as ScHandle;
            if !handle.is_null() {
                let status = SERVICE_STATUS {
                    dwServiceType: SERVICE_WIN32_OWN_PROCESS,
                    dwCurrentState: SERVICE_STOP_PENDING,
                    dwControlsAccepted: 0,
                    dwWin32ExitCode: NO_ERROR,
                    dwServiceSpecificExitCode: 0,
                    dwCheckPoint: 1,
                    dwWaitHint: 30_000,
                };
                let _ = unsafe { SetServiceStatus(handle, &status) };
            }
            let event = STOP_EVENT.load(Ordering::SeqCst);
            if event != 0 {
                // SAFETY: the event handle was created by service_main and is
                // never closed before process exit.
                let _ = unsafe { SetEvent(event as ScHandle) };
            }
        }
        NO_ERROR
    }

    fn run_service(config_path: &Path, status_handle: ScHandle) -> Result<()> {
        let config = ServiceConfig::load(config_path)?;
        let reporter = ReporterConfig::load(&config.report_config)?;
        service_config::validate_reporting_contract(&reporter)?;
        let log = ClientLog::for_config(config_path);

        set_status(status_handle, SERVICE_RUNNING, NO_ERROR, 0, 0);
        write_event(
            SERVICE_NAME,
            EVENTLOG_INFORMATION_TYPE,
            "The DisklessManagerAgent service started",
        );
        log.write(&format!(
            "agent service started with configuration {}",
            config_path.display()
        ));

        let mut record = ServiceStatusRecord {
            state: "running".to_string(),
            pid: std::process::id(),
            ..ServiceStatusRecord::default()
        };
        persist_status(config_path, &record, &log);

        let mut first_cycle = true;
        loop {
            if config.report_on_start || !first_cycle {
                record.next_report_utc = None;
                // Retry manually so a stop request can interrupt the delay
                // between attempts instead of waiting for the full retry budget.
                let mut result = Err(anyhow::anyhow!("no report attempt was made"));
                for attempt in 0..REPORT_ATTEMPTS {
                    result = crate::windows_client_report::run_report_client(&config.report_config);
                    if result.is_ok() {
                        break;
                    }
                    if attempt + 1 < REPORT_ATTEMPTS
                        && wait_for_stop(
                            u32::try_from(REPORT_RETRY_DELAY.as_millis()).unwrap_or(u32::MAX),
                        )
                    {
                        break;
                    }
                }
                let timestamp = format_utc(unix_seconds_now());
                record.last_report_utc = Some(timestamp.clone());
                record.last_report_ok = Some(result.is_ok());
                record.last_error = result.as_ref().err().map(|error| format!("{error:#}"));
                match &result {
                    Ok(()) => {
                        let message = format!("Client report uploaded at {timestamp}");
                        write_event(SERVICE_NAME, EVENTLOG_INFORMATION_TYPE, &message);
                        log.write(&message);
                    }
                    Err(error) => {
                        let message = format!("Client report failed at {timestamp}: {error:#}");
                        write_event(SERVICE_NAME, EVENTLOG_ERROR_TYPE, &message);
                        log.write(&message);
                    }
                }
                persist_status(config_path, &record, &log);
            }
            first_cycle = false;

            if config.report_interval_minutes == 0 {
                if wait_for_stop(u32::MAX) {
                    break;
                }
            } else {
                let wait_ms = u32::try_from(config.report_interval_minutes.saturating_mul(60_000))
                    .unwrap_or(u32::MAX);
                record.next_report_utc = Some(format_utc(
                    unix_seconds_now() + config.report_interval_minutes * 60,
                ));
                persist_status(config_path, &record, &log);
                if wait_for_stop(wait_ms) {
                    break;
                }
            }
        }

        record.state = "stopped".to_string();
        record.next_report_utc = None;
        persist_status(config_path, &record, &log);
        log.write("agent service stopped");
        write_event(
            SERVICE_NAME,
            EVENTLOG_INFORMATION_TYPE,
            "The DisklessManagerAgent service stopped",
        );
        Ok(())
    }

    /// Wait for a stop request. `true` means the service should exit; a
    /// timeout (`false`) means the caller should continue its loop.
    fn wait_for_stop(timeout_ms: u32) -> bool {
        let event = STOP_EVENT.load(Ordering::SeqCst);
        if event == 0 {
            return true;
        }
        // SAFETY: the event handle was created by service_main and is never
        // closed before process exit.
        match unsafe { WaitForSingleObject(event as ScHandle, timeout_ms) } {
            WAIT_OBJECT_0 => true,
            WAIT_TIMEOUT => false,
            // A failed wait must not keep an unattended service running.
            _ => true,
        }
    }

    fn persist_status(config_path: &Path, record: &ServiceStatusRecord, log: &ClientLog) {
        if let Err(error) = service_config::write_status_record(config_path, record) {
            log.write(&format!(
                "failed to write the service status file: {error:#}"
            ));
        }
    }

    fn set_status(
        handle: ScHandle,
        state: u32,
        win32_exit_code: u32,
        service_exit_code: u32,
        wait_hint: u32,
    ) {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP
            } else {
                0
            },
            dwWin32ExitCode: win32_exit_code,
            dwServiceSpecificExitCode: service_exit_code,
            dwCheckPoint: if state == SERVICE_START_PENDING { 1 } else { 0 },
            dwWaitHint: wait_hint,
        };
        let _ = unsafe { SetServiceStatus(handle, &status) };
    }

    fn state_name(state: u32) -> &'static str {
        match state {
            SERVICE_STOPPED => "stopped",
            SERVICE_START_PENDING => "start-pending",
            SERVICE_STOP_PENDING => "stop-pending",
            SERVICE_RUNNING => "running",
            _ => "unknown",
        }
    }

    fn unix_seconds_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    fn last_error() -> u32 {
        unsafe { GetLastError() }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
}

#[cfg(all(windows, feature = "service"))]
pub use supported::{install, restart, run, start, status, stop, uninstall};

#[cfg(not(all(windows, feature = "service")))]
mod unsupported {
    use super::*;

    fn unavailable() -> anyhow::Error {
        anyhow::anyhow!(
            "the DisklessManagerAgent service is not available in this build; build for Windows with the service feature"
        )
    }

    pub fn install(_config_path: &Path) -> Result<()> {
        Err(unavailable())
    }

    pub fn uninstall() -> Result<()> {
        Err(unavailable())
    }

    pub fn start() -> Result<()> {
        Err(unavailable())
    }

    pub fn stop() -> Result<()> {
        Err(unavailable())
    }

    pub fn restart() -> Result<()> {
        Err(unavailable())
    }

    pub fn status(_config_path: &Path) -> Result<AgentServiceStatus> {
        Err(unavailable())
    }

    pub fn run(_config_path: &Path) -> Result<()> {
        Err(unavailable())
    }
}

#[cfg(not(all(windows, feature = "service")))]
pub use unsupported::{install, restart, run, start, status, stop, uninstall};
