//! Virtual machines on this server that stand in for a client PC while an
//! image is built. They are run by libvirt, so a server restart does not stop
//! a machine and its state can always be read back by name.

use anyhow::{ensure, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::Command;

/// Memory of a build machine. WinPE keeps its whole image in memory.
pub const MEMORY_MIB: u64 = 4096;
/// Memory that must stay available to the server itself.
const RESERVED_MIB: u64 = 1024;
const SYSFS_NET: &str = "/sys/class/net";

/// A network-booting machine without a disk of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSpec {
    pub name: String,
    pub mac: String,
    /// Network bridge that also carries the server's client address.
    pub bridge: String,
}

/// Runs build machines. All calls block; use a blocking task.
pub trait BuildMachineHost: Send + Sync {
    /// Check that this server can run one more machine whose network card
    /// reaches `server_ip`. Returns the network bridge to use.
    fn check(&self, server_ip: &str) -> Result<String>;
    /// Create the machine if it does not exist, and power it on.
    fn start(&self, spec: &MachineSpec) -> Result<()>;
    fn is_running(&self, name: &str) -> Result<bool>;
    /// Cut the power. Succeeds when the machine is off or does not exist.
    fn power_off(&self, name: &str) -> Result<()>;
    /// Power off and delete the machine. Succeeds when it does not exist.
    fn remove(&self, name: &str) -> Result<()>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LibvirtHost;

fn run(program: &str, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("could not run {program}"))?;
    ensure!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn virsh(arguments: &[&str]) -> Result<String> {
    let mut all = vec!["--connect", "qemu:///system"];
    all.extend_from_slice(arguments);
    run("virsh", &all)
}

fn lists(names: &str, name: &str) -> bool {
    names.lines().any(|line| line.trim() == name)
}

fn exists(name: &str) -> Result<bool> {
    Ok(lists(&virsh(&["list", "--all", "--name"])?, name))
}

/// Interface name in `ip -o -4 addr show to <address>` output.
fn interface_of(output: &str) -> Option<&str> {
    output.lines().next()?.split_whitespace().nth(1)
}

fn available_mib(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kib / 1024)
}

fn domain_xml(spec: &MachineSpec, cpus: usize) -> String {
    let MachineSpec { name, mac, bridge } = spec;
    // Network boot loaders are not signed for Secure Boot. e1000e has a driver
    // in every supported Windows version.
    format!(
        "<domain type='kvm'>
  <name>{name}</name>
  <description>Temporary machine of Diskless Manager; removed after the image is built</description>
  <memory unit='MiB'>{MEMORY_MIB}</memory>
  <vcpu>{cpus}</vcpu>
  <os firmware='efi'>
    <type arch='x86_64' machine='q35'>hvm</type>
    <firmware>
      <feature enabled='no' name='enrolled-keys'/>
      <feature enabled='no' name='secure-boot'/>
    </firmware>
    <boot dev='network'/>
  </os>
  <features>
    <acpi/>
    <apic/>
    <hyperv>
      <relaxed state='on'/>
      <vapic state='on'/>
      <spinlocks state='on' retries='8191'/>
    </hyperv>
  </features>
  <cpu mode='host-passthrough'/>
  <clock offset='localtime'>
    <timer name='hypervclock' present='yes'/>
  </clock>
  <on_poweroff>destroy</on_poweroff>
  <on_reboot>restart</on_reboot>
  <on_crash>destroy</on_crash>
  <devices>
    <interface type='bridge'>
      <mac address='{mac}'/>
      <source bridge='{bridge}'/>
      <model type='e1000e'/>
    </interface>
    <input type='tablet' bus='usb'/>
    <graphics type='vnc' port='-1' autoport='yes' listen='127.0.0.1'/>
    <video><model type='vga'/></video>
  </devices>
</domain>
"
    )
}

impl BuildMachineHost for LibvirtHost {
    fn check(&self, server_ip: &str) -> Result<String> {
        ensure!(
            Path::new("/dev/kvm").exists(),
            "this server cannot run virtual machines: hardware virtualization is off or unsupported (/dev/kvm is missing)"
        );
        virsh(&["version"]).context(
            "libvirt is not available; install QEMU, libvirt and the UEFI firmware (OVMF) on this server",
        )?;
        let addresses = run("ip", &["-o", "-4", "addr", "show", "to", server_ip])?;
        let interface = interface_of(&addresses).with_context(|| {
            format!("no network card of this server has the address {server_ip}")
        })?;
        ensure!(
            Path::new(SYSFS_NET).join(interface).join("bridge").is_dir(),
            "{interface}, which has the address {server_ip}, is not a network bridge; a virtual machine can only reach clients' boot services through one"
        );
        let available = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .as_deref()
            .and_then(available_mib)
            .context("could not read this server's available memory")?;
        ensure!(
            available >= MEMORY_MIB + RESERVED_MIB,
            "not enough free memory: a build needs {} MiB, {available} MiB is available",
            MEMORY_MIB + RESERVED_MIB
        );
        Ok(interface.to_owned())
    }

    fn start(&self, spec: &MachineSpec) -> Result<()> {
        if !exists(&spec.name)? {
            let cpus = std::thread::available_parallelism()
                .map_or(2, |count| count.get() / 2)
                .clamp(1, 4);
            let mut file = tempfile::NamedTempFile::new()?;
            file.write_all(domain_xml(spec, cpus).as_bytes())?;
            let path = file
                .path()
                .to_str()
                .context("temporary path is not UTF-8")?;
            virsh(&["define", "--validate", path])
                .context("could not create the virtual machine")?;
        }
        virsh(&["start", &spec.name])
            .map(drop)
            .context("could not start the virtual machine")
    }

    fn is_running(&self, name: &str) -> Result<bool> {
        Ok(lists(&virsh(&["list", "--name"])?, name))
    }

    fn power_off(&self, name: &str) -> Result<()> {
        if let Err(error) = virsh(&["destroy", name]) {
            // It may have powered off by itself in the meantime.
            if self.is_running(name)? {
                return Err(error).context("could not power off the virtual machine");
            }
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<()> {
        if !exists(name)? {
            return Ok(());
        }
        if self.is_running(name)? {
            self.power_off(name)?;
        }
        virsh(&["undefine", "--nvram", name])
            .map(drop)
            .context("could not delete the virtual machine")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interface_with_the_server_address_is_found() {
        let output = "6: br0    inet 192.0.2.250/24 brd 192.0.2.255 scope global br0\\       valid_lft forever\n";
        assert_eq!(interface_of(output), Some("br0"));
        assert_eq!(interface_of(""), None);
    }

    #[test]
    fn available_memory_is_read_in_mebibytes() {
        let meminfo =
            "MemTotal:       24000000 kB\nMemFree:  100 kB\nMemAvailable:    6291456 kB\n";
        assert_eq!(available_mib(meminfo), Some(6144));
        assert_eq!(available_mib("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn machine_names_match_whole_lines() {
        let names = "diskless-build-ab\nother\n\n";
        assert!(lists(names, "diskless-build-ab"));
        assert!(!lists(names, "diskless-build"));
    }

    #[test]
    fn the_machine_boots_from_the_network_with_its_own_address() {
        let xml = domain_xml(
            &MachineSpec {
                name: "diskless-build-ab".into(),
                mac: "52:54:00:00:00:01".into(),
                bridge: "br0".into(),
            },
            2,
        );
        assert!(xml.contains("<boot dev='network'/>"));
        assert!(xml.contains("<mac address='52:54:00:00:00:01'/>"));
        assert!(xml.contains("<source bridge='br0'/>"));
        assert!(!xml.contains("<disk"));
    }

    /// Starts a real, diskless machine for a moment:
    /// `DISKLESS_VM_TEST_SERVER_IP=<server address> cargo test real_machine -- --ignored`
    #[test]
    #[ignore = "needs KVM, libvirt and a network bridge"]
    fn a_real_machine_starts_stops_and_leaves_nothing_behind() {
        let server_ip = std::env::var("DISKLESS_VM_TEST_SERVER_IP").expect("name the server IP");
        let host = LibvirtHost;
        let name = format!("diskless-build-test-{}", std::process::id());
        let spec = MachineSpec {
            name: name.clone(),
            mac: "52:54:00:ff:ff:01".into(),
            bridge: host.check(&server_ip).unwrap(),
        };
        let started = host.start(&spec).and_then(|()| host.is_running(&name));
        let stopped = host.power_off(&name).and_then(|()| host.is_running(&name));
        // Powering off twice and starting again both happen in a build.
        let restarted = host
            .power_off(&name)
            .and_then(|()| host.start(&spec))
            .and_then(|()| host.is_running(&name));
        host.remove(&name).unwrap();
        assert!(started.unwrap());
        assert!(!stopped.unwrap());
        assert!(restarted.unwrap());
        assert!(!exists(&name).unwrap());
        host.remove(&name).unwrap();
    }
}
