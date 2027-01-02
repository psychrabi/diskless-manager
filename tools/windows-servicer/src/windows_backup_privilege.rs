//! Lets this process read files whose permissions shut out even SYSTEM.
//!
//! Windows creates `hiberfil.sys` with an access list that grants nobody read
//! access, so the offline hibernation check cannot open it otherwise.

use anyhow::{bail, Context, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_BACKUP_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Enable `SeBackupPrivilege` for this process until it exits.
///
/// It only takes effect on files opened with `FILE_FLAG_BACKUP_SEMANTICS`.
/// Fails if the account does not hold the privilege; SYSTEM and elevated
/// administrators do.
pub fn enable() -> Result<()> {
    let mut token = std::ptr::null_mut();
    // SAFETY: the pseudo handle is always valid and `token` outlives the call.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error()).context("cannot open the process token");
    }
    // SAFETY: the call above succeeded, so this is an open handle only we own.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut luid = LUID::default();
    // SAFETY: a null system name means this computer; the name is a constant.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_BACKUP_NAME, &mut luid) } == 0 {
        return Err(std::io::Error::last_os_error()).context("cannot look up the backup privilege");
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: the token is open and `privileges` holds the one entry it counts.
    let adjusted = unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // Success with ERROR_NOT_ALL_ASSIGNED means the account lacks the privilege.
    let result = std::io::Error::last_os_error();
    if adjusted == 0 {
        return Err(result).context("cannot enable the backup privilege");
    }
    if result.raw_os_error() != Some(ERROR_SUCCESS as i32) {
        bail!("this account does not hold the backup privilege");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::windows_volume_safety::ensure_not_hibernated;

    /// A volume whose `hiberfil.sys` has the access list Windows gives it:
    /// Everyone may delete the file, and nobody may read it.
    fn volume(header: &[u8; 4]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("hiberfil.sys");
        std::fs::write(&file, header).unwrap();
        let icacls = |arguments: &[&str]| {
            let output = std::process::Command::new("icacls.exe")
                .arg(&file)
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        icacls(&["/inheritance:r", "/grant:r", "*S-1-1-0:(DE)"]);
        // Some machines also give a new file its own entries for these accounts.
        let user = std::env::var("USERNAME").unwrap();
        icacls(&["/remove:g", "*S-1-5-18", "*S-1-5-32-544", &user]);
        // Checked before the privilege is on: it may open the file by itself.
        assert!(std::fs::read(&file).is_err(), "{}", icacls(&[]));
        root
    }

    #[test]
    fn hibernation_state_is_read_from_a_file_that_grants_no_access() {
        let shut_down = volume(&[0; 4]);
        let hibernated = volume(b"HIBR");
        super::enable().unwrap();
        ensure_not_hibernated(shut_down.path()).unwrap();
        let error = ensure_not_hibernated(hibernated.path()).unwrap_err();
        assert!(error.to_string().contains("hibernated"), "{error:#}");
    }
}
