use std::{
    ffi::OsString,
    io,
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::PathBuf,
    process::Command,
};

use windows_sys::Win32::{
    Foundation::HWND,
    System::{SystemInformation::GetSystemDirectoryW, Threading::CREATE_NEW_CONSOLE},
    UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR},
};

pub(crate) fn open(owner: HWND) {
    if let Err(error) = spawn() {
        let message = format!("Could not open Command Prompt. {error}");
        let message: Vec<_> = message.encode_utf16().chain([0]).collect();
        // The message is null-terminated and remains live for the modal call.
        unsafe {
            MessageBoxW(
                owner,
                message.as_ptr(),
                windows_sys::core::w!("Open Command Prompt"),
                MB_ICONERROR,
            )
        };
    }
}

fn spawn() -> io::Result<()> {
    let mut directory = [0u16; 260];
    // The buffer is writable for the supplied number of UTF-16 code units.
    let length = unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize >= directory.len() {
        return Err(io::Error::other(
            "Windows system directory exceeds MAX_PATH",
        ));
    }
    let executable =
        PathBuf::from(OsString::from_wide(&directory[..length as usize])).join("cmd.exe");
    Command::new(executable)
        .arg("/D")
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()?;
    Ok(())
}
