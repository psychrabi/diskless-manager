//! Application event-log entries for the Windows helper services.
//!
//! `install-client.ps1` registers the event sources so events render their
//! message text; without registration the event still appears with the raw
//! text in the event detail view.

use windows_sys::Win32::System::EventLog::{
    DeregisterEventSource, RegisterEventSourceW, ReportEventW, REPORT_EVENT_TYPE,
};

/// Best-effort event-log entry under `source`. A failure is discarded because
/// diagnostics must never block a report or a service state change.
pub fn write_event(source: &str, event_type: REPORT_EVENT_TYPE, message: &str) {
    let name = wide(source);
    let text = wide(message);
    let strings = [text.as_ptr()];
    // SAFETY: the name and one-element string array remain alive for each call.
    unsafe {
        let handle = RegisterEventSourceW(std::ptr::null(), name.as_ptr());
        if !handle.is_null() {
            ReportEventW(
                handle,
                event_type,
                0,
                1,
                std::ptr::null_mut(),
                1,
                0,
                strings.as_ptr(),
                std::ptr::null(),
            );
            DeregisterEventSource(handle);
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
