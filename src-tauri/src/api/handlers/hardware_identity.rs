use crate::{
    api::error::{api_error, require_admin, ApiResult},
    application::hardware_identity_service::{ClientNotFound, IdentityStatus},
    state::AppState,
    types::Claims,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Extension, Json, Router,
};
use serde_json::Value;

/// Map an identity-cache failure to an HTTP error.
///
/// A missing client is 404 and a database failure is a logged 500 whose
/// details stay in the server log. Every other failure is a storage or state
/// precondition the administrator can act on (mounted volume, pending
/// recovery, missing writeback), so it is 409 with the reason.
fn identity_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    if error.chain().any(|cause| cause.is::<ClientNotFound>()) {
        return api_error(StatusCode::NOT_FOUND, error.to_string(), Value::Null);
    }
    if error.chain().any(|cause| cause.is::<sqlx::Error>()) {
        log::error!("Identity cache database operation failed: {error:#}");
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Identity cache database operation failed",
            Value::Null,
        );
    }
    log::warn!("Identity cache operation failed: {error:#}");
    api_error(StatusCode::CONFLICT, error.to_string(), Value::Null)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/clients/{id}/identity", get(status).delete(delete))
        .route("/api/clients/{id}/identity/capture", post(capture))
        .route("/api/clients/{id}/identity/apply", post(apply))
}

pub async fn status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<IdentityStatus>> {
    require_admin(&claims)?;
    state
        .hardware_identity_service()
        .status(&id)
        .await
        .map(Json)
        .map_err(identity_error)
}

pub async fn capture(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<IdentityStatus>> {
    require_admin(&claims)?;
    state
        .hardware_identity_service()
        .capture(&id)
        .await
        .map(Json)
        .map_err(identity_error)
}

pub async fn apply(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<IdentityStatus>> {
    require_admin(&claims)?;
    state
        .hardware_identity_service()
        .apply(&id)
        .await
        .map(Json)
        .map_err(identity_error)
}

pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<IdentityStatus>> {
    require_admin(&claims)?;
    state
        .hardware_identity_service()
        .delete(&id)
        .await
        .map(Json)
        .map_err(identity_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn identity_errors_distinguish_missing_clients_database_failures_and_conflicts() {
        assert_eq!(
            identity_error(ClientNotFound.into()).0,
            StatusCode::NOT_FOUND
        );

        let database: anyhow::Error = sqlx::Error::PoolTimedOut.into();
        let (status, Json(body)) =
            identity_error(database.context("failed to load identity cache"));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!body.to_string().contains("pool"), "{body}");

        let precondition: anyhow::Result<()> =
            Err(anyhow::anyhow!("mounted")).context("client volume is mounted");
        let (status, Json(body)) = identity_error(precondition.unwrap_err());
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["message"], "client volume is mounted");
        assert_eq!(body["code"], "state_conflict");
    }

    #[tokio::test]
    async fn status_of_an_unknown_client_is_not_found() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let state = AppState::for_tests(pool);
        let claims = Claims {
            sub: "admin".into(),
            username: "admin".into(),
            role: "admin".into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        };

        let (status, _) = super::status(State(state), Path("missing".into()), Extension(claims))
            .await
            .err()
            .expect("missing client must fail");

        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
