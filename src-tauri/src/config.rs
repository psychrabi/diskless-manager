use std::path::Path;
use std::sync::Arc;
use std::sync::RwLock;

use crate::core::config::Settings;
use crate::types::AppConfig;
use anyhow::Context;
use log::info;
use serde_json::{json, Value};

/// Instance-owned legacy configuration snapshot shared with storage integrations.
#[derive(Clone, Default)]
pub struct RuntimeConfig(Arc<RwLock<AppConfig>>);

impl std::fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeConfig { .. }")
    }
}

/// Read this server instance's legacy configuration snapshot.
pub fn get_config(runtime: &RuntimeConfig) -> AppConfig {
    runtime.0.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Publish a snapshot only after its database changes have succeeded.
pub fn set_config(runtime: &RuntimeConfig, config: &AppConfig) {
    *runtime.0.write().unwrap_or_else(|e| e.into_inner()) = config.clone();
}

/// Persist application settings and the legacy masters/services snapshots in
/// one transaction so a failed write cannot leave a partial configuration.
pub async fn write_config(pool: &sqlx::SqlitePool, config: &AppConfig) -> anyhow::Result<()> {
    let mut transaction = pool.begin().await?;

    for (key, value) in [
        ("masters", serde_json::to_string(&config.masters)?),
        ("services", serde_json::to_string(&config.services)?),
    ] {
        sqlx::query("INSERT OR REPLACE INTO app_config (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(&mut *transaction)
            .await?;
    }

    if let Some(obj) = config.settings.as_object() {
        for (key, value) in obj {
            sqlx::query("INSERT OR REPLACE INTO app_config (key, value) VALUES (?, ?)")
                .bind(key)
                .bind(serde_json::to_string(value)?)
                .execute(&mut *transaction)
                .await?;
        }
    }

    transaction.commit().await?;
    Ok(())
}

pub async fn read_config_db(pool: &sqlx::SqlitePool) -> anyhow::Result<AppConfig> {
    info!("read_config_db called");

    let mut config = AppConfig::default();

    // Fetch all configuration keys from app_config
    let rows: Vec<(String, String)> =
        crate::persistence::repositories::configuration::configuration_rows(pool).await?;

    let mut settings_map = serde_json::Map::new();

    for (key, value) in rows {
        match key.as_str() {
            "masters" => {
                config.masters = serde_json::from_str(&value).unwrap_or(json!({}));
            }
            "services" => {
                config.services = serde_json::from_str(&value).unwrap_or(json!({}));
            }
            "settings_legacy" => {
                // Merge legacy settings if they exist and haven't been overridden by individual keys
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&value) {
                    for (k, v) in map {
                        settings_map.entry(k).or_insert(v);
                    }
                }
            }
            _ => {
                // Treat every other key as an individual setting
                if let Ok(v) = serde_json::from_str::<Value>(&value) {
                    settings_map.insert(key, v);
                }
            }
        }
    }

    config.settings = Value::Object(settings_map);

    Ok(config)
}

/// Load and check the settings this server runs with. A missing setting has its
/// default. Damaged or unsafe settings are an error: running with other values
/// than the saved ones could serve the wrong network or storage.
pub async fn load_settings(pool: &sqlx::SqlitePool) -> anyhow::Result<(AppConfig, Settings)> {
    let known = serde_json::to_value(Settings::default())?;
    for (key, value) in
        crate::persistence::repositories::configuration::configuration_rows(pool).await?
    {
        if known.get(&key).is_some() || key == "settings_legacy" {
            serde_json::from_str::<Value>(&value)
                .with_context(|| format!("the saved setting \"{key}\" is damaged"))?;
        }
    }
    let mut config = read_config_db(pool).await?;
    let settings: Settings = serde_json::from_value(config.settings.clone())
        .context("the saved settings cannot be read")?;
    settings
        .validate()
        .context("the saved settings are not valid")?;
    if let (Some(all), Value::Object(typed)) = (
        config.settings.as_object_mut(),
        serde_json::to_value(&settings)?,
    ) {
        all.extend(typed);
    }
    Ok((config, settings))
}

/// Read the settings from a server's database file without changing it.
pub async fn read_settings_file(path: &Path) -> anyhow::Result<Settings> {
    anyhow::ensure!(
        path.is_file(),
        "{} is not an existing database file",
        path.display()
    );
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .read_only(true),
        )
        .await
        .with_context(|| format!("cannot open {}", path.display()))?;
    let settings = load_settings(&pool).await;
    pool.close().await;
    Ok(settings
        .with_context(|| format!("cannot read the settings in {}", path.display()))?
        .1)
}

/// Returns the configured ZFS pool name from config.settings.
/// Prefers 'zpool_name' and falls back to legacy 'zfsPool'. Defaults to 'diskless'.
pub fn get_zpool_name(runtime: &RuntimeConfig) -> String {
    let cfg = get_config(runtime);
    let settings = cfg.settings.as_object();
    let from_new = settings
        .and_then(|s| s.get("zpool_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let from_legacy = settings
        .and_then(|s| s.get("zfsPool"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    from_new
        .or(from_legacy)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "diskless".to_string())
}

#[cfg(test)]
mod runtime_tests {
    use super::*;

    #[test]
    fn independent_servers_do_not_share_configuration() {
        let first = RuntimeConfig::default();
        let shared = first.clone();
        let second = RuntimeConfig::default();
        let config = AppConfig {
            settings: json!({"zpool_name": "test-pool"}),
            ..AppConfig::default()
        };
        set_config(&first, &config);
        assert_eq!(get_zpool_name(&shared), "test-pool");
        assert_eq!(get_zpool_name(&second), "diskless");
        assert!(!format!("{first:?}").contains("test-pool"));
    }
    #[tokio::test]
    async fn settings_come_from_the_database_and_bad_ones_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diskless.db");
        assert!(read_settings_file(&path).await.is_err());
        let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}?mode=rwc", path.display()))
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        // A new database has the defaults.
        let defaults = read_settings_file(&path).await.unwrap();
        assert_eq!(defaults.iscsi.portal_port, 3260);

        let mut settings = json!({"server": {"ip_address": "192.0.2.50"}, "zpool_name": "tank"});
        let config = |settings: &Value| AppConfig {
            settings: settings.clone(),
            ..AppConfig::default()
        };
        write_config(&pool, &config(&settings)).await.unwrap();
        let (merged, loaded) = load_settings(&pool).await.unwrap();
        assert_eq!(loaded.server.ip_address, "192.0.2.50");
        assert_eq!(merged.settings["zpool_name"], "tank");
        assert_eq!(merged.settings["iscsi"]["portal_port"], 3260);
        let from_file = read_settings_file(&path).await.unwrap();
        assert_eq!(from_file.server.ip_address, "192.0.2.50");

        settings["http"] = json!({"root_dir": "/etc"});
        write_config(&pool, &config(&settings)).await.unwrap();
        let error = format!("{:#}", load_settings(&pool).await.unwrap_err());
        assert!(error.contains("not valid"), "{error}");

        sqlx::query("UPDATE app_config SET value = '{broken' WHERE key = 'http'")
            .execute(&pool)
            .await
            .unwrap();
        let error = format!("{:#}", load_settings(&pool).await.unwrap_err());
        assert!(error.contains("\"http\" is damaged"), "{error}");
        pool.close().await;
    }

    #[tokio::test]
    async fn settings_saves_do_not_replay_stale_clients() {
        let pool = crate::test_support::migrated_memory_pool().await;
        let client = |name: &str, mac: &str, ip: &str| {
            crate::core::client::Client::new(
                serde_json::from_value(
                    json!({"name":name,"mac":mac,"ip":ip,"master":"diskless/image-disk/test"}),
                )
                .unwrap(),
            )
            .unwrap()
        };
        let first = client("PC001", "00:11:22:33:44:55", "192.168.1.101");
        let second = client("PC002", "00:11:22:33:44:66", "192.168.1.102");
        for client in [&first, &second] {
            crate::core::client::ClientManager::upsert_client(&pool, client)
                .await
                .unwrap();
        }
        let stale = AppConfig {
            clients: vec![first.clone(), second.clone()],
            settings: json!({"zpool_name":"diskless"}),
            ..AppConfig::default()
        };
        let runtime = RuntimeConfig::default();
        set_config(&runtime, &stale);
        sqlx::query("DELETE FROM clients WHERE id = ?")
            .bind(&first.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE clients SET chap_secret = 'rotated-fixture', block_device = '/dev/zvol/diskless/new' WHERE id = ?").bind(&second.id).execute(&pool).await.unwrap();
        write_config(&pool, &stale).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients WHERE id = ?")
            .bind(&first.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "deleted client must stay deleted");
        let (secret, device): (String, String) =
            sqlx::query_as("SELECT chap_secret, block_device FROM clients WHERE id = ?")
                .bind(&second.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(secret, "rotated-fixture");
        assert_eq!(device, "/dev/zvol/diskless/new");
    }
}
