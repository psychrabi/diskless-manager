use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    api::error::api_error,
    application::client_groups::{self, GroupError, GroupInput, GroupView},
    state::AppState,
};

type ApiError = (StatusCode, Json<Value>);

pub(crate) fn group_error(error: GroupError) -> ApiError {
    let status = match &error {
        GroupError::SavedChanges(names) => {
            let (status, Json(mut body)) = api_error(
                StatusCode::CONFLICT,
                error.to_string(),
                json!({ "clients": names }),
            );
            body["code"] = json!("group_saved_changes");
            return (status, Json(body));
        }
        GroupError::Invalid(_) => StatusCode::BAD_REQUEST,
        GroupError::Conflict(_) => StatusCode::CONFLICT,
        GroupError::NotFound(_) => StatusCode::NOT_FOUND,
        GroupError::Database(database) => {
            tracing::error!(error = %database, "client group storage failed");
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read or save client groups",
                json!({}),
            );
        }
    };
    api_error(status, error.to_string(), json!({}))
}

/// Run a change in a task that a dropped request cannot cancel, so a client is
/// never left without its disk and no lock is released early.
async fn detached<T: Send + 'static>(
    change: impl std::future::Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(change).await.map_err(|error| {
        tracing::error!(%error, "client group task failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not finish the client group change",
            json!({}),
        )
    })?
}

pub async fn list_client_groups(
    State(state): State<AppState>,
) -> Result<Json<Vec<GroupView>>, ApiError> {
    client_groups::list(&state.db_pool)
        .await
        .map(Json)
        .map_err(group_error)
}

pub async fn create_client_group(
    State(state): State<AppState>,
    Json(input): Json<GroupInput>,
) -> Result<Json<GroupView>, ApiError> {
    client_groups::create(&state.db_pool, input)
        .await
        .map(Json)
        .map_err(group_error)
}

/// Saves the group, then applies it to every member that is powered off.
/// Running members take the new settings at their next boot.
pub async fn update_client_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<GroupInput>,
) -> Result<Json<Value>, ApiError> {
    detached(async move {
        let group = {
            let _guard = state.client_mutations.lock().await;
            client_groups::update(&state, &id, input)
                .await
                .map_err(group_error)?
        };
        let mut notes = Vec::new();
        for client_id in &group.client_ids {
            let _guard = state.client_mutations.lock_client(client_id).await;
            notes.extend(apply_group_now(&state, client_id).await);
        }
        Ok(Json(json!({ "group": group, "notes": notes })))
    })
    .await
}

pub async fn delete_client_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let _guard = state.client_mutations.lock().await;
    client_groups::delete(&state.db_pool, &id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(group_error)
}

#[derive(Deserialize)]
pub struct ClientGroupAssignment {
    /// `null` removes the client from its group.
    pub group_id: Option<String>,
    /// `false` keeps the client's own image instead of the group's.
    #[serde(default = "follow_by_default")]
    pub follow_group_image: bool,
}

fn follow_by_default() -> bool {
    true
}

/// Applies the group's settings to a member that is powered off. A running
/// member is left alone and takes them at its next boot. Returns a note for
/// the operator when the settings could not be applied now. The caller holds
/// the client's mutation lock.
async fn apply_group_now(state: &AppState, client_id: &str) -> Option<String> {
    let client = match state.application.clients.get_by_string(client_id).await {
        Ok(Some(client)) => client,
        _ => return None,
    };
    let running = crate::infrastructure::iscsi::target_has_active_sessions(
        client.target_iqn.as_deref().unwrap_or_default(),
    )
    .unwrap_or(true);
    if running {
        return Some(format!(
            "{} is running and takes the group's settings at its next boot",
            client.name
        ));
    }
    match crate::application::group_sync::sync_client_with_group(state, client_id, true).await {
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(client = %client.name, error = %format!("{error:#}"), "could not apply group settings");
            Some(format!(
                "{} could not take the group's settings now: {error:#}",
                client.name
            ))
        }
    }
}

pub async fn set_client_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(assignment): Json<ClientGroupAssignment>,
) -> Result<Json<Value>, ApiError> {
    detached(async move {
        let _guard = state.client_mutations.lock_client(&id).await;
        client_groups::join_group(
            &state,
            &id,
            assignment.group_id.as_deref(),
            assignment.follow_group_image,
        )
        .await
        .map_err(group_error)?;
        let note = match assignment.group_id {
            Some(_) => apply_group_now(&state, &id).await,
            None => None,
        };
        Ok(Json(json!({ "note": note })))
    })
    .await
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

    async fn call(
        app: &Router,
        token: &str,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn insert_client(pool: &sqlx::SqlitePool, id: &str, ip: &str) {
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES (?, ?, ?, ?, 'pool/master', 0, 0, 1, '', '')")
            .bind(id)
            .bind(id)
            .bind(format!("02:00:00:00:00:{:02x}", ip.rsplit('.').next().unwrap().parse::<u8>().unwrap()))
            .bind(ip)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn group_lifecycle_tracks_members_and_the_next_free_address() {
        let (state, app, admin, user) = crate::api::security_tests::setup().await;
        insert_client(&state.db_pool, "pc1", "10.0.20.100").await;
        insert_client(&state.db_pool, "pc2", "10.0.20.101").await;

        let (status, group) = call(
            &app,
            &user,
            Method::POST,
            "/api/groups",
            Some(json!({
                "name": " Lab ",
                "master": "win11",
                "snapshot": "win11@v1",
                "ip_start": "10.0.20.100",
                "ip_end": "10.0.20.102",
                "keep_writeback": true,
                "use_game_disk": true,
                "game_disks": ["pool/games/g1", "pool/games/g1"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{group}");
        assert_eq!(group["name"], "Lab");
        assert_eq!(group["game_disks"], json!(["pool/games/g1"]));
        assert_eq!(group["next_free_ip"], "10.0.20.102");
        let id = group["id"].as_str().unwrap().to_string();

        // Joining applies the group at once to a powered-off client. This
        // group asks for nothing pc1 does not already have, so no storage is
        // touched; applying real changes is covered in `group_sync`.
        let (status, plain) = call(
            &app,
            &user,
            Method::POST,
            "/api/groups",
            Some(json!({ "name": "Plain" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{plain}");
        let plain_id = plain["id"].as_str().unwrap().to_string();
        let (status, joined) = call(
            &app,
            &user,
            Method::PUT,
            "/api/clients/pc1/group",
            Some(json!({ "group_id": plain_id, "follow_group_image": false })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{joined}");
        assert_eq!(joined["note"], Value::Null);
        let (_, groups) = call(&app, &user, Method::GET, "/api/groups", None).await;
        let listed = groups
            .as_array()
            .unwrap()
            .iter()
            .find(|group| group["id"] == plain_id.as_str())
            .unwrap();
        assert_eq!(listed["client_ids"], json!(["pc1"]));
        assert_eq!(listed["overriding_client_ids"], json!(["pc1"]));

        let (status, _) = call(
            &app,
            &user,
            Method::PUT,
            "/api/clients/missing/group",
            Some(json!({ "group_id": plain_id })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Operators manage groups but cannot remove them.
        let uri = format!("/api/groups/{plain_id}");
        let (status, _) = call(&app, &user, Method::DELETE, &uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&app, &admin, Method::DELETE, &uri, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Deleting the group keeps its members, ungrouped.
        let group_id: Option<String> =
            sqlx::query_scalar("SELECT group_id FROM clients WHERE id='pc1'")
                .fetch_one(&state.db_pool)
                .await
                .unwrap();
        assert_eq!(group_id, None);
        let _ = id;
    }

    #[tokio::test]
    async fn a_member_outside_the_group_range_is_offered_a_free_address() {
        use crate::application::client_groups::{member_defaults, set_client_group};
        let (state, app, admin, _) = crate::api::security_tests::setup().await;
        let pool = &state.db_pool;
        insert_client(pool, "inside", "10.0.20.100").await;
        insert_client(pool, "outside", "192.0.2.7").await;
        let (_, group) = call(
            &app,
            &admin,
            Method::POST,
            "/api/groups",
            Some(json!({
                "name": "Lab", "master": "win11", "snapshot": "win11@v1",
                "ip_start": "10.0.20.100", "ip_end": "10.0.20.101",
            })),
        )
        .await;
        let id = group["id"].as_str().unwrap();
        assert_eq!(member_defaults(pool, "outside").await.unwrap(), None);

        set_client_group(pool, "inside", Some(id), true)
            .await
            .unwrap();
        set_client_group(pool, "outside", Some(id), false)
            .await
            .unwrap();

        let inside = member_defaults(pool, "inside").await.unwrap().unwrap();
        assert_eq!(inside.ip, None);
        assert_eq!(inside.image, Some(("win11".into(), "win11@v1".into())));

        // Its own image is kept; its address moves into the range.
        let outside = member_defaults(pool, "outside").await.unwrap().unwrap();
        assert_eq!(outside.image, None);
        assert_eq!(outside.ip.as_deref(), Some("10.0.20.101"));
    }

    #[tokio::test]
    async fn invalid_and_conflicting_groups_are_rejected() {
        let (state, app, admin, _) = crate::api::security_tests::setup().await;
        let create = |body: Value| {
            let app = app.clone();
            let admin = admin.clone();
            async move { call(&app, &admin, Method::POST, "/api/groups", Some(body)).await }
        };

        let (status, _) = create(json!({
            "name": "Lab", "ip_start": "10.0.0.10", "ip_end": "10.0.0.20"
        }))
        .await;
        assert_eq!(status, StatusCode::OK);

        for (body, expected) in [
            (json!({ "name": "  " }), StatusCode::BAD_REQUEST),
            (json!({ "name": "lab" }), StatusCode::CONFLICT),
            (
                json!({ "name": "A", "ip_start": "10.0.0.20", "ip_end": "10.0.0.30" }),
                StatusCode::CONFLICT,
            ),
            (
                json!({ "name": "B", "ip_start": "10.0.1.9", "ip_end": "10.0.1.1" }),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({ "name": "C", "ip_start": "10.0.1.1" }),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({ "name": "D", "ip_start": "10.0.0.0", "ip_end": "10.1.0.0" }),
                StatusCode::BAD_REQUEST,
            ),
            // Nothing to follow: the master has no snapshot yet.
            (
                json!({ "name": "E", "master": "win11" }),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({ "name": "F", "master": "win11", "snapshot": "other@v1" }),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({ "name": "G", "use_game_disk": true, "game_disks": ["../etc"] }),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let (status, response) = create(body.clone()).await;
            assert_eq!(status, expected, "{body} -> {response}");
            assert!(response["code"].is_string() && response["message"].is_string());
        }

        // Draft images are not assignable, exactly as for a single client.
        sqlx::query("INSERT INTO images (id, name, os_type, size_gb, path, status, created_at, updated_at) VALUES ('d', 'draft', 'windows', 1, 'pool/draft', 'draft', '', '')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (status, _) = create(json!({
            "name": "H", "master": "draft", "snapshot": "draft@v1"
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
