//! The `DisklessClientScreen` service.
//!
//! Services cannot see the desktop. This one starts `screen` as a process in
//! the session on the monitor and starts it again when that session changes,
//! as it does when a user signs out. The password stays the same throughout, so
//! a viewer only has to connect again.

use crate::windows_client_report::{ClientLog, ReporterConfig};
use crate::windows_remote_console::{self as console, Registered, SERVICE_NAME};
use anyhow::{anyhow, Context, Result};
use std::ffi::c_void;
use std::io::{BufRead, BufReader, PipeReader, PipeWriter, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{
    GetLastError, SetHandleInformation, ERROR_SERVICE_SPECIFIC_ERROR, HANDLE, HANDLE_FLAG_INHERIT,
    NO_ERROR, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
    TOKEN_ALL_ACCESS, TOKEN_DUPLICATE,
};
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, SetEvent,
    TerminateProcess, WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
};

/// How often to look whether another session is on the monitor.
const SESSION_CHECK_MS: u32 = 1000;
const RESTART_MS: u32 = 2000;
const REGISTER_RETRY_MS: [u32; 4] = [2000, 5000, 15_000, 60_000];
const NO_SESSION: u32 = u32::MAX;

struct Settings {
    config: PathBuf,
    target_iqn: String,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();
/// A manual-reset event, so a stop request is never missed.
static STOP: AtomicUsize = AtomicUsize::new(0);

pub fn run(config: PathBuf, target_iqn: String) -> Result<()> {
    SETTINGS
        .set(Settings { config, target_iqn })
        .map_err(|_| anyhow!("the screen service was already started"))?;
    // SAFETY: the event stays open until the process ends.
    let stop = unsafe { CreateEventW(null(), 1, 0, null()) };
    if stop.is_null() {
        return Err(windows_error("could not create the stop event"));
    }
    STOP.store(stop as usize, SeqCst);
    let name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_ptr().cast_mut(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the name and table live through this blocking call.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(windows_error("only Windows can start this service"));
    }
    Ok(())
}

unsafe extern "system" fn service_main(_count: u32, _arguments: *mut windows_sys::core::PWSTR) {
    let name = wide(SERVICE_NAME);
    // SAFETY: the name is null-terminated and the handler has the right type.
    let handle = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control), null()) };
    if handle.is_null() {
        return;
    }
    let mut status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_RUNNING,
        dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        ..Default::default()
    };
    // SAFETY: Windows returned this handle; it needs no closing.
    unsafe { SetServiceStatus(handle, &status) };
    let result = SETTINGS
        .get()
        .context("the service has no settings")
        .and_then(share_screen);
    status.dwCurrentState = SERVICE_STOPPED;
    status.dwControlsAccepted = 0;
    if let Err(error) = result {
        if let Some(settings) = SETTINGS.get() {
            ClientLog::for_config(&settings.config)
                .write(&format!("the screen service stopped: {error:#}"));
        }
        status.dwWin32ExitCode = ERROR_SERVICE_SPECIFIC_ERROR;
        status.dwServiceSpecificExitCode = 1;
    }
    // SAFETY: as above.
    unsafe { SetServiceStatus(handle, &status) };
}

unsafe extern "system" fn control(
    control: u32,
    _event: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    if matches!(control, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        // SAFETY: created before the service started and never closed.
        unsafe { SetEvent(STOP.load(SeqCst) as HANDLE) };
    }
    NO_ERROR
}

/// `true` when Windows asked the service to stop.
fn stopping_within(milliseconds: u32) -> bool {
    // SAFETY: created before the service started and never closed.
    unsafe { WaitForSingleObject(STOP.load(SeqCst) as HANDLE, milliseconds) != WAIT_TIMEOUT }
}

fn share_screen(settings: &Settings) -> Result<()> {
    let log = ClientLog::for_config(&settings.config);
    let config = ReporterConfig::load(&settings.config)?;
    let password = console::generate_password()?;
    let mut attempt = 0;
    let registered = loop {
        let result = console::register(
            &config.server_url,
            config.client_id.as_deref(),
            &settings.target_iqn,
            &password,
        );
        match result {
            Ok(registered) => break registered,
            Err(error) => {
                if attempt == 0 {
                    log.write(&format!("the screen is not shared yet: {error:#}"));
                }
                let delay = REGISTER_RETRY_MS[attempt.min(REGISTER_RETRY_MS.len() - 1)];
                attempt += 1;
                if stopping_within(delay) {
                    return Ok(());
                }
            }
        }
    };
    let executable = std::env::current_exe()?;
    console::configure_firewall(&executable, &registered)?;
    log.write(&format!(
        "the screen is shared with {} only",
        registered.allowed_host
    ));
    loop {
        // SAFETY: plain query.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == NO_SESSION {
            if stopping_within(SESSION_CHECK_MS) {
                return Ok(());
            }
            continue;
        }
        match Helper::start(session, &registered, &password, &settings.config) {
            Ok(helper) => {
                if helper.watch()? {
                    return Ok(());
                }
            }
            Err(error) => {
                log.write(&format!("could not share session {session}: {error:#}"));
                if stopping_within(RESTART_MS) {
                    return Ok(());
                }
            }
        }
    }
}

/// The process that reads the screen of one session. It ends when dropped,
/// and by itself if this service dies, because its input then closes.
struct Helper {
    session: u32,
    process: OwnedHandle,
    _input: PipeWriter,
}

impl Helper {
    fn start(
        session: u32,
        registered: &Registered,
        password: &str,
        config: &std::path::Path,
    ) -> Result<Self> {
        let token = system_token_in(session)?;
        let (child_input, mut input) = std::io::pipe()?;
        let (output, child_output) = std::io::pipe()?;
        for handle in [child_input.as_raw_handle(), child_output.as_raw_handle()] {
            // SAFETY: both pipe ends are open.
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }
                == 0
            {
                return Err(windows_error("could not pass on a pipe"));
            }
        }
        let executable = wide(&std::env::current_exe()?.display().to_string());
        let mut command = wide(&format!(
            "diskless-client screen {} {}",
            registered.allowed_host, registered.port
        ));
        let mut desktop = wide(r"winsta0\default");
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: desktop.as_mut_ptr(),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: child_input.as_raw_handle(),
            hStdOutput: child_output.as_raw_handle(),
            hStdError: child_output.as_raw_handle(),
            ..Default::default()
        };
        let mut created = PROCESS_INFORMATION::default();
        // SAFETY: every string is null-terminated and outlives the call, and
        // the handles passed on are open.
        let started = unsafe {
            CreateProcessAsUserW(
                token.as_raw_handle(),
                executable.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW,
                null(),
                null(),
                &startup,
                &mut created,
            )
        };
        if started == 0 {
            return Err(windows_error("could not start the screen process"));
        }
        // SAFETY: CreateProcessAsUserW returned two handles that are now ours.
        let process = unsafe {
            drop(OwnedHandle::from_raw_handle(created.hThread));
            OwnedHandle::from_raw_handle(created.hProcess)
        };
        // Close our copies, so that the output ends together with the process.
        drop((child_input, child_output));
        let helper = Self {
            session,
            process,
            _input: {
                writeln!(input, "{password}").context("the screen process ended at once")?;
                input
            },
        };
        log_output(output, ClientLog::for_config(config));
        Ok(helper)
    }

    /// Wait until this helper is no longer wanted: `true` to stop the service,
    /// `false` to start another helper.
    fn watch(&self) -> Result<bool> {
        let handles = [
            STOP.load(SeqCst) as HANDLE,
            self.process.as_raw_handle() as HANDLE,
        ];
        loop {
            // SAFETY: both handles stay open during the wait.
            let ended = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, SESSION_CHECK_MS) };
            match ended {
                WAIT_OBJECT_0 => return Ok(true),
                WAIT_TIMEOUT => {
                    // SAFETY: plain query.
                    if unsafe { WTSGetActiveConsoleSessionId() } != self.session {
                        return Ok(false);
                    }
                }
                // The process ended, by itself or with its session.
                ended if ended == WAIT_OBJECT_0 + 1 => return Ok(stopping_within(RESTART_MS)),
                _ => return Err(windows_error("could not wait for the screen process")),
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // SAFETY: the handle is open. Waiting frees the port for the next one.
        unsafe {
            TerminateProcess(self.process.as_raw_handle(), 0);
            WaitForSingleObject(self.process.as_raw_handle(), 5000);
        }
    }
}

/// This service's own token, moved to `session`. Only SYSTEM may read the
/// sign-in screen and permission prompts.
fn system_token_in(session: u32) -> Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: each handle is owned as soon as it is returned.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut token) == 0 {
            return Err(windows_error("could not open the service's token"));
        }
        let own = OwnedHandle::from_raw_handle(token);
        let mut copy = null_mut();
        if DuplicateTokenEx(
            own.as_raw_handle(),
            TOKEN_ALL_ACCESS,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut copy,
        ) == 0
        {
            return Err(windows_error("could not copy the service's token"));
        }
        let copy = OwnedHandle::from_raw_handle(copy);
        if SetTokenInformation(
            copy.as_raw_handle(),
            TokenSessionId,
            (&raw const session).cast(),
            size_of::<u32>() as u32,
        ) == 0
        {
            return Err(windows_error("could not enter the session"));
        }
        Ok(copy)
    }
}

/// Copy what the helper prints to the log until it ends.
fn log_output(output: PipeReader, log: ClientLog) {
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if line != "ready" {
                log.write(&format!("screen: {line}"));
            }
        }
    });
}

fn windows_error(what: &str) -> anyhow::Error {
    // SAFETY: plain query, made before anything else can change the value.
    anyhow!("{what} (Windows error {})", unsafe { GetLastError() })
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
