//! `POST /api/images/{id}/client-tools`: publish a copy of a Windows image
//! with Diskless Client and the boot-time client setup added.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use serde_json::Value;

use crate::api::error::{api_error, require_admin, ApiResult};
use crate::application::client_tools::{self, ClientToolsRequest};
use crate::core::image::Image;
use crate::state::AppState;
use crate::types::Claims;

pub async fn add_client_tools(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(request): Json<ClientToolsRequest>,
) -> ApiResult<(StatusCode, Json<Image>)> {
    require_admin(&claims)?;
    let image = client_tools::add(&state, &id, request)
        .await
        .map_err(|error| {
            // Every cause is an image, snapshot or file the operator can fix.
            let message = format!("{error:#}");
            tracing::error!(image_id = %id, "adding client tools failed: {message}");
            api_error(StatusCode::CONFLICT, message, Value::Null)
        })?;
    Ok((StatusCode::CREATED, Json(image)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_administrators_can_add_client_tools() {
        let state = AppState::for_tests(crate::test_support::migrated_memory_pool().await);
        let claims = Claims {
            sub: "tester".into(),
            username: "tester".into(),
            role: "user".into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        };
        let request = serde_json::from_value(serde_json::json!({
            "source_snapshot": "installed",
            "new_name": "win11-tools",
        }))
        .unwrap();
        let (status, _) = add_client_tools(
            State(state),
            Extension(claims),
            Path("x".into()),
            Json(request),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
