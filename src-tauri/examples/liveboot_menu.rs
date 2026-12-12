use app_lib::core::config::LiveBootEntry;
use app_lib::infrastructure::pxe::live_boot::render_live_boot_menu;

fn main() {
    let entries = vec![LiveBootEntry {
        label: "Alpine Live".into(),
        kernel: "http://192.168.123.1:4237/vmlinuz-lts".into(),
        initrd: "http://192.168.123.1:4237/initramfs-lts".into(),
        cmdline: "console=ttyS0".into(),
        ..Default::default()
    }];
    print!("{}", render_live_boot_menu(&entries));
}
