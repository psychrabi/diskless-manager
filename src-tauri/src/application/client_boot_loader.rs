//! The iPXE build each client loads first.
//!
//! Every x86-64 UEFI client normally gets the loader from the DHCP settings.
//! A client can instead be given a build carrying
//! `packaging/ipxe/hold-transmitted-buffers.patch`. The choice becomes part of
//! the client's own DHCP host entry, so regenerating the DHCP configuration
//! keeps it.

use std::{collections::HashMap, path::Path};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum BootLoader {
    /// The loader configured in the DHCP settings.
    #[default]
    Default,
    /// Patched iPXE using the machine's own network firmware.
    PatchedSnponly,
    /// Patched iPXE with iPXE's own network drivers.
    PatchedIpxe,
}

impl BootLoader {
    /// The TFTP path DHCP hands out, or `None` for the configured default.
    ///
    /// This is the shim: it starts the iPXE binary named after it in the same
    /// directory. The patched builds are unsigned, so Secure Boot must be off.
    pub fn boot_file(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::PatchedSnponly => Some("ipxe-2.0.0/txhold/snponly-shimx64.efi"),
            Self::PatchedIpxe => Some("ipxe-2.0.0/txhold/ipxe-shimx64.efi"),
        }
    }

    /// Files this choice needs that are absent below the TFTP root.
    pub fn missing_files(self, tftp_root: &Path) -> Vec<String> {
        self.boot_file()
            .into_iter()
            .flat_map(|shim| [shim.to_owned(), shim.replace("-shimx64", "")])
            .filter(|file| !tftp_root.join(file).is_file())
            .collect()
    }
}

/// The stored choice, or `None` when the client does not exist.
pub async fn get(pool: &SqlitePool, client_id: &str) -> sqlx::Result<Option<BootLoader>> {
    sqlx::query_scalar("SELECT boot_loader FROM clients WHERE id = ?")
        .bind(client_id)
        .fetch_optional(pool)
        .await
}

/// Stores the choice. Returns `false` when the client does not exist.
pub async fn set(pool: &SqlitePool, client_id: &str, loader: BootLoader) -> sqlx::Result<bool> {
    sqlx::query("UPDATE clients SET boot_loader = ? WHERE id = ?")
        .bind(loader)
        .bind(client_id)
        .execute(pool)
        .await
        .map(|result| result.rows_affected() > 0)
}

/// Clients that do not use the configured default, by client ID.
pub async fn overrides(pool: &SqlitePool) -> sqlx::Result<HashMap<String, BootLoader>> {
    sqlx::query_as(
        "SELECT CAST(id AS TEXT), boot_loader FROM clients WHERE boot_loader <> 'default'",
    )
    .fetch_all(pool)
    .await
    .map(|rows: Vec<(String, BootLoader)>| rows.into_iter().collect())
}
