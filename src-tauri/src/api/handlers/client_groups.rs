use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    api::error::api_error,
    application::{
        client_groups::{self, GroupError, GroupInput, GroupView},
        group_sync,
    },
    state::AppState,
};

type ApiError = (StatusCode, Json<Value>);

pub(crate) fn group_error(error: GroupError) -> ApiError {
    let status = match &error {
        GroupError::SavedChanges(blocked) => {
            let names: Vec<&str> = blocked.iter().map(|one| one.client.as_str()).collect();
            let (status, Json(mut body)) = api_error(
                StatusCode::CONFLICT,
                error.to_string(),
                json!({ "clients": names }),
            );
            body["code"] = json!("group_saved_changes");
            return (status, Json(body));
        }
        GroupError::NotUndone(_) => StatusCode::INTERNAL_SERVER_ERROR,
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
            let _guard = state
                .client_mutations
                .lock_client_and_addresses(client_id)
                .await;
            notes.extend(
                apply_group_now(&state, client_id)
                    .await
                    .map(|note| note.text),
            );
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

/// What the operator should know about a member after its group was applied.
struct MemberNote {
    text: String,
    /// The member still lacks some of the group's settings and will not get
    /// them by itself.
    needs_attention: bool,
}

impl MemberNote {
    fn attention(text: String) -> Option<Self> {
        Some(Self {
            text,
            needs_attention: true,
        })
    }
}

/// Applies the group's settings to a member that is powered off. A running
/// member is left alone and takes them at its next boot, except for its
/// address. Returns a note when the member did not take everything now. The
/// caller holds the client's mutation lock and the address lock.
async fn apply_group_now(state: &AppState, client_id: &str) -> Option<MemberNote> {
    let client = match state.application.clients.get_by_string(client_id).await {
        Ok(Some(client)) => client,
        Ok(None) => return None,
        Err(error) => return not_applied(client_id, &error),
    };
    let running = crate::infrastructure::iscsi::target_has_active_sessions(
        client.target_iqn.as_deref().unwrap_or_default(),
    )
    .unwrap_or(true);
    let mut kept = Vec::new();
    if !running {
        match group_sync::in_super_session(state, &client).await {
            Ok(false) => {}
            Ok(true) => {
                return MemberNote::attention(format!(
                    "{} has an open Super session and keeps its current settings; finish the session, then retry",
                    client.name
                ))
            }
            Err(error) => return not_applied(&client.name, &error),
        }
        match group_sync::sync_client_with_group(state, client_id, true).await {
            Ok(notes) => kept = notes,
            Err(error) => return not_applied(&client.name, &error),
        }
    }
    let defaults = match client_groups::member_defaults(&state.db_pool, client_id).await {
        Ok(defaults) => defaults?,
        Err(error) => return not_applied(&client.name, &error.into()),
    };
    if running {
        kept = group_sync::kept_at_next_boot(state, &client, &defaults).await;
    }
    if defaults.range_full {
        kept.push(format!(
            "{} keeps its address {} because the IP range of group '{}' has no free address. Enlarge the range or free an address, then retry.",
            client.name, client.ip, defaults.group_name
        ));
    } else if running && defaults.ip.is_some() {
        kept.push(format!(
            "{} keeps its address {}. Shut it down and retry to move it into the group's IP range.",
            client.name, client.ip
        ));
    }
    let needs_attention = !kept.is_empty();
    if running {
        let settings = if needs_attention {
            "other settings"
        } else {
            "settings"
        };
        kept.insert(
            0,
            format!(
                "{} is running and takes the group's {settings} at its next boot",
                client.name
            ) + if needs_attention { "." } else { "" },
        );
    }
    (!kept.is_empty()).then(|| MemberNote {
        text: kept.join(" "),
        needs_attention,
    })
}

fn not_applied(client: &str, error: &anyhow::Error) -> Option<MemberNote> {
    tracing::warn!(client, error = %format!("{error:#}"), "could not apply group settings");
    MemberNote::attention(format!(
        "{client} could not take the group's settings now: {error:#}"
    ))
}

/// Stores the membership and applies the group to a client that is powered
/// off. `needs_attention` in the answer says that the client joined but could
/// not take every setting; the same request can then be repeated.
pub async fn set_client_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(assignment): Json<ClientGroupAssignment>,
) -> Result<Json<Value>, ApiError> {
    detached(async move {
        // Joining may take the next free address of the group's range.
        let _guard = match assignment.group_id {
            Some(_) => state.client_mutations.lock_client_and_addresses(&id).await,
            None => state.client_mutations.lock_client(&id).await,
        };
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
        Ok(Json(json!({
            "needs_attention": note.as_ref().is_some_and(|note| note.needs_attention),
            "note": note.map(|note| note.text),
        })))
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
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES (?, ?, ?, ?, 'pool/master', 0, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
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

    /// No exports, so an address change never looks at this computer's.
    struct NoExports;

    impl crate::application::nvmeof_boot_service::NvmeExports for NoExports {
        fn connected_peers(&self) -> std::io::Result<std::collections::HashSet<String>> {
            Ok(Default::default())
        }
        fn remove(&self, _: &str) -> Result<bool, String> {
            Ok(false)
        }
    }

    /// The API on a database file opened the way the server opens it.
    async fn file_backed(directory: &std::path::Path) -> (crate::state::AppState, Router, String) {
        let pool = crate::state::AppState::open_database(&directory.join("diskless.db"))
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let (state, app, admin, _) = crate::api::security_tests::setup_on(pool, |state| {
            let services = std::sync::Arc::get_mut(&mut state.application).unwrap();
            services.nvmeof_boot = services
                .nvmeof_boot
                .clone()
                .with_target(std::sync::Arc::new(NoExports));
        })
        .await;
        state.settings.write().await.dhcp.enabled = false;
        (state, app, admin)
    }

    async fn join_all(
        app: &Router,
        token: &str,
        group: &str,
        clients: usize,
    ) -> Vec<(StatusCode, Value)> {
        let requests = (1..=clients).map(|number| {
            let (app, token) = (app.clone(), token.to_owned());
            let body = json!({ "group_id": group, "follow_group_image": false });
            tokio::spawn(async move {
                let uri = format!("/api/clients/pc{number}/group");
                call(&app, &token, Method::PUT, &uri, Some(body)).await
            })
        });
        let mut answers = Vec::new();
        for request in requests.collect::<Vec<_>>() {
            answers.push(request.await.unwrap());
        }
        answers
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_joins_share_out_the_range_and_report_when_it_is_full() {
        const CLIENTS: usize = 24;
        const FREE: usize = 20;
        let directory = tempfile::tempdir().unwrap();
        let (state, app, admin) = file_backed(directory.path()).await;
        for number in 1..=CLIENTS {
            insert_client(
                &state.db_pool,
                &format!("pc{number}"),
                &format!("192.0.2.{number}"),
            )
            .await;
        }
        let (status, group) = call(
            &app,
            &admin,
            Method::POST,
            "/api/groups",
            Some(json!({ "name": "Lab", "ip_start": "10.0.20.1", "ip_end": "10.0.20.20" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{group}");
        let id = group["id"].as_str().unwrap();

        let answers = join_all(&app, &admin, id, CLIENTS).await;
        let mut moved = std::collections::HashSet::new();
        let mut waiting = Vec::new();
        for (index, (status, body)) in answers.iter().enumerate() {
            let client = format!("pc{}", index + 1);
            assert_eq!(*status, StatusCode::OK, "{client}: {body}");
            let (ip, joined): (String, Option<String>) =
                sqlx::query_as("SELECT ip, group_id FROM clients WHERE id = ?")
                    .bind(&client)
                    .fetch_one(&state.db_pool)
                    .await
                    .unwrap();
            assert_eq!(joined.as_deref(), Some(id));
            if ip.starts_with("10.0.20.") {
                assert_eq!(body["needs_attention"], false, "{client}: {body}");
                assert_eq!(body["note"], Value::Null);
                assert!(moved.insert(ip), "an address was handed out twice");
            } else {
                assert_eq!(body["needs_attention"], true, "{client}: {body}");
                let note = body["note"].as_str().unwrap();
                assert!(
                    note.contains(&client) && note.contains("no free address"),
                    "{note}"
                );
                waiting.push(client);
            }
        }
        assert_eq!((moved.len(), waiting.len()), (FREE, CLIENTS - FREE));

        // Repeating the request finishes the job once an address is free.
        sqlx::query("UPDATE clients SET ip = '198.51.100.1' WHERE ip = '10.0.20.7'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let uri = format!("/api/clients/{}/group", waiting[0]);
        let (status, body) = call(
            &app,
            &admin,
            Method::PUT,
            &uri,
            Some(json!({ "group_id": id, "follow_group_image": false })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "needs_attention": false, "note": null }));
        let ip: String = sqlx::query_scalar("SELECT ip FROM clients WHERE id = ?")
            .bind(&waiting[0])
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(ip, "10.0.20.7");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn groups_can_be_created_and_deleted_at_the_same_time() {
        let directory = tempfile::tempdir().unwrap();
        let (_state, app, admin) = file_backed(directory.path()).await;
        let requests = (0..24).map(|number| {
            let (app, admin) = (app.clone(), admin.clone());
            tokio::spawn(async move {
                let (status, group) = call(
                    &app,
                    &admin,
                    Method::POST,
                    "/api/groups",
                    Some(json!({ "name": format!("Lab {number}") })),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{group}");
                let uri = format!("/api/groups/{}", group["id"].as_str().unwrap());
                let (status, body) = call(&app, &admin, Method::DELETE, &uri, None).await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            })
        });
        for request in requests.collect::<Vec<_>>() {
            request.await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_image_in_direct_use_is_explained_when_adding_a_client() {
        let (state, app, admin, _) = crate::api::security_tests::setup().await;
        crate::config::set_config(
            &state.config,
            &crate::types::AppConfig {
                settings: json!({ "zpool_name": "pool" }),
                ..Default::default()
            },
        );
        insert_client(&state.db_pool, "first", "192.0.2.1").await;
        let (status, body) = call(
            &app,
            &admin,
            Method::POST,
            "/api/clients",
            Some(json!({
                "name": "second", "mac": "02:00:00:00:01:02", "ip": "192.0.2.2",
                "master": "pool/master", "snapshot": null, "use_game_disk": false,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(
            message.contains("pool/master") && message.contains("first"),
            "{message}"
        );
    }
}
