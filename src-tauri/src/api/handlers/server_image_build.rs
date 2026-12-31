//! Building a Windows image in a temporary virtual machine on this server.
use crate::{
    api::error::{api_error, require_admin, ApiResult},
    application::server_image_build::{ServerBuildRequest, ServerBuildService, ServerBuildStatus},
    state::AppState,
    types::Claims,
};
use axum::{extract::State, http::StatusCode, Extension, Json};
use serde_json::{json, Value};

/// Whether this server can build an image, and the client of a running build.
pub async fn status(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<ServerBuildStatus>> {
    require_admin(&claims)?;
    ServerBuildService::new(state)
        .status()
        .await
        .map(Json)
        .map_err(|error| {
            tracing::error!(error = %format_args!("{error:#}"), "could not read the server image build");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read the server image build",
                Value::Null,
            )
        })
}

/// Start a build. Its progress is the installation session of the returned client.
pub async fn start(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<ServerBuildRequest>,
) -> ApiResult<Json<Value>> {
    require_admin(&claims)?;
    ServerBuildService::new(state)
        .start(request)
        .await
        .map(|client_id| Json(json!({ "client_id": client_id })))
        .map_err(|error| api_error(StatusCode::CONFLICT, format!("{error:#}"), Value::Null))
}
