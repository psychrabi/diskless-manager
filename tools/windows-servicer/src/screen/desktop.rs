//! Windows shows the sign-in screen, the lock screen and permission prompts on
//! a desktop of their own. Reading the screen and typing work only on the
//! desktop a thread is attached to, so each thread follows the visible one.

use anyhow::{bail, Result};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{GetLastError, GENERIC_ALL};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, OpenInputDesktop, SetThreadDesktop, HDESK,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

/// Attaches the thread that uses it, and must stay on that thread.
pub struct VisibleDesktop {
    original: HDESK,
    attached: HDESK,
}

impl VisibleDesktop {
    pub fn new() -> Self {
        Self {
            // SAFETY: plain query; this handle does not need closing.
            original: unsafe { GetThreadDesktop(GetCurrentThreadId()) },
            attached: null_mut(),
        }
    }

    /// Attach this thread to the desktop that is visible now.
    pub fn follow(&mut self) -> Result<()> {
        // SAFETY: the handle is closed here on failure, or once it is replaced.
        unsafe {
            let visible = OpenInputDesktop(0, 0, GENERIC_ALL);
            if visible.is_null() {
                bail!(
                    "Windows does not allow access to the visible desktop (error {})",
                    GetLastError()
                );
            }
            if SetThreadDesktop(visible) == 0 {
                let error = GetLastError();
                CloseDesktop(visible);
                bail!("could not switch to the visible desktop (error {error})");
            }
            self.close();
            self.attached = visible;
        }
        Ok(())
    }

    fn close(&mut self) {
        if !self.attached.is_null() {
            // SAFETY: opened by `follow`, and the thread has left it.
            unsafe { CloseDesktop(self.attached) };
            self.attached = null_mut();
        }
    }
}

impl Drop for VisibleDesktop {
    fn drop(&mut self) {
        // A desktop cannot be closed while the thread is still attached.
        // SAFETY: the original handle belongs to the process.
        unsafe { SetThreadDesktop(self.original) };
        self.close();
    }
}
