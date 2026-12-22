//! Operator dialog for the WinPE build, using standard controls from user32.

use std::{
    cell::RefCell,
    io::{self, BufRead, BufReader},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::null_mut,
    sync::mpsc::{self, Receiver, Sender},
    thread,
};

use anyhow::{Context, Result};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::CREATE_NO_WINDOW},
    UI::{
        Input::KeyboardAndMouse::{EnableWindow, SetFocus},
        WindowsAndMessaging::{
            DialogBoxIndirectParamW, EndDialog, GetDlgItem, GetDlgItemTextW, GetWindowLongPtrW,
            GetWindowTextLengthW, KillTimer, MessageBoxW, SetDlgItemTextW, SetTimer,
            SetWindowLongPtrW, DS_CENTER, DS_SETFONT, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE,
            ES_READONLY, GWLP_USERDATA, IDCANCEL, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_YESNO,
            WM_CLOSE, WM_COMMAND, WM_INITDIALOG, WM_TIMER, WS_BORDER, WS_CAPTION, WS_CHILD,
            WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
        },
    },
};

use crate::winpe_inventory::{network_diagnostics, read_server, report_inventory};

const SERVER: u16 = 100;
const INVENTORY: u16 = 101;
const DIAGNOSTICS: u16 = 102;
const QUEUED: u16 = 103;
const OUTPUT: u16 = 104;
const SERVICE_IMAGE: u16 = 105;
const COMMAND_PROMPT: u16 = 106;
const CLOSE: u16 = IDCANCEL as u16;
const WORK_TIMER: usize = 1;
const SERVER_LIMIT: usize = 259;

struct Dialog {
    configured_server: String,
    run_id: Option<String>,
    servicing_script: Option<PathBuf>,
    work: RefCell<Option<Operation>>,
}

struct Operation {
    command: u16,
    worker: thread::JoinHandle<Result<String>>,
    progress: Receiver<String>,
}

/// Open the WinPE dialog. The configured enrollment address and optional
/// injected diagnostics run ID are read from files next to the executable.
pub fn run() -> Result<()> {
    let exe = std::env::current_exe()?;
    let directory = exe
        .parent()
        .context("cannot find the WinPE helper directory")?;
    let dialog = Dialog {
        configured_server: read_server(&directory.join("diskless-server.txt")).unwrap_or_default(),
        run_id: std::fs::read_to_string(directory.join("network-diagnostics-id.txt")).ok(),
        servicing_script: {
            let path = directory.join("service-image.ps1");
            path.is_file().then_some(path)
        },
        work: RefCell::new(None),
    };
    let template = template(dialog.servicing_script.is_some());
    // The synchronous modal loop borrows the aligned template and this dialog state.
    let status = unsafe {
        DialogBoxIndirectParamW(
            GetModuleHandleW(std::ptr::null()),
            template.as_ptr().cast(),
            null_mut(),
            Some(dialog_proc),
            &dialog as *const Dialog as LPARAM,
        )
    };
    anyhow::ensure!(
        status > 0,
        "open WinPE dialog: {}",
        io::Error::last_os_error()
    );
    Ok(())
}

unsafe extern "system" fn dialog_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    if message == WM_INITDIALOG {
        // DialogBox passes our live state here. No pointer outlives the modal loop.
        let dialog = unsafe { &*(lparam as *const Dialog) };
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, lparam) };
        set_text(window, SERVER, &dialog.configured_server);
        set_busy(window, dialog, false);
        return 1;
    }
    let command = wparam as u16;
    match message {
        WM_CLOSE | WM_TIMER => {}
        WM_COMMAND
            if wparam >> 16 == 0
                && matches!(
                    command,
                    CLOSE | INVENTORY | DIAGNOSTICS | QUEUED | SERVICE_IMAGE | COMMAND_PROMPT
                ) => {}
        _ => return 0,
    }
    // The pointer is installed once during initialization and points to state on this thread.
    let Some(dialog) =
        (unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Dialog).as_ref() })
    else {
        return 0;
    };
    match message {
        WM_CLOSE | WM_COMMAND if message == WM_CLOSE || command == CLOSE => {
            if dialog.work.borrow().is_none() {
                unsafe { EndDialog(window, 1) };
            }
        }
        WM_COMMAND if command == COMMAND_PROMPT => crate::command_prompt::open(window),
        WM_COMMAND => start(window, dialog, command),
        WM_TIMER if wparam == WORK_TIMER => {
            let progress = dialog
                .work
                .borrow()
                .as_ref()
                .and_then(|work| work.progress.try_iter().last());
            if let Some(progress) = progress {
                set_text(window, OUTPUT, &progress);
            }
            if dialog
                .work
                .borrow()
                .as_ref()
                .is_some_and(|work| work.worker.is_finished())
            {
                let completed = dialog.work.borrow_mut().take();
                if let Some(Operation {
                    command, worker, ..
                }) = completed
                {
                    let message = match worker.join() {
                        Ok(Ok(message)) => message,
                        Ok(Err(error)) => format!("Operation failed: {error:#}"),
                        Err(_) => "The diagnostics worker stopped unexpectedly.".into(),
                    };
                    unsafe { KillTimer(window, WORK_TIMER) };
                    set_busy(window, dialog, false);
                    set_text(window, OUTPUT, &message);
                    // Disabling the active button displaced focus during the operation.
                    unsafe { SetFocus(GetDlgItem(window, i32::from(command))) };
                }
            }
        }
        _ => return 0,
    }
    1
}

fn start(window: HWND, dialog: &Dialog, command: u16) {
    if dialog.work.borrow().is_some() {
        return;
    }
    let servicing_script = if command == SERVICE_IMAGE {
        let Some(script) = &dialog.servicing_script else {
            return;
        };
        // The action changes the private draft and restarts WinPE for verification.
        let confirmed = unsafe {
            MessageBoxW(
                window,
                windows_sys::core::w!(
                    "Service this session's private Windows image and reboot for verification?"
                ),
                windows_sys::core::w!("Service Windows image"),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            )
        };
        if confirmed != IDYES {
            return;
        }
        Some(script.clone())
    } else {
        None
    };
    let server = if servicing_script.is_some() {
        String::new()
    } else {
        match server_address(window) {
            Ok(server) => server,
            Err(error) => {
                set_text(window, OUTPUT, &error.to_string());
                return;
            }
        }
    };
    let run_id = if command == QUEUED {
        match &dialog.run_id {
            Some(id) if server == dialog.configured_server => Some(id.clone()),
            _ => {
                set_text(
                    window,
                    OUTPUT,
                    "Use the configured server address to submit the queued run.",
                );
                return;
            }
        }
    } else {
        None
    };
    // The dialog uses its timer to collect the result without blocking the UI thread.
    if unsafe { SetTimer(window, WORK_TIMER, 150, None) } == 0 {
        set_text(window, OUTPUT, "Unable to start the operation timer.");
        return;
    }
    let (sender, progress) = mpsc::channel();
    let work = thread::Builder::new().spawn(move || {
        if let Some(script) = servicing_script {
            service_image(&script, &sender)
        } else if command == INVENTORY {
            report_inventory(&server)
        } else {
            network_diagnostics(&server, run_id.as_deref())
        }
    });
    match work {
        Ok(work) => {
            *dialog.work.borrow_mut() = Some(Operation {
                command,
                worker: work,
                progress,
            });
            set_busy(window, dialog, true);
            set_text(window, OUTPUT, "Running…");
        }
        Err(error) => {
            unsafe { KillTimer(window, WORK_TIMER) };
            set_text(
                window,
                OUTPUT,
                &format!("Unable to start operation: {error}"),
            );
        }
    }
}

fn service_image(script: &Path, progress: &Sender<String>) -> Result<String> {
    let mut worker = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(script)
        .arg("-OperatorGui")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start the WinPE adaptation worker")?;
    let mut last = None;
    if let Some(stdout) = worker.stdout.take() {
        for line in BufReader::new(stdout)
            .split(b'\n')
            .map_while(|line| line.ok())
        {
            // Only display the worker's explicit status lines, never process output that may contain credentials.
            let line = String::from_utf8_lossy(&line);
            if let Some(message) = line.strip_prefix("DISKLESS_GUI_STATUS ") {
                let message = message.trim().to_owned();
                let _ = progress.send(message.clone());
                last = Some(message);
            }
        }
    }
    let status = worker
        .wait()
        .context("wait for the WinPE adaptation worker")?;
    anyhow::ensure!(
        status.success(),
        "{}",
        last.unwrap_or_else(|| format!(
            "Windows image servicing exited with {status}. Check the server's installation events."
        ))
    );
    Ok("Image servicing finished. Restarting for server boot verification.".into())
}

fn server_address(window: HWND) -> Result<String> {
    let mut text = [0u16; SERVER_LIMIT + 1];
    // The edit control and our buffer live on the dialog thread.
    let len = unsafe {
        let edit = GetDlgItem(window, i32::from(SERVER));
        anyhow::ensure!(
            GetWindowTextLengthW(edit) as usize <= SERVER_LIMIT,
            "The server address is too long."
        );
        GetDlgItemTextW(
            window,
            i32::from(SERVER),
            text.as_mut_ptr(),
            text.len() as i32,
        )
    };
    let server = String::from_utf16(&text[..len as usize])?;
    let server = server.trim();
    anyhow::ensure!(
        !server.is_empty(),
        "Enter the enrollment server as host:port."
    );
    Ok(server.to_owned())
}

fn set_busy(window: HWND, dialog: &Dialog, busy: bool) {
    // Use native enabled states so the controls reflect the available actions.
    for id in [SERVER, INVENTORY, DIAGNOSTICS, QUEUED, SERVICE_IMAGE, CLOSE] {
        let enabled = !busy && (id != QUEUED || dialog.run_id.is_some());
        unsafe { EnableWindow(GetDlgItem(window, i32::from(id)), i32::from(enabled)) };
    }
}

fn set_text(window: HWND, id: u16, message: &str) {
    let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
    // SetDlgItemText copies the terminated string into the target control.
    unsafe { SetDlgItemTextW(window, i32::from(id), text.as_ptr()) };
}

fn template(servicing: bool) -> Vec<u32> {
    const BUTTON: u16 = 0x0080;
    const EDIT: u16 = 0x0081;
    const STATIC: u16 = 0x0082;
    let row = if servicing { 24 } else { 0 };
    let mut items = vec![
        (STATIC, 10, 12, 76, 10, u16::MAX, 0, "Enrollment server"),
        (
            EDIT,
            85,
            10,
            255,
            14,
            SERVER,
            WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
            "",
        ),
        (
            BUTTON,
            10,
            32,
            105,
            17,
            INVENTORY,
            WS_TABSTOP,
            "Report &NIC inventory",
        ),
        (
            BUTTON,
            120,
            32,
            105,
            17,
            DIAGNOSTICS,
            WS_TABSTOP,
            "Run &diagnostics",
        ),
        (
            BUTTON,
            230,
            32,
            110,
            17,
            QUEUED,
            WS_TABSTOP,
            "&Submit queued diagnostics",
        ),
        (STATIC, 10, 60 + row, 330, 10, u16::MAX, 0, "Results"),
        (
            EDIT,
            10,
            72 + row,
            330,
            105,
            OUTPUT,
            WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | (ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL) as u32,
            "Run a test or report this machine's boot NIC to the server.",
        ),
        (
            BUTTON,
            10,
            185 + row,
            105,
            16,
            COMMAND_PROMPT,
            WS_TABSTOP,
            "Open Command &Prompt",
        ),
        (BUTTON, 275, 185 + row, 65, 16, CLOSE, WS_TABSTOP, "&Close"),
    ];
    if servicing {
        items.insert(
            5,
            (
                BUTTON,
                10,
                56,
                195,
                17,
                SERVICE_IMAGE,
                WS_TABSTOP,
                "Connect and ser&vice Windows image",
            ),
        );
    }
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | (DS_SETFONT | DS_CENTER) as u32;
    let mut words = vec![
        style as u16,
        (style >> 16) as u16,
        0,
        0,
        items.len() as u16,
        0,
        0,
        350,
        210 + row,
        0,
        0,
    ];
    words.extend("Diskless Manager - WinPE".encode_utf16().chain([0, 9]));
    words.extend("Segoe UI".encode_utf16().chain([0]));
    for (class, x, y, width, height, id, style, caption) in items {
        // DLGTEMPLATE uses UTF-16 words, with each DLGITEMTEMPLATE aligned to a DWORD.
        if words.len() % 2 != 0 {
            words.push(0);
        }
        let style = style | WS_CHILD | WS_VISIBLE;
        words.extend([
            style as u16,
            (style >> 16) as u16,
            0,
            0,
            x,
            y,
            width,
            height,
            id,
            0xffff,
            class,
        ]);
        words.extend(caption.encode_utf16().chain([0, 0]));
    }
    words
        .chunks(2)
        .map(|pair| u32::from(pair[0]) | (u32::from(*pair.get(1).unwrap_or(&0)) << 16))
        .collect()
}
