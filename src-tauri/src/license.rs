use crate::config;
use crate::state::AppState;
use log::info;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const LICENSE_SERVER_URL: &str = "https://license.example.com/api/verify";

// One shared client keeps the connection pool and TLS configuration instead of
// rebuilding them for every license check.
static LICENSE_HTTP_CLIENT: once_cell::sync::OnceCell<Client> = once_cell::sync::OnceCell::new();

fn license_http_client() -> Result<&'static Client, String> {
    LICENSE_HTTP_CLIENT.get_or_try_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|error| format!("failed to build http client: {error}"))
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LicenseVerifyResponse {
    valid: bool,
    message: Option<String>,
    expires_at: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LicenseInfo {
    #[serde(skip_serializing)]
    pub license_key: Option<String>,
    pub license_status: Option<String>,
    pub license_expires: Option<String>,
}

async fn verify_license_remote(key: &str) -> Result<LicenseVerifyResponse, String> {
    let client = license_http_client()?;

    let response = client
        .post(LICENSE_SERVER_URL)
        .json(&serde_json::json!({ "license_key": key }))
        .send()
        .await
        .map_err(|error| format!("license server request failed: {error}"))?;

    if !response.status().is_success() {
        return Err(format!(
            "license server returned status: {}",
            response.status()
        ));
    }

    response
        .json::<LicenseVerifyResponse>()
        .await
        .map_err(|error| format!("failed to parse license server response: {error}"))
}

pub fn get_license_info(runtime: &crate::config::RuntimeConfig) -> Result<LicenseInfo, String> {
    let config = config::get_config(runtime);
    let settings = config.settings.as_object();

    Ok(LicenseInfo {
        license_key: settings
            .and_then(|values| values.get("license_key"))
            .and_then(|value| value.as_str())
            .map(str::to_owned),
        license_status: settings
            .and_then(|values| values.get("license_status"))
            .and_then(|value| value.as_str())
            .map(str::to_owned),
        license_expires: settings
            .and_then(|values| values.get("license_expires"))
            .and_then(|value| value.as_str())
            .map(str::to_owned),
    })
}

pub async fn activate_license_http(state: AppState, key: &str) -> Result<String, String> {
    if key.trim().is_empty() {
        return Err("License key cannot be empty".to_string());
    }

    let is_trial = key.trim() == "trial";
    let (status, expires, message) = if is_trial {
        (
            "valid".to_string(),
            Some("2027-10-12".to_string()),
            "Trial License activated".to_string(),
        )
    } else {
        let response = verify_license_remote(key).await?;
        if !response.valid {
            return Err(response
                .message
                .unwrap_or_else(|| "License not valid".to_string()));
        }

        (
            "valid".to_string(),
            response.expires_at,
            "License activated".to_string(),
        )
    };

    // Settings handlers read, merge, and publish the configuration under the
    // fleet-wide mutation lock. Take it for this read-modify-write too, but
    // only after the remote check, so a slow license server cannot stall them.
    let _settings_guard = state.client_mutations.lock().await;
    let mut config = config::read_config_db(&state.db_pool)
        .await
        .map_err(|error| format!("failed to read config: {error}"))?;
    let mut settings = config.settings.as_object().cloned().unwrap_or_default();
    let stored_key = if is_trial { "trial" } else { key };
    settings.insert("license_key".to_string(), serde_json::json!(stored_key));
    settings.insert("license_status".to_string(), serde_json::json!(status));
    if let Some(expires) = expires {
        settings.insert("license_expires".to_string(), serde_json::json!(expires));
    }
    config.settings = serde_json::Value::Object(settings);
    config::write_config(&state.db_pool, &config)
        .await
        .map_err(|error| format!("failed to save license: {error}"))?;
    config::set_config(&state.config, &config);

    info!("{message}");
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::LicenseInfo;

    #[tokio::test]
    async fn activation_waits_for_settings_writers_before_touching_the_config() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let state = crate::state::AppState::for_tests(pool);
        let settings_writer = state.client_mutations.lock().await;

        let activation = tokio::spawn(super::activate_license_http(state.clone(), "trial"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !activation.is_finished(),
            "activation changed the config while a settings write held the lock"
        );

        drop(settings_writer);
        activation.await.unwrap().unwrap();
        let config = crate::config::get_config(&state.config);
        assert_eq!(config.settings["license_status"], "valid");
    }

    #[test]
    fn license_api_response_does_not_include_the_key() {
        let value = serde_json::to_value(LicenseInfo {
            license_key: Some("secret-key".to_string()),
            license_status: Some("valid".to_string()),
            license_expires: None,
        })
        .unwrap();

        assert!(value.get("license_key").is_none());
    }
}
