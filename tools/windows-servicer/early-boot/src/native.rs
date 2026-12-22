//! ntdll calls behind the boot-stage program.
//!
//! SAFETY, for every call below: pointers refer to live stack or static
//! buffers whose sizes are passed alongside them, handles come from the call
//! that opened them, and the process has exactly one thread.

use crate::{ibft, plan};
use core::{ffi::c_void, mem::size_of, ptr::null_mut};

type Handle = *mut c_void;

/// `EarlyBootStatus` bits: the program ran, found a boot NIC in the firmware
/// table, applied the computer name, and pinned the address.
const STATUS_RAN: u32 = 1;
const STATUS_FIRMWARE: u32 = 2;
const STATUS_NAME: u32 = 4;
const STATUS_ADDRESS: u32 = 8;

const REG_SZ: u32 = 1;
const REG_DWORD: u32 = 4;
const REG_MULTI_SZ: u32 = 7;
const KEY_READ: u32 = 0x2_0019;
const KEY_WRITE: u32 = 0x2_0006;
const SYNCHRONIZE: u32 = 0x10_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_SHARE_READ_WRITE: u32 = 3;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const SYSTEM_FIRMWARE_TABLE_INFORMATION: u32 = 76;
const IOCTL_NDIS_QUERY_GLOBAL_STATS: u32 = 0x0017_0002;
const OID_802_3_CURRENT_ADDRESS: u32 = 0x0101_0102;

/// The boot NIC already carries the system disk, so it is normally present at
/// once; other adapters may still be starting. 20 waits of 250 ms.
const ADAPTER_ATTEMPTS: u32 = 20;
const ADAPTER_DELAY_100NS: i64 = -2_500_000;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum: u16,
    buffer: *const u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root: Handle,
    name: *const UnicodeString,
    attributes: u32,
    security: *const c_void,
    quality: *const c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status: usize,
    information: usize,
}

#[link(name = "ntdll")]
extern "system" {
    fn NtOpenKey(key: *mut Handle, access: u32, object: *const ObjectAttributes) -> i32;
    fn NtQueryValueKey(
        key: Handle,
        name: *const UnicodeString,
        class: u32,
        buffer: *mut c_void,
        length: u32,
        written: *mut u32,
    ) -> i32;
    fn NtSetValueKey(
        key: Handle,
        name: *const UnicodeString,
        title: u32,
        kind: u32,
        data: *const c_void,
        length: u32,
    ) -> i32;
    fn NtEnumerateKey(
        key: Handle,
        index: u32,
        class: u32,
        buffer: *mut c_void,
        length: u32,
        written: *mut u32,
    ) -> i32;
    fn NtOpenFile(
        file: *mut Handle,
        access: u32,
        object: *const ObjectAttributes,
        status: *mut IoStatusBlock,
        share: u32,
        options: u32,
    ) -> i32;
    fn NtDeviceIoControlFile(
        file: Handle,
        event: Handle,
        routine: *const c_void,
        context: *const c_void,
        status: *mut IoStatusBlock,
        code: u32,
        input: *const c_void,
        input_length: u32,
        output: *mut c_void,
        output_length: u32,
    ) -> i32;
    fn NtQuerySystemInformation(
        class: u32,
        buffer: *mut c_void,
        length: u32,
        written: *mut u32,
    ) -> i32;
    fn NtDelayExecution(alertable: u8, interval: *const i64) -> i32;
    fn NtClose(handle: Handle) -> i32;
    fn NtTerminateProcess(process: Handle, status: i32) -> i32;
}

/// An ASCII literal as UTF-16 code units.
macro_rules! wide {
    ($text:literal) => {{
        const UNITS: [u16; $text.len()] = {
            let bytes = $text.as_bytes();
            let mut units = [0; $text.len()];
            let mut index = 0;
            while index < bytes.len() {
                units[index] = bytes[index] as u16;
                index += 1;
            }
            units
        };
        &UNITS
    }};
}

fn unicode(units: &[u16]) -> UnicodeString {
    let length = (units.len() * 2) as u16;
    UnicodeString {
        length,
        maximum: length,
        buffer: units.as_ptr(),
    }
}

fn attributes(root: Handle, name: &UnicodeString) -> ObjectAttributes {
    ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root,
        name,
        attributes: OBJ_CASE_INSENSITIVE,
        security: null_mut(),
        quality: null_mut(),
    }
}

/// A kernel handle closed on drop.
struct Owned(Handle);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: see the module documentation.
        unsafe { NtClose(self.0) };
    }
}

impl Owned {
    fn key(root: Handle, path: &[u16], access: u32) -> Option<Self> {
        let name = unicode(path);
        let object = attributes(root, &name);
        let mut handle = null_mut();
        // SAFETY: see the module documentation.
        (unsafe { NtOpenKey(&mut handle, access, &object) } >= 0).then_some(Self(handle))
    }

    /// A value's type and its first bytes, up to eight.
    fn value(&self, name: &[u16]) -> Option<(u32, u32, [u8; 8])> {
        // KEY_VALUE_PARTIAL_INFORMATION: title, type, length, data.
        let mut buffer = [0u32; 5];
        let name = unicode(name);
        let mut written = 0;
        // SAFETY: see the module documentation. A longer value fills the
        // buffer and returns the STATUS_BUFFER_OVERFLOW warning.
        let status = unsafe {
            NtQueryValueKey(
                self.0,
                &name,
                2,
                buffer.as_mut_ptr().cast(),
                size_of::<[u32; 5]>() as u32,
                &mut written,
            )
        };
        const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;
        if status < 0 && status != STATUS_BUFFER_OVERFLOW {
            return None;
        }
        let mut data = [0; 8];
        data[..4].copy_from_slice(&buffer[3].to_le_bytes());
        data[4..].copy_from_slice(&buffer[4].to_le_bytes());
        Some((buffer[1], buffer[2], data))
    }

    fn dword(&self, name: &[u16]) -> u32 {
        match self.value(name) {
            Some((REG_DWORD, 4, data)) => u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            _ => 0,
        }
    }

    fn set(&self, name: &[u16], kind: u32, data: *const c_void, length: usize) -> bool {
        let name = unicode(name);
        // SAFETY: see the module documentation.
        unsafe { NtSetValueKey(self.0, &name, 0, kind, data, length as u32) >= 0 }
    }

    fn set_text(&self, name: &[u16], kind: u32, text: &plan::Text) -> bool {
        let units = text.units();
        self.set(name, kind, units.as_ptr().cast(), units.len() * 2)
    }

    fn set_dword(&self, name: &[u16], value: u32) -> bool {
        self.set(name, REG_DWORD, (&raw const value).cast(), 4)
    }
}

/// The firmware table, preceded by its SYSTEM_FIRMWARE_TABLE_INFORMATION
/// header. Static because a page-sized stack buffer would need a stack probe.
static mut FIRMWARE: [u32; 1024] = [0; 1024];

fn firmware_table() -> Option<&'static [u8]> {
    const HEADER: usize = 16;
    // SAFETY: this is the only reference to FIRMWARE and it is taken once per
    // call, on the only thread; callers hold at most one result at a time.
    #[allow(static_mut_refs)]
    let buffer = unsafe { &mut FIRMWARE };
    for signature in [*b"iBFT", *b"IBFT"] {
        let capacity = size_of::<[u32; 1024]>();
        buffer[0] = u32::from_be_bytes(*b"ACPI");
        buffer[1] = 1; // SystemFirmwareTable_Get
        buffer[2] = u32::from_le_bytes(signature);
        buffer[3] = (capacity - HEADER) as u32;
        let mut written = 0;
        // SAFETY: see the module documentation.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_FIRMWARE_TABLE_INFORMATION,
                buffer.as_mut_ptr().cast(),
                capacity as u32,
                &mut written,
            )
        };
        let length = buffer[3] as usize;
        if status >= 0 && length > 0 && length <= capacity - HEADER {
            // SAFETY: the kernel wrote `length` bytes after the header.
            return Some(unsafe {
                core::slice::from_raw_parts(buffer.as_ptr().cast::<u8>().add(HEADER), length)
            });
        }
    }
    None
}

/// Set the name Windows derives its active name and DNS host name from. A
/// domain member is left alone: renaming it here would break its trust.
fn apply_name(services: &Owned, hostname: &[u8]) -> bool {
    let Some(name) = plan::computer_name(hostname) else {
        return false;
    };
    let access = KEY_READ | KEY_WRITE;
    let Some(tcpip) = Owned::key(services.0, wide!("Tcpip\\Parameters"), access) else {
        return false;
    };
    let joined = tcpip
        .value(wide!("Domain"))
        .is_some_and(|(_, length, data)| length > 2 && data[..2] != [0; 2]);
    if joined {
        return false;
    }
    let Some(key) = Owned::key(
        null_mut(),
        wide!(
            "\\Registry\\Machine\\SYSTEM\\CurrentControlSet\\Control\\ComputerName\\ComputerName"
        ),
        access,
    ) else {
        return false;
    };
    key.set_text(wide!("ComputerName"), REG_SZ, &name)
        && tcpip.set_text(wide!("Hostname"), REG_SZ, &name)
        && tcpip.set_text(wide!("NV Hostname"), REG_SZ, &name)
}

/// The MAC address of the adapter whose interface GUID is `guid`.
fn adapter_mac(guid: &[u16]) -> Option<[u8; 6]> {
    const PREFIX: &[u16; 8] = wide!("\\Device\\");
    let mut path = [0u16; 64];
    let length = PREFIX.len() + guid.len();
    path.get_mut(..PREFIX.len())?.copy_from_slice(PREFIX);
    path.get_mut(PREFIX.len()..length)?.copy_from_slice(guid);
    let name = unicode(&path[..length]);
    let object = attributes(null_mut(), &name);
    let mut handle = null_mut();
    let mut io = IoStatusBlock {
        status: 0,
        information: 0,
    };
    // SAFETY: see the module documentation.
    let opened = unsafe {
        NtOpenFile(
            &mut handle,
            SYNCHRONIZE | FILE_READ_ATTRIBUTES,
            &object,
            &mut io,
            FILE_SHARE_READ_WRITE,
            FILE_SYNCHRONOUS_IO_NONALERT,
        )
    };
    if opened < 0 {
        return None;
    }
    let adapter = Owned(handle);
    let query = OID_802_3_CURRENT_ADDRESS;
    let mut mac = [0u8; 6];
    // SAFETY: see the module documentation.
    let status = unsafe {
        NtDeviceIoControlFile(
            adapter.0,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut io,
            IOCTL_NDIS_QUERY_GLOBAL_STATS,
            (&raw const query).cast(),
            4,
            mac.as_mut_ptr().cast(),
            6,
        )
    };
    (status >= 0 && io.information == 6).then_some(mac)
}

/// Open the TCP/IP settings of the adapter with this MAC address.
fn interface(services: &Owned, mac: [u8; 6]) -> Option<Owned> {
    let interfaces = Owned::key(services.0, wide!("Tcpip\\Parameters\\Interfaces"), KEY_READ)?;
    for index in 0.. {
        // KEY_BASIC_INFORMATION: write time, title, name length, name.
        let mut buffer = [0u64; 32];
        let mut written = 0;
        // SAFETY: see the module documentation.
        let status = unsafe {
            NtEnumerateKey(
                interfaces.0,
                index,
                0,
                buffer.as_mut_ptr().cast(),
                size_of::<[u64; 32]>() as u32,
                &mut written,
            )
        };
        if status < 0 {
            return None;
        }
        let length = (buffer[1] >> 32) as usize / 2;
        if length > (size_of::<[u64; 32]>() - 16) / 2 {
            continue;
        }
        // SAFETY: `length` units follow the 16-byte header inside `buffer`.
        let guid =
            unsafe { core::slice::from_raw_parts(buffer.as_ptr().cast::<u16>().add(8), length) };
        if adapter_mac(guid) == Some(mac) {
            return Owned::key(interfaces.0, guid, KEY_READ | KEY_WRITE);
        }
    }
    None
}

fn pin_address(services: &Owned, nic: &ibft::BootNic<'_>, gateway: Option<[u8; 4]>) -> bool {
    let Some(address) = plan::static_address(nic, gateway) else {
        return false;
    };
    for attempt in 0..ADAPTER_ATTEMPTS {
        if attempt > 0 {
            // SAFETY: see the module documentation.
            unsafe { NtDelayExecution(0, &ADAPTER_DELAY_100NS) };
        }
        let Some(key) = interface(services, nic.mac) else {
            continue;
        };
        // DHCP is switched off last, so a partial write leaves DHCP in charge.
        return key.set_text(wide!("IPAddress"), REG_MULTI_SZ, &address.address)
            && key.set_text(wide!("SubnetMask"), REG_MULTI_SZ, &address.mask)
            && key.set_text(wide!("DefaultGateway"), REG_MULTI_SZ, &address.gateway)
            && key.set_text(wide!("NameServer"), REG_SZ, &address.dns)
            && key.set_dword(wide!("EnableDHCP"), 0);
    }
    false
}

fn run() {
    let Some(policy) = Owned::key(
        null_mut(),
        wide!("\\Registry\\Machine\\SYSTEM\\CurrentControlSet\\Control\\Diskless Manager"),
        KEY_READ | KEY_WRITE,
    ) else {
        return;
    };
    let mut status = STATUS_RAN;
    let nic = firmware_table().and_then(|table| ibft::boot_nic(table).ok().flatten());
    let services = Owned::key(
        null_mut(),
        wide!("\\Registry\\Machine\\SYSTEM\\CurrentControlSet\\Services"),
        KEY_READ,
    );
    if let (Some(nic), Some(services)) = (nic, services) {
        status |= STATUS_FIRMWARE;
        if policy.dword(wide!("SetComputerName")) == 1 && apply_name(&services, nic.hostname) {
            status |= STATUS_NAME;
        }
        if policy.dword(wide!("PinStaticAddress")) == 1 {
            let gateway = Some(policy.dword(wide!("Gateway")).to_be_bytes())
                .filter(|gateway| *gateway != [0; 4]);
            if pin_address(&services, &nic, gateway) {
                status |= STATUS_ADDRESS;
            }
        }
    }
    policy.set_dword(wide!("EarlyBootStatus"), status);
}

/// The compiler emits calls to these. The usual provider, msvcrt.dll, needs
/// Win32 and cannot load at this stage, so the image carries its own.
///
/// # Safety
/// The C contracts of `memcpy` and `memset` apply.
#[no_mangle]
unsafe extern "C" fn memcpy(to: *mut c_void, from: *const c_void, count: usize) -> *mut c_void {
    // SAFETY: the caller guarantees both ranges; the direction flag is clear.
    unsafe {
        core::arch::asm!(
            "rep movsb",
            inout("rcx") count => _, inout("rdi") to => _, inout("rsi") from => _,
            options(nostack, preserves_flags)
        );
    }
    to
}

/// # Safety
/// See [`memcpy`].
#[no_mangle]
unsafe extern "C" fn memset(to: *mut c_void, value: i32, count: usize) -> *mut c_void {
    // SAFETY: the caller guarantees the range; the direction flag is clear.
    unsafe {
        core::arch::asm!(
            "rep stosb",
            inout("rcx") count => _, inout("rdi") to => _, in("al") value as u8,
            options(nostack, preserves_flags)
        );
    }
    to
}

/// Entry point the Session Manager calls. A native image must end its own
/// process; returning would leave the boot waiting.
#[no_mangle]
extern "system" fn NtProcessStartup(_peb: *mut c_void) -> ! {
    run();
    terminate(0)
}

fn terminate(status: i32) -> ! {
    loop {
        // SAFETY: -1 is the current-process pseudo handle.
        unsafe { NtTerminateProcess(-1isize as Handle, status) };
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    terminate(1)
}
