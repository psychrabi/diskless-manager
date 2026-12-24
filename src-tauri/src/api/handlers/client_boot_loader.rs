use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    api::error::api_error,
    application::client_boot_loader::{self, BootLoader},
    state::AppState,
};

type ApiError = (StatusCode, Json<Value>);

#[derive(Debug, Serialize, Deserialize)]
pub struct BootLoaderChoice {
    pub boot_loader: BootLoader,
}

fn storage_error(error: sqlx::Error) -> ApiError {
    tracing::error!(%error, "client boot loader storage failed");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not read or save the client's boot file",
        json!({}),
    )
}

fn not_found() -> ApiError {
    api_error(StatusCode::NOT_FOUND, "Client was not found", json!({}))
}

pub async fn get_client_boot_loader(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<BootLoaderChoice>, ApiError> {
    client_boot_loader::get(&state.db_pool, &id)
        .await
        .map_err(storage_error)?
        .map(|boot_loader| Json(BootLoaderChoice { boot_loader }))
        .ok_or_else(not_found)
}

/// Stores the choice and refreshes the client's DHCP entry. The client uses it
/// at its next network boot. `note` is set when DHCP could not be refreshed.
pub async fn set_client_boot_loader(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(choice): Json<BootLoaderChoice>,
) -> Result<Json<Value>, ApiError> {
    let loader = choice.boot_loader;
    let _guard = state.client_mutations.lock_client(&id).await;
    let settings = state.settings.read().await.clone();
    if loader != BootLoader::Default {
        if !settings.dhcp.enabled {
            return Err(api_error(
                StatusCode::CONFLICT,
                "A per-client boot file needs the DHCP server managed by this application",
                json!({}),
            ));
        }
        let missing = loader.missing_files(std::path::Path::new(&settings.tftp.root_dir));
        if !missing.is_empty() {
            return Err(api_error(
                StatusCode::CONFLICT,
                "The patched iPXE files are not installed on this server; run scripts/build-patched-ipxe.sh --install",
                json!({ "missing": missing }),
            ));
        }
    }
    if !client_boot_loader::set(&state.db_pool, &id, loader)
        .await
        .map_err(storage_error)?
    {
        return Err(not_found());
    }
    let mut note = None;
    if settings.dhcp.enabled {
        let dhcp = crate::services::DhcpService::new(settings, state.db_pool.clone());
        if let Err(error) = dhcp.reload_clients().await {
            tracing::warn!(client_id = %id, error = %format!("{error:#}"), "could not refresh DHCP after a boot file change");
            note = Some("The boot file is saved, but DHCP could not be refreshed. Reload the DHCP service before starting the client.");
        }
    }
    Ok(Json(json!({ "boot_loader": loader, "note": note })))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{to_bytes, Body},
        http::{Method, Request, StatusCode},
        Router,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::application::client_boot_loader::{get, overrides, set, BootLoader};

    async fn call(
        app: &Router,
        token: &str,
        method: Method,
        id: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/clients/{id}/boot-loader"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_patched_loader_is_refused_until_its_files_are_installed() {
        let (state, app, admin, _) = crate::api::security_tests::setup().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('pc1', 'pc1', '02:00:00:00:00:01', '192.0.2.1', 'm', 1, '', '')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let tftp = tempfile::tempdir().unwrap();
        {
            let mut settings = state.settings.write().await;
            settings.dhcp.enabled = true;
            settings.tftp.root_dir = tftp.path().display().to_string();
        }
        let (status, stored) = call(&app, &admin, Method::GET, "pc1", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stored["boot_loader"], "default");

        let choice = json!({ "boot_loader": "patched_snponly" });
        let (status, body) = call(&app, &admin, Method::PUT, "pc1", choice.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        state.settings.write().await.dhcp.enabled = false;
        let (status, body) = call(&app, &admin, Method::PUT, "pc1", choice).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            get(&state.db_pool, "pc1").await.unwrap(),
            Some(BootLoader::Default)
        );

        // Returning to the default never depends on DHCP or installed files.
        set(&state.db_pool, "pc1", BootLoader::PatchedIpxe)
            .await
            .unwrap();
        assert_eq!(
            overrides(&state.db_pool).await.unwrap()["pc1"],
            BootLoader::PatchedIpxe
        );
        let default = json!({ "boot_loader": "default" });
        let (status, _) = call(&app, &admin, Method::PUT, "pc1", default.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(overrides(&state.db_pool).await.unwrap().is_empty());

        let (status, _) = call(&app, &admin, Method::PUT, "gone", default).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            &admin,
            Method::PUT,
            "pc1",
            json!({ "boot_loader": "../x" }),
        )
        .await;
        assert!(status.is_client_error());
    }

    #[test]
    fn both_the_shim_and_its_ipxe_binary_must_exist() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("ipxe-2.0.0/txhold");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("snponly-shimx64.efi"), b"shim").unwrap();
        assert_eq!(
            BootLoader::PatchedSnponly.missing_files(root.path()),
            ["ipxe-2.0.0/txhold/snponly.efi"]
        );
        std::fs::write(dir.join("snponly.efi"), b"ipxe").unwrap();
        assert!(BootLoader::PatchedSnponly
            .missing_files(root.path())
            .is_empty());
        assert!(BootLoader::Default.missing_files(root.path()).is_empty());
    }
}
