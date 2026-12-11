fn subsystem_ids(ids: &[String]) -> (String, String) {
    for id in ids {
        let upper = id.to_ascii_uppercase();
        if let Some((_, suffix)) = upper.split_once("SUBSYS_") {
            let raw = suffix.split('&').next().unwrap_or_default();
            if raw.len() == 8 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return (raw[4..].to_owned(), raw[..4].to_owned());
            }
        }
    }
    (String::new(), String::new())
}

fn upload_with_retry<T: Eq>(
    expected_adapter: &T,
    mut read_adapter: impl FnMut() -> anyhow::Result<T>,
    mut upload: impl FnMut() -> anyhow::Result<()>,
    mut wait: impl FnMut(),
) -> anyhow::Result<()> {
    let mut attempt = || {
        let current = match read_adapter() {
            Ok(current) => current,
            Err(error) => return Ok(Err(error)),
        };
        anyhow::ensure!(
            &current == expected_adapter,
            "enrollment route changed during inventory"
        );
        Ok(upload())
    };
    for _ in 0..2 {
        if attempt()?.is_ok() {
            return Ok(());
        }
        wait();
    }
    attempt()?
}

fn diagnostics_report_path(id: &str) -> anyhow::Result<String> {
    let id = id.trim();
    anyhow::ensure!(
        id.len() == 36
            && id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            }),
        "invalid network diagnostics run ID"
    );
    Ok(format!("/boot/network-diagnostics/{id}/report"))
}

#[cfg(all(windows, feature = "winpe", not(feature = "gui")))]
pub(crate) use windows::{network_diagnostics, read_server, report_inventory};
#[cfg(windows)]
pub use windows::{run, run_network_diagnostics};

#[cfg(windows)]
mod windows {
    use super::{diagnostics_report_path, subsystem_ids, upload_with_retry};
    use crate::network_diagnostics::{
        NetworkLink, NetworkProbe, NetworkReport, ECHO_COUNT, ECHO_TIMEOUT_MS,
    };
    use anyhow::{ensure, Context, Result};
    use serde::Serialize;
    use std::{
        ffi::c_void,
        io,
        mem::{size_of, size_of_val},
        net::{SocketAddr, SocketAddrV4, ToSocketAddrs},
        path::Path,
        ptr::{null, null_mut},
        thread::sleep,
        time::Duration,
    };
    use windows_sys::Win32::{
        Devices::DeviceAndDriverInstallation::{
            CM_Get_DevNode_Status, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
            SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW,
            SetupDiOpenDevRegKey, CR_SUCCESS, DICS_FLAG_GLOBAL, DIGCF_PRESENT, DIREG_DRV,
            GUID_DEVCLASS_NET, HDEVINFO, SPDRP_COMPATIBLEIDS, SPDRP_HARDWAREID, SP_DEVINFO_DATA,
        },
        Foundation::{
            ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
            HANDLE, INVALID_HANDLE_VALUE,
        },
        NetworkManagement::{
            IpHelper::{
                GetBestInterface, GetIfEntry2, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
                ICMP_ECHO_REPLY, MIB_IF_ROW2,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinHttp::{
            WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
            WinHttpQueryHeaders, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
            WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_DISABLE_REDIRECTS,
            WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
        },
        System::{
            Registry::{RegCloseKey, RegGetValueW, KEY_QUERY_VALUE, REG_MULTI_SZ, RRF_RT_REG_SZ},
            SystemInformation::{FirmwareTypeBios, FirmwareTypeUefi, GetFirmwareType},
        },
    };

    #[derive(Serialize)]
    struct Inventory {
        boot_nic_instance_id: String,
        boot_nic_ids: Vec<String>,
        secondary_ids: Vec<String>,
        architecture: String,
        firmware: &'static str,
        subvendor_id: String,
        subdevice_id: String,
    }

    pub fn run() -> Result<()> {
        let args: Vec<_> = std::env::args_os().skip(2).collect();
        let [config] = args.as_slice() else {
            anyhow::bail!("winpe-inventory requires the path to diskless-server.txt");
        };
        println!("{}", report_inventory(&read_server(Path::new(config))?)?);
        Ok(())
    }

    pub fn read_server(config: &Path) -> Result<String> {
        let config = std::fs::read_to_string(config).context("read enrollment listener address")?;
        Ok(config.trim_start_matches('\u{feff}').trim().to_owned())
    }

    pub fn report_inventory(server: &str) -> Result<String> {
        let (destination, adapter) = wait_for_route(server)?;
        let (mac, inventory) = inventory(&adapter)?;
        let body = serde_json::to_vec(&inventory)?;
        let path = format!("/inventory/{mac}");
        post_routed(destination, &adapter, &path, &body)?;
        Ok(format!(
            "Inventory accepted for {mac}\r\nBoot NIC: {}\r\n{}",
            inventory.boot_nic_instance_id,
            inventory.boot_nic_ids.join("\r\n")
        ))
    }

    fn wait_for_route(server: &str) -> Result<(SocketAddrV4, MIB_IF_ROW2)> {
        let mut last_error = None;
        // Link and DHCP may still be settling after wpeinit returns.
        let mut ready = None;
        for attempt in 0..30 {
            match discover_route(server) {
                Ok(route) => {
                    ready = Some(route);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
            if attempt < 29 {
                sleep(Duration::from_secs(2));
            }
        }
        ready.ok_or_else(|| last_error.unwrap_or_else(|| anyhow::anyhow!("no enrollment route")))
    }

    fn post_routed(
        destination: SocketAddrV4,
        adapter: &MIB_IF_ROW2,
        path: &str,
        body: &[u8],
    ) -> Result<()> {
        upload_with_retry(
            &(interface_guid(adapter), adapter.PhysicalAddress),
            || {
                let current = routed_adapter(destination)?;
                Ok((interface_guid(&current), current.PhysicalAddress))
            },
            || post(destination, path, body),
            || sleep(Duration::from_secs(5)),
        )
    }

    pub fn run_network_diagnostics() -> Result<()> {
        let args: Vec<_> = std::env::args_os().skip(2).collect();
        let [config, id_file] = args.as_slice() else {
            anyhow::bail!("WinPE network diagnostics requires the server address and run ID files");
        };
        let id = std::fs::read_to_string(id_file).context("read network diagnostics run ID")?;
        println!(
            "{}",
            network_diagnostics(&read_server(Path::new(config))?, Some(&id))?
        );
        Ok(())
    }

    pub fn network_diagnostics(server: &str, run_id: Option<&str>) -> Result<String> {
        let path = run_id.map(diagnostics_report_path).transpose()?;
        let (destination, adapter) = wait_for_route(server)?;
        let speed = |bps| if bps == u64::MAX { 0 } else { bps };
        let description = decode_string(&adapter.Description);
        let link = NetworkLink {
            adapter: if description.is_empty() {
                decode_string(&adapter.Alias)
            } else {
                description
            },
            receive_bps: speed(adapter.ReceiveLinkSpeed),
            transmit_bps: speed(adapter.TransmitLinkSpeed),
        };
        let link_summary = format!(
            "{}\r\nLink: {} Mbps receive / {} Mbps transmit",
            link.adapter,
            link.receive_bps / 1_000_000,
            link.transmit_bps / 1_000_000
        );
        if let Some(path) = &path {
            post_routed(
                destination,
                &adapter,
                path,
                &serde_json::to_vec(&NetworkReport::Link { link })?,
            )?;
        }
        let (replies, average_ms) = echo_server(*destination.ip())?;
        let after = routed_adapter(destination).ok().filter(|current| {
            interface_guid(current) == interface_guid(&adapter)
                && current.PhysicalAddress == adapter.PhysicalAddress
        });
        let probe = NetworkProbe {
            replies,
            average_ms,
            receive_errors: after
                .as_ref()
                .and_then(|row| row.InErrors.checked_sub(adapter.InErrors)),
            transmit_errors: after
                .as_ref()
                .and_then(|row| row.OutErrors.checked_sub(adapter.OutErrors)),
        };
        let display = |value: Option<u64>| {
            value.map_or_else(|| "Unavailable".into(), |value| value.to_string())
        };
        let summary = format!(
            "{link_summary}\r\nEcho replies: {replies}/{ECHO_COUNT}\r\nAverage round trip (ms): {}\r\nNIC errors: {} receive / {} transmit",
            display(average_ms.map(u64::from)),
            display(probe.receive_errors),
            display(probe.transmit_errors),
        );
        if let Some(path) = &path {
            post_routed(
                destination,
                &adapter,
                path,
                &serde_json::to_vec(&NetworkReport::Probe { probe })?,
            )?;
            Ok(format!(
                "Network diagnostics accepted by the server.\r\n{summary}"
            ))
        } else {
            Ok(summary)
        }
    }

    struct IcmpHandle(HANDLE);

    impl Drop for IcmpHandle {
        fn drop(&mut self) {
            // The handle was opened by IcmpCreateFile and belongs to this guard.
            unsafe { IcmpCloseHandle(self.0) };
        }
    }

    fn echo_server(ip: std::net::Ipv4Addr) -> Result<(u32, Option<u32>)> {
        // The Windows API returns INVALID_HANDLE_VALUE on failure.
        let handle = unsafe { IcmpCreateFile() };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error()).context("open IPv4 echo handle");
        }
        let handle = IcmpHandle(handle);
        let address = u32::from_ne_bytes(ip.octets());
        let payload = [0u8; 16];
        let mut replies = 0;
        let mut total_ms = 0u64;
        for _ in 0..ECHO_COUNT {
            // Aligned storage for ICMP_ECHO_REPLY, the payload, and ICMP error data.
            let mut buffer = [0u64; 32];
            let count = unsafe {
                IcmpSendEcho(
                    handle.0,
                    address,
                    payload.as_ptr().cast(),
                    payload.len() as u16,
                    null(),
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer) as u32,
                    ECHO_TIMEOUT_MS,
                )
            };
            if count > 0 {
                // A nonzero count means the synchronous call wrote at least one reply.
                let reply = unsafe { &*buffer.as_ptr().cast::<ICMP_ECHO_REPLY>() };
                if reply.Status == 0 && reply.Address == address {
                    replies += 1;
                    total_ms += u64::from(reply.RoundTripTime);
                }
            }
            sleep(Duration::from_millis(100));
        }
        let average = total_ms.checked_div(u64::from(replies)).map(|ms| ms as u32);
        Ok((replies, average))
    }

    fn discover_route(server: &str) -> Result<(SocketAddrV4, MIB_IF_ROW2)> {
        let destination = server
            .to_socket_addrs()
            .context("resolve enrollment listener host:port")?
            .find_map(|address| match address {
                SocketAddr::V4(ip) if ip.port() != 0 => Some(ip),
                _ => None,
            })
            .context("enrollment listener has no IPv4 address")?;
        let adapter = routed_adapter(destination)?;
        Ok((destination, adapter))
    }

    fn routed_adapter(destination: SocketAddrV4) -> Result<MIB_IF_ROW2> {
        let mut adapter = MIB_IF_ROW2::default();
        // Both calls fill stack outputs. GetBestInterface accepts IPv4 in network byte order.
        unsafe {
            check_status(GetBestInterface(
                u32::from_ne_bytes(destination.ip().octets()),
                &mut adapter.InterfaceIndex,
            ))?;
            check_status(GetIfEntry2(&mut adapter))?;
        }
        // HardwareInterface is bit 0 in MIB_IF_ROW2.InterfaceAndOperStatusFlags.
        ensure!(
            adapter.InterfaceAndOperStatusFlags._bitfield & 1 != 0
                && adapter.OperStatus == IfOperStatusUp
                && adapter.PhysicalAddressLength == 6
                && adapter.PhysicalAddress[..6] != [0; 6],
            "enrollment route does not use an active physical adapter with a MAC"
        );
        Ok(adapter)
    }

    fn interface_guid(adapter: &MIB_IF_ROW2) -> String {
        let g = adapter.InterfaceGuid;
        format!(
            "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
            g.data1,
            g.data2,
            g.data3,
            g.data4[0],
            g.data4[1],
            g.data4[2],
            g.data4[3],
            g.data4[4],
            g.data4[5],
            g.data4[6],
            g.data4[7],
        )
    }

    struct DeviceSet(HDEVINFO);

    impl Drop for DeviceSet {
        fn drop(&mut self) {
            // The handle comes from SetupDiGetClassDevsW and is owned by this guard.
            unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }

    fn inventory(adapter: &MIB_IF_ROW2) -> Result<(String, Inventory)> {
        let guid = interface_guid(adapter);
        let mac = adapter.PhysicalAddress[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        // SetupAPI reads a static class GUID and returns an owned set of present devices.
        let handle =
            unsafe { SetupDiGetClassDevsW(&GUID_DEVCLASS_NET, null(), null_mut(), DIGCF_PRESENT) };
        if handle == INVALID_HANDLE_VALUE as isize {
            return Err(io::Error::last_os_error()).context("enumerate present network devices");
        }
        let devices = DeviceSet(handle);
        let mut boot = None;
        let mut secondary_ids = Vec::new();
        for index in 0.. {
            let mut device = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            // The set stays open and device has the required size for this architecture.
            if unsafe { SetupDiEnumDeviceInfo(devices.0, index, &mut device) } == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NO_MORE_ITEMS as i32) {
                    break;
                }
                return Err(error).context("read network device");
            }
            let (mut status, mut problem) = (0, 0);
            // Configuration Manager writes only to these two status outputs.
            if unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, device.DevInst, 0) }
                != CR_SUCCESS
                || problem != 0
            {
                continue;
            }
            let routed = matches_interface(&devices, &device, &guid);
            let ids = device_ids(&devices, &device);
            if routed {
                ensure!(boot.is_none(), "multiple devices match the routed adapter");
                boot = Some((instance_id(&devices, &device)?, ids?));
            } else if let Ok(ids) = ids {
                for id in ids {
                    push_unique(&mut secondary_ids, id);
                }
            }
        }
        let (boot_nic_instance_id, boot_nic_ids) =
            boot.context("routed adapter did not match a present PnP network device")?;
        ensure!(
            !boot_nic_ids.is_empty(),
            "routed adapter has no hardware or compatible IDs"
        );
        let (subvendor_id, subdevice_id) = subsystem_ids(&boot_nic_ids);
        let mut firmware = 0;
        // GetFirmwareType writes a single FIRMWARE_TYPE value.
        unsafe { GetFirmwareType(&mut firmware) };
        Ok((
            mac,
            Inventory {
                boot_nic_instance_id,
                boot_nic_ids,
                secondary_ids,
                architecture: std::env::var("PROCESSOR_ARCHITECTURE")
                    .unwrap_or_else(|_| "AMD64".into()),
                firmware: if firmware == FirmwareTypeUefi {
                    "uefi"
                } else if firmware == FirmwareTypeBios {
                    "bios"
                } else {
                    "unknown"
                },
                subvendor_id,
                subdevice_id,
            },
        ))
    }

    fn matches_interface(devices: &DeviceSet, device: &SP_DEVINFO_DATA, guid: &str) -> bool {
        // NetCfgInstanceId links the PnP device's software key to the IP interface GUID.
        unsafe {
            let key = SetupDiOpenDevRegKey(
                devices.0,
                device,
                DICS_FLAG_GLOBAL,
                0,
                DIREG_DRV,
                KEY_QUERY_VALUE,
            );
            if key == INVALID_HANDLE_VALUE {
                return false;
            }
            let mut value = [0u16; 39];
            let result = RegGetValueW(
                key,
                null(),
                wide("NetCfgInstanceId").as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                value.as_mut_ptr().cast(),
                &mut (size_of_val(&value) as u32),
            );
            RegCloseKey(key);
            result == ERROR_SUCCESS && decode_string(&value).eq_ignore_ascii_case(guid)
        }
    }

    fn instance_id(devices: &DeviceSet, device: &SP_DEVINFO_DATA) -> Result<String> {
        let mut value = [0u16; 200]; // MAX_DEVICE_ID_LEN includes the trailing NUL.
                                     // SetupAPI receives the capacity in UTF-16 code units.
        if unsafe {
            SetupDiGetDeviceInstanceIdW(
                devices.0,
                device,
                value.as_mut_ptr(),
                value.len() as u32,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("read NIC instance ID");
        }
        Ok(decode_string(&value))
    }

    fn device_ids(devices: &DeviceSet, device: &SP_DEVINFO_DATA) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for property in [SPDRP_HARDWAREID, SPDRP_COMPATIBLEIDS] {
            let (mut bytes, mut kind) = (0, 0);
            // First query the byte count, then read into an aligned UTF-16 buffer.
            unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    devices.0,
                    device,
                    property,
                    null_mut(),
                    null_mut(),
                    0,
                    &mut bytes,
                );
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_INVALID_DATA as i32) {
                    continue;
                }
                if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                    return Err(error).context("size NIC hardware or compatible IDs");
                }
                let mut value = vec![0u16; (bytes as usize).div_ceil(2)];
                if SetupDiGetDeviceRegistryPropertyW(
                    devices.0,
                    device,
                    property,
                    &mut kind,
                    value.as_mut_ptr().cast(),
                    bytes,
                    null_mut(),
                ) == 0
                {
                    return Err(io::Error::last_os_error())
                        .context("read NIC hardware or compatible IDs");
                }
                ensure!(
                    kind == REG_MULTI_SZ,
                    "unexpected registry format for NIC IDs"
                );
                for id in value
                    .split(|unit| *unit == 0)
                    .take_while(|id| !id.is_empty())
                {
                    push_unique(&mut ids, String::from_utf16(id)?);
                }
            }
        }
        Ok(ids)
    }

    fn push_unique(ids: &mut Vec<String>, id: String) {
        if !id.trim().is_empty() && !ids.iter().any(|known| known.eq_ignore_ascii_case(&id)) {
            ids.push(id);
        }
    }

    fn decode_string(value: &[u16]) -> String {
        String::from_utf16_lossy(value.split(|unit| *unit == 0).next().unwrap_or_default())
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    fn check_status(status: u32) -> Result<()> {
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32).into());
        }
        Ok(())
    }

    struct HttpHandle(*mut c_void);

    impl HttpHandle {
        fn new(handle: *mut c_void) -> io::Result<Self> {
            if handle.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(handle))
            }
        }
    }

    impl Drop for HttpHandle {
        fn drop(&mut self) {
            // The handle is owned by this guard and closed before its parent.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }

    fn post(destination: SocketAddrV4, path: &str, body: &[u8]) -> Result<()> {
        // All strings and body buffers live through these synchronous WinHTTP calls.
        unsafe {
            let session = HttpHandle::new(WinHttpOpen(
                wide("Diskless Manager WinPE Inventory").as_ptr(),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                null(),
                null(),
                0,
            ))?;
            let connection = HttpHandle::new(WinHttpConnect(
                session.0,
                wide(&destination.ip().to_string()).as_ptr(),
                destination.port(),
                0,
            ))?;
            let request = HttpHandle::new(WinHttpOpenRequest(
                connection.0,
                wide("POST").as_ptr(),
                wide(path).as_ptr(),
                null(),
                null(),
                null(),
                0,
            ))?;
            let redirects = WINHTTP_DISABLE_REDIRECTS;
            let length = u32::try_from(body.len())?;
            let mut status = 0u32;
            if WinHttpSetTimeouts(request.0, 60_000, 60_000, 60_000, 60_000) == 0
                || WinHttpSetOption(
                    request.0,
                    WINHTTP_OPTION_DISABLE_FEATURE,
                    (&redirects as *const u32).cast(),
                    size_of_val(&redirects) as u32,
                ) == 0
                || WinHttpSendRequest(
                    request.0,
                    wide("Content-Type: application/json").as_ptr(),
                    u32::MAX,
                    body.as_ptr().cast(),
                    length,
                    length,
                    0,
                ) == 0
                || WinHttpReceiveResponse(request.0, null_mut()) == 0
                || WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                    null(),
                    (&mut status as *mut u32).cast(),
                    &mut (size_of::<u32>() as u32),
                    null_mut(),
                ) == 0
            {
                return Err(io::Error::last_os_error()).context("POST enrollment inventory");
            }
            ensure!(
                (200..300).contains(&status),
                "inventory rejected with HTTP {status}"
            );
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::{diagnostics_report_path, subsystem_ids, upload_with_retry};

    #[test]
    fn diagnostics_report_requires_a_run_id_without_url_components() {
        let id = "12000000-3420-4ded-bade-010000000999";
        assert_eq!(
            diagnostics_report_path(&format!("{id}\n")).unwrap(),
            format!("/boot/network-diagnostics/{id}/report")
        );
        assert!(diagnostics_report_path("12000000-3420-4ded-bade/010000000999").is_err());
        assert!(diagnostics_report_path("").is_err());
    }

    #[test]
    fn transient_route_errors_retry_but_a_different_nic_prevents_upload() {
        let expected = "boot-nic";
        for (last, expected_posts) in [(expected, 2), ("other-nic", 1)] {
            let mut routes =
                [Ok(expected), Err(anyhow::anyhow!("link down")), Ok(last)].into_iter();
            let mut posts = 0;
            let mut waits = 0;
            let result = upload_with_retry(
                &expected,
                || {
                    routes
                        .next()
                        .expect("the upload gets at most three attempts")
                },
                || {
                    posts += 1;
                    anyhow::ensure!(posts > 1, "first request failed");
                    Ok(())
                },
                || waits += 1,
            );
            assert_eq!(result.is_ok(), last == expected);
            assert_eq!(posts, expected_posts);
            assert_eq!(waits, 2);
        }
    }

    #[test]
    fn reports_subsystem_vendor_and_device_in_protocol_order() {
        let ids = [
            r"PCI\VEN_8086&DEV_100E&SUBSYS_001E8086F".to_string(),
            r"pci\ven_8086&dev_100e&subsys_a01e1af4&rev_01".to_string(),
        ];
        assert_eq!(subsystem_ids(&ids), ("1AF4".into(), "A01E".into()));
        assert_eq!(subsystem_ids(&ids[..1]), (String::new(), String::new()));
    }
}
