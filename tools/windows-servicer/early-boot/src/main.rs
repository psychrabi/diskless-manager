//! Boot-stage program for diskless Windows clients.
//!
//! The Session Manager runs this image from `BootExecute`, the phase that also
//! runs `autochk`: before Win32, services and the logon screen, and before
//! Windows derives its active computer name. It reads the iSCSI Boot Firmware
//! Table and, when the image opted in, applies the client's computer name and
//! pins the address firmware booted with. Nothing is written without a table,
//! so the same image booted from a local disk is left alone.
//!
//! Policy lives in `HKLM\SYSTEM\CurrentControlSet\Control\Diskless Manager`:
//! `SetComputerName` and `PinStaticAddress` (DWORD switches) and `Gateway`
//! (DWORD, first octet most significant). `EarlyBootStatus` reports what the
//! last boot did; see the `STATUS_*` constants in `native`.
//!
//! The program can never stop a boot: every failure skips its step and exits.

#![cfg_attr(all(windows, not(test)), no_std, no_main)]
#![cfg_attr(not(windows), allow(dead_code))]

// The shared table reader names `std`; only `core` exists at this stage.
#[cfg(all(windows, not(test)))]
extern crate core as std;

#[path = "../../../../src-tauri/src/infrastructure/pxe/ibft.rs"]
mod ibft;
#[cfg(all(windows, not(test)))]
mod native;
mod plan;

#[cfg(not(all(windows, not(test))))]
fn main() {
    eprintln!("diskless-early-boot runs only from the Windows Session Manager");
}
