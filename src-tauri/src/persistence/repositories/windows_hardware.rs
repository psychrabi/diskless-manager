use sqlx::SqlitePool;

pub(crate) async fn driver_report_details(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<Option<(String, String, String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT boot_nic_ids, architecture, reported_at, boot_nic_instance_id FROM windows_driver_reports WHERE client_id = ?",
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn inventory_details(
    pool: &SqlitePool,
    mac: &str,
) -> Result<Option<(String, String, String, String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT boot_nic_ids, architecture, firmware, observed_at, boot_nic_instance_id FROM windows_nic_inventory WHERE lower(replace(replace(mac, ':', ''), '-', '')) = ? LIMIT 1",
    )
    .bind(mac)
.fetch_optional(pool)
    .await
}

/// Boot NIC facts for one MAC: hardware IDs, architecture and the client's own
/// PnP device instance path when the evidence recorded one.
///
/// A Windows driver report and a preboot WinPE inventory can both describe the
/// same machine, and either can be newer: an adapter replacement is first seen
/// by WinPE, while an in-Windows boot reports the adapter it actually used.
/// The later observation wins so preparation arms the machine's current PCI
/// location instead of a stale one; a tie prefers the verified Windows report.
pub(crate) async fn boot_nic_by_normalized_mac(
    pool: &SqlitePool,
    mac: &str,
) -> Result<Option<(String, String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT boot_nic_ids, architecture, boot_nic_instance_id FROM (
            SELECT report.boot_nic_ids AS boot_nic_ids,
                   report.architecture AS architecture,
                   report.boot_nic_instance_id AS boot_nic_instance_id,
                   report.reported_at AS observed_at,
                   0 AS source
            FROM windows_driver_reports AS report
            JOIN clients AS client ON client.id = report.client_id
            WHERE lower(replace(replace(client.mac, ':', ''), '-', '')) = ?1
            UNION ALL
            SELECT inventory.boot_nic_ids, inventory.architecture,
                   inventory.boot_nic_instance_id, inventory.observed_at, 1
            FROM windows_nic_inventory AS inventory
            WHERE lower(replace(replace(inventory.mac, ':', ''), '-', '')) = ?1
        )
        ORDER BY observed_at DESC, source LIMIT 1"#,
    )
    .bind(mac)
    .fetch_optional(pool)
    .await
}

pub(crate) async fn effective_nic_inventory(
    pool: &SqlitePool,
) -> Result<Vec<(String, String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT inventory.mac, inventory.boot_nic_ids, inventory.architecture FROM windows_nic_inventory AS inventory WHERE NOT EXISTS (SELECT 1 FROM windows_driver_reports AS report JOIN clients AS client ON client.id = report.client_id WHERE lower(replace(replace(client.mac, ':', ''), '-', '')) = lower(replace(replace(inventory.mac, ':', ''), '-', ''))) UNION ALL SELECT client.mac, report.boot_nic_ids, report.architecture FROM windows_driver_reports AS report JOIN clients AS client ON client.id = report.client_id ORDER BY 1",
    )
    .fetch_all(pool)
    .await
}

pub(crate) async fn inventory_boot_nics(
    pool: &SqlitePool,
    mac: &str,
) -> Result<Option<(String,)>, sqlx::Error> {
    sqlx::query_as("SELECT boot_nic_ids FROM windows_nic_inventory WHERE mac = ?")
        .bind(mac)
        .fetch_optional(pool)
        .await
}

pub(crate) struct DriverReport<'a> {
    pub client_id: &'a str,
    pub windows_version: &'a str,
    pub architecture: &'a str,
    pub boot_nic_ids: &'a str,
    pub boot_nic_instance_id: Option<&'a str>,
    pub package_ids: &'a str,
    pub peer_address: &'a str,
    pub reported_at: &'a str,
}

pub(crate) async fn upsert_driver_report(
    pool: &SqlitePool,
    record: &DriverReport<'_>,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO windows_driver_reports
        (client_id, windows_version, architecture, boot_nic_ids, boot_nic_instance_id, package_ids, peer_address, reported_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(client_id) DO UPDATE SET
            windows_version = excluded.windows_version,
            architecture = excluded.architecture,
            boot_nic_ids = excluded.boot_nic_ids,
            boot_nic_instance_id = excluded.boot_nic_instance_id,
            package_ids = excluded.package_ids,
            peer_address = excluded.peer_address,
            reported_at = excluded.reported_at"#,
    )
        .bind(record.client_id)
    .bind(record.windows_version)
    .bind(record.architecture)
    .bind(record.boot_nic_ids)
    .bind(record.boot_nic_instance_id)
    .bind(record.package_ids)
    .bind(record.peer_address)
    .bind(record.reported_at)
    .execute(pool)
    .await
}

pub(crate) struct NicInventory<'a> {
    pub mac: &'a str,
    pub client_id: &'a str,
    pub boot_nic_ids: &'a str,
    pub boot_nic_instance_id: Option<&'a str>,
    pub secondary_ids: &'a str,
    pub architecture: &'a str,
    pub firmware: &'a str,
    pub subvendor_id: &'a str,
    pub subdevice_id: &'a str,
    pub observed_at: &'a str,
}

pub(crate) async fn upsert_nic_inventory(
    pool: &SqlitePool,
    record: NicInventory<'_>,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO windows_nic_inventory
        (mac, client_id, boot_nic_ids, boot_nic_instance_id, secondary_ids, architecture, firmware, subvendor_id, subdevice_id, observed_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(mac) DO UPDATE SET
            client_id = excluded.client_id,
            boot_nic_ids = excluded.boot_nic_ids,
            boot_nic_instance_id = excluded.boot_nic_instance_id,
            secondary_ids = excluded.secondary_ids,
            architecture = excluded.architecture,
            firmware = excluded.firmware,
            subvendor_id = excluded.subvendor_id,
            subdevice_id = excluded.subdevice_id,
            observed_at = excluded.observed_at"#,
    )
        .bind(record.mac)
    .bind(record.client_id)
    .bind(record.boot_nic_ids)
    .bind(record.boot_nic_instance_id)
    .bind(record.secondary_ids)
    .bind(record.architecture)
    .bind(record.firmware)
    .bind(record.subvendor_id)
    .bind(record.subdevice_id)
    .bind(record.observed_at)
    .execute(pool)
    .await
}
