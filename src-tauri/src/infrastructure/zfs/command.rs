use anyhow::{Context, Result};
use std::ffi::OsStr;

use crate::infrastructure::command::{run_command, run_command_check, run_command_output_no_sudo};

/// Low-level ZFS command adapter.
///
/// This is the only V2 ZFS module that should know how the `zfs`
/// command-line interface is invoked.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZfsCommand;

impl ZfsCommand {
    pub const fn new() -> Self {
        Self
    }

    /// Execute a privileged ZFS command.
    pub fn execute<I, S>(&self, args: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_command(args)
            .map_err(anyhow::Error::from)
            .context("ZFS command failed")
    }

    /// Execute a privileged ZFS command and return stdout.
    pub fn execute_output<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_command_output_no_sudo(args)
            .map_err(anyhow::Error::from)
            .context("ZFS query failed")
    }

    /// Check whether a ZFS command succeeds.
    pub fn check<I, S>(&self, args: I) -> bool
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_command_check(args) == 0
    }

    /// Publish a clone delta. ZFS rejects a changed destination without `-F`.
    pub fn receive_incremental(&self, origin: &str, source: &str, destination: &str) -> Result<()> {
        use std::process::{Command, Stdio};

        let mut sender = Command::new("sudo")
            .args(["-n", "zfs", "send", "-i", origin, source])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to start incremental ZFS send")?;
        let stream = sender.stdout.take().context("missing ZFS send stream")?;
        let receiver = Command::new("sudo")
            .args(["-n", "zfs", "receive", "-u", destination])
            .stdin(Stdio::from(stream))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        let receiver = match receiver {
            Ok(receiver) => receiver,
            Err(error) => {
                // The pipe has been closed, so send will exit even if it has already started.
                sender
                    .wait_with_output()
                    .context("failed to reap ZFS send")?;
                return Err(error).context("failed to start incremental ZFS receive");
            }
        };
        let (sent, received) = std::thread::scope(|scope| {
            let sender = scope.spawn(move || sender.wait_with_output());
            let received = receiver.wait_with_output();
            let sent = sender
                .join()
                .map_err(|_| std::io::Error::other("ZFS send worker panicked"))
                .and_then(|result| result);
            (sent, received)
        });
        let received = received.context("failed to wait for ZFS receive")?;
        let sent = sent.context("failed to wait for ZFS send")?;
        anyhow::ensure!(
            received.status.success() && sent.status.success(),
            "ZFS incremental publication failed (send: {}, receive: {})",
            String::from_utf8_lossy(&sent.stderr).trim(),
            String::from_utf8_lossy(&received.stderr).trim(),
        );
        Ok(())
    }

    /// Query a ZFS property.
    pub fn get_property(&self, property: &str, dataset: &str) -> Result<Option<String>> {
        let output = self.execute_output(["zfs", "get", "-H", "-o", "value", property, dataset])?;

        let value = output.trim();

        if value.is_empty() || value == "-" {
            Ok(None)
        } else {
            Ok(Some(value.to_string()))
        }
    }

    /// Set a ZFS property.
    pub fn set_property(&self, property: &str, value: &str, dataset: &str) -> Result<()> {
        self.execute(["zfs", "set", &format!("{property}={value}"), dataset])
    }
}
